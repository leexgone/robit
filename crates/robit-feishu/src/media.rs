//! 入站**媒体下载**（C11/C12）：把事件里的资源 key 换成本地文件。
//!
//! Task 10 Step 0 四分拆从 `platform.rs` 搬来，**行为逐字未变**；掩蔽 helper 与
//! `read_capped` 则按同一步骤的第 2 条**合并上移**到 [`crate::token`]——Task 4/5/8
//! 各留了一份掩蔽实现就是"多份纪律实现必然漂移"的开始，这里只引用、不再复刻。
//!
//! 为什么下载在这里而不在 [`crate::inbound`] 的 `on_event` 里：`on_event` 是同步 fn，
//! 坐在 C2 的 3 秒 ACK 窗口上；下载要发 HTTP、要写盘，只能落在事件泵。泵由
//! [`crate::platform`] 串行驱动，同一会话的回合顺序因此不变。
//!
//! 设计：`docs/robit-rfc-feishu-bot-design.md` §6.2（媒体下载段）、§3 C11/C12。
//!
//! **测试时钟警告**：本 crate 的 `reqwest` client 带真实 `connect_timeout`/`read_timeout`，
//! 而 `now_ms()` 与 `SendLimiter` 都走 `SystemTime`。`#[tokio::test(start_paused = true)]` 只
//! 推进 tokio 的虚拟时钟 ⇒ **凡走网络路径的用例禁用 `start_paused`**，否则请求会被瞬间超时
//! 打回、断言拿到 `0 次请求` 这种假信号（Task 10 实测踩过）。虚拟时钟只用于纯 `TokenCache
//! + wiremock` 且自己不带超时的用例。

use robit_agent::error::Result;
use robit_chatbot::adapter::{ChatMessage, MediaAttachment};
use serde_json::Value;
use tracing::warn;

use crate::dedup::now_ms;
use crate::platform::{internal, FeishuPlatformAdapter};
use crate::protocol::{classify_reject, message_resource_url, Reject};
use crate::token::{body_preview, read_capped};

impl FeishuPlatformAdapter {
    /// 给这条消息的附件补上 `local_path`。
    ///
    /// 下载失败的附件被**丢弃**：留着也没用——它的 `url` 只是个资源 key，
    /// manager 的通用下载会把 key 当 URL 再失败一次（`manager.rs:504-533`），
    /// 而正文里的 `[图片]` 占位已经把"这里本来有媒体"说清楚了。
    pub(crate) async fn attach_media(&self, message: &mut ChatMessage, message_id: Option<&str>) {
        if message.attachments.is_empty() {
            return;
        }
        let Some(message_id) = message_id else {
            warn!(
                "feishu: 事件里没有 message_id，{} 个入站附件无法下载，已丢弃",
                message.attachments.len()
            );
            message.attachments.clear();
            return;
        };

        let mut kept = Vec::with_capacity(message.attachments.len());
        for (index, att) in std::mem::take(&mut message.attachments)
            .into_iter()
            .enumerate()
        {
            match self.save_inbound_media(message_id, &att, index).await {
                Ok(done) => kept.push(done),
                Err(e) => warn!(
                    "feishu: 入站媒体下载失败 message_id={} file_key={}: {e}",
                    message_id, att.url
                ),
            }
        }
        message.attachments = kept;
    }

    /// `GET /open-apis/im/v1/messages/{message_id}/resources/{file_key}?type=image|file`
    /// （C11/C12）：带 `Authorization: Bearer <裸 token>`（`TokenCache::bearer` 返回裸值，
    /// 头由我们拼）；成功响应是**二进制流**不是 JSON，`content_type` 取响应头；
    /// 流式累加字节，超 `max_media_bytes` 拒收并**不留半截文件**；文件名过
    /// [`sanitize_filename`]。填上 `local_path` 后 manager 会跳过它的通用下载。
    ///
    /// `type=image` 不支持 Range，上传侧 30MB 上限（C12）也决定了这里无需分片。
    pub(crate) async fn save_inbound_media(
        &self,
        message_id: &str,
        att: &MediaAttachment,
        index: usize,
    ) -> Result<MediaAttachment> {
        if att.url.is_empty() {
            return Err(internal("feishu: 附件没有资源 key，无法下载".to_string()));
        }
        // `type` 是必填 query（C12）：image 用 image，file / 视频用 file。
        let kind = if att.content_type.starts_with("image/") {
            "image"
        } else {
            "file"
        };
        let url = message_resource_url(&self.config.domain, message_id, &att.url, kind);
        let token = self.tokens.bearer().await?;
        let mut response = self
            .http
            .get(&url)
            // TokenCache 给的是裸 token，这里自己拼方案名。
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .map_err(|e| internal(format!("feishu resource download request failed: {e}")))?;

        let status = response.status();
        let declared = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        // 成功是二进制流；非 2xx，或 200 配 JSON（`= {"code":!=0,...}` 的拒绝形态）
        // 都是失败。飞书在 HTTP 200 里也回错误体，所以两个条件都要看。
        if !status.is_success()
            || declared
                .as_deref()
                .is_some_and(|c| c.starts_with("application/json"))
        {
            let body = read_capped(&mut response).await;
            let code = serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|v| v.get("code").and_then(Value::as_i64))
                .unwrap_or(0);
            let reject = classify_reject(code, status.as_u16(), None);
            // Step 0.5：命中 token 失效族**必须**作废缓存，否则被提前踢掉的 token
            // 要等到自己的 TTL（最长 6900s）才换新的，这期间每一条入站媒体都失败，
            // 而且日志和"应用没进群"（234004，NotWritable 族）长得一模一样。
            // 其余四族一律不作废：频控要等、不可写要人来处理、Permanent 是我们的
            // bug、Unknown 是猜的——重取 token 对这四族同样无效，白打端点。
            if matches!(reject, Reject::TokenInvalid) {
                self.tokens.invalidate();
            }
            let family = match reject {
                Reject::RateLimited { .. } => "rate-limited",
                Reject::TokenInvalid => "token-invalid",
                Reject::NotWritable(_) => "not-writable",
                Reject::Permanent(_) => "permanent",
                Reject::Unknown => "unknown",
            };
            return Err(internal(format!(
                "feishu resource download refused: HTTP {} code {code} family {family} body {}",
                status.as_u16(),
                body_preview(&body)
            )));
        }

        // Content-Length 预检（有头就早退），随后流式累加再兜一层（远端可以撒谎/无头）。
        self.check_advertised_length(&response)?;
        let content_type = declared.unwrap_or_else(|| att.content_type.clone());
        let base = att
            .filename
            .clone()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| att.url.clone());
        let base = sanitize_filename(&base);
        // 已经有扩展名就不再补（远端文件名通常带着），否则按响应的 MIME 补一个。
        let ext = if std::path::Path::new(&base).extension().is_some() {
            String::new()
        } else {
            extension_for(&content_type)
        };
        let name = format!("fs-{}-{index}-{base}{ext}", now_ms());
        let dest = self.media_dir.join(&name);

        use tokio::io::AsyncWriteExt;
        tokio::fs::create_dir_all(&self.media_dir)
            .await
            .map_err(|e| internal(format!("feishu: 建媒体目录失败: {e}")))?;
        let mut file = tokio::fs::File::create(&dest)
            .await
            .map_err(|e| internal(format!("feishu: 建媒体文件失败: {e}")))?;
        let mut total: u64 = 0;
        let streamed: Result<()> = async {
            loop {
                let chunk = response
                    .chunk()
                    .await
                    .map_err(|e| internal(format!("feishu: 读媒体流失败: {e}")))?;
                let Some(chunk) = chunk else { break };
                total += chunk.len() as u64;
                if self.exceeds_limit(total) {
                    return Err(internal(self.over_limit_message()));
                }
                file.write_all(&chunk)
                    .await
                    .map_err(|e| internal(format!("feishu: 写媒体失败: {e}")))?;
            }
            file.flush()
                .await
                .map_err(|e| internal(format!("feishu: 写媒体失败: {e}")))?;
            Ok(())
        }
        .await;
        if let Err(e) = streamed {
            drop(file);
            let _ = tokio::fs::remove_file(&dest).await;
            return Err(e);
        }
        drop(file);
        if total == 0 {
            let _ = tokio::fs::remove_file(&dest).await;
            return Err(internal("feishu: 媒体响应是空 body，已拒收".to_string()));
        }

        Ok(MediaAttachment {
            content_type,
            url: att.url.clone(),
            filename: Some(name),
            size: Some(total),
            width: att.width,
            height: att.height,
            local_path: Some(dest),
        })
    }

    fn exceeds_limit(&self, total: u64) -> bool {
        self.max_media_bytes > 0 && total > self.max_media_bytes
    }

    fn over_limit_message(&self) -> String {
        format!(
            "feishu: 媒体超过单次下载上限 {} 字节，已拒收",
            self.max_media_bytes
        )
    }

    fn check_advertised_length(&self, response: &reqwest::Response) -> Result<()> {
        if self.max_media_bytes == 0 {
            return Ok(());
        }
        match response.content_length() {
            Some(len) if len > self.max_media_bytes => Err(internal(self.over_limit_message())),
            _ => Ok(()),
        }
    }
}

/// 把远端文件名/资源 key 收成单个安全的路径分量：丢控制字符、分隔符（`/ \ :`）换
/// 下划线、去掉前导非字母数字（`..\evil` → `evil`）、清掉尾部点号（Windows 不允许）、
/// 空结果兜底 `unnamed`。本地实现，不跨 crate 引私有函数。
pub(crate) fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|c| !c.is_control())
        .map(|c| match c {
            '/' | '\\' | ':' => '_',
            other => other,
        })
        .collect();
    let trimmed = cleaned
        .trim()
        .trim_start_matches(|c: char| !c.is_alphanumeric())
        .trim_end_matches('.')
        .trim();
    if trimmed.is_empty() {
        "unnamed".to_string()
    } else {
        trimmed.to_string()
    }
}

/// 落盘名缺扩展时按响应 `Content-Type` 补一个（`read` 工具与外部查看器都靠它认类型）。
/// 已有扩展名时不加。
fn extension_for(content_type: &str) -> String {
    let mime = content_type.split(';').next().unwrap_or("").trim();
    let ext = match mime {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "video/mp4" => "mp4",
        "application/pdf" => "pdf",
        _ => return String::new(),
    };
    format!(".{ext}")
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    use robit_chatbot::adapter::{MediaAttachment, PlatformAdapter, PlatformEvent};
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use crate::feishu_ws::Handler;
    use crate::inbound::tests::ws_event;
    use crate::inbound_map::tests::{message_event, with};
    use crate::platform::tests::{fake_feishu, feishu_config, TempDir};

    use super::*;

    fn image_attachment() -> MediaAttachment {
        MediaAttachment {
            content_type: "image/*".into(),
            url: "img_v2_abc".into(),
            filename: None,
            size: None,
            width: None,
            height: None,
            local_path: None,
        }
    }

    /// 发出资源下载请求那条（token 端点那条不算）。
    async fn download_request(server: &MockServer) -> wiremock::Request {
        server
            .received_requests()
            .await
            .expect("有请求记录")
            .into_iter()
            .find(|r| r.url.path().contains("/resources/"))
            .expect("应发出资源下载请求")
    }

    /// 裸 TCP 假服务器：**不发 Content-Length**（close-delimited），
    /// 用来钉住"流式累加字节"那一道闸门——wiremock 的 ResponseTemplate 总会带上
    /// Content-Length，只能验预检分支。
    async fn spawn_chunked_server(body: Vec<u8>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut head: Vec<u8> = Vec::new();
                let mut buf = [0u8; 1024];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                let mut reply: Vec<u8> = Vec::new();
                if head.starts_with(b"POST") {
                    let json: &[u8] =
                        br#"{"code":0,"msg":"ok","tenant_access_token":"t_canary_token_value","expire":3600}"#;
                    reply.extend_from_slice(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                            json.len()
                        )
                        .as_bytes(),
                    );
                    reply.extend_from_slice(json);
                } else {
                    // 关键：不带 Content-Length，body 由连接关闭定界。
                    reply.extend_from_slice(b"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\n\r\n");
                    reply.extend_from_slice(&body);
                };
                let _ = sock.write_all(&reply).await;
                let _ = sock.shutdown().await;
            }
        });
        format!("http://{addr}")
    }

    /// 媒体名 sanitize：目录分量、控制字符、纯点号都要处理（本地实现，不跨 crate 引私有函数）。
    #[test]
    fn sanitize_filename_keeps_a_single_safe_component() {
        assert_eq!(sanitize_filename("../../etc/passwd"), "etc_passwd");
        assert_eq!(sanitize_filename("报告\0.pdf"), "报告.pdf");
        assert_eq!(sanitize_filename(""), "unnamed");
        assert_eq!(sanitize_filename("."), "unnamed");
        assert_eq!(sanitize_filename("a/b/c.txt"), "a_b_c.txt");
    }
    // ------------------------------------------------------------- 媒体下载（泵侧）

    /// 下载请求必须带 `Authorization: Bearer <裸 token>` 与必填的 `type` query（C12），
    /// `Content-Type` 从响应头取回，文件落进 media 目录并填 `local_path`。
    #[tokio::test]
    async fn media_download_sends_bearer_auth_and_type_query() {
        let server = fake_feishu().await;
        Mock::given(method("GET"))
            .and(path(
                "/open-apis/im/v1/messages/om_trigger_1/resources/img_v2_abc",
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(b"PNGDATA".to_vec())
                    .insert_header("content-type", "image/png"),
            )
            .mount(&server)
            .await;
        let media = TempDir::new("auth");
        let adapter = FeishuPlatformAdapter::for_test_media(
            feishu_config(&server.uri()),
            media.path().to_path_buf(),
            1 << 20,
        );

        let att = adapter
            .save_inbound_media("om_trigger_1", &image_attachment(), 0)
            .await
            .expect("应下载成功");

        let request = download_request(&server).await;
        assert_eq!(
            request
                .headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default(),
            "Bearer t_canary_token_value",
            "TokenCache 给裸 token，Authorization 由我们自己拼"
        );
        assert!(
            request
                .url
                .query_pairs()
                .any(|(k, v)| k == "type" && v == "image"),
            "type 是必填 query（C12）: {}",
            request.url
        );
        assert_eq!(att.content_type, "image/png", "content_type 取响应头");
        assert!(
            att.local_path.as_ref().is_some_and(|p| p.exists()),
            "文件要落盘"
        );
        assert!(att.local_path.as_ref().unwrap().starts_with(media.path()));
        assert_eq!(att.size, Some(7), "记下真实字节数");
        assert_eq!(att.url, "img_v2_abc", "url 保留原 key 便于排障");
        // 无文件名时用资源 key 当基名，并按响应 MIME 补扩展名。
        let name = att.filename.clone().expect("落盘名要回传");
        assert!(name.starts_with("fs-"), "{name}");
        assert!(name.ends_with("-0-img_v2_abc.png"), "{name}");
        assert_eq!(
            att.local_path
                .as_ref()
                .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                .as_deref(),
            Some(name.as_str()),
            "filename 必须就是实际落盘名"
        );
    }

    /// 文件名过 `sanitize_filename`；非 `image/*` 的内容类型走 `type=file`。
    #[tokio::test]
    async fn media_download_sanitizes_remote_filename_and_picks_file_type() {
        let server = fake_feishu().await;
        Mock::given(method("GET"))
            .and(path("/open-apis/im/v1/messages/om_1/resources/file_v2_x"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(b"payload".to_vec())
                    .insert_header("content-type", "application/pdf"),
            )
            .mount(&server)
            .await;
        let media = TempDir::new("sanitize");
        let adapter = FeishuPlatformAdapter::for_test_media(
            feishu_config(&server.uri()),
            media.path().to_path_buf(),
            1 << 20,
        );
        let mut att = image_attachment();
        att.url = "file_v2_x".into();
        att.content_type = "video/mp4".into();
        att.filename = Some("../../..\x00恶意 报告.pdf".into());

        let done = adapter
            .save_inbound_media("om_1", &att, 0)
            .await
            .expect("非 image/* 应走 type=file 下载");
        let name = done
            .local_path
            .as_ref()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .expect("落盘名可见");
        assert!(
            !name.contains('/') && !name.contains('\\') && !name.contains(".."),
            "落盘名只能是单个路径分量: {name}"
        );
        assert!(
            name.chars().all(|c| !c.is_control()),
            "控制字符必须清掉: {name:?}"
        );
        assert!(name.ends_with("恶意 报告.pdf"), "{name}");
        assert_eq!(done.filename.as_deref(), Some(name.as_str()));

        let request = download_request(&server).await;
        assert!(
            request
                .url
                .query_pairs()
                .any(|(k, v)| k == "type" && v == "file"),
            "非 image/* 必须用 type=file: {}",
            request.url
        );
    }

    /// `Content-Length` 预检：上限之外直接拒收，不读 body、不留文件。
    #[tokio::test]
    async fn media_download_rejects_advertised_length_over_limit() {
        let server = fake_feishu().await;
        Mock::given(method("GET"))
            .and(path("/open-apis/im/v1/messages/om_1/resources/img_v2_abc"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(vec![b'x'; 4096])
                    .insert_header("content-type", "image/png"),
            )
            .mount(&server)
            .await;
        let media = TempDir::new("length");
        let adapter = FeishuPlatformAdapter::for_test_media(
            feishu_config(&server.uri()),
            media.path().to_path_buf(),
            1024,
        );

        let err = adapter
            .save_inbound_media("om_1", &image_attachment(), 0)
            .await
            .expect_err("4KB 正文配 1KB 上限必须被拒");
        assert!(
            err.to_string().contains("1024"),
            "错误要给出上限便于自查: {err}"
        );
        assert_eq!(dir_count(media.path()), 0, "拒收后不能留下文件");
    }

    /// 流式累加闸门：响应**不带** `Content-Length` 时，靠逐块累加撞上限，
    /// 拒收并删掉已写入的半截文件（远端可以撒谎或不声明长度）。
    #[tokio::test]
    async fn media_download_rejects_undisclosed_stream_over_limit_and_leaves_no_file() {
        let domain = spawn_chunked_server(vec![b'x'; 4096]).await;
        let media = TempDir::new("stream");
        let adapter = FeishuPlatformAdapter::for_test_media(
            feishu_config(&domain),
            media.path().to_path_buf(),
            1024,
        );

        let err = tokio::time::timeout(
            Duration::from_secs(10),
            adapter.save_inbound_media("om_1", &image_attachment(), 0),
        )
        .await
        .expect("假服务器应尽快回包")
        .expect_err("无 Content-Length 的 4KB 正文配 1KB 上限必须被累加闸门拒收");
        assert!(err.to_string().contains("1024"), "错误要给出上限: {err}");
        assert_eq!(dir_count(media.path()), 0, "拒收后不能留下半截文件");
    }

    /// 目录里的文件数。**目录不存在即失败**：`check_advertised_length` 在建目录之前
    /// 就返回，若这里退化成 `unwrap_or(0)`，"拒收后不留文件"会变成恒真断言。
    fn dir_count(dir: &Path) -> usize {
        std::fs::read_dir(dir)
            .expect("媒体目录应存在（TempDir::new 已建）")
            .count()
    }

    /// 飞书用 JSON 错误体（HTTP 200 + `code != 0`）回绝下载时：错误要能诊断，
    /// 但**不得**把响应体里的 token 原值带进错误串（裁定 9 的反向断言）。
    #[tokio::test]
    async fn media_download_rejection_does_not_leak_secrets() {
        let server = fake_feishu().await;
        Mock::given(method("GET"))
            .and(path("/open-apis/im/v1/messages/om_1/resources/img_v2_abc"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "code": 234004,
                "msg": "Bot should be in the chat to access the resource",
                "tenant_access_token": "t_canary_token_value"
            })))
            .mount(&server)
            .await;
        let media = TempDir::new("reject");
        let adapter = FeishuPlatformAdapter::for_test_media(
            feishu_config(&server.uri()),
            media.path().to_path_buf(),
            1 << 20,
        );

        let err = adapter
            .save_inbound_media("om_1", &image_attachment(), 0)
            .await
            .expect_err("HTTP 200 配 code != 0 必须判为失败");
        let text = err.to_string();
        assert!(text.contains("234004"), "要带上平台 code 便于诊断: {text}");
        assert!(
            text.contains("not-writable"),
            "234004 应按不可写族报出（C11）: {text}"
        );
        assert!(
            !text.contains("t_canary_token_value"),
            "错误串不得回显响应体里的 token 值: {text}"
        );
        assert!(
            !text.contains("secret_test"),
            "错误串不得回显 app_secret: {text}"
        );
    }

    /// 非 2xx 的纯文本错误体同样不得原样回显。
    #[tokio::test]
    async fn media_download_http_error_does_not_echo_raw_body() {
        let server = fake_feishu().await;
        Mock::given(method("GET"))
            .and(path("/open-apis/im/v1/messages/om_1/resources/img_v2_abc"))
            .respond_with(
                ResponseTemplate::new(403)
                    .set_body_string("forbidden, token=t_canary_token_value please retry"),
            )
            .mount(&server)
            .await;
        let media = TempDir::new("httperr");
        let adapter = FeishuPlatformAdapter::for_test_media(
            feishu_config(&server.uri()),
            media.path().to_path_buf(),
            1 << 20,
        );

        let err = adapter
            .save_inbound_media("om_1", &image_attachment(), 0)
            .await
            .expect_err("非 2xx 必须失败");
        let text = err.to_string();
        assert!(text.contains("403"), "要带上 HTTP 状态: {text}");
        assert!(
            !text.contains("t_canary_token_value"),
            "非 JSON 错误体也不得原样回显: {text}"
        );
    }

    /// 泵侧链路闭合证明：`on_event → 泵（下载媒体、填 local_path）→ recv_event`。
    /// C11 说 manager 见 `local_path` 才跳过它的通用下载，而映射只给出 `image_key`
    /// （不是可 GET 的地址），所以媒体必须由泵下载——这条用例钉的就是这件事。
    #[tokio::test]
    async fn pump_downloads_media_before_forwarding() {
        let server = fake_feishu().await;
        Mock::given(method("GET"))
            .and(path(
                "/open-apis/im/v1/messages/om_trigger_1/resources/img_v2_abc",
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(b"PNGDATA".to_vec())
                    .insert_header("content-type", "image/png"),
            )
            .mount(&server)
            .await;
        let media = TempDir::new("pump");
        let adapter = FeishuPlatformAdapter::for_test_media(
            feishu_config(&server.uri()),
            media.path().to_path_buf(),
            1 << 20,
        );

        let frames = adapter.take_pump_receiver().expect("泵通道只能取一次");
        let handle = tokio::spawn(adapter.clone().run_inbound_pump(frames));

        let image_event = with(
            message_event(json!({"image_key": "img_v2_abc"})),
            &[("/event/message/message_type", json!("image"))],
        );
        adapter.bridge().on_event(ws_event(image_event));

        let got = tokio::time::timeout(Duration::from_secs(10), adapter.recv_event())
            .await
            .expect("泵应在超时前投出消息")
            .expect("recv_event 应成功");
        let msg = match got {
            PlatformEvent::Message(m) => m,
            other => panic!("应是 Message, got {other:?}"),
        };
        assert_eq!(msg.attachments.len(), 1, "{msg:?}");
        assert!(
            msg.attachments[0]
                .local_path
                .as_ref()
                .is_some_and(|p| p.exists()),
            "泵必须已把媒体落到本地: {:?}",
            msg.attachments[0]
        );
        assert_eq!(msg.attachments[0].content_type, "image/png");
        assert_eq!(
            adapter.reply_msg_id("user:ou_sender").await.as_deref(),
            Some("om_trigger_1"),
            "泵登记的触发消息 id 要能被 reply 路径取到"
        );
        handle.abort();
    }

    /// 同会话连着两条带媒体的消息：各自的 `message_id` 必须配各自的 key
    /// （用"最近一条"兜会拿错 id 撞 234003，媒体白丢）。
    #[tokio::test]
    async fn pump_pairs_each_attachment_with_its_own_message_id() {
        let server = fake_feishu().await;
        for (mid, key) in [("om_first", "img_first"), ("om_second", "img_second")] {
            Mock::given(method("GET"))
                .and(path(format!(
                    "/open-apis/im/v1/messages/{mid}/resources/{key}"
                )))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_bytes(b"DATA".to_vec())
                        .insert_header("content-type", "image/png"),
                )
                .mount(&server)
                .await;
        }
        let media = TempDir::new("pairing");
        let adapter = FeishuPlatformAdapter::for_test_media(
            feishu_config(&server.uri()),
            media.path().to_path_buf(),
            1 << 20,
        );
        let frames = adapter.take_pump_receiver().expect("泵通道只能取一次");
        let handle = tokio::spawn(adapter.clone().run_inbound_pump(frames));

        for (event_id, mid, key) in [
            ("e-first", "om_first", "img_first"),
            ("e-second", "om_second", "img_second"),
        ] {
            let event = with(
                message_event(json!({"image_key": key})),
                &[
                    ("/header/event_id", json!(event_id)),
                    ("/event/message/message_id", json!(mid)),
                    ("/event/message/message_type", json!("image")),
                ],
            );
            adapter.bridge().on_event(ws_event(event));
        }

        let mut paths = Vec::new();
        for _ in 0..2 {
            let got = tokio::time::timeout(Duration::from_secs(10), adapter.recv_event())
                .await
                .expect("两条消息都要投出来")
                .expect("recv_event 应成功");
            let PlatformEvent::Message(msg) = got else {
                panic!("应是 Message")
            };
            assert_eq!(msg.attachments.len(), 1, "各自的媒体都不能丢: {msg:?}");
            paths.push(
                msg.attachments[0]
                    .local_path
                    .as_ref()
                    .expect("已落盘")
                    .clone(),
            );
        }
        assert_ne!(paths[0], paths[1], "两条消息的媒体应是两个不同文件");

        let requests = server.received_requests().await.unwrap();
        let downloaded: Vec<String> = requests
            .iter()
            .filter(|r| r.url.path().contains("/resources/"))
            .map(|r| r.url.path().to_string())
            .collect();
        assert_eq!(
            downloaded,
            vec![
                "/open-apis/im/v1/messages/om_first/resources/img_first",
                "/open-apis/im/v1/messages/om_second/resources/img_second",
            ],
            "message_id 必须按投递顺序与各自的 key 配对"
        );
        handle.abort();
    }

    /// **不变量**：媒体下载失败只丢附件，不丢回合——正文（含 `[图片]` 占位）仍要
    /// 投给 manager。这是"绝不静默丢消息"的底线，也是后人最顺手改坏的地方
    /// （给 `attach_media` 加个 `return` / 给泵加个 `continue` 就会把整条消息吃掉）。
    #[tokio::test]
    async fn pump_forwards_text_when_media_download_fails() {
        let server = fake_feishu().await;
        Mock::given(method("GET"))
            .and(path(
                "/open-apis/im/v1/messages/om_trigger_1/resources/img_v2_abc",
            ))
            .respond_with(ResponseTemplate::new(403).set_body_string("bot not in chat"))
            .mount(&server)
            .await;
        let media = TempDir::new("mediafail");
        let adapter = FeishuPlatformAdapter::for_test_media(
            feishu_config(&server.uri()),
            media.path().to_path_buf(),
            1 << 20,
        );
        let frames = adapter.take_pump_receiver().expect("泵通道只能取一次");
        let handle = tokio::spawn(adapter.clone().run_inbound_pump(frames));

        let image_event = with(
            message_event(json!({"image_key": "img_v2_abc"})),
            &[("/event/message/message_type", json!("image"))],
        );
        adapter.bridge().on_event(ws_event(image_event));

        let got = tokio::time::timeout(Duration::from_secs(10), adapter.recv_event())
            .await
            .expect("下载失败也必须把消息投出去（不得静默丢回合）")
            .expect("recv_event 应成功");
        let msg = match got {
            PlatformEvent::Message(m) => m,
            other => panic!("应是 Message, got {other:?}"),
        };
        assert!(msg.attachments.is_empty(), "失败的附件不带着走: {msg:?}");
        assert_eq!(msg.text, "[图片]", "正文占位必须留着: {:?}", msg.text);
        assert_eq!(dir_count(media.path()), 0, "403 之后不该留下文件");
        handle.abort();
    }

    /// Step 0.5 的钉子：入站媒体命中 `Reject::TokenInvalid` 必须作废 token 缓存。
    ///
    /// 不作废的后果：token 被提前踢掉（改密 / 后台停用 / 租户切换）之后，缓存要等到
    /// 自己的 TTL（最长 6900s）才刷新，这期间**每一条**入站媒体都失败；而日志里它
    /// 长得和"应用没进群"（234004）一模一样，运维只能瞎猜。
    ///
    /// 断言的比较对象是 token 端点的**命中次数**与两次下载各自带的
    /// **Authorization 值**：令牌按请求轮换（t-1 / t-2），作废生效 ⇒ 第二次下载是
    /// `Bearer t-2`；不作废 ⇒ 缓存还在用死 token，端点只被打过一次、两次下载同值。
    /// 单看"下载失败"证不出这条（两个世界都失败）。
    #[tokio::test]
    async fn media_download_token_invalid_invalidates_the_cached_token() {
        let server = MockServer::start().await;
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&hits);
        Mock::given(method("POST"))
            .and(path("/open-apis/auth/v3/tenant_access_token/internal"))
            .respond_with(move |_: &wiremock::Request| {
                let n = counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                ResponseTemplate::new(200).set_body_json(json!({
                    "code": 0, "msg": "ok",
                    "tenant_access_token": format!("t-{n}"), "expire": 7200,
                }))
            })
            .mount(&server)
            .await;
        // 资源端点恒拒 401 + 99991663（invalid access token）。
        Mock::given(method("GET"))
            .and(path("/open-apis/im/v1/messages/om_1/resources/img_v2_abc"))
            .respond_with(ResponseTemplate::new(401).set_body_json(json!({
                "code": 99991663, "msg": "invalid access token"
            })))
            .mount(&server)
            .await;

        let media = TempDir::new("inval");
        let adapter = FeishuPlatformAdapter::for_test_media(
            feishu_config(&server.uri()),
            media.path().to_path_buf(),
            1 << 20,
        );
        let att = image_attachment();

        adapter
            .save_inbound_media("om_1", &att, 0)
            .await
            .expect_err("token 被拒必须报失败");
        adapter
            .save_inbound_media("om_1", &att, 1)
            .await
            .expect_err("假服务器恒拒，重取后的 token 同样被拒");

        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "第一次被拒后必须 invalidate() 让第二次下载重取 token；只取一次说明缓存还在用死 token"
        );
        let auths: Vec<String> = server
            .received_requests()
            .await
            .expect("有请求记录")
            .iter()
            .filter(|r| r.url.path().contains("/resources/"))
            .filter_map(|r| {
                r.headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string)
            })
            .collect();
        assert_eq!(
            auths,
            vec!["Bearer t-1".to_string(), "Bearer t-2".to_string()],
            "两次下载必须带不同的 token（第二次是重取来的）"
        );
    }

    /// 对照臂：**非** token 失效族（234004 = 机器人不在会话内）不得作废缓存。
    /// 作废一次就多打一次 token 端点，而"没进群"重取一万次 token 也不会好——
    /// 两个家族的处置互斥（设计 §6.4）。断言的比较对象还是 token 端点命中次数。
    #[tokio::test]
    async fn media_download_not_writable_does_not_invalidate_token() {
        let server = fake_feishu().await;
        Mock::given(method("GET"))
            .and(path("/open-apis/im/v1/messages/om_1/resources/img_v2_abc"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "code": 234004, "msg": "Bot should be in the chat to access the resource"
            })))
            .mount(&server)
            .await;
        let media = TempDir::new("notinval");
        let adapter = FeishuPlatformAdapter::for_test_media(
            feishu_config(&server.uri()),
            media.path().to_path_buf(),
            1 << 20,
        );
        let att = image_attachment();

        adapter
            .save_inbound_media("om_1", &att, 0)
            .await
            .unwrap_err();
        let err = adapter
            .save_inbound_media("om_1", &att, 1)
            .await
            .unwrap_err();

        let token_hits = server
            .received_requests()
            .await
            .expect("有请求记录")
            .iter()
            .filter(|r| r.url.path().contains("tenant_access_token"))
            .count();
        assert_eq!(
            token_hits, 1,
            "不可写族不得重取 token（重取同样无效，白打端点）"
        );
        assert!(err.to_string().contains("234004"), "{err}");
    }
}

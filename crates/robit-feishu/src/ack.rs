//! 回合回执表情：飞书这一端的"正在处理"状态。
//!
//! ## 为什么不是原生 typing
//!
//! 飞书开放平台**没有**输入状态接口。官方 `im/v1` 方法列表（消息管理 / 图片 / 文件 /
//! 消息卡片 / 表情回复 / 加急 / Pin / URL 预览）里逐条都没有 typing 端点，
//! <https://open.feishu.cn/document/server-docs/im-v1/introduction>。所以基座那个
//! [`robit_chatbot::adapter::PlatformAdapter::set_typing`] 钩子在 QQ / 微信那边是"原生
//! 临时状态"，在这一端只能渲染成**用户消息上的一枚表情回复**：
//!
//! ```text
//! 回合开始  → POST   /im/v1/messages/{入站 msg_id}/reactions   {"reaction_type":{"emoji_type":"Typing"}}
//! 回合结束  → DELETE /im/v1/messages/{同一 msg_id}/reactions/{reaction_id}
//! ```
//!
//! 这是飞书生态里通行做法（hermes-agent、cherry-studio、octo-agent 都是同一手），
//! 而不是我们自创的近似。**撤销必须凭添加时拿回的 `reaction_id`**：官方限制写着
//! "只能删除由自己添加的表情回复"，没有按 emoji 名撤的写法，所以那张小表是必需的。
//!
//! ## 生命周期为什么整个搬进一条通道
//!
//! `set_typing` 的契约是"立刻返回，绝不挡在回合关键路径上"（基座 `adapter.rs` 写死了
//! 这条）。若在 trait 方法里做 HTTP，一次 200ms 的回执就会把回合的第一帧推迟 200ms；
//! 若用 `Mutex<HashMap<..>>` + 每枚徽章一条任务，就要处理"POST 还在路上时回合已经结束"
//! 这种交错——撤销拿不到 id、或撤错代际。
//!
//! 这里的做法是：`set_ack` 只做一次 `send`（零 await、零 HTTP），**所有状态归一个任务
//! 顺序处理**。单写者把交错问题直接消掉了：`Set(true)` 排在 `Set(false)` 前面，工作
//! 任务就必然先完成 POST 再发 DELETE，`reaction_id` 一定在手里，不需要代际号、不需要
//! 取消令牌、不需要任何锁。
//!
//! ## 三个必须承认的差别（与微信原生 typing 相比）
//!
//! 1. **表情不会自己过期**。微信 sendtyping 是客户端侧临时态，进程死了状态随之消失；
//!    这里的徽章是持久装饰，收尾信号丢了它就永久挂着。所以有一条 TTL 扫描兜底
//!    （`typing_hold_secs`，缺省 600s），下线时也主动清一遍。硬 `kill` / 断电仍会留下
//!    残留，本模块不假装能解决——要根治得把 id 持久化后下次启动补撤，见 roadmap。
//! 2. **不占发送配额，但也不隐形**。它是会话里所有人可见的一条消息装饰，属于
//!    `RejectCtx::arms_send_bucket = false` 那一族：表情是**第四个**配额域（接口级
//!    1000 次/分、50 次/秒），它失败或撞限丝毫不说明"这个会话还能不能发消息"。
//! 3. **只在有入站锚点时点亮**。回执挂在触发本轮的那条用户消息上，宿主主动推送
//!    （没有入站消息）时无处可挂，直接跳过——不为了"看起来在忙"去新发一条消息。

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use tokio::sync::mpsc;
use tracing::{debug, warn};

use crate::dedup::now_ms;
use crate::outbound::{RejectCtx, JSON_CONTENT_TYPE};
use crate::platform::FeishuPlatformAdapter;
use crate::protocol::{build_reaction_content, reaction_url, reactions_url, Reject};

/// `lit` 表的条数上界。正常收尾会自己清空，这条只挡"配了 `typing_hold_secs = 0`
/// （永不过期）又碰上大量会话"的极端形状。
const ACK_LIT_CAP: usize = 512;

/// 一次回执状态变更（基座的 `set_typing` 翻成它）。
///
/// `message_id` 只在点亮时需要；撤销沿用表里已登记的那条消息，所以那是 `None`。
#[derive(Debug, Clone)]
pub(crate) struct AckRequest {
    pub(crate) chat_id: String,
    pub(crate) message_id: Option<String>,
    pub(crate) active: bool,
}

/// 一枚挂着的徽章：撤它需要的两把钥匙 + TTL 读数。
#[derive(Debug, Clone)]
struct Badge {
    message_id: String,
    /// `None` = 平台说加成功了却没回 `reaction_id`。此时本进程再也撤不掉它，
    /// 但仍占住表位——否则每一回合都会再贴一枚上去。
    reaction_id: Option<String>,
    lit_ms: u64,
}

/// 一次回执调用的失败族。分族口径与出站一致（**处置互斥**），但只留回执用得到的三档。
#[derive(Debug, PartialEq, Eq)]
enum AckFailure {
    /// 我们的拼装/配置 bug（`231001` 键名不在官方表里、`231013`/`231014` 请求体组装错）。
    /// 重试、重取 token、等待都同样无用 ⇒ **熔断**。
    Ours,
    /// 这条消息 / 这个会话现在挂不上（已撤回、机器人不在会话、用户屏蔽、外部群、
    /// 不在可用范围…）。跳过本次，**不熔断**——下一条消息很可能就能挂。
    Barred,
    /// 其余：频控、未识别码、传输层与 token 端点自己失败。等就好，本次放弃。
    Transient,
}

fn classify_ack_failure(family: Option<Reject>) -> AckFailure {
    match family {
        Some(Reject::Permanent(_)) => AckFailure::Ours,
        Some(Reject::NotWritable(_)) => AckFailure::Barred,
        _ => AckFailure::Transient,
    }
}

// ===========================================================================
// 投递侧：trait 方法 → 通道
// ===========================================================================

impl FeishuPlatformAdapter {
    /// 起回执工作任务并把句柄交出去（`spawn_channels` 调用；测试也直接用它）。
    ///
    /// 句柄**不进看门狗**：这条链路失能只意味着"没有回执徽章"，不该被读成
    /// "长连接链路挂了"（看门狗那条路会判 fatal 并走 203 退出码）。
    pub(crate) fn spawn_ack_worker(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let rx = self
            .take_ack_receiver()
            .expect("回执通道必须被取走一次（否则 set_typing 的投递无界增长）");
        tokio::spawn(run_ack_worker(Arc::clone(self), rx))
    }

    /// 点亮 / 撤销本会话的回执徽章。**只投递，不等待**。
    ///
    /// 幂等与去重在工作任务里做（那里才有"已经挂着"这个状态），这里连表都不碰，
    /// 所以回合关键路径上的成本是一次 `last_inbound_msg` 读锁 + 一次 channel send。
    pub(crate) async fn set_ack(&self, chat_id: &str, active: bool) {
        if !self.config.ack_enabled || self.ack_dead.load(Ordering::Relaxed) {
            return;
        }
        let message_id = if active {
            self.reply_msg_id(chat_id).await
        } else {
            None
        };
        let req = AckRequest {
            chat_id: chat_id.to_string(),
            message_id,
            active,
        };
        if self.ack_tx.send(req).is_err() {
            // 接收端已被 drop：工作任务退出过（或从未被 `take_ack_receiver` 接走后又丢了）。
            // 回执是装饰性的，为它报错或重启进程都不对，所以：**进程内不再尝试**，只说一次。
            self.ack_dead.store(true, Ordering::Relaxed);
            warn!("feishu: 回执通道无人接收（工作任务已退出），本进程内停用回合回执表情（不影响收发消息）");
        }
    }

    /// POST 一枚表情回复，拿回 `reaction_id`（平台没回 = `Ok(None)`）。
    ///
    /// 模块私有：只有本文件的工作任务会调它， widen 到 `pub(crate)` 只会让
    /// "谁能绕过 TTL 直接加表情"这条边界变模糊。
    async fn add_reaction(
        &self,
        chat_id: &str,
        message_id: &str,
    ) -> Result<Option<String>, AckFailure> {
        let url = reactions_url(&self.config.domain, message_id);
        let body = build_reaction_content(&self.config.ack_emoji);
        let ctx = RejectCtx {
            what: "reaction-add",
            chat_id,
            // 表情是第四个配额域，与 per-chat 发送桶互不相干（同 PATCH 编辑的裁定 4）。
            arms_send_bucket: false,
        };
        let data = self
            .send_with_token_retry(
                |token| {
                    self.http
                        .post(&url)
                        .header(AUTHORIZATION, format!("Bearer {token}"))
                        .header(CONTENT_TYPE, JSON_CONTENT_TYPE)
                        .body(body.clone())
                },
                &ctx,
            )
            .await
            .map_err(|boxed| {
                let (err, family) = *boxed;
                let kind = classify_ack_failure(family);
                // 只有熔断那一档值得 WARN：它说明配置错了，说一次操作者就该去改。
                // 其余各族共享层已经按族落过日志（NotWritable 是 WARN），这里补一行
                // 带 msg_id 的归因即可，别把"用户把消息撤了"刷成告警。
                match kind {
                    AckFailure::Ours => warn!(
                        "feishu: 加回执表情失败，判定为我们的配置/拼装问题，停用回执表情: \
                         chat_id={chat_id} emoji_type={:?} {}",
                        self.config.ack_emoji, err
                    ),
                    AckFailure::Barred | AckFailure::Transient => debug!(
                        "feishu: 本回合无回执表情: chat_id={chat_id} msg_id={message_id} {err}"
                    ),
                }
                if kind == AckFailure::Ours {
                    self.ack_dead.store(true, Ordering::Relaxed);
                }
                kind
            })?;
        Ok(data
            .get("reaction_id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string))
    }

    /// DELETE 自己加过的那一枚。失败一律只 `debug`：撤不掉的后果只是徽章多挂一会儿，
    /// 而"能不能撤"完全不说明别的出站能力。
    async fn drop_reaction(&self, chat_id: &str, badge: &Badge) {
        let Some(reaction_id) = badge.reaction_id.as_deref() else {
            return; // 当初就没拿到 id，无从撤起
        };
        let url = reaction_url(&self.config.domain, &badge.message_id, reaction_id);
        let ctx = RejectCtx {
            what: "reaction-del",
            chat_id,
            arms_send_bucket: false,
        };
        if let Err(boxed) = self
            .send_with_token_retry(
                |token| {
                    self.http
                        .delete(&url)
                        .header(AUTHORIZATION, format!("Bearer {token}"))
                        .header(CONTENT_TYPE, JSON_CONTENT_TYPE)
                },
                &ctx,
            )
            .await
        {
            let (err, _) = *boxed;
            debug!(
                "feishu: 回执表情没撤掉（徽章会挂到 TTL 或被下次清扫）: chat_id={chat_id} {err}"
            );
        }
    }
}

// ===========================================================================
// 工作侧：单写者状态机
// ===========================================================================

/// 回执工作任务：顺序消费 [`AckRequest`]，自己持有 `chat_id → Badge` 这张唯一的表。
pub(crate) async fn run_ack_worker(
    adapter: Arc<FeishuPlatformAdapter>,
    mut rx: mpsc::UnboundedReceiver<AckRequest>,
) {
    let hold = adapter.config.ack_hold;
    let mut lit: HashMap<String, Badge> = HashMap::new();
    // TTL 扫描节拍：最多晚 1/10 个窗撤除；`hold = 0`（不过期）时这一路彻底挂起。
    let mut sweep = tokio::time::interval(if hold.is_zero() {
        Duration::from_secs(u64::MAX / 4)
    } else {
        (hold / 10).max(Duration::from_millis(50))
    });
    loop {
        tokio::select! {
            biased;
            // 关停优先：先把已经挂着的徽章清掉，再退出。
            _ = adapter.shutdown.cancelled() => {
                flush_badges(&adapter, &mut lit, "shutdown").await;
                return;
            }
            cmd = rx.recv() => {
                let Some(req) = cmd else {
                    // 发送端随适配器一起被 drop：进程在收尾，撤干净再走。
                    flush_badges(&adapter, &mut lit, "channel closed").await;
                    return;
                };
                handle_request(&adapter, &mut lit, req).await;
            }
            _ = sweep.tick() => {
                if !hold.is_zero() {
                    expire_badges(&adapter, &mut lit, hold).await;
                }
            }
        }
    }
}

async fn handle_request(
    adapter: &Arc<FeishuPlatformAdapter>,
    lit: &mut HashMap<String, Badge>,
    req: AckRequest,
) {
    if req.active {
        let Some(message_id) = req.message_id else {
            // 没有入站锚点（宿主主动推送，或事件里缺 message_id）。无处可挂：
            // 回执的价值在于"贴在你那句话下面"，为它另发一条消息正好违背初衷。
            debug!(
                "feishu: 本回合没有可挂回执的入站消息，跳过: chat_id={}",
                req.chat_id
            );
            return;
        };
        if lit.contains_key(&req.chat_id) {
            return; // 已经挂着了，一枚就够（重复 POST 只会撞 231015）
        }
        // 失败路径不在这里处理：`add_reaction` 已按族落好日志并在必要时熔断，
        // 这里不占表位就是全部该做的。
        if let Ok(reaction_id) = adapter.add_reaction(&req.chat_id, &message_id).await {
            if reaction_id.is_none() {
                warn!("feishu: 加表情成功但响应里没有 reaction_id，本进程撤不掉这枚徽章");
            }
            evict_overflow(adapter, lit).await;
            lit.insert(
                req.chat_id.clone(),
                Badge {
                    message_id,
                    reaction_id,
                    lit_ms: now_ms(),
                },
            );
        }
    } else if let Some(badge) = lit.remove(&req.chat_id) {
        adapter.drop_reaction(&req.chat_id, &badge).await;
    }
}

/// 表满了：把挂得最久的那枚**撤掉**再腾位（不是悄悄丢弃——丢弃等于永久留下徽章）。
async fn evict_overflow(adapter: &Arc<FeishuPlatformAdapter>, lit: &mut HashMap<String, Badge>) {
    while lit.len() >= ACK_LIT_CAP {
        let oldest = lit
            .iter()
            .min_by_key(|(_, badge)| badge.lit_ms)
            .map(|(chat, _)| chat.clone());
        let Some(chat) = oldest else { return };
        let Some(badge) = lit.remove(&chat) else {
            return;
        };
        debug!("feishu: 回执表已满（{ACK_LIT_CAP}），先撤最旧的一枚: chat_id={chat}");
        adapter.drop_reaction(&chat, &badge).await;
    }
}

/// TTL 兜底：收尾信号没来（回合卡住、任务被硬停、撤删除了错）时的最后一道。
async fn expire_badges(
    adapter: &Arc<FeishuPlatformAdapter>,
    lit: &mut HashMap<String, Badge>,
    hold: Duration,
) {
    let now = now_ms();
    let hold_ms = hold.as_millis() as u64;
    let stale: Vec<String> = lit
        .iter()
        .filter(|(_, badge)| now.saturating_sub(badge.lit_ms) >= hold_ms)
        .map(|(chat, _)| chat.clone())
        .collect();
    for chat in stale {
        let Some(badge) = lit.remove(&chat) else {
            continue;
        };
        debug!(
            "feishu: 回执徽章挂满 {hold:?} 仍无收尾信号，主动撤除: chat_id={chat} msg_id={}",
            badge.message_id
        );
        adapter.drop_reaction(&chat, &badge).await;
    }
}

/// 下线清扫：把还挂着的徽章全部撤掉，best-effort。
async fn flush_badges(
    adapter: &Arc<FeishuPlatformAdapter>,
    lit: &mut HashMap<String, Badge>,
    why: &str,
) {
    if lit.is_empty() {
        return;
    }
    debug!("feishu: {why} 前清扫 {} 枚回执徽章", lit.len());
    for (chat, badge) in lit.drain() {
        adapter.drop_reaction(&chat, &badge).await;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use robit_chatbot::adapter::{PlatformAdapter, PlatformCaps};
    use serde_json::json;
    use wiremock::matchers::{method, path, path_regex};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use crate::config::FeishuConfig;
    use crate::feishu_ws::Handler;
    use crate::inbound::tests::ws_event;
    use crate::inbound_map::tests::{message_event, with};
    use crate::platform::tests::{fake_feishu, feishu_config};

    use super::*;

    const CHAT: &str = "user:ou_sender";
    /// POST 打这条精确路径；DELETE 是它后面再接一段 id，所以按**前缀**计数时
    /// 用 method 区分两者即可。
    const REACTIONS: &str = "/open-apis/im/v1/messages/om_trigger_1/reactions";
    const DEL_REGEX: &str = "/open-apis/im/v1/messages/om_trigger_1/reactions/[^/]+";

    /// 加表情的成功回包（`data.reaction_id` 是撤销唯一可用的钥匙）。
    fn added(id: &str) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!({
            "code": 0, "msg": "success", "data": { "reaction_id": id }
        }))
    }

    /// 平台按错误码拒绝（官方文档的形状就是 HTTP 400 + 非零 code）。
    fn refused(code: i64) -> ResponseTemplate {
        ResponseTemplate::new(400).set_body_json(json!({ "code": code, "msg": "nope", "data": {} }))
    }

    /// 开了回执的适配器 + 已接走通道的工作任务。
    async fn ack_adapter(server: &MockServer, hold: Duration) -> Arc<FeishuPlatformAdapter> {
        let cfg = FeishuConfig {
            ack_enabled: true,
            ack_hold: hold,
            ..feishu_config(&server.uri())
        };
        let adapter = FeishuPlatformAdapter::for_test_media(
            cfg,
            std::env::temp_dir().join("robit-feishu-ack-unused"),
            1 << 20,
        );
        // 句柄故意丢弃：任务由 `adapter.shutdown` / 运行时销毁收尾，
        // 而它**不该**进看门狗（同 `spawn_channels` 里的理由）。
        drop(adapter.spawn_ack_worker());
        adapter
    }

    /// 把触发消息登记进 `last_inbound_msg`。
    ///
    /// **走真实入站链路**（桥 → 泵 → 车道 → `record_inbound`），不手工插表：
    /// `media.rs` 里那条纪律的由来，正是"手工注入掩盖了纯文本消息根本不登记 id
    /// 的真 bug"。回执挂的是同一条 id，所以这里同样不许抄近路。
    async fn inbound_text(adapter: &Arc<FeishuPlatformAdapter>, event_id: &str) {
        let frames = adapter.take_pump_receiver().expect("泵通道只能取一次");
        tokio::spawn(adapter.clone().run_inbound_pump(frames));
        adapter.bridge().on_event(ws_event(with(
            message_event(json!({"text": "帮我改 main.rs"})),
            &[("/header/event_id", json!(event_id))],
        )));
        // 登记发生在车道任务里，不在泵的同步路径上 ⇒ 轮询到可见为止。
        for _ in 0..500 {
            if adapter.reply_msg_id(CHAT).await.as_deref() == Some("om_trigger_1") {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("车道始终没登记触发消息 id");
    }

    async fn hits(server: &MockServer, m: &str) -> usize {
        server
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.method.as_str() == m && r.url.path().starts_with(REACTIONS))
            .count()
    }

    /// 等到某类请求至少出现一次。
    async fn wait_hit(server: &MockServer, m: &str) {
        for _ in 0..300 {
            if hits(server, m).await > 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("等待超时：没有 {m} 打到 {REACTIONS}");
    }

    /// 反向断言用的静默窗：环回 wiremock 的往返是毫秒级，200ms 留了两个数量级的余量。
    async fn settle() {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    /// 回合开始点亮、回合结束撤销，撤销用的是 POST 回来的那个 id。
    #[tokio::test]
    async fn ack_lights_on_turn_start_and_clears_on_turn_end() {
        let server = fake_feishu().await;
        Mock::given(method("POST"))
            .and(path(REACTIONS))
            .respond_with(added("r_first"))
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path_regex(DEL_REGEX))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"code": 0, "msg": "success", "data": {}})),
            )
            .mount(&server)
            .await;
        let adapter = ack_adapter(&server, Duration::from_secs(600)).await;
        inbound_text(&adapter, "evt-ack-1").await;

        adapter.set_typing(CHAT, true).await.unwrap();
        wait_hit(&server, "POST").await;
        adapter.set_typing(CHAT, false).await.unwrap();
        wait_hit(&server, "DELETE").await;

        // 撤销必须带 reaction_id：官方"只能删自己加的"，按 emoji 名撤不存在。
        let requests = server.received_requests().await.unwrap();
        let del = requests
            .iter()
            .find(|r| r.method.as_str() == "DELETE")
            .expect("应有一条 DELETE");
        assert_eq!(del.url.path(), format!("{REACTIONS}/r_first"));

        // 请求体逐字核对官方形状：只有 reaction_type.emoji_type，没夹 operator_id
        // （带了会撞 231006）。
        let post = requests
            .iter()
            .find(|r| r.method.as_str() == "POST" && r.url.path() == REACTIONS)
            .expect("应有一条打 reactions 的 POST（别抓成取 token 那发）");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&post.body).unwrap(),
            json!({"reaction_type": {"emoji_type": "Typing"}})
        );
        assert_eq!(
            post.headers.get(CONTENT_TYPE).and_then(|v| v.to_str().ok()),
            Some(JSON_CONTENT_TYPE),
            "表情回复要求固定 application/json"
        );
    }

    /// 幂等：同一会话亮着的时候不再重复 POST（重复只会撞 231015）。
    #[tokio::test]
    async fn repeated_turn_start_adds_exactly_one_badge() {
        let server = fake_feishu().await;
        Mock::given(method("POST"))
            .and(path(REACTIONS))
            .respond_with(added("r_one"))
            .mount(&server)
            .await;
        let adapter = ack_adapter(&server, Duration::from_secs(600)).await;
        inbound_text(&adapter, "evt-ack-dup").await;

        for _ in 0..4 {
            adapter.set_typing(CHAT, true).await.unwrap();
        }
        wait_hit(&server, "POST").await;
        settle().await;
        assert_eq!(hits(&server, "POST").await, 1, "亮着时不得重复加表情");
        assert_eq!(hits(&server, "DELETE").await, 0);
    }

    /// 没有入站锚点（宿主主动推送那类）：零请求。为"看起来在忙"去新发一条消息
    /// 正是回执要避免的事。
    #[tokio::test]
    async fn no_inbound_anchor_sends_nothing() {
        let server = fake_feishu().await;
        let adapter = ack_adapter(&server, Duration::from_secs(600)).await;
        // 不喂任何入站事件 ⇒ last_inbound_msg 是空的。
        adapter.set_typing(CHAT, true).await.unwrap();
        adapter.set_typing("chat:oc_other", true).await.unwrap();
        adapter.set_typing(CHAT, false).await.unwrap();
        settle().await;
        assert_eq!(hits(&server, "POST").await, 0);
        assert_eq!(hits(&server, "DELETE").await, 0);
    }

    /// `typing = false` 必须既关掉钩子也关掉请求。
    #[tokio::test]
    async fn config_switch_gates_the_whole_feature() {
        let server = fake_feishu().await;
        let cfg = FeishuConfig {
            ack_enabled: false,
            ..feishu_config(&server.uri())
        };
        let adapter = FeishuPlatformAdapter::for_test_media(
            cfg,
            std::env::temp_dir().join("robit-feishu-ack-off"),
            1 << 20,
        );
        drop(adapter.spawn_ack_worker());
        assert!(!adapter.typing_enabled(), "typing=false 应把策略关成 false");
        inbound_text(&adapter, "evt-ack-off").await;
        adapter.set_typing(CHAT, true).await.unwrap();
        settle().await;
        assert_eq!(hits(&server, "POST").await, 0, "关掉后一条表情请求都不该发");
    }

    /// 表情键名不在官方枚举表里（231001）是**我们的配置 bug**：重试永远不会好，
    /// 所以熔断——本进程不再打第二条，也不影响回合。
    #[tokio::test]
    async fn bad_emoji_key_latches_off() {
        let server = fake_feishu().await;
        Mock::given(method("POST"))
            .and(path(REACTIONS))
            .respond_with(refused(231001))
            .mount(&server)
            .await;
        let adapter = ack_adapter(&server, Duration::from_secs(600)).await;
        inbound_text(&adapter, "evt-ack-badkey").await;

        adapter.set_typing(CHAT, true).await.unwrap();
        wait_hit(&server, "POST").await;
        adapter.set_typing(CHAT, false).await.unwrap();
        adapter.set_typing(CHAT, true).await.unwrap();
        settle().await;
        assert_eq!(
            hits(&server, "POST").await,
            1,
            "判为我们自己的 bug 之后不得继续撞平台"
        );
        assert!(adapter.ack_dead.load(Ordering::Relaxed));
    }

    /// 而"这条消息撤了 / 用户屏蔽"那族（231003…）**不是**全局 bug：下一条消息
    /// 很可能就能挂，所以绝不熔断。这条与上一条是一对反例，防的是把两族焊在一起。
    #[tokio::test]
    async fn barred_message_does_not_latch_off() {
        let server = fake_feishu().await;
        Mock::given(method("POST"))
            .and(path(REACTIONS))
            .respond_with(refused(231003))
            .mount(&server)
            .await;
        let adapter = ack_adapter(&server, Duration::from_secs(600)).await;
        inbound_text(&adapter, "evt-ack-barred-1").await;

        adapter.set_typing(CHAT, true).await.unwrap();
        wait_hit(&server, "POST").await;
        adapter.set_typing(CHAT, true).await.unwrap();
        wait_hit_more(&server, 2).await;
        assert!(
            !adapter.ack_dead.load(Ordering::Relaxed),
            "不可写族不得熔断"
        );
    }

    async fn wait_hit_more(server: &MockServer, want: usize) {
        for _ in 0..300 {
            if hits(server, "POST").await >= want {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("等待超时：POST 未达 {want} 条");
    }

    /// TTL 兜底：收尾信号根本没来（回合卡住），徽章挂满 `ack_hold` 也要自己摘掉。
    /// 这是"表情不会自己过期"那一头的解药。
    #[tokio::test]
    async fn ttl_clears_badge_without_turn_end() {
        let server = fake_feishu().await;
        Mock::given(method("POST"))
            .and(path(REACTIONS))
            .respond_with(added("r_ttl"))
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path_regex(DEL_REGEX))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"code": 0, "msg": "success", "data": {}})),
            )
            .mount(&server)
            .await;
        let adapter = ack_adapter(&server, Duration::from_millis(150)).await;
        inbound_text(&adapter, "evt-ack-ttl").await;

        adapter.set_typing(CHAT, true).await.unwrap();
        wait_hit(&server, "POST").await;
        // 全程不再调用 set_typing(false)。
        wait_hit(&server, "DELETE").await;
        assert_eq!(hits(&server, "DELETE").await, 1);
    }

    /// 优雅下线（Ctrl+C / SIGTERM）时把挂着的徽章清掉。
    /// 硬 `kill` / 断电仍会留残留——那是 TTL 那条兜底负责承认的边界。
    #[tokio::test]
    async fn shutdown_sweeps_lit_badge() {
        let server = fake_feishu().await;
        Mock::given(method("POST"))
            .and(path(REACTIONS))
            .respond_with(added("r_live"))
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path_regex(DEL_REGEX))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"code": 0, "msg": "success", "data": {}})),
            )
            .mount(&server)
            .await;
        let adapter = ack_adapter(&server, Duration::from_secs(600)).await;
        inbound_text(&adapter, "evt-ack-shutdown").await;
        adapter.set_typing(CHAT, true).await.unwrap();
        wait_hit(&server, "POST").await;

        adapter.shutdown.cancel();
        wait_hit(&server, "DELETE").await;
    }

    /// 表情是**第四个配额域**：它回 429 丝毫不说明"这个会话还能不能发消息"，
    /// 所以绝不允许去 arm per-chat 发送桶（裁定 4 的同一条纪律，PATCH 编辑那条
    /// 由变异测试 M1 钉着，这里是它在回执侧的对应物）。
    #[tokio::test]
    async fn reaction_quota_never_arms_the_send_bucket() {
        let server = fake_feishu().await;
        Mock::given(method("POST"))
            .and(path("/open-apis/im/v1/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"code": 0, "msg": "success", "data": {"message_id": "om_reply_1"}}),
            ))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(REACTIONS))
            .respond_with(
                ResponseTemplate::new(429)
                    .set_body_json(json!({"code": 99991400, "msg": "too fast", "data": {}}))
                    .insert_header("x-ogw-ratelimit-reset", "60"),
            )
            .mount(&server)
            .await;
        let adapter = ack_adapter(&server, Duration::from_secs(600)).await;
        inbound_text(&adapter, "evt-ack-quota").await;

        // 先真发一条，把该会话的令牌桶建起来并占掉一格。
        adapter.send_message(CHAT, "答案").await.unwrap();
        let before = adapter.outbound_state(CHAT).await;
        assert_eq!(before.window_used, 1, "夹具应已占一格");

        adapter.set_typing(CHAT, true).await.unwrap();
        wait_hit(&server, "POST").await;
        settle().await;

        let after = adapter.outbound_state(CHAT).await;
        assert!(!after.cooling_down, "表情的 429 不得冷却发送桶");
        assert_eq!(after.cooldown_remaining_ms, 0);
        assert_eq!(
            after.window_used, before.window_used,
            "表情不得占用发送窗口"
        );
        assert!(
            !adapter.ack_dead.load(Ordering::Relaxed),
            "频控是瞬态，不该把功能整个关掉"
        );
    }

    /// caps 与配置门的合力：`supports_typing = true` 但 `typing = false` 时基座不该
    /// 调钩子（`typing_enabled()` 是唯一的策略出口）。
    #[test]
    fn caps_declare_the_hook_is_rendered() {
        assert!(
            PlatformCaps::feishu().supports_typing,
            "飞书的 set_typing 有真实渲染（表情回复），不再是 no-op"
        );
    }
}

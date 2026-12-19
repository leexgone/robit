//! `[channels.feishu_bot]` → 运行期 [`FeishuConfig`]。
//!
//! 与 `robit-qq::QqConfig::from_config` / `robit-wechat::WechatConfig::from_config`
//! 同签名同职责：**配置面**（`robit_ai::config::FeishuBotConfig`，纯 serde 结构）留在
//! robit-ai，**取值与缺省**留在这里，因为只有平台 crate 知道自己该按什么节奏出站。
//!
//! 本文件最重要的一条纪律：出站预算的缺省值来自**飞书自己的常量**，不是
//! `ThrottleConfig::default()`。后者是微信 iLink 的形状（2000ms / 10 条 / 180s /
//! 120s 冷却 / 180s max_wait，见 `robit-chatbot/src/throttle.rs:54-68`），照抄到飞书
//! 会让群里第 11 条出站排满 5s 后返回 `RateLimited` —— 用户看到 ❌，而机器人其实活着。
//! 飞书的服务端口径是「同一用户 / 同一群组 5 QPS、单卡片更新 5 QPS、接口级 1000 次/分、
//! 50 次/秒」（设计 §3 C8），所以缺省是 250ms 间隔 + 30s/20 条窗口。
//!
//! 秘密卫生：`app_secret` 的原值与未解析的 `${ENV_VAR}` 占位符都算敏感，
//! 任何错误串都不得回显（`from_config` 的错误只点字段名，不点取值）。

use std::time::Duration;

use robit_ai::config::{RateLimitSection, RobitConfig};
use robit_chatbot::throttle::ThrottleConfig;

use crate::feishu_ws::FEISHU_DOMAIN;

/// 相邻两条出站的最小间隔：对齐 C8「同一用户 / 同一群组 5 QPS」（1000ms/5 = 200ms，留头寸）。
const FEISHU_SEND_MIN_INTERVAL: Duration = Duration::from_millis(250);
/// 同一 chat 滑动窗口内允许的条数。
const FEISHU_SEND_WINDOW_SENDS: u32 = 20;
/// 滑动窗口长度：30s × 20 条 = 0.67 QPS 均摊，配 250ms 间隔的突发上限 4 QPS，都在 5 QPS 下。
const FEISHU_SEND_WINDOW: Duration = Duration::from_secs(30);
/// 被判限频后的本进程冷却**建议值**（不是服务端恢复时刻）。
const FEISHU_COOLDOWN: Duration = Duration::from_secs(15);
/// 必达出站的最长排队时间。
const FEISHU_MAX_WAIT: Duration = Duration::from_millis(5_000);
/// 同一条卡片两次编辑的最小间隔：对齐 C8「单卡片更新 5 QPS」。
const FEISHU_EDIT_MIN_INTERVAL: Duration = Duration::from_millis(250);

/// `edit_min_interval_ms` 的**下限**（评审 M-4）。
///
/// 不设下限时 `Some(0)` 会一路走到 `Duration::ZERO`，节拍器等于关掉：一次回合每帧
/// flush 都会立刻打一发 PATCH，直接把 C8 的「单卡片更新 5 QPS」撞穿，然后被平台按
/// 频控拒绝——而拒绝在编辑侧是不回落 send 的（裁定 5），用户看到的就是卡片冻住。
/// 0 与 1ms 之间没有可用档位，所以直接给一个真实的最小节拍。
const FEISHU_EDIT_MIN_INTERVAL_FLOOR: Duration = Duration::from_millis(50);

/// 回执表情的默认键名：官方[表情文案说明](https://open.feishu.cn/document/server-docs/im-v1/message-reaction/emojis-introduce)
/// 里语义正好是"正在输入"的那一个（`emoji_type` 大小写混排是真表，`TYPING` 不在表内）。
const FEISHU_ACK_EMOJI: &str = "Typing";

/// 回执徽章的最长悬挂时间（秒）。
///
/// 为什么需要这个兜底：飞书的表情回复**不会自己过期**（与微信 iLink 的 sendtyping 相反，
/// 那边是客户端侧临时状态）。正常收尾会撤掉，但进程在回合中途被 `kill` / 断电时没人撤，
/// 用户消息上就永久挂着一个 ⌨️。宁可 10 分钟后自己摘掉，也不要留下一个永久的假状态。
/// 10 分钟覆盖得住绝大多数回合（`max_steps` 触顶也远短于此）。
const FEISHU_ACK_HOLD: Duration = Duration::from_secs(600);

/// 飞书自己的缺省出站预算（**不是** `ThrottleConfig::default()` 的微信 iLink 形状）。
fn feishu_default_rate_limit() -> RateLimitSection {
    RateLimitSection {
        // `ThrottleConfig::from_section` 把缺省 `enabled` 当 true，这里不覆盖。
        enabled: None,
        min_interval_ms: Some(ms(FEISHU_SEND_MIN_INTERVAL)),
        window_sends: Some(FEISHU_SEND_WINDOW_SENDS),
        window_secs: Some(FEISHU_SEND_WINDOW.as_secs()),
        cooldown_secs: Some(FEISHU_COOLDOWN.as_secs()),
        max_wait_ms: Some(ms(FEISHU_MAX_WAIT)),
    }
}

/// 逐字段把用户写的 `[channels.feishu_bot.rate_limit]` 补到飞书缺省上。
///
/// 顺序很关键：必须**先补默认再交给** `ThrottleConfig::from_section`。`from_section`
/// 对缺省字段回落的是 `robit-chatbot/src/throttle.rs:54-68` 的微信口径
/// （2000ms / 10 条 / 180s / 120s / 180s），直接喂原始段就等于继承微信预算。
fn with_feishu_defaults(user: &RateLimitSection) -> RateLimitSection {
    let d = feishu_default_rate_limit();
    RateLimitSection {
        enabled: user.enabled,
        min_interval_ms: user.min_interval_ms.or(d.min_interval_ms),
        window_sends: user.window_sends.or(d.window_sends),
        window_secs: user.window_secs.or(d.window_secs),
        cooldown_secs: user.cooldown_secs.or(d.cooldown_secs),
        max_wait_ms: user.max_wait_ms.or(d.max_wait_ms),
    }
}

fn ms(duration: Duration) -> u64 {
    duration.as_millis() as u64
}

/// Resolved Feishu runtime configuration, read from `[channels.feishu_bot]`.
#[derive(Clone)]
pub struct FeishuConfig {
    /// Self-built app ID.
    pub app_id: String,
    /// Self-built app secret (never logged; never interpolated into an error).
    pub app_secret: String,
    /// Open-platform base URL, trailing `/` trimmed. Absent/blank falls back to
    /// the vendored layer's `FEISHU_DOMAIN` (international Lark: `LARK_DOMAIN`) —
    /// 单一真值源在 `feishu_ws`，这里不再抄一遍 URL 字面量。
    pub domain: String,
    /// Per-chat outbound budget (Feishu defaults, see module docs).
    pub throttle: ThrottleConfig,
    /// Per-message card-edit spacing (C8 单卡片 5 QPS).
    pub edit_min_interval: Duration,
    /// 回合回执表情开关（配置键是 `typing`，见 [`crate::ack`] 为何在这一端改叫"回执表情"）。
    pub ack_enabled: bool,
    /// 用哪个 `emoji_type`。已经过 [`resolve_ack_emoji`] 归一（空白/未解析占位符回落默认）。
    pub ack_emoji: String,
    /// 徽章悬挂上限，`Duration::ZERO` = 不过期（只靠收尾撤销与下线清扫）。
    pub ack_hold: Duration,
}

/// 手写 `Debug`（不用 derive）：`app_secret` 一律以 `[masked]` 呈现。
///
/// 这个类型迟早会出现在宿主的一行 `debug!` 里，而密钥卫生要求 secret 不进日志
/// （设计 §6.4）。derive 出来的 `Debug` 会把 secret 原样打出来，所以这里把它挡死。
impl std::fmt::Debug for FeishuConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FeishuConfig")
            .field("app_id", &self.app_id)
            .field("app_secret", &"[masked]")
            .field("domain", &self.domain)
            .field("throttle", &self.throttle)
            .field("edit_min_interval", &self.edit_min_interval)
            .field("ack_enabled", &self.ack_enabled)
            .field("ack_emoji", &self.ack_emoji)
            .field("ack_hold", &self.ack_hold)
            .finish()
    }
}

impl FeishuConfig {
    /// Extract Feishu config from the loaded `RobitConfig` (`${ENV_VAR}` already
    /// resolved by `robit_ai::config::load_config`).
    ///
    /// 错误串只点名缺了什么字段，不回显任何取值（`app_secret` 原值与未解析的
    /// `${ENV}` 占位符都算敏感）。
    pub fn from_config(config: &RobitConfig) -> std::result::Result<Self, String> {
        let section = config
            .channels
            .as_ref()
            .and_then(|c| c.feishu_bot.as_ref())
            .ok_or_else(|| {
                "Feishu Bot config not found. Add [channels.feishu_bot] section to config.toml"
                    .to_string()
            })?;

        check_credential("app_id", &section.app_id)?;
        check_credential("app_secret", &section.app_secret)?;

        let raw_domain = section
            .domain
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty());
        // 未解析的 `${ENV}` 占位符当域名用，失败点会跑到 TLS 里（报 `invalid peer
        // certificate` 一类，完全看不出是配置没填），所以在这里就说清（评审 M-5）。
        // 只检查域名本身，不回显取值（占位符里可能夹着内网主机名）。
        if let Some(d) = raw_domain {
            if d.starts_with("${") && d.ends_with('}') {
                return Err(
                    "Feishu Bot config `channels.feishu_bot.domain` is still an unresolved \
                     ${ENV_VAR} placeholder — set the environment variable or remove the key \
                     to use the default domain"
                        .to_string(),
                );
            }
        }
        let domain = raw_domain
            .unwrap_or(FEISHU_DOMAIN)
            .trim_end_matches('/')
            .to_string();

        let edit_min_interval = clamp_edit_min_interval(
            section
                .edit_min_interval_ms
                .unwrap_or(ms(FEISHU_EDIT_MIN_INTERVAL)),
        );

        Ok(Self {
            app_id: section.app_id.trim().to_string(),
            app_secret: section.app_secret.trim().to_string(),
            throttle: ThrottleConfig::from_section(&with_feishu_defaults(&section.rate_limit)),
            edit_min_interval,
            domain,
            ack_enabled: section.typing.unwrap_or(true),
            ack_emoji: resolve_ack_emoji(section.typing_emoji.as_deref()),
            ack_hold: section
                .typing_hold_secs
                .map(Duration::from_secs)
                .unwrap_or(FEISHU_ACK_HOLD),
        })
    }
}

/// 回执表情键名归一：空白与未解析的 `${ENV}` 占位符都回落默认值，并点名键名。
///
/// 这里**不报错**（与 `domain` 的占位符处置不同）：回执只是一个装饰性状态，为它挡住
/// 启动是本末倒置。但也不能静默收下——配错键名的后果是每次回执都被平台以 231001 拒掉，
/// 症状（"怎么没有正在输入"）离原因（"键名拼错"）很远，所以当场说清。
fn resolve_ack_emoji(raw: Option<&str>) -> String {
    let Some(raw) = raw else {
        return FEISHU_ACK_EMOJI.to_string();
    };
    let trimmed = raw.trim();
    // 未解析的占位符不回显取值（里面可能是环境变量名，与 `domain` 同口径）。
    if trimmed.starts_with("${") && trimmed.ends_with('}') {
        tracing::warn!(
            "channels.feishu_bot.typing_emoji 仍是未解析的 ${{ENV_VAR}} 占位符，按默认值 \
             {FEISHU_ACK_EMOJI} 生效——设好那个变量，或直接把键名写成表情名"
        );
        return FEISHU_ACK_EMOJI.to_string();
    }
    if trimmed.is_empty() {
        tracing::warn!(
            "channels.feishu_bot.typing_emoji 是空串，按默认值 {FEISHU_ACK_EMOJI} 生效\
             （要关掉回执表情请配 typing = false）"
        );
        return FEISHU_ACK_EMOJI.to_string();
    }
    trimmed.to_string()
}

/// `edit_min_interval_ms` 的下限钳制（评审 M-4）。
///
/// 与 `throttle.rs:134-164` 同一处置形状：钳住 + `warn!` 点名键名与实际生效值，
/// 不让操作者以为自己配的 0/1ms 真的生效了。上界不设——想放慢节拍是合法诉求。
fn clamp_edit_min_interval(raw_ms: u64) -> Duration {
    let floor_ms = FEISHU_EDIT_MIN_INTERVAL_FLOOR.as_millis() as u64;
    if raw_ms < floor_ms {
        tracing::warn!(
            "channels.feishu_bot.edit_min_interval_ms = {raw_ms} 小于下限 {floor_ms}，\
             按 {floor_ms}ms 生效（0 = 关掉节拍器，每帧 flush 都打一发 PATCH，\
             会直接撞穿 C8 的「单卡片更新 5 QPS」）"
        );
        return FEISHU_EDIT_MIN_INTERVAL_FLOOR;
    }
    Duration::from_millis(raw_ms)
}

/// 凭据缺省校验：空白、或 `load_config` 之后仍是未解析 `${ENV_VAR}` 占位符，都算没配。
/// 错误文案带完整配置路径便于用户定位，但不含取值。
fn check_credential(field: &str, value: &str) -> std::result::Result<(), String> {
    let path = format!("channels.feishu_bot.{field}");
    let value = value.trim();
    if value.is_empty() {
        return Err(format!(
            "Feishu Bot config is missing `{path}` in config.toml"
        ));
    }
    if value.starts_with("${") && value.ends_with('}') {
        return Err(format!(
            "Feishu Bot config `{path}` is still an unresolved ${{ENV_VAR}} placeholder \
             — set the environment variable or add it to .robit/.env"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use robit_ai::config::RobitConfig;
    use robit_chatbot::throttle::{ThrottleConfig, DEFAULT_MIN_INTERVAL};

    use super::FeishuConfig;

    /// 只有必填凭据的最小段（`providers` 是 `RobitConfig` 的必填表，留个空表）。
    const MIN_TOML: &str = r#"
        [providers]

        [channels.feishu_bot]
        app_id = "cli_test_app"
        app_secret = "secret_test_value"
    "#;

    fn parse(toml_str: &str) -> RobitConfig {
        toml::from_str(toml_str).unwrap_or_else(|e| panic!("config.toml 解析失败: {e}"))
    }

    fn minimal() -> FeishuConfig {
        FeishuConfig::from_config(&parse(MIN_TOML)).expect("最小段应能解析")
    }

    /// 测试期护栏：离开作用域（含 panic 展开）时删临时配置目录、清掉自己设的环境变量。
    struct EnvFixture {
        dir: std::path::PathBuf,
        var: &'static str,
    }

    impl Drop for EnvFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
            // SAFETY: Edition 2024 起 remove_var 是 unsafe fn（env 为进程级全局状态）。
            // 本护栏只删自己设过的那一个 var，且 var 名在本模块内用例独占。
            unsafe { std::env::remove_var(self.var) };
        }
    }

    /// 缺 `[channels.feishu_bot]` 必须报错，且文案点名要补哪一段——二进制入口直接展示它。
    #[test]
    fn from_config_requires_section() {
        let cfg = parse(
            r#"
            [providers]

            [channels.qq_bot]
            app_id = "123"
            app_secret = "s"
            "#,
        );
        let err = FeishuConfig::from_config(&cfg).expect_err("缺 feishu_bot 段必须报错");
        assert!(
            err.contains("channels.feishu_bot"),
            "错误文案应指明缺的是哪一段: {err}"
        );
    }

    /// 空凭据、以及**未解析的 `${ENV_VAR}` 占位符**都要报错；两种错误串都不得回显取值。
    #[test]
    fn from_config_errors_never_leak_app_secret() {
        let canary = "leak_canary_secret_value";
        let cfg = parse(&format!(
            r#"
            [providers]

            [channels.feishu_bot]
            app_id = "  "
            app_secret = "{canary}"
            "#
        ));
        let err = FeishuConfig::from_config(&cfg).expect_err("空白 app_id 必须报错");
        assert!(err.contains("app_id"), "错误应点名 app_id: {err}");
        assert!(
            !err.contains(canary),
            "错误串不得携带 app_secret 原值: {err}"
        );

        // 环境变量缺失时 `resolve_env_var` 原样留下占位符；占位符同样算敏感。
        let cfg = parse(
            r#"
            [providers]

            [channels.feishu_bot]
            app_id = "cli_test_app"
            app_secret = "${ROBIT_FEISHU_T7_UNSET_SECRET}"
            "#,
        );
        let err = FeishuConfig::from_config(&cfg).expect_err("未解析的 ${ENV_VAR} 占位符必须报错");
        assert!(err.contains("app_secret"), "错误应点名 app_secret: {err}");
        assert!(
            !err.contains("ROBIT_FEISHU_T7_UNSET_SECRET"),
            "错误串不得回显占位符（含变量名）: {err}"
        );
    }

    /// 只给凭据时，domain / 出站预算 / 编辑间隔全部落在飞书自己的缺省上。
    /// **M-4**：`edit_min_interval_ms` 没有下限会让 `Some(0)` 一路走到
    /// `Duration::ZERO`，节拍器等于关掉，每帧 flush 立刻打一发 PATCH 撞穿 C8 的
    /// 单卡片 5 QPS（编辑侧又不回落 send，症状是卡片冻在半途）。钳到下限并 WARN。
    ///
    /// 断言的比较对象是 `FeishuConfig::edit_min_interval` 这个 Duration 本身。
    #[test]
    fn from_config_clamps_edit_min_interval_floor() {
        let with = |ms: Option<u64>| {
            let line = match ms {
                Some(v) => format!("edit_min_interval_ms = {v}\n"),
                None => String::new(),
            };
            FeishuConfig::from_config(&parse(&format!(
                r#"
            [providers]

            [channels.feishu_bot]
            app_id = "cli_x"
            app_secret = "s"
            {line}"#
            )))
            .expect("配置合法")
            .edit_min_interval
        };
        assert_eq!(
            with(Some(0)),
            Duration::from_millis(50),
            "Some(0) 必须被钳到 50ms 下限，而不是原样变成 Duration::ZERO"
        );
        assert_eq!(
            with(Some(1)),
            Duration::from_millis(50),
            "0 与下限之间没有可用档位，一并钳住"
        );
        assert_eq!(
            with(Some(1_000)),
            Duration::from_secs(1),
            "合法值原样通过，不得被抬高或压低"
        );
        assert_eq!(
            with(None),
            Duration::from_millis(250),
            "缺省仍是 250ms，本次改动不得动缺省"
        );
    }

    /// **M-5**：`domain` 里留着一个没解析的 `${ENV}` 占位符时，必须在配置层报错，
    /// 不能让它跑到 TLS 里去报一个看不出根因的错。
    ///
    /// 断言的比较对象是错误串：点名 `domain` 与"placeholder"，且不含占位符原值。
    #[test]
    fn from_config_rejects_unresolved_domain_placeholder() {
        let cfg = parse(
            r#"
            [providers]

            [channels.feishu_bot]
            app_id = "cli_x"
            app_secret = "s"
            domain = "${FEISHU_DOMAIN}"
            "#,
        );
        let err = FeishuConfig::from_config(&cfg).expect_err("未解析的域名占位符必须报错");
        assert!(err.contains("domain"), "错误应点名 domain: {err}");
        assert!(err.contains("placeholder"), "应说明是没解析的占位符: {err}");
        assert!(!err.contains("FEISHU_DOMAIN"), "不得回显占位符内容: {err}");
    }

    /// 环境变量解析后的 domain（robit-ai 侧 M-5 的另一半）要真的落到 `FeishuConfig.domain`。
    #[test]
    fn from_config_uses_resolved_domain_value() {
        let cfg = parse(
            r#"
            [providers]

            [channels.feishu_bot]
            app_id = "cli_x"
            app_secret = "s"
            domain = "https://open.larksuite.com/"
            "#,
        );
        let out = FeishuConfig::from_config(&cfg).expect("合法域名应通过");
        assert_eq!(out.domain, "https://open.larksuite.com");
    }

    #[test]
    fn from_config_applies_defaults() {
        let cfg = minimal();
        assert_eq!(cfg.app_id, "cli_test_app");
        assert_eq!(cfg.app_secret, "secret_test_value");
        assert_eq!(
            cfg.domain,
            crate::feishu_ws::FEISHU_DOMAIN,
            "domain 缺省取 vendored 层常量，不另立字符串"
        );

        let t = &cfg.throttle;
        assert!(t.enabled, "缺省即启用限流");
        assert_eq!(t.min_interval, Duration::from_millis(250));
        assert_eq!(t.window_sends, 20);
        assert_eq!(t.window_len, Duration::from_secs(30));
        assert_eq!(t.cooldown, Duration::from_secs(15));
        assert_eq!(t.max_wait, Duration::from_millis(5_000));
        assert_eq!(cfg.edit_min_interval, Duration::from_millis(250));
    }

    /// 关键断言：缺省**不能**是微信口径（`ThrottleConfig::default()`）。
    #[test]
    fn defaults_do_not_inherit_wechat_window() {
        let cfg = minimal();
        assert_ne!(
            cfg.throttle.min_interval, DEFAULT_MIN_INTERVAL,
            "2000ms 是微信 iLink 的间隔，飞书按 5 QPS 应是 250ms"
        );
        assert_ne!(
            cfg.throttle,
            ThrottleConfig::default(),
            "整套缺省预算都该是飞书自己的，不是 throttle 的微信形状"
        );
        assert_eq!(cfg.throttle.window_sends, 20);
        assert_eq!(cfg.throttle.window_len, Duration::from_secs(30));
    }

    /// 配了 domain 与 rate_limit 子段时逐项生效（不被缺省覆盖回去）。
    /// domain 取 vendored 层的 `LARK_DOMAIN` 常量，不在测试里再抄一遍 URL 字面量。
    #[test]
    fn from_config_honours_lark_domain_and_rate_limit() {
        let lark = crate::feishu_ws::LARK_DOMAIN;
        let cfg = parse(&format!(
            r#"
            [providers]

            [channels.feishu_bot]
            app_id = "cli_lark"
            app_secret = "lark_secret"
            domain = "{lark}"

            [channels.feishu_bot.rate_limit]
            enabled = false
            min_interval_ms = 300
            window_sends = 7
            window_secs = 11
            cooldown_secs = 4
            max_wait_ms = 900
            "#,
        ));
        let cfg = FeishuConfig::from_config(&cfg).expect("完整段应能解析");
        assert_eq!(cfg.domain, lark);
        let t = &cfg.throttle;
        assert!(!t.enabled, "enabled = false 要能整体关掉限流");
        assert_eq!(t.min_interval, Duration::from_millis(300));
        assert_eq!(t.window_sends, 7);
        assert_eq!(t.window_len, Duration::from_secs(11));
        assert_eq!(t.cooldown, Duration::from_secs(4));
        assert_eq!(t.max_wait, Duration::from_millis(900));
    }

    /// 只配 rate_limit 的一部分字段：未配的仍取飞书缺省，而不是微信缺省。
    #[test]
    fn partial_rate_limit_keeps_feishu_defaults() {
        let cfg = parse(
            r#"
            [providers]

            [channels.feishu_bot]
            app_id = "cli_partial"
            app_secret = "partial_secret"

            [channels.feishu_bot.rate_limit]
            window_sends = 5
            "#,
        );
        let t = &FeishuConfig::from_config(&cfg)
            .expect("部分子段应能解析")
            .throttle;
        assert_eq!(t.window_sends, 5, "配了的字段生效");
        assert_eq!(
            t.min_interval,
            Duration::from_millis(250),
            "没配的仍走飞书缺省"
        );
        assert_eq!(t.window_len, Duration::from_secs(30));
        assert_eq!(t.cooldown, Duration::from_secs(15));
        assert_eq!(t.max_wait, Duration::from_millis(5_000));
    }

    /// `edit_min_interval_ms` 覆盖生效（per-message 卡片编辑节奏，对齐单卡片 5 QPS）。
    #[test]
    fn edit_min_interval_ms_override_applies() {
        let cfg = parse(
            r#"
            [providers]

            [channels.feishu_bot]
            app_id = "cli_edit"
            app_secret = "edit_secret"
            edit_min_interval_ms = 400
            "#,
        );
        let cfg = FeishuConfig::from_config(&cfg).expect("edit 间隔覆盖应生效");
        assert_eq!(cfg.edit_min_interval, Duration::from_millis(400));
    }

    /// domain 归一化：尾部斜杠去掉（否则拼出 `//open-apis/...`），空白视为未配置。
    #[test]
    fn domain_normalizes_trailing_slash_and_blank() {
        let lark = crate::feishu_ws::LARK_DOMAIN;
        let with_slashes = parse(&format!(
            r#"
            [providers]

            [channels.feishu_bot]
            app_id = "cli_slash"
            app_secret = "slash_secret"
            domain = "{lark}///"
            "#,
        ));
        assert_eq!(
            FeishuConfig::from_config(&with_slashes)
                .expect("带尾斜杠的 domain 应能解析")
                .domain,
            lark
        );

        let blank = parse(
            r#"
            [providers]

            [channels.feishu_bot]
            app_id = "cli_blank"
            app_secret = "blank_secret"
            domain = "   "
            "#,
        );
        assert_eq!(
            FeishuConfig::from_config(&blank)
                .expect("空白 domain 应回落缺省")
                .domain,
            crate::feishu_ws::FEISHU_DOMAIN
        );
    }

    /// `{:?}` 是日志里最容易顺手写的一行：`Debug` 必须遮蔽 secret，否则 secret 经
    /// `tracing::debug!("{cfg:?}")` 直接进日志文件。
    #[test]
    fn debug_output_masks_app_secret() {
        let cfg = minimal();
        let printed = format!("{cfg:?}");
        assert!(
            !printed.contains("secret_test_value"),
            "Debug 不得输出 app_secret 原值: {printed}"
        );
        assert!(printed.contains("cli_test_app"), "app_id 可辨识，便于排障");
    }

    /// 存储口径必须与校验口径一致：`check_credential` 是 trim 后判空，若把带首尾
    /// 空白的 secret 原样发出，它会**通过校验**却在 token 端点 401，本地毫无线索。
    #[test]
    fn credentials_are_trimmed_like_they_are_validated() {
        let cfg = parse(
            r#"
            [providers]

            [channels.feishu_bot]
            app_id = " cli_pad "
            app_secret = "  s3cr3t  "
            "#,
        );
        let cfg = FeishuConfig::from_config(&cfg).expect("带首尾空白的凭据应能解析");
        assert_eq!(cfg.app_secret, "s3cr3t", "secret 必须与校验用的是同一个值");
        assert_eq!(cfg.app_id, "cli_pad");
    }

    /// `${ENV_VAR}` 真被替换：走 `load_config` 这条生产路径（替换是逐字段硬编码的，
    /// 新字段漏接就会**静默**把 `${...}` 原样当 secret 用），再交给 `from_config`。
    ///
    /// 前提事实（不影响断言，但必须可见）：`load_config` 第一件事是
    /// `load_env_from`（`robit-ai/src/config.rs:603`，dotenvy 灌入在 :631），
    /// 它会把开发者**真实的** `~/.robit/.env`（以及 cwd/.robit/.env）读进本测试进程。
    /// 所以本用例不是跑在纯净环境里——变量名取足够独特的名字来避免撞名。
    #[test]
    fn env_var_substitution_works_for_app_secret() {
        const VAR: &str = "ROBIT_FEISHU_T7_ENV_SECRET";
        const CANARY: &str = "env-resolved-canary";
        unsafe { std::env::set_var(VAR, CANARY) };

        let dir = std::env::temp_dir().join(format!("robit-feishu-t7-env-{}", std::process::id()));
        // 护栏：断言 panic 时 Drop 仍会跑，临时目录与 canary 变量不会留在磁盘/进程里。
        let _fix = EnvFixture {
            dir: dir.clone(),
            var: VAR,
        };

        let robit_dir = dir.join(".robit");
        std::fs::create_dir_all(&robit_dir).expect("建临时配置目录");
        std::fs::write(
            robit_dir.join("config.toml"),
            "default_model = \"x/y\"\n\n[providers]\n\n[channels.feishu_bot]\n\
             app_id = \"cli_env\"\napp_secret = \"${ROBIT_FEISHU_T7_ENV_SECRET}\"\n",
        )
        .expect("写临时 config.toml");

        let resolved = robit_ai::config::load_config(Some(&dir))
            .map_err(|e| format!("load_config 应读到临时 config.toml: {e}"))
            .and_then(|loaded| FeishuConfig::from_config(&loaded));

        let cfg = resolved.expect("临时配置应能解析出 FeishuConfig");
        assert_eq!(
            cfg.app_secret, CANARY,
            "${{ENV}} 未被替换：新字段漏接进 resolve_env_var"
        );
    }
}

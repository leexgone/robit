# robit 设计文档 · Bot 忙碌状态信号（typing）统一抽象与微信落地

- **日期**：2026-11-23（**v2**，替代同日 v1）
- **修订依据**：维护者指示——**以 W-D（上游 SDK 暴露 client 级 typing API）为最终目标设计**；必要时可做架构/API 层重构，允许适度破坏兼容性。v1 的"W-C 内置协议客户端起步"路线据此**废弃**，robit 内不保留任何 typing 协议重复代码。
- **版本基准**：robit **0.5.1**（`main` @ `d9ea180`）——文中行号均按此基线核实；协议 SDK 为 crates.io 依赖 `weixin-agent` **0.3.0**
- **影响面**：`weixin-agent`（上游 API 增补，0.4.0）、`robit-chatbot`（adapter.rs / frontend.rs / manager.rs，含 `PlatformCaps` 一次性破坏重构）、`robit-wechat`（platform.rs）、`robit-ai`（config.rs）；QQ / 飞书零行为变化
- **状态**：方向已确认（W-D 终态 + 接受 `PlatformCaps` 破坏重构，2026-11-23 维护者拍板）；**上游路径待定**——weixin-agent 为**第三方库**（`github.com/spensercai/weixin-agent-sdk-rs`，作者 spensercai，非 robit 维护者所有），路径 A 不适用，B/C 取舍待维护者判断（§7.1）
- **实施进度**（2026-12-02 更新）：①chatbot 层抽象已发布（main 0.6.0，后续 main 演进至 0.9.0）；②上游 [PR #4](https://github.com/SpenserCai/weixin-agent-sdk-rs/pull/4) 仍 OPEN（等待 review，继续挂）；③`feat/wechat-typing` 已 rebase 到 main 0.9.0（失败集与 main 逐一同=零回归，环境性 tempdir 用例除外），TurnCancel 语义复查完成（§3.5 已更新：所有取消路径发 TurnComplete，F2 完整）；④**vendoring 形态 B 已落地**（docs/robit-rfc-weixin-agent-vendoring.md）：协议层内嵌 `crates/robit-wechat/src/weixin_agent/`，上游依赖与 `[patch.crates-io]` 已移除，发布链门禁解除——本分支可合 main；⑤**真机探针已定案**（§11.1，2026-12-02）：P1 阳性、P4 无 -2、5s 刷新稳定，`typing` 默认值翻转为 `true`，附带修复硬 abort 滞留灯（`2d25f17`）；⑥**已合 main 并随 v0.10.0 发布**（2026-12-02，merge `702dcdf`，crates.io + 三平台产物齐）

## 1. 背景与问题

### 1.1 现状

用户给 Bot 发消息后，在答案到达前看不到任何"对方在干活"的信号：

- 微信：`progress_hint` 默认 `off`（`adapter.rs:179`），且微信无原地编辑，提示是独立消息、占反刷配额（R14），不宜常开。
- QQ：靠"增长消息"（首条消息原地编辑成答案，`frontend.rs:266-299`）+ `HintPolicy::Always` 表达忙碌，但首条消息发出前（LLM 首 token 延迟、工具确认等待）仍是空窗。
- 模型思考过程（`ThinkingDelta`）Bot 端刻意不渲染（`frontend.rs:416-425`），只计数记日志。

### 1.2 平台能力差异（事实核查）

| 平台 | 原生瞬时"输入状态" | 协议证据 |
|---|---|---|
| 微信 iLink | **有**：`ilink/bot/sendtyping`（Typing/Cancel），不产生聊天消息 | SDK `messaging/inbound.rs:141-171`、`api/client.rs:265-275` |
| QQ 官方 Bot | **无**（"正在输入"是真人客户端间能力，不对 bot 开放） | QQ 开放平台 API 无对应端点 |
| 飞书（计划） | ~~**无** typing API；将来可用流式卡片~~ → **无 typing API（已复核成立）**，改用**表情回复**渲染同一钩子 | 官方 im/v1 方法列表逐条核对 + §15 |

另核实：iLink 的工具进度 item（类型 11/12）服务端接受但**微信客户端不渲染**（SDK `messaging/outbound_run.rs:28-42`，2026-08-13 生产实测五种线格式变体均无效）。微信面当前唯一可用的原生忙碌显示就是 typing。

### 1.3 关键约束：SDK 0.3.0 的 typing 公开面极窄（W-D 的动机）

| SDK 项 | 可见性 | 后果 |
|---|---|---|
| `MessageContext::send_typing()` / `cancel_typing()` | **pub**，但只在 `on_message(ctx)` 回调内可用 | 唯一公开 typing 路径 |
| `MessageContext` 本体 | 无 `Clone`；`sender` 字段 `pub(crate)`（`inbound.rs:91`） | 无法把句柄带出回调、无法外部构造 |
| `WeixinClient` | pub，但**无** typing 方法（`client.rs:20-119`） | 回调外无法经 client 调 typing |
| `HttpApiClient` / `ConfigCache` / `GetConfigRequest` | `pub(crate)`（`api/client.rs:85` 等） | 无法直接复用底层 API 客户端 |
| `MessageSender` 字段与方法 | 全 `pub(crate)`（`messaging/sender.rs`） | `OutboundRun` 也带不出 typing 能力 |

**结论**：轮次全生命周期（点亮/刷新/取消）驱动 typing，必须让 SDK 在 client 级暴露该能力。这就是 W-D——**协议代码始终留在 SDK 层**，robit 只做策略与生命周期。v1 曾以"robit 内置最小协议客户端（W-C）"绕过此约束，现按维护者指示废弃：不在 robit 内制造协议重复。

## 2. 语义模型与总体架构

### 2.1 抽象对象：忙碌状态，不是 typing 功能

统一抽象的是**语义状态**："本聊天有一轮 agent 工作正在进行"。typing 只是该状态在微信的原生渲染；QQ 的增长消息、无原生能力平台的文字 hint 是同一语义的其他渲染。因此：

- **生命周期归 chatbot 层**：只有 manager/frontend 看得见轮次边界（注入成功、TurnComplete、Error、确认等待）。
- **渲染归平台 adapter**：微信委托 SDK client 级 typing（刷新节奏等策略仍在 robit）；QQ 默认 no-op，**不承诺人人能显示 typing**。（2026-12-12 订正：飞书不再是 no-op，它用表情回复渲染同一钩子，见 §15；QQ 一侧结论不变。）
- **best-effort 契约**：typing 是可选信号，任何失败只记日志，绝不影响答案投递；adapter 实现必须**立即返回**（内部 spawn），不得让 HTTP/节流排队阻塞 `on_event`。

### 2.2 架构分层（终态）

```
ChatbotManager                     ChatbotFrontend (per chat)
  注入成功 ──notify_turn_started──▶  typing_on 期望态去重
                                      │ on_event: busy 置位臂 re-assert(true)
                                      │ TurnComplete / Error ──▶ (false)
                                      │ request_tool_confirmation:
                                      │   手动模式等待前 (false) / 决议后 (true)
                                      ▼
                              PlatformSender::set_typing(chat_id, active)
                                      │ PlatformSenderBridge 显式委托
                                      ▼
                              PlatformAdapter::set_typing   ← 默认 no-op
                                      │
                    ┌─────────────────┼──────────────────┐
                 QQ/飞书            微信 adapter
                 (no-op)        per-chat 状态格 + 刷新任务（策略）
                                      │ TypingTransport 缝（可测试）
                                      ▼
                              WeixinClient::send_typing / cancel_typing   ← W-D 新增
                                      │ SDK 内部：ConfigCache(ticket) + sendtyping
                                      ▼
                              ilink/bot/sendtyping（协议始终在 SDK）
```

与现有设计哲学同构：caps 声明能力（`supports_edit` 先例）、trait 可选方法带默认实现（`edit_message` / `upload_file` 先例）、per-channel 策略覆盖（`hint_policy()` 先例）、frontend 拥有轮次状态（`busy` / `progress_hint_sent` 先例）。

## 3. chatbot 层 API 设计

### 3.1 能力声明与 PlatformCaps 重构（adapter.rs）

`PlatformCaps`（:33-51）增加字段，并**借本次破坏窗口做一次性加固**（维护者已允许适度破坏兼容）：

```rust
#[derive(Debug, Clone)]
#[non_exhaustive]                       // 新增：此后增补能力字段不再破坏下游
pub struct PlatformCaps {
    // ...既有字段不变...
    /// Native ephemeral "busy/typing" status (e.g. WeChat iLink sendtyping).
    /// Descriptive capability; the per-channel policy is `typing_enabled()`.
    pub supports_typing: bool,
}

impl Default for PlatformCaps {
    /// 保守基线：纯文本、无编辑、无媒体、提示关闭。
    fn default() -> Self {
        Self {
            supports_edit: false,
            returns_msg_id: false,
            supports_markdown: false,
            markdown_features: MarkdownFeatures::default(),
            max_message_length: 2000,
            supports_images: false,
            supports_files: false,
            max_upload_size: 0,
            progress_hints: HintPolicy::Off,
            supports_typing: false,
        }
    }
}
```

- 取值：`qq()`（:133-147）/`feishu()`（:150-162）`supports_typing: false`；`wechat()`（:167-181）`true`。三个构造器改写为 `Self { ..., ..Default::default() }` 结构更新语法。
  - **2026-12-12 订正**：`feishu()` 已翻成 `true`（表情回复渲染，§15）。这颗钉子当时的作用是**拦住"顺手打开一个没实现的东西"**——它现在仍然有效，只是判据换了：`supports_typing=true` 的含义是"钩子有可见效果"，而"该不该调用"由 `typing_enabled()` 的配置门决定。字段文档已按此改写（不再是 native ephemeral）。
- **破坏面（已逐点核实）**：workspace 内字面量构造仅 7 处测试代码（`frontend.rs:573/819/867`、`confirmer.rs:262`、`outbound.rs:273/287/303`），同 PR 改为 `Default` + 字段覆写；`robit-qq`/`robit-wechat` 均经构造器（`qq()`/`wechat()`），不受影响。**下游自定义 adapter** 若字面量构造 `PlatformCaps` 会一次性编译失败，迁移见 §8。
- 收益：caps 是持续生长的能力面，`#[non_exhaustive]` + `Default` 让**未来每次能力增补都不再是破坏变更**——本次是最后的破坏窗口。

### 3.2 平台钩子（adapter.rs，PlatformAdapter trait :280-391）

```rust
/// Signal the chat's busy state. Idempotent; best-effort.
///
/// Contract:
/// - Must return promptly: spawn internal work, never block on HTTP or
///   send-budget queues (callers are on the turn's critical path).
/// - `active=true`: show the native busy indicator (adapter owns refresh).
///   `active=false`: cancel it. Repeated same-value calls are no-ops.
/// - Errors are logged by the adapter, never propagated as turn failures.
///
/// Default: no-op — platforms without a native indicator keep their
/// existing behavior exactly (QQ's growing message + hints are untouched).
async fn set_typing(&self, _chat_id: &str, _active: bool) -> Result<()> {
    Ok(())
}

/// Per-channel typing policy. Defaults to the capability declaration;
/// adapters with a config override (WeChat) override this method.
/// Mirrors the `hint_policy()` pattern (:345-347).
fn typing_enabled(&self) -> bool {
    Self::capabilities().supports_typing
}
```

带默认实现，对现有 trait 实现者**非破坏**。

### 3.3 发送桥（frontend.rs PlatformSender :51-74；manager.rs Bridge :61-105）

`PlatformSender` 增加同签名默认 no-op 方法 `set_typing`。**Bridge 必须显式委托**（同 `send_best_effort` 的注释先例 :71-79——默认实现会吞掉平台实现）：

```rust
async fn set_typing(&self, chat_id: &str, active: bool) -> Result<()> {
    self.platform.set_typing(chat_id, active).await
}
```

### 3.4 前端状态机（frontend.rs ChatbotFrontend）

新增字段与构造：

```rust
/// Resolved typing policy (manager wires `platform.typing_enabled()`).
pub typing_enabled: bool,                 // new() 默认 false
/// Desired typing state, dedupes hook calls (events re-assert constantly).
typing_on: Mutex<bool>,                   // tokio Mutex，跨 send 持锁防并发乱序

pub fn with_typing_enabled(mut self, enabled: bool) -> Self { ... }
```

核心 helper（唯一调用钩子的地方）：

```rust
/// Transition the desired typing state; calls the platform hook only on
/// change. Never fails the turn: hook errors are logged and swallowed.
async fn set_typing_state(&self, on: bool) {
    if !self.typing_enabled { return; }
    let mut cur = self.typing_on.lock().await;
    if *cur == on { return; }
    *cur = on;
    if let Err(e) = self.platform_sender.set_typing(&self.chat_id, on).await {
        tracing::warn!("[chatbot] set_typing({}) failed: chat_id='{}', error={}",
            on, self.chat_id, e);
    }
}

/// Manager calls this right after a user turn was successfully injected
/// (earliest correct point — covers LLM first-token latency).
pub async fn notify_turn_started(&self) {
    self.set_typing_state(true).await;
}
```

调用点（全部在既有挂点上追加，不改变原有逻辑）：

| # | 位置 | 动作 | 说明 |
|---|---|---|---|
| F1 | `on_event` TextDelta / ThinkingDelta / ToolCallRequested 臂（:413/:417/:427，`busy=true` 处） | `set_typing_state(true)` | re-assert：确认暂停后首个事件自动复亮；去重闸保证每轮只真正调一次 |
| F2 | `on_event` TurnComplete 臂（:476，`busy=false` 处） | `set_typing_state(false)` | 与 flush 同簇；flush 若被节流排队，typing 保持点亮（答案仍在路上，语义正确） |
| F3 | `on_event` Error 臂（:485，`busy=false` 处） | `set_typing_state(false)` | 出错必灭 |
| F4 | `request_tool_confirmation`（:517-521） | 手动模式：`confirmer.request` 前 `(false)`、返回后 `(true)`；auto_approve 不暂停 | 等用户的 60s 里 agent 实际闲着，不应显示"正在输入"；决议后无论批准/拒绝/超时都复亮，随后 F2/F3 收口 |

F4 包裹后：

```rust
async fn request_tool_confirmation(&self, info: &ToolCallInfo) -> Result<bool> {
    if !self.auto_approve {
        self.set_typing_state(false).await;
        let decision = self.confirmer.request(&self.chat_id, info, self.auto_approve).await;
        self.set_typing_state(true).await;
        decision
    } else {
        self.confirmer.request(&self.chat_id, info, self.auto_approve).await
    }
}
```

**Confirmer 本体零改动**——暂停/复亮完全由 frontend 包裹实现。

### 3.5 manager 接线（manager.rs）

| # | 位置 | 动作 |
|---|---|---|
| M1 | `spawn_session_agent`（:808-816，`with_hint_policy` 旁） | `.with_typing_enabled(self.platform.typing_enabled())` |
| M2 | `route_user_input` 正常注入成功（:427-429，`tx.send` ok 后、save 前） | `frontend.notify_turn_started().await` |
| M3 | `route_user_input` 死句柄重生注入成功（:440-443） | 同上 |
| M4 | `inject_message` 两分支汇合后（:496，save 前） | 同上（宿主注入轮同等待遇） |

`/stop` **不需要独立挂点**（0.9.0 语义复查确认）：main 新增的 `TurnCancel` 已让同步回合可被真正中断（step 边界与逐 chunk 检查点），但**所有取消路径都以 `AgentEvent::TurnComplete` 收尾**（step 边界中断、SSE mid-stream 中断、max_steps 触顶、工具批上限——上游带测试断言"前端收到已取消提示 + TurnComplete"）。typing 的 F2 灭灯因此自动覆盖，且中断轮次的灭灯延迟从"跑完为止"降为亚秒级。`/context` 的 Manager 本地快照主路径不进 Agent、不点亮（快响应非轮次）；schedule 触发经 `inject_message` 投递，由 M4 覆盖点亮。

## 4. 生命周期状态机与边界情形

```
                 注入成功 (M2/M3/M4)
      Idle ─────────────────────────────▶ Busy [typing on]
       ▲                                    │
       │ TurnComplete / Error (F2/F3)       │ 手动确认请求 (F4)
       ├────────────────────────────────────┤
       │                                    ▼
       │                             AwaitingConfirm [typing off]
       │                                    │ 决议返回（批准/拒绝/超时）(F4)
       │                                    ▼
       └──────────────────────────── Busy [typing on]（F1 亦会 re-assert）
```

| 情形 | 行为 | 依据 |
|---|---|---|
| LLM 首 token 延迟 | 注入成功即点亮，不等首个事件 | M2-M4 早于 F1 |
| 多工具长轮次 | 持续点亮；adapter 内部刷新 | §6.3 |
| 手动确认等待 | 灭灯；决议后复亮 | F4 |
| auto_approve | 不暂停（confirmer 立即返回，避免 cancel/send 抖动） | F4 守卫 |
| 中途出错 | Error 臂灭灯 + 错误通知照发 | F3 |
| `/stop`（同步轮次进行中，0.9.0 TurnCancel） | 中断路径同样发 TurnComplete → F2 灭灯（亚秒级） | §3.5 复查 |
| `/stop`（空闲） | typing 本就 off，无动作 | 状态机 |
| 死句柄重生 | 新 frontend 期望态全新；adapter per-chat 状态格幂等，重复 true 不重起任务 | §6.3 |
| 会话空闲驱逐 | busy 会话不被驱逐（`manager.rs:1032`）；驱逐必发生在灭灯后 | 既有守卫 |
| 进程关停 | adapter shutdown token 级联取消全部刷新任务；drain 宽限期内收口的轮次正常走 F2 | §6.3 |
| 宿主直推（绕过 manager 直调 `adapter.send_message`） | 无 typing（瞬时发送，非 agent 轮次） | 非目标 §13 |
| 空答案轮次（buffer 为空，flush 不发） | F2 仍执行灭灯——不依赖"有回复才清 typing" | F2 与 flush 解耦 |

## 5. 上游 SDK API 设计（W-D 目标 · weixin-agent 0.4.0）

本节是可直接执行的上游变更规格。**设计原则：SDK 保持纯协议层**（其 crate 文档自述）——只暴露既有能力的 client 级入口，不引入刷新/轮次等集成策略；ticket 管理沿用内部 `ConfigCache`。

### 5.1 公开 API 增补

```rust
impl WeixinClient {
    /// Send a typing indicator to a user.
    ///
    /// The typing ticket is fetched/cached internally (per-user ConfigCache,
    /// 24h TTL + jitter + backoff) — callers never manage tickets.
    /// Best-effort semantics are the caller's policy; this method returns
    /// the raw API result.
    pub async fn send_typing(&self, to: &str, context_token: Option<&str>) -> Result<()>;

    /// Cancel the typing indicator for a user.
    pub async fn cancel_typing(&self, to: &str, context_token: Option<&str>) -> Result<()>;
}
```

签名与 `MessageContext::send_typing/cancel_typing` 的语义对齐（`to` = 对方 ilink_user_id，`context_token` 可选关联），调用方从回调内句柄换成 client 即可，心智模型不变。

### 5.2 内部实现：共享 helper，消除双份

现状 `MessageContext::send_typing/cancel_typing`（`inbound.rs:141-171`）各自内联构造请求。增补时顺手收敛为单一实现：

```rust
// messaging/sender.rs
impl MessageSender {
    pub(crate) async fn set_typing(
        &self, to: &str, context_token: Option<&str>, status: TypingStatus,
    ) -> Result<()> {
        let ticket = self.config_cache.get_typing_ticket(to, context_token).await;
        let req = SendTypingRequest {
            ilink_user_id: to.to_owned(),
            typing_ticket: ticket,
            status,
            base_info: self.api.base_info(),
        };
        self.api.send_typing(&req).await
    }
}

// MessageContext::send_typing  → self.sender.set_typing(&self.from, ctx_token, TypingStatus::Typing)
// MessageContext::cancel_typing → ... TypingStatus::Cancel
// WeixinClient::send_typing     → self.sender.set_typing(to, context_token, TypingStatus::Typing)
// WeixinClient::cancel_typing   → ... TypingStatus::Cancel
```

净变更约 40–60 行（含文档注释），**零新协议代码**——全部委托既有 `ConfigCache` + `HttpApiClient::send_typing` 路径。`OutboundRun` 不加 typing（无需求，保持最小公开面）。

### 5.3 上游测试与示例

- 单测：`set_typing` 请求构造（status 线格式 `typing`/`cancel`、ticket 注入、base_info 一致）；`WeixinClient` 两方法委托断言（mock API 层）。
- e2e 示例：`examples/e2e_test.rs` 的 `typing` 命令（:184-188）增补 client 级调用变体，供 robit 真机探针（§11）复用。
- CHANGELOG：明记新增 API 与动机（回调外生命周期驱动）。

### 5.4 版本与依赖

- 上游：纯增补 → **0.4.0**（0.x 阶段 minor 即功能位）。
- robit：workspace `Cargo.toml:46` `weixin-agent = "0.3"` → `"0.4"`；`Cargo.lock` 同步。对 robit 既有源码**零破坏**（上游只增不改）。
- 发布顺序约束见 §7.3（crates.io 门禁）。

## 6. 微信侧终态实现（robit-wechat）

**终态没有 typing.rs 协议模块**——v1 的 W-C 设计整体删除。adapter 只做三件事：配置解析、per-chat 状态格与刷新策略、委托 SDK。

### 6.1 配置面（robit-ai config.rs WechatBotConfig :319-337）

```rust
/// Native typing indicator switch (default `true`). The protocol layer is
/// vendored in-crate with client-level typing built in. Verified against the
/// real client (§11.1). Set `false` to opt out.
#[serde(default)]
pub typing: Option<bool>,
/// Typing refresh interval in seconds (default 10; 0 = no refresh).
/// 5s/10s both verified stable; 10s halves request volume.
#[serde(default)]
pub typing_refresh_secs: Option<u64>,
```

`WechatConfig`（platform.rs:54-67）增 `typing: bool`（解析默认 `false`）与 `typing_refresh: Duration`（默认 5s）。adapter 覆写 `typing_enabled()` 返回 `self.typing`（同 `hint_policy()` 覆写先例 :669-672）。caps 静态声明 `supports_typing=true` 与配置开关分离：**能力是事实，开关是策略**。新增 serde 可选字段，非破坏。

### 6.2 委托缝：TypingTransport（可测试性）

`WeixinClient` 是具体类型，为让状态格逻辑离线可测，adapter 内部引入最小传输缝：

```rust
#[async_trait]
trait TypingTransport: Send + Sync {
    async fn typing(&self, peer: &str, context_token: Option<&str>) -> weixin_agent::Result<()>;
    async fn cancel(&self, peer: &str, context_token: Option<&str>) -> weixin_agent::Result<()>;
}

/// 生产实现：纯委托，无协议代码。
struct SdkTyping(Arc<WeixinClient>);
#[async_trait]
impl TypingTransport for SdkTyping {
    async fn typing(&self, peer: &str, token: Option<&str>) -> weixin_agent::Result<()> {
        self.0.send_typing(peer, token).await
    }
    async fn cancel(&self, peer: &str, token: Option<&str>) -> weixin_agent::Result<()> {
        self.0.cancel_typing(peer, token).await
    }
}
```

adapter 持 `Arc<dyn TypingTransport>`（`typing=false` 时不构建）；测试注入记录型 mock。此缝是 robit 内部私有 trait，不进公开 API。

### 6.3 状态格与刷新任务（platform.rs）

```rust
struct TypingCell {
    desired: bool,                  // 期望态（幂等闸）
    task: Option<JoinHandle<()>>,   // 点亮期间的刷新循环
    cancel: CancellationToken,      // shutdown 的子 token
}
// WechatPlatformAdapter 新增：
typing_cells: Mutex<HashMap<String, TypingCell>>,  // key = chat_id
typing: Option<Arc<dyn TypingTransport>>,
typing_refresh: Duration,
```

`set_typing(chat_id, active)` 实现（**立即返回**，HTTP 全在任务内）：

- `true`：`desired=true`；已有存活任务 → no-op（幂等，覆盖死句柄重生）；否则 spawn 子 token 任务：
  ```text
  loop {
      transport.typing(peer, outbound_context_token(peer) 现值)
      连续失败计数：≥3 → warn 一次并退出（熔断降级为无 typing，下次 true 重置）
      sleep(refresh_interval)；refresh=0 时发一次即驻留等待取消（不刷新）
      被 cancel → 退出
  }
  ```
- `false`：`desired=false`；取消任务；spawn 一次性 `transport.cancel`（best-effort，失败仅日志）。inactive 时重复 false → no-op（不刷 Cancel）。
- 关停：adapter `shutdown` token 级联取消全部子任务；**不**在关停路径阻塞发 Cancel（进程将退出，客户端状态自行过期；drain 宽限期内自然收口的轮次走正常 false 分支）。
- `typing=false`（配置关）：`set_typing` 直接 no-op（防御纵深，frontend 侧已有闸）。

每次发送取**当时**的 `outbound_context_token(peer)`（platform.rs:279 既有 helper），与回复的 token 关联策略一致；token 缺失照发（SDK 同行为）。ticket 获取/缓存/续期**全部在 SDK 内部**，robit 零感知。

### 6.4 与 progress_hint / SendLimiter 的关系

- **hint 不变**：微信 `progress_hint` 保持默认 `off`。typing 开启后 hint 依旧不建议开（独立消息占配额，R14）。两套机制语义重叠但互不干扰，**本次不合并 `HintPolicy`**（§13）。
- **绕过消息节流**：sendtyping 是独立端点、不产生聊天消息，`SendLimiter` 管的是 sendMessage 配额，typing 调用**不入**该预算。自带节奏约束：刷新间隔 ≥ 配置值（默认 5s）+ 失败退避 + 熔断。
- **待验证**：sendtyping 是否与 sendMessage 共享账号级 -2 反刷惩罚（§11 探针 P4）。若共享：typing 循环观测到 -2 时自行长退避，并可在消息冷却期内暂停点亮（按探针结果定，v1 先只做自身退避）。

## 7. 过渡机制与发布门禁

W-D 依赖上游发版。按维护者与 weixin-agent 的关系分三条路径——**终态架构完全相同，仅过渡机制不同**：

### 7.1 路径决策（已确认：B，2026-11-23 维护者拍板）

weixin-agent 是第三方 crate（作者 spensercai），路径 A 不适用。**采用路径 B**（PR + fork 桥接）：delta 极小且纯增补，合并概率高；门禁（§7.3）把等待隔离在 feature 分支。若上游长期无响应则落入 C，每个发版窗口重议。chatbot 层抽象与真机探针不依赖上游，先行实施。

**上游现状核查（2026-11-23，GitHub API + crates.io 实测）：**

- 仓库 [SpenserCai/weixin-agent-sdk-rs](https://github.com/SpenserCai/weixin-agent-sdk-rs)：MIT、允许 fork、PR 政策 `all`（任何人可提）；11 star / 4 fork，个人项目，代码约 4.3k 行。
- 发版节奏（crates.io）：0.1.0（2026-03-29）→ 0.2.0（2026-05-19）→ 0.3.0（2026-08-13），约 2–3 个月一版；**0.3.0 至今已 3 个月无新版**，仓库最后 push 2026-08-13。
- PR 历史仅 2 条，均来自同一外部贡献者（zensh / ldclabs）：
  - [PR #1](https://github.com/SpenserCai/weixin-agent-sdk-rs/pull/1) `with_cancel_token`（纯暴露内部能力的小增补）：04-12 提出 → **05-19 随 0.2.0 合并**（约 5 周）。**robit-wechat 已在用这个外部贡献的功能**（platform.rs:230）——同类增补被接受的直接先例。
  - [PR #2](https://github.com/SpenserCai/weixin-agent-sdk-rs/pull/2) 错误响应体校验（含 typing 端点 ret 检查）：06-06 提出 → **至今 open（约 5.5 个月无合并动作）**。与本设计 delta 互补不冲突（其改 api/client.rs 响应校验，本 delta 在 sender/inbound/client 暴露层）。
- **结论**：上游接受小型纯增补 PR 有先例，但节奏是"间歇性、数周到数月"，无响应保证。设计必须把等待隔离在 feature 分支（§7.3），且 robit 侧零返工。

| 路径 | 上游关系 | 过渡机制 | robit 侧动作 |
|---|---|---|---|
| ~~A · 上游优先~~ | ~~自己可控~~ | — | **不适用**（上游非本维护者所有） |
| **B · PR + fork 桥接**（第三方可提 PR） | 可提交、排期不可控 | 受控 fork（如 `github.com/<org>/weixin-agent`，分支 `typing-client-api`，仅含 §5 delta）+ feature 分支上 `[patch.crates-io]` | 立即提 PR；robit typing 在 **feature 分支**对着 fork 开发（代码从第一天就是终态写法）；上游 0.4.0 上架 → bump 依赖、删 patch → 合 main |
| **C · 长期 fork**（上游不可控且 PR 无望） | 不可控 | 同 B 但 fork 长期存续 | 同 B；每个发版窗口决策：继续等上游 / 功能滞留分支。**不推荐**——优先把 C 转化为 B（任何人都可开 PR） |

```toml
# 路径 B/C：仅 feature 分支的根 Cargo.toml，合 main 前删除
[patch.crates-io]
weixin-agent = { git = "https://github.com/<org>/weixin-agent", branch = "typing-client-api" }
```

fork 纪律：delta 严格限于 §5（约 60 行 + 测试），定期 rebase 上游；**不**在 fork 里加 robit 专属逻辑——它就是要原样合入上游的 PR 内容。

### 7.2 为什么不用 W-C 过渡

v1 的 W-C（robit 内置协议客户端）虽不依赖上游排期，但把协议代码搬进 robit、终态还要再删一次，与维护者"协议归 SDK、W-D 为终态"的指示相悖。fork 桥接把同样的等待期成本放在**正确的层**（SDK 层），robit 代码零返工。W-C 仅在上游彻底无望且发版期限不可延的极端情形下作为最后备选重议（需新决策，本文档不展开）。

### 7.3 发布门禁（硬约束）

**crates.io 不接受 git 依赖**，而 robit 发版流程（`release.yml`）会把全部 crate 发布到 crates.io。因此：

- `[patch.crates-io]` 只能活在 feature 分支；**main 必须始终依赖 registry 上的 weixin-agent ≥ 0.4.0**。
- typing 功能合入 main 的前置条件 = 上游 0.4.0 已在 crates.io 可用。路径 A 天然满足；路径 B/C 的合入时点由上游发版触发。
- 门禁期间 main 照常可发（无 typing，行为同 0.5.1）；typing 在 feature 分支持续集成（CI 用 fork）。
- 上游 0.4.0 上架后的合入 PR：bump `weixin-agent = "0.4"` + 删 patch + `Cargo.lock` 同步，robit 源码**零改动**（从第一天就按终态 API 写）。

## 8. 兼容性破坏清单与迁移（需确认）

维护者已允许适度破坏。本次**唯一**的公开 API 破坏是 `PlatformCaps`，其余均为增补：

| 变更 | 性质 | 波及与迁移 |
|---|---|---|
| `PlatformCaps` 增 `supports_typing` + `#[non_exhaustive]` + `Default` | **破坏**（外部字面量构造失效） | workspace 内 7 处测试字面量同 PR 改写（§3.1 已列点）；下游自定义 adapter 迁移：`let mut caps = PlatformCaps::default(); caps.supports_edit = true; ...`（字段仍 pub，可读写；`non_exhaustive` 只禁外部字面量构造）。**此后增补能力字段永久非破坏** |
| `PlatformAdapter` / `PlatformSender` 增 `set_typing`、`typing_enabled` | 非破坏 | 带默认实现（no-op / caps 声明），既有实现者零改动 |
| `ChatbotFrontend` 增 `typing_enabled` pub 字段 + 私有 `typing_on` | 事实破坏（外部字面量构造失效） | 受支持构造路径是 `new()` + builder，文档明示；不另加 `non_exhaustive`（控制破坏面） |
| `WechatBotConfig` 增 `typing` / `typing_refresh_secs` | 非破坏 | serde 可选字段，缺省行为同 0.5.1 |
| `weixin-agent` 0.3 → 0.4 | 非破坏（上游纯增补） | 依赖号 bump；robit 既有调用不受影响 |
| QQ / 飞书行为 | 零变化 | caps `supports_typing=false` + 默认 no-op；回归钉守住（§10）。**飞书那一半在 §15 被后续工作替换**（2026-12-12 起 `feishu()` = true）；QQ 不变 |

**版本策略**：破坏项随下个 **0.6.0** 发布（0.x 阶段 minor 即不兼容位，与 cargo 语义一致）；CHANGELOG 明列 `PlatformCaps` 破坏与迁移示例。发版时按 CLAUDE.md 三处版本号流程执行。

## 9. 可观测性

| 事件 | 级别 | 内容 |
|---|---|---|
| 期望态迁移 | debug | `[chatbot] typing on/off: chat_id=...`（去重后每轮至多两条） |
| 钩子调用失败 | warn | chat_id + 错误（frontend 吞错不失败轮次） |
| sendtyping/getconfig 失败 | warn | SDK 侧类别化传输日志（既有）；robit 侧熔断 warn 每聊天一次 |
| 观测到 -2（若探针证实共享惩罚） | warn | 明示"服务端反刷、分钟级自愈、勿密集重试"（对齐 R14 W4） |

## 10. 测试计划

**上游（weixin-agent PR 内）：**

1. `MessageSender::set_typing` 请求构造：status 线格式、ticket 注入、base_info 一致。
2. `WeixinClient` / `MessageContext` 两入口委托同一 helper（mock API 断言）。
3. e2e `typing` 命令 client 级变体（真机探针复用）。

**chatbot 层（MockSender 记录 `set_typing` 调用序列，离线）：**

4. 注入成功 → 恰好一次 `(chat, true)`；TurnComplete → 恰好一次 `(chat, false)`。
5. Error 收口 → false；空答案轮次（buffer 空）→ false 仍发出。
6. 一轮内 N 个 TextDelta/工具事件 → true 只调一次（去重闸）。
7. 手动确认：request 前 false、决议后 true；批准/拒绝/超时三路径均复亮后由收口事件灭灯。
8. auto_approve：确认路径零 typing 调用（不暂停）。
9. `typing_enabled=false`：全程零调用。
10. 钩子返回 Err：轮次正常完成（吞错断言）。
11. `PlatformCaps::default()` 基线快照 + 三构造器取值断言（重构回归钉）。

**wechat 层（TypingTransport mock，离线）：**

12. 状态格：true/true 幂等、false/false 幂等、true→false→true 任务重建、shutdown 级联取消。
13. 熔断：连续 3 次失败退出循环，下次 true 重置。
14. refresh=0：发一次后驻留，不重复调用。
15. 委托正确性：SdkTyping 把 peer/token 原样传给 client（mock client 层断言）。

**回归钉：**

16. QQ caps 逐位不变（除新增 `supports_typing=false`）+ 现有 hint/编辑合并测试全绿。
17. 微信 `typing` 缺省（未配置）→ 行为与 0.5.1 逐位一致（零 typing 调用）。

## 11. 真机验证清单（Stage 0，先于默认值翻转）

用 SDK e2e `typing` 命令（含 §5.3 新增 client 级变体）扩展探针，逐项记录：

| # | 探针 | 决定的设计参数 |
|---|---|---|
| P1 | 点亮后不取消、不回复，客户端显示持续多久？是否自动过期？ | 刷新间隔默认值（现设 5s 保守值）；若永久持续可设 `typing_refresh_secs=0` 省调用 |
| P2 | 发出回复后 typing 是否自动清除？任意出站消息（如确认提示）是否清除？ | F2 灭灯与回复的时序观感 |
| P3 | 长轮次（>60s）期间按 5s 刷新，显示是否稳定连续？ | 刷新间隔与熔断阈值 |
| P4 | 高频 sendtyping（如 1s 间隔连发）是否触发 -2？是否波及 sendMessage？ | §6.4 冷却联动是否实现 |
| P5 | ticket 有效期是否确为 ~24h？空 ticket 发送的服务端响应？ | SDK 缓存 TTL 验证（上游既有语义，robit 零感知） |
| P6 | 确认等待场景：灭灯后客户端是否立即消失？ | F4 观感验收 |

探针结论回填本文档 §6 参数，再开默认值翻转 PR。

### 11.1 探针结论（2026-12-02 实测，robit-wechat 本体路径 + debug 日志取证）

| # | 结果 | 依据与决定 |
|---|---|---|
| P1 | **阳性：客户端渲染 typing**。1:1 bot 会话内可见"正在输入"态 | 两轮长回合实测（5s 刷新全程 ret:0）。**决定：`typing` 默认值翻转为 `true`**。注意一个黑盒细节：回合已发出完成消息后又挂死在无超时 I/O 的场景下，持续 87s 的刷新未观察到显示；而正常执行工具的 60s 回合显示稳定。渲染规则未成文，保持 5s 刷新即可 |
| P2 | 灭灯依赖我方显式 cancel（status=2，ret:0），F2 挂点时序观感正常（回复到达即"完成"态） | 任意出站消息是否自动清除未单独验证——我方总是显式 cancel，无影响 |
| P3 | 5.0–5.1s 刷新节奏下显示连续稳定，两轮共 ~30 发零失败；**追加实测 10s 节奏显示同样稳定**（2026-12-02） | **默认刷新间隔改为 10s**（调用量减半，每 60s 回合 ≈ 7 发）；熔断阈值 3 次不动 |
| P4 | **未观测到 -2**，sendtyping 不占消息反刷配额（87s 连发 17 次期间 sendMessage 正常） | §6.4 冷却联动**不实现**，维持"独立端点、自行节流"设计 |
| P5 | ticket 当日内有效（缓存命中 + 重取均 ret:0）；24h TTL 为上游既有语义，未跨日验证 | 不动 |
| P6 | 未单独实测；F4 与 F2 同路径，风险低 | 待有用户反馈再查 |

附带收获（边界修复，commit `2d25f17`）：drain_agents 第 3 级硬 abort 不给任务发 `TurnComplete` 的机会，typing 灯会滞留常亮——manager 现于 abort 前代调 `notify_turn_aborted()` 灭灯（幂等）。

## 12. 风险

| 风险 | 缓解 |
|---|---|
| 上游排期不可控（路径 B/C） | §7.3 门禁把等待隔离在 feature 分支，main 随时可发；fork delta 极小（~60 行）易合并；优先转化为路径 A/B |
| fork 与上游漂移 | delta 严格限 §5、定期 rebase、不含 robit 专属逻辑；上游合入即删 fork |
| 客户端 typing 显示语义未实测（P1/P2） | ~~默认关 + Stage 0 探针门禁~~ **已定案（§11.1，2026-12-02）：P1 阳性，默认开**；钩子 best-effort，最坏退回"无 typing"现状 |
| sendtyping 共享反刷惩罚（P4） | **探针未观测到（§11.1）**；保守刷新间隔 + 熔断保留，冷却联动不实现 |
| 进程崩溃时 typing 滞留 | 优雅关停已覆盖（含硬 abort 代灭灯，§11.1 附带修复）；客户端侧过期 TTL 未实测，崩溃后显示滞留无害且无法控制 |
| 钩子阻塞关键路径 | trait 契约"立即返回"+ adapter 全 spawn 实现；代码评审检查项 |
| `PlatformCaps` 破坏波及下游自定义 adapter | §8 迁移示例 + CHANGELOG 明示；`non_exhaustive`+`Default` 保证此后不再破坏 |

## 13. 非目标与后续

**非目标（本次不做）：**

- 渲染思考内容（ThinkingDelta 维持静默计数）。
- 合并 `HintPolicy` 为 native/hint/off 大一统——两套机制先并存跑稳，合并是后续可选整理。
- 工具进度 item（类型 11/12）——客户端不渲染（§1.2），纯协议储备，不接入。
- QQ typing——平台无 API，no-op 即诚实表达。
- 宿主直推（绕过 manager）的 typing——瞬时发送非轮次，无语义。
- robit 内任何 typing 协议代码（W-C 废弃，协议始终在 SDK）。

**后续：**

1. ~~飞书流式卡片：实现同一 `set_typing` 钩子（渲染为卡片更新），生命周期零重写。~~ → **已实现，但渲染方式换了**（2026-12-12，§15）：落地的是**表情回复**而不是卡片更新。原因很实际——回合的第一个 PATCH 要等到第一帧正文才有，而用户问"它到底收没收到"恰恰发生在那之前；表情可以立刻贴上去、不占发送额度、也不往会话里塞新消息。流式卡片（CardKit `streaming_mode` + 逐字上屏）解决的是**另一个**问题（答案文本的打字机效果），仍留在后面第 2 档，未做。
2. 探针数据支持时：`typing` 默认值翻转、刷新间隔调优、冷却联动。
3. 上游若接受更大重构：`MessageContext` typing 与 client typing 的文档互链、`TypingStatus` 便利构造等（不阻塞本次）。

## 14. 变更清单与实施顺序

| 仓库/文件 | 变更 | 量级 |
|---|---|---|
| **weixin-agent**（上游或 fork）`messaging/sender.rs` / `messaging/inbound.rs` / `client.rs` | §5 共享 helper + client 级 API + 测试 + e2e 变体 | ~60 行 + 测试 |
| `crates/robit-chatbot/src/adapter.rs` | caps 字段 + `non_exhaustive`/`Default` 重构 + 三构造器改写 + `set_typing`/`typing_enabled` | 小 |
| `crates/robit-chatbot/src/frontend.rs` | PlatformSender 钩子 + 字段/builder + `set_typing_state`/`notify_turn_started` + F1-F4 + 测试字面量改写 | 小 |
| `crates/robit-chatbot/src/manager.rs` | Bridge 显式委托 + M1-M4 | 小 |
| `crates/robit-chatbot/src/{confirmer,outbound}.rs` | 测试 caps 字面量改写（§3.1 列点） | 小 |
| `crates/robit-ai/src/config.rs` | WechatBotConfig 两字段 | 小 |
| `crates/robit-wechat/src/platform.rs` | WechatConfig 解析 + TypingTransport/SdkTyping + TypingCell 状态格 + `set_typing`/`typing_enabled` + 关停级联 | 中 |
| 根 `Cargo.toml` / `Cargo.lock` | `weixin-agent = "0.4"`（合 main 时）；feature 分支期间 `[patch.crates-io]` | 小 |
| 测试 | §10 4-17 | 中 |
| CLAUDE.md / CHANGELOG.md | 配置文档 + 破坏项与迁移 + 变更登记 | 小 |

**实施顺序：**

1. **上游 delta**（§5）：路径 A 直接实现并发 0.4.0；路径 B/C 提 PR + 建 fork 分支。
2. **robit-chatbot 抽象 + caps 重构**（§3，含测试与 QQ 回归钉）——不依赖 SDK 新 API，可先行合 main（默认 no-op，行为不变）。
3. **robit-wechat 实现**（§6）：feature 分支对着 fork/0.4.0 开发（路径 A 直接在 main 线）。
4. **真机探针**（§11）→ 参数回填。
5. **合入与发布**：上游 0.4.0 上架 → bump 依赖、删 patch → 合 main → 随 0.6.0 发布（默认关）。
6. **默认值翻转**（另 PR，探针门禁通过后）。

---

## 15. 飞书落地（2026-12-12）：用表情回复渲染同一个钩子

§1.2 当年给飞书留的是"无 typing API，将来可用流式卡片"。这次实现完了，但渲染方式换了，
且换的理由值得记下来。基座那一侧（§3、§4）**零改动**——生命周期、去重、硬 abort 兜底灭灯
全都是本 RFC 已完成的部分，飞书只是接上了 `set_typing` 这一个钩子。

### 15.1 事实复核：飞书确实没有 typing 接口（原判断成立）

两条独立证据：

1. **官方穷举列表**。[消息概述](https://open.feishu.cn/document/server-docs/im-v1/introduction)
   的「方法列表」按资源分组逐条列了 im-v1 的全部端点：消息管理（发送 / 批量发送 / 回复 / 编辑 /
   撤回 / 批量撤回 / 转发 / 合并转发 / 转发话题 / 查询已读 / 历史消息 / 资源文件 / 指定消息内容 /
   批量消息进度 ×2 / 添加跟随气泡）、图片、文件、消息卡片、表情回复、加急、Pin、URL 预览。
   **其中没有 typing / 输入状态一类端点**。
2. **三个互不相干的开源项目同一说法**：hermes-agent
   [PR #6890](https://github.com/NousResearch/hermes-agent/pull/6890)（"Feishu does not provide a
   native typing API"）、cherry-studio
   [PR #14799](https://github.com/CherryHQ/cherry-studio/pull/14799)（"sendTypingIndicator was a
   no-op because Feishu has no native typing API"）、octo-agent 直接把 `SendTyping` 的文档注释写成
   "Feishu does not have a typing indicator API"。

**一条被否决的反例**（记下来，免得下次又有人拿它来推翻本节）：QwenPaw issue
[#895](https://github.com/agentscope-ai/QwenPaw/issues/895)/#896/#900 声称存在
`POST /open-apis/im/v1/messages/{message_id}/typing`，参数 `typing_status` 0/1，"设置后 10 秒自动
清除"。否决理由三条：同一篇文本被重复提交到三个 issue 号、通篇**没有任何文档链接**、与上面那条
官方穷举列表直接冲突。判定为 AI 生成的 issue 正文，按"接口不存在"处理。

> 如果真机验证推翻这个结论，正确的接法是把 §15.3 那个 transport 换掉——`add_reaction` /
> `drop_reaction` 是唯一碰 HTTP 的地方，状态机一行不用改。

同一轮顺手记下两个**相关但不是本用途**的官方能力，别混进这次的方案：

- `POST /im/v1/messages/{message_id}/push_follow_up`「添加跟随气泡」：气泡挂在**机器人自己发的
  消息**下方，用户点击或新消息到达即消失。做不了"收到即回执"（回执那一刻还没有 bot 消息），
  但适合做答案下方的快捷追问入口。
- [流式更新卡片](https://open.feishu.cn/document/uAjLw4CM/ukzMukzMukzM/feishu-cards/streaming-updates-openapi-overview)：
  卡片 JSON 开 `config.streaming_mode = true`，再用 `PUT /cardkit/v1/cards/{card_id}/elements/{element_id}/content`
  传全量文本，客户端自己算增量做打字机。这是 §13-1 原本的设想，解决的是**答案正文的上屏效果**，
  不是"收没收到"。代价：先建卡片实体拿 `card_id`/`element_id`、多一类权限、且飞书 7.20–7.22
  **不支持**自定义流式参数（7.23+ 才行）。留在下一档。

### 15.2 选定的渲染：消息表情回复

```text
点亮  POST   {domain}/open-apis/im/v1/messages/{入站 msg_id}/reactions
      body   {"reaction_type":{"emoji_type":"Typing"}}   → data.reaction_id
撤销  DELETE {domain}/open-apis/im/v1/messages/{同一 msg_id}/reactions/{reaction_id}
```

| 面 | 口径 | 出处 |
| --- | --- | --- |
| 权限 | `im:message` **或** `im:message.reactions:write_only`，任一即可 | 官方 create/delete 页 |
| 现有部署 | **零新增**：README 早就要求 `im:message`。**已真机确认**（2026-12-12，未加任何权限就能加/撤表情） | README.cn.md「为应用开通权限」一步 + 操作者真机 |
| 频率 | 接口级 1000 次/分、50 次/秒 | 官方 create/delete 页 |
| 配额域归属 | **第四个**域，与 per-chat 发送桶、per-message 编辑节拍都无关 | 因此 `RejectCtx::arms_send_bucket = false` |
| 撤销约束 | 只能删自己加的 ⇒ 必须记住 `reaction_id` | 官方 delete 页「使用限制」 |
| 挂不上去的情形 | 消息已撤回 / 系统消息 / 机器人不在会话 / 用户屏蔽 / 外部群无权限 / 不在可用范围 | 官方 create 页错误码表 |
| 键名大小写 | 官方表**混排**：`Typing` `OnIt` `OneSecond` `EatingFood` 是标题式，`THUMBSUP` `DONE` 是全大写 | [表情文案说明](https://open.feishu.cn/document/uAjLw4CM/ukTMukTMukTM/reference/im-v1/message-reaction/emojis-introduce) |

最后一条是个真陷阱：`TYPING` 看着更"像枚举"，但不在表里，会撞 `231001`。所以缺省值用
`Typing`，并且**不**在代码里维护那张 180+ 项的白名单（抄成第二处真值源必然过时）——写错的代价
交给分族：`231001` → `Permanent` → 熔断 + 一条点名键名的 WARN。

### 15.3 唯一的架构偏离：一条通道 + 单写任务

微信那侧（§6.3）是 `cells: Mutex<HashMap<..>>` + 每会话一个刷新循环 + `child_token`，
因为它**必须**按节拍重发 sendtyping。飞书不需要刷新（表情一直挂着），但需要处理一个新交错：
**`Set(false)` 到来时那次 POST 还在路上**——此时手里还没有 `reaction_id`，撤不了。
沿用"每徽章一任务 + 共享表"的写法，就得引入代际号才能保证撤对代。

这里改成：`set_typing` 只做一次 `channel.send`（零 await、零 HTTP），**所有状态归一条任务
顺序处理**。单写者把交错问题变成顺序问题：`Set(true)` 排在 `Set(false)` 前面，工作任务就必然
先拿到 `reaction_id` 再发 DELETE。于是——

- 不需要代际号、不需要取消令牌、不需要给表加锁（表是任务局部变量）；
- TTL 用 `select!` 里的一路 `interval` 扫表，而不是每徽章一个 `sleep`；
- 下线清扫是同一路 `select!` 的关停分支（`CancellationToken`），先清徽章再退出。

代价说清楚：一次 HTTP 延迟会顺延同一批里其它会话的回执命令。回执是装饰性旁路，
顺延 200ms 无任何后果；而回合关键路径**完全不经过**这里（这才是要紧的那条）。

### 15.4 生命周期（复用基座，一行没重写）

| 事件 | 挂点（robit-chatbot） |
| --- | --- |
| 回合开始点亮 | `frontend.rs` `on_event` 首帧 |
| `TextDelta` / `ToolStart` 期间再点亮 | 同处，由 `typing_on` 去重 ⇒ 适配器只收到一次跃迁 |
| 回合完成 / 出错灭灯 | `frontend.rs` 收尾两处 |
| 等人工确认时暂停 | `frontend.rs`（"等你点确认"不该显示成"我正在打字"） |
| 硬 abort 代灭 | `manager.rs`（任务被停后 F1/F2 挂点永远不会跑，只能隔着 `Arc` 代它灭） |

`no_inbound_anchor_sends_nothing` 是这套生命周期里唯一飞书自己加的判断：没有入站 `message_id`
（宿主主动推送那类）就**不点亮**——不为了"看起来在忙"去新发一条消息，那正是 §2 反目标。

### 15.5 三个必须承认的、与微信原生 typing 的差别

1. **表情不会自己过期**。微信 sendtyping 是客户端侧临时状态，进程没了自然消失；这一枚是持久
   装饰。三道收口：收尾撤销、优雅下线清扫、`typing_hold_secs`（缺省 600s）TTL 兜底。
   真机（2026-12-12，缺省配置，正常收尾与错误收尾）观察到**徽章均随回合结束消失、无残留**，
   说明主路径是"收尾撤销"，TTL 只是没被需要到的兜底。
   **硬 `kill` / 断电仍会留残留**——这条**没有被真机证伪**（未做 kill -9 实验），本设计不假装解决：
   根治要把 `(msg_id, reaction_id)` 持久化、下次启动补撤，已登记 roadmap。
2. **它是会话内所有人可见的消息装饰**，不是只有输入框那一行。所以默认开但给了一键关
   （`typing = false`）；群聊里每条被回答的消息下面会多一枚徽章。
3. **不占发送额度，也不受发送节流保护**。它是第四个配额域，撞限时既不冷却发送也不冷却编辑
   （`reaction_quota_never_arms_the_send_bucket` 钉住这条，与 PATCH 侧的变异测试 M1 同一纪律）。

### 15.6 失败分族与熔断

| 族 | 代表码 | 处置 | 为什么 |
| --- | --- | --- | --- |
| `Permanent` | 231001 / 231013 / 231014 | **进程内熔断**，零请求，一条 WARN 点名键名 | 重试永远不会好；不熔断就是每回合白撞两次 |
| `NotWritable` | 231003 / 231002 / 231019 / 231022 … | 本次跳过，**不熔断** | 消息撤了 / 这个用户不行，不代表下一条也不行 |
| `RateLimited` / `Unknown` / 传输层 | 231015 / 99991400 / 未识别 | 本次跳过，不熔断 | 瞬态 |

两族**必须**分开：`bad_emoji_key_latches_off` 与 `barred_message_does_not_latch_off` 是一对反例。
分族本身复用 `classify_reject` 那三族，没有为回执另立一套（新码的判断对发送/编辑同样成立）。

### 15.7 配置面

| 键 | 缺省 | 说明 |
| --- | --- | --- |
| `typing` | `true` | 开关。与微信同名同义，尽管渲染不同 |
| `typing_emoji` | `Typing` | `emoji_type`。空白 / 未解析 `${ENV}` ⇒ 回落缺省 + WARN（**不**报错挡启动：为装饰性配置挡住启动本末倒置，但配错的后果是每次被 231001 拒，症状离原因很远，所以必须当场说） |
| `typing_hold_secs` | `600` | TTL；`0` = 不过期（此时仍有下线清扫兜底） |

### 15.8 测试与变异对照（本轮实测记录）

`crates/robit-feishu/src/ack.rs` 的 10 条用例（全绿）：
`ack_lights_on_turn_start_and_clears_on_turn_end`（含请求体逐字 + 撤销 URL 带 `reaction_id` +
`content-type`）、`repeated_turn_start_adds_exactly_one_badge`、`no_inbound_anchor_sends_nothing`、
`config_switch_gates_the_whole_feature`、`bad_emoji_key_latches_off`、`barred_message_does_not_latch_off`、
`ttl_clears_badge_without_turn_end`、`shutdown_sweeps_lit_badge`、
`reaction_quota_never_arms_the_send_bucket`、`caps_declare_the_hook_is_rendered`。
点亮那条走**真实入站链路**（桥 → 泵 → 车道 → `record_inbound`）取 `message_id`，不手工插表。

两次变异对照（改完即还原，还原后 SHA256 与变异前逐字节相同）：

| 变异 | 预期 | 实测 |
| --- | --- | --- |
| `arms_send_bucket: false` → `true` | 只有额度隔离那条红 | 红，且报的是"表情的 429 不得冷却发送桶" |
| 熔断条件 `AckFailure::Ours` → `Barred` | 两条反例同时红 | 红，两条都红（9 passed / 1 failed → 8 passed / 2 failed） |

协议层另有 `reaction_endpoints_match_the_official_paths`（URL 字面量）、
`reaction_content_is_the_documented_single_field`（请求体只有一个顶层字段）、
`reaction_codes_split_by_remedy`（18 条码的分族 + 两条刻意不映射必须落 `Unknown`）。

### 15.9 真机待钉项（新增，接 §11 那张表）

**已钉（2026-12-12 操作者真机，缺省配置）**：权限前提（下列 3）与"收尾是否真的撤干净"（§15.5-1）。

1. `Typing` 键名在 PC / 移动 / 网页版各端是否都渲染，以及 tooltip 文案是什么（我们假定是"正在输入"类）。
2. 同一条消息上被同一 app 重复加**同一** emoji：是计数 +1、还是幂等覆盖？（本地靠表去重，真机行为值得知道——
   它决定"两个回合贴在同一句话上"会不会看起来像没撤干净。）
3. ~~只有 `im:message` 时加表情是否真的够（我们的前提）。若报 `231002` 而 `im:message` 确实已开，
   则需补 `im:message.reactions:write_only`。~~ → **够了，已实测**：未新增任何权限即可加/撤。
   别的租户若仍报 `231002`，应查可用范围 / 外部群配置，而不是往权限表里再加一项。
4. 群聊里给**别人**的消息加表情会不会撞 `231018`（消息对操作者不可见）。
5. 600s 这个 TTL 合不合用：`max_steps = 20` 的长回合 + 慢工具会不会真的顶到十分钟。（真机本轮**没触发过**
   TTL，所以这条只是"没出问题"，不是"数值合适"的证据。）
6. 硬 `kill` 后残留徽章的实际观感（决定 roadmap 里"启动补撤"那条要不要提前）——**仍未测**。

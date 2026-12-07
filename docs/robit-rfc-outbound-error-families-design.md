# robit 设计/实施记录 · 出站拒绝的错误分族（对应需求件 R22）

- **对应需求**：[`robit-rfc-outbound-error-families.md`](robit-rfc-outbound-error-families.md)（子木第十轮移交 R22，2026-12-07）
- **前件**：[`robit-rfc-log-visibility-and-outbound-diagnostics.md`](robit-rfc-log-visibility-and-outbound-diagnostics.md)（L1/L2/L3 已在 0.11.0 落地）与其 [design 件](robit-rfc-log-visibility-and-outbound-diagnostics-design.md)
- **日期**：2026-12-07
- **状态**：**已实施**（A/B/C/D/E 全做，验收见 §6）；随 0.12.0 发布
- **一句话**：`ret=-2` 不是一个码，是一族码里最含糊的那个；分族之后**只有真突发族才有资格动发送预算**。

## 1. 判定：需求件结论成立，且比它自己写的更重要

0.11.0 交出的字段第一次拿到数据就把 0.11.0 写下的标签判掉了——这正是可观测性件该有的产出方式。robit 侧核对：

- 代码引用 13 条逐条对上（`is_anti_flood` 只读 errcode、`Error::Api` 里 errmsg 就在手边被 `..` 丢弃、`AgentError` 已 `#[non_exhaustive]`、`context_tokens` 无时间戳、`STALE_TOKEN_ERRCODE` 命名先例）。
- 外部四源独立核实为真：[wechatbot.dev 协议表](https://www.wechatbot.dev/zh/protocol)（`ret:-2` = 参数错误 / 检查请求体，**全表无限流码**）、hermes-agent [PR #80152](https://github.com/NousResearch/hermes-agent/pull/80152)（修 #80125，给出同一 errmsg 分族）、[issue #147821](https://github.com/NousResearch/hermes-agent/issues/147821)（销毁有效 token 的下游代价）、[dsh-pocket-glide 施工账](https://raw.githubusercontent.com/Gaudi-XIX/dsh-pocket-glide/5deab965e9479e142db30279efd0e55833e17f40/CHANGELOG.md)（"失效 token 做的排除实验全部无效"）。
- 12-07 的一手数据是决定性的：当日首发、窗口占用 1/10、`context_token_present=true` 而 token 龄 66h、19 分钟后同 peer 3.2KB 秒过。

## 2. 本件真正的伤害不止是文案（需求件未点出）

`map_send_error` 原先对**任何** `-2` 一律 `throttle.note_throttled(120s)` 并落盘。也就是说：一次"该 peer 的 token 过期"会把**整个进程的出站预算**压停两分钟——包括此刻正要回复的、完全可写的其他会话。12-07 那天没造成观感伤害纯属运气（09:25 拒、09:44 才下一次发送）。

所以本件的验收不止"换个变体名"，而是三条独立不变量：

1. **只有突发族能起冷却**（`reject_action` 决策表，纯函数单测）；
2. **拒绝路径只读 token，绝不销毁/重取**（iLink 无条件拒无 token 发送，销毁会把可恢复失败变成永久丢失——hermes #147821 的教训；robit 也不采纳 #81734 那种"删 token 裸发一次"的恢复法，理由记在 `NotReadyLatch` 文档上）；
3. **宿主 `is_rate_limited()` 对新族返回 `false`**（`AgentError` 层单测）。

## 3. 与需求件映射表的三处偏离

### 3.1 `unknown error` 不等价于"等用户发消息"

需求件 A1 把 `prepare failed` 与 `unknown error` 都塞进 `ConversationNotReady`。变体共用是对的（两者都不是限流），但**处置动作不同**，所以拆进 `reason`：

| 分族（内部） | `NotReadyReason`（宿主可见） | 处置 |
|---|---|---|
| `TokenRejected` | `NeedsInbound` | 该 peer 必须先发一条消息 |
| `SessionExpired` | `SessionExpired` | 对端重新激活 / 操作员重登——**入站不会治好它** |
| `BadRequest` | `MalformedRequest` | 我们的 bug 或上游契约变更，用户侧无事可做 |

界面若把两者混成一句"请先跟它说句话"，`SessionExpired` 就会永远等不到解锁——这正是子木 C23② 要区分的东西。

### 3.2 `prepare failed` 与真突发共用 errmsg，必须用本地证据仲裁

需求件暗示 errmsg 能把两族分开。实际不能：**R14 当年那次真突发（34s/18 条）返回的也是 `prepare failed`**，上游 README 的突发阈值至今有效。所以 `reject_action(family, window_saturated)`：

- `prepare failed` + 窗口未满 ⇒ `NeedsInbound`，挂闸门、**不起冷却、不落盘**；
- `prepare failed` + 窗口已满 ⇒ 按突发处理（起冷却、`RateLimited`），**不挂闸门**——反向误判会把一个本来可写的会话封到下次入站，比多等两分钟更糟；
- 未识别 errmsg ⇒ 仍按限流上报（保留旧行为），但 WARN 明写"**这是猜的**"。

`recent_sends_in_window` / `window_sends` 两个字段因此从"诊断辅助"升级为**分类输入**，这是 0.11.0 那批变量在本件里的第二次兑现。

### 3.3 年龄是 per-peer 的，`OutboundState` 是 adapter 级的

需求件 B 写"`OutboundState` 增 `context_token_age`"——但 `OutboundState` 回答的是"我能不能发"（预算面），token 年龄是"这个人能不能收"（会话面），两者维度不同，混在一个结构里会让宿主以为存在全局 token 龄。故拆成两个读口：

- `outbound_state() -> OutboundState`（0.11.0，不变）
- `conversation_state(chat_id) -> ConversationState { token_present, token_age: Option<Duration>, not_ready: Option<NotReadyReason> }`（新）

年龄来源是 state 侧**平行 map** `context_token_ms`（需求件倾向的方案，照做）：JSON 里 `context_tokens` 仍是 `{peer: "token"}` 纯字符串，旧卷照常加载、新字段缺失读作 `None`（不把 unknown 报成 0，与 `window_usage` 同一原则）；`set_context_token` 内部盖章、`set_context_token_at` 供测试注入。

## 4. 顺手加的一格：not-ready 闸门（超出诉求，被本件解锁）

`NotReadyLatch`（进程内 `HashMap<peer, NotReadyReason>`，**刻意不持久化**）：

- token 族 / 会话族拒绝 ⇒ 置位 + 一条 WARN（仅状态翻转时打，后续静默）；
- 该 peer 的新入站 ⇒ 清除 + 一条 INFO（"conversation reopened"）；
- `-14` 重登终态 ⇒ 清空（凭据都换了，闸门无意义）；
- 出站入口在扣发送槽**之前**查闸门：`Final` 直接 `Err(ConversationNotReady)`、`BestEffort` 返回 `Ok(None)`（保持"可选消息从不挤占必达消息"的既有契约）。

为什么值得加：闸门把"同一个失败反复烧掉真实发送配额"这条链剪断——而在分族之前，没人知道那些被烧掉的配额里有相当一部分根本不可能成功。**不持久化**是刻意的：跨重启的真值已经由 token 年龄承担，一个旧闸门会在新入站已经解锁会话之后继续封杀它。

## 5. 我要还的债（0.11.0 侧的三处更正）

1. **前件 design 件 §5 的探针设计部分作废**：P-A~P-D 建立在"`-2` 只有一族"之上，会把 token 族当突发族采样。已在原文标注并改为"仅对真突发族测作用域"（R20①⑦ 的遗留问题仍在，但只有分族之后才谈得上测——需求件 §5.3 这句话是对的）。
2. **`throttle.rs` 模块头**（我在 0.11.0 刚软化过一次）仍以 `ret=-2 / prepare failed` 作反刷举例——已改：本模块只对突发族上膛，并指向 `classify_reject`。
3. **R14 需求件 §1.2 标题「SDK 文档实锤，非假设」**是这次错误自信的源头。子木原文不改，更正记在 vendored `VENDOR.md` 的新增小节（**只改记录、不改 vendored 代码**，revendor 无冲突，即需求件 D 项要的形态）。

`SendLimiter` 的缺省参数（2s / 10 条 / 180s / 冷却 120s）**不改**：它们对齐的是真实突发线，分族不推翻那个阈值，只是不再让它为非突发原因上膛。

## 6. 验收对照

| 需求件验收 | 状态 |
|---|---|
| 1 分族单测（四种 errmsg + 未知 errmsg 带 warn） | ✅ `classify_splits_errcode_minus_two_by_errmsg` / `rejection_is_only_errcode_minus_two` |
| 2 `is_rate_limited()` 新族 false、本地节流仍 true | ✅ `not_ready_is_not_rate_limited`（robit-agent）+ `only_burst_shapes_arm_the_send_budget` 末段 |
| 3 旧卷缺新字段 ⇒ age `None` 不 panic 不报 0；写回一致 | ✅ `legacy_state_without_outbound_still_loads`（扩展）/ `token_age_roundtrips_and_removal_is_paired` / `tokens_stay_plain_strings_on_disk` |
| 4 WARN 渲染无 token 形状字段 | ✅ `both_warnings_render_fields_without_secrets`（≥24 连续串哨兵）+ `only_token_shaped_fields_are_number_and_bool` |
| 5 真机两腿对照（A 隔夜首发 / B 先入站再推） | ⏳ 子木侧发版后验；A 腿期望 `family=token_rejected` + `reason=needs a new inbound message...` + `context_token_age_secs` 为小时级 |
| 6 文档三态处置 + CHANGELOG 明写 `is_rate_limited()` 收窄 | ✅ `architecture.md` 新增"出站拒绝的分族"小节、`CLAUDE.md` rate_limit 段、CHANGELOG 0.12.0 |
| 7 `assert_eq!(ERRCODE_ANTI_FLOOD, -2)` 与 throttle 单测逐位不动 | ⚠️ **有意偏离**：常量名本身写死了错误诊断（D 项要求改名），已更名 `ERRCODE_REJECTED` 并保留同值断言 + 新增族映射断言（`error_code_guidance_is_disjoint`）。数字一个没动，测的不是值而是"两码不混"的意图，语义保持并加强；throttle 既有单测逐位未动 |

## 7. 兼容性与宿主动作

- `AgentError` 是 `#[non_exhaustive]`，新变体**不破**任何下游 match（`#[non_exhaustive]` 加在枚举上而非变体上——加在变体上会让其他 crate 无法构造，实测 `E0639`，已在代码注释记录）。
- **唯一宿主可见行为变更**：`is_rate_limited()` 覆盖面收窄。全仓 grep 确认 robit 内部零消费者，故影响面只在宿主分支；子木 §6 末条判断正确——新族落到"永久失败"文案，不会误重试，安全。
- 子木侧接法：`07` C23③ 的补投队列可直接读 `conversation_state(peer).not_ready` / `token_age`，不必再自建 `last_inbound_at`；C23② 界面把"等一等"与"请先跟它说句话"分开，依据就是 `reason`。
- QQ / 飞书：同样应把"会话需先激活"类拒绝映射到 `ConversationNotReady`，而不是 `RateLimited`。`robit-qq` 目前没有节流器，本件在 QQ 侧无落点，约定已写在 `adapter.rs`。

## 8. 测试

`cargo check --workspace --all-targets` 零 error 零 warning；robit-agent / robit-chatbot / robit-wechat 全量单测通过（robit-wechat 157 通过，唯一失败是 vendored SDK 里需监听端口的既有用例，沙箱禁 bind，0.10.0 CHANGELOG 已记为上游既有问题）。

附带一处环境性修复：`state.rs` / `platform.rs` 里 9 个用例改用可写临时目录（优先 `CARGO_TARGET_TMPDIR`，回退 `<workspace>/target/test-tmp`），此前它们在任何禁写系统 temp 的运行环境里都会以"拒绝访问"失败，掩盖真实回归。

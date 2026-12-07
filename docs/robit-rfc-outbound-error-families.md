# robit 需求件 · 出站拒绝的错误分族（`ret=-2` 至少两族；`prepare failed` 的主因是 `context_token` 过期，不是反刷）

- **提出方**：子木 StockAgent（第十轮移交，本仓 `docs/07-backlog.md` **R22**）
- **日期**：2026-12-07
- **基线**：robit 0.11.0 @ `6ab4cd7`（下列行号已在本仓 checkout 逐条复核）
- **前件**：[`robit-rfc-log-visibility-and-outbound-diagnostics.md`](robit-rfc-log-visibility-and-outbound-diagnostics.md)（L1/L2/L3 已在 0.11.0 落地）——**本件是它的续集，不是重复**：0.11.0 把判据变量交出来了，第一次拿到数据就把"反刷"这个标签判掉了
- **状态**：提议
- **一句话**：`is_anti_flood()` 只看 `errcode == -2`、**不读 `errmsg`**，于是"会话 token 过期"这一族被整族塞进 `AgentError::RateLimited`；而 `RateLimited` 自己的文档明写"**不**是因为内容或凭据有误"（`robit-agent/src/error.rs:41-53`）——今天这一族恰恰就是"参数过期"。分类错了，宿主所有的退避与补投设计都建在错的前提上。

---

## 1. 事实链

### 1.1 真机（NAS 生产，子木 v0.1.16，一天之内同一 peer 三种结局）

| 时刻 | 事件 | 服务端返回 | 0.11.0 WARN 给出的判据 |
|---|---|---|---|
| 08:01:09 | 进程启动 | — | 启动序列里**没有** `Restored WeChat outbound cooldown` ⇒ 无跨重启冷却 |
| 09:25:38 | 当日**第一次**出站（预警批 10 条合并、486 字、单段） | HTTP 200 + `{"ret":-2,"errmsg":"prepare failed"}` | `recent_sends_in_window=1` / `window_sends=10` / `cooldown_secs_set=120` / `segments_sent=0` / `context_token_present=true` |
| 09:44:55 | 用户入站后回复（427 字节 body） | `{"message_id":7535519683892176520}` ✅ | — |
| 09:45:07 | 同回合第二条回复（**3243 字节** body） | `{"message_id":7535519734408374792}` ✅ | — |
| ~10:0x | 宿主手点「推送上一条」（走 `push_to_bound` 的**主动**面，非回复） | ✅ 成功 | — |

三条同时排掉三个旧假设：**突发**（窗口占用 1/10，且这是当日第一条出站）、**封号/账号级惩罚**（19 分钟后同 peer 发 3.2KB 毫无问题）、**主动面根本不通**（入站后主动推也成功）。翻转的唯一自变量 = 那条入站，也就是 `context_token` 的新鲜度。

**旁证（同一天从日志里掉出来的）**：NAS 那台容器每晚 ~23:00 收 SIGINT、早 08–09 点再起（`robit-2026-12-06.log` 末行 23:00:44「子木服务已停止，再见」，12-07 首行 08:01:09 是全新启动序列）。⇒ 每天 09:25 **必然**是当日第一条出站，本地窗口物理上不可能有历史流量。**"早晨第一条就被拒"这个形状，在任何"突发触发反刷"模型里都无法表达。**

### 1.2 历史账（同一 peer，按 token 龄重排）

| 日期 | 距上次入站 | 主动推送结果 | 判定 |
|---|---|---|---|
| 12-01 二 | 1.1h / 0h | ✅ ✅ | 窗口内 |
| 12-02 三 | 18.3h → 19.2h 起 | ✅ ✅ 然后 ❌ ×5 全天 | 唯一不合"约 24h 线"的一天；当天调试端在线（17:29 扫码把生产顶成 `-14` 为证）——**双实例同凭据抢 `getupdates`**，入站被对方接走、服务端为对方签发新 token，生产手里那个变成"被取代的旧 token" ⇒ 按协议同样报 `prepare failed` |
| 12-03 四 | 14.8h–20.5h（当天零入站） | ✅ ×6 | ⇒ 窗口 **> 20.5h** |
| 12-04 五 | 38.8h 起 | ❌ ×5 全天，15:18 入站后立刻 ✅ | 典型本族 |
| 12-07 一 | **66h**（上次入站 = 12-04 15:18；周日日志证实零入站零出站） | ❌ 首发 → 入站后 ✅ ✅ → 主动推 ✅ | 定案 |

11-23～11-27 连续全绿（那周用户每天在生产端聊天）、11-30（周一，隔了周末）全灭 —— 全部落在同一条线上。

### 1.3 协议与生态侧的独立印证（四家，互不相识）

- **[wechatbot.dev/zh/protocol](https://www.wechatbot.dev/zh/protocol)**（iLink Bot 协议文档）错误码表：`ret: 0` 成功、**`errcode: -14` 会话过期**、**`ret: -2` = 参数错误 / 检查请求体**；`context_token` 一节明写"每条出站 `sendmessage` 必须携带它，按用户缓存最新的"。⇒ `-2` 在协议层从来不是限流码。
- **[hermes-agent #80125](https://github.com/NousResearch/hermes-agent/issues/80125)**：标题即本件主张——「weixin adapter: `ret=-2` with `errmsg 'prepare failed'` **misreported as 'rate limited'**, hiding real cause (missing `context_token`)」，并给出 errmsg 分族：`prepare failed` = token 缺失/无效，`unknown error` = 会话过期。
- **[hermes-agent #147821](https://github.com/NousResearch/hermes-agent/issues/147821)**：同一误判的下游代价——按"限流"处理时把**有效** token 销毁并无 token 重试，而 iLink 无条件拒绝无 token 发送 ⇒ 回复永久丢失。**分族不只影响补投策略，也影响是否销毁 token。**
- **[dsh-pocket-glide 施工账](https://raw.githubusercontent.com/Gaudi-XIX/dsh-pocket-glide/5deab965e9479e142db30279efd0e55833e17f40/CHANGELOG.md)**：「用已失效的 `context_token` 做的排除实验**全部无效**——同一 token 反复发必然复现 `prepare failed`；排查 iLink 必须先确认 token 是新的，判据是它的落盘时间是否在近几分钟内」；另记 `ret:-2 invalid arguments` 是第三种 -2（请求体字段问题），与 `prepare failed` 可凭 errmsg 区分。
- **[360 skillhub · weixinclaw-proactive-push](https://skillhub.360.com/skills/weixinclaw-proactive-push)**：2026-08-28 实测修正「服务端行为已收紧——会话过期后**连空 token 的文本也回 `ret:-2 prepare failed`**；激活后文本/媒体在**当天**会话窗口内都正常」。（"当天"这条与我们的 12-03 数据存在张力，见 §5 开放问题。）

---

## 2. 缺口定位（0.11.0 现状）

| 位置 | 现状 | 问题 |
|---|---|---|
| `crates/robit-wechat/src/platform.rs:224-234` `is_anti_flood()` | `matches!(error, Error::Api { errcode, .. } if *errcode == ERRCODE_ANTI_FLOOD)` | **`errmsg` 就在 `Error::Api` 的字段里**（vendored SDK `weixin_agent/error.rs`：`Api { errcode: i32, errmsg: String }`），却被 `..` 丢弃。分族**零管道成本** |
| 同文件 `:462-487` `map_send_error()` | `if is_anti_flood(..) { … return AgentError::RateLimited { retry_after_secs: Some(cooldown) } }` | 两族（乃至三族，含 `invalid arguments`）同归 `RateLimited` |
| `crates/robit-agent/src/error.rs:41-63` `RateLimited` | 文档自陈：transient platform-side limit，"**not** because the content or credentials were wrong" | 本族的成因恰恰是"参数（token）过期"，**违反该变体自己的契约** |
| `error.rs:66-71` `is_rate_limited()` | `matches!(self, Self::RateLimited { .. })` | 宿主据此判"可重试"，而本族重试永远不会成功（12-04 连拒 6 小时；今天 09:25 失败、10:0x 成功，中间只发生了一条入站） |
| `platform.rs:58` + `:45-63` | `const ERRCODE_ANTI_FLOOD: i32 = -2;` 与 `-2`/`-14` 对照表 | 常量名本身就把语义焊死成"反刷"。对照表写的是"等 / 重登"，**缺第三种处置：等用户先发消息** |
| `platform.rs:562-579` `warn_anti_flood()` | 文案第一排查项 = "check whether another process shares this bot credential" | 对 12-02 那类双实例抢入站是对的，对本族会把读者带去调 `rate_limit` 参数 |
| `platform.rs:164-177` `OutboundState` / `:523` `SendCtx` | `context_token_present: bool` | **只回答"带没带"，不回答"还活着没"**——今天这次 -2 恰恰发生在 `present=true` 之下（token 龄 66h） |
| `crates/robit-wechat/src/state.rs:33-35`（写入点 `:91` `context_tokens.insert(…)`） | `context_tokens: HashMap<String, String>` | **无时间戳** ⇒ 年龄无法跨重启推得；而生产形态每天重启，进程内计时等于没有 |
| `crates/robit-wechat/src/weixin_agent/types.rs:19` | `pub const STALE_TOKEN_ERRCODE: i32 = -14;` | 上游已有"stale"命名先例，分族命名可与之对齐（`stale` vs `flood`） |

兼容性判定：`AgentError` 枚举本身是 `#[non_exhaustive]`（`error.rs:5-10`，注释明写"new variants are expected as platforms are added"）⇒ **新增变体不破坏下游**；但 `RateLimited { .. }` 变体的字段**不是** `non_exhaustive`（`error.rs:60-63`）⇒ 往它加字段会打断穷举构造方。这条决定了下面 A 的取舍。

---

## 3. 诉求

### A · 按 `errmsg` 分族上报类型化错误（承重项）

- **A1（倾向）**：新增变体，例如
  ```rust
  /// 出站目标会话不可写：服务端要求携带"足够新鲜"的 context_token。
  /// 等待与重启都无效——只有该 peer 的新入站能刷新它。
  #[non_exhaustive]
  ConversationNotReady { reason: StaleReason, message: String },
  ```
  `is_anti_flood()` 拆成 `classify_reject(errcode, errmsg) -> RejectFamily`（穷举内部枚举），映射：`prepare failed` → `ConversationNotReady{reason: TokenRejected}`、`unknown error` → `ConversationNotReady{reason: SessionExpired}`、`invalid arguments` → 现有 `InternalError` 或新 `BadRequest`（**它不是限流，等也没用**）、其余未识别 `errmsg` → 保留 `RateLimited` **并 warn 一次**（"未识别的 -2 errmsg，暂按限流上报"），别静默归类。
  `is_rate_limited()` 对新变体返回 `false`。本地节流那条（`platform.rs:239-251` `throttle_to_agent_error`）不变——它才是真正的"等一会儿就好"。
- **A2**：不新增变体，给 `RateLimited` 加 `#[non_exhaustive]` 后扩字段。缺点：变体字段目前非 non_exhaustive，改造本身要一次破坏性发版，且 `is_rate_limited()` 仍对"要用户先发消息"这一族返回 true，宿主语义照旧错。
- **A3**：只改文档与日志文案。**不够**——本件的全部教训就是"能被读出来的文字"敌不过"能被 match 的类型"。
- 无论选哪种，`error.rs:41-53` 那句"**not** because the content or credentials were wrong"要么被真正实现，要么被删掉——现在它是错的。

### B · `context_token` 从"布尔"升级为"年龄"

- `OutboundState` 增 `context_token_age: Option<Duration>`（`None` = 该 peer 从未有过 token，**刻意不把 unknown 报成 0**，理由同 `snapshot().recent_ms.len()` 那次的教训）；事故 WARN 字段 `context_token_present` 换成或并列 `context_token_age_secs`。
- 数据来源需要 state 侧一个小改动：`state.rs:33-35` 的 `context_tokens: HashMap<String, String>` 存不下年龄 ⇒ 盖章点就在 `state.rs:91` 的插入处。两种形状：加一个**平行 map** `context_token_ms: HashMap<String, u64>`（`#[serde(default)]`，旧 `wechat-state.json` 读得到、新字段缺失时返回 `None`），或把值换成 `{ token, stored_at_ms }` 结构体 + 自定义 `Deserialize` 兼容旧字符串形态（`state.rs:149` 那条测试正是旧形态的样本）。**倾向平行 map**：state 结构不动、序列化向后兼容，且 `R13④`（save 非原子）那条不改范围。
- 泄漏面：年龄是纯整数，不触碰你们在 `platform.rs:584-594` 立的"唯一 token 形状条目"哨兵（该测试断言渲染输出里除 `context_token_present` 外无任何 token 形状字段，加数值字段不破）。

### C · 事故 WARN 文案的排查顺序

第一条改「先确认距上次入站多久（`context_token_age_secs`）」，第二条留「是否有第二实例共用该凭据（会抢 `getupdates`，令对端手里的 token 变成被取代的旧值）」，第三条「当日本地窗口是否确实发满（真突发反刷）」，第四条「都不是 ⇒ 按 `Retry-After` 类退避」。**别删原关键词**（`ret=-2`、`prepare failed` 仍在句首，宿主 grep 不破——这是 0.11.0 已立的兼容约定）。

### D · vendored 层的叙事与 delta 记账

`R14` 当年那句"突发发送触发服务端反刷限制 → `{"ret":-2,"errmsg":"prepare failed"}`"出自上游 weixin-agent README，而 robit 的 `ERRCODE_ANTI_FLOOD` 常量名、`platform.rs:45` 文档、`throttle.rs` 模块头都继承了它。诉求：① 常量与文档改名为中性（如 `ERRCODE_REJECTED` / 保留 `ERRCODE_ANTI_FLOOD` 但注明"只覆盖真突发那一流行成因"）；② 在 `crates/robit-wechat/src/weixin_agent/VENDOR.md` 的 delta 清单里记一条"上游 README 关于 `-2` 的说法不完整"，并（可选）向 [上游 PR #4 同仓](https://github.com/SpenserCai/weixin-agent-sdk-rs)提 issue——**不改 vendored 代码**，只改记录，避免 revendor 冲突。

### E · 权威错误码表放哪儿（顺手一提）

`docs/protocol.md` 写的是 robit **内部**三层协议（LLM 消息面 / `AgentEvent` / `robit-web` JSON），不是 iLink 线协议——别把这张表放那儿。建议落点：`crates/robit-wechat` 模块文档里一张 `-2 / -14 / 0` 三态处置表（等用户入站 / 重登 / 成功），并在 `docs/architecture.md` 微信小节引一句；理由同前件 §L3.5——**处置相反且都跨重启存续的两码，文档不同框就会被人拿错**。

---

## 4. 验收标准

1. 单测：`Error::Api { errcode: -2, errmsg: "prepare failed" }` → 新分族；`"unknown error"` → 会话过期分族；`"invalid arguments"` → 非限流分族；未知 errmsg → 走 `RateLimited` **且**打一条 warn 说明分类不确定。
2. 单测：`is_rate_limited()` 对 `ConversationNotReady` 返回 `false`；对本地节流 `Cooldown`/`Saturated` 仍返回 `true`（现行为逐位不变）。
3. 单测：`wechat-state.json` 缺新字段（旧卷）→ 读出 `context_token_age = None`，不 panic、不报 0；写入后再读回年龄一致。
4. 单测（沿用 0.11.0 的哨兵）：新 WARN 渲染输出里除数值/布尔外无 token 形状字段（≥24 连续串）。
5. 真机（子木侧执行，两腿对照）：**A 腿**隔夜不聊天 → 早晨首发 → 期望新 WARN 同时给出 `context_token_age_secs` 与新分族；**B 腿**先发一句话再点「推送上一条」→ 期望成功且 age 为分钟级。
6. 文档：`docs/architecture.md`、`CLAUDE.md` 的 `-2` 段落改口（三态处置：等冷却 / 等用户入站 / 重登），CHANGELOG 明写「`is_rate_limited()` 覆盖面收窄」——**这是本件唯一对宿主真正的行为变更**，`AgentError` 的 `#[non_exhaustive]` 已保证穷举 match 不破。
7. `platform.rs:1115` 那条 `assert_eq!(ERRCODE_ANTI_FLOOD, -2)` 与既有 throttle 单测逐位不动（同 0.11.0 的验收 5 约定）。

---

## 5. 开放问题（希望探针顺手答）

1. **窗口的确切长度与形状**：我们的数据支持"约 24h"（12-03 在 20.5h 仍通、12-04 在 38.8h 不通），而 360 那份实测说"**当天**会话窗口"（午夜重置）。两者可用一次跨午夜观测分辨：入站于 21:00 → 次日 09:25 主动推（龄 12.4h，跨午夜）。子木侧今明两天就有这两个数据点，届时回填本件。
2. **是否服务端为同 peer 只承认"最新"token**（12-02 那一天的解释依赖它）：可用 P-D 的变体验——同一 peer 连续两次入站拿到 token₁/token₂，然后用 token₁ 主动发，看是否 `prepare failed`。
3. **突发族的作用域**（前件 R20①⑦ 的遗留）仍未证；本件不重复诉求，只提醒两族混在同一 `is_anti_flood()` 里使那个探针设计不出来——**先分族，才谈得上测作用域**。

---

## 6. 子木侧现状与消费计划

**已做（不依赖本件）**：v0.1.16 上线后，09:25 那次失败在第一分钟就被新 WARN 的字段定性；自家日志与注释已改"两族并列"（本仓 commit `93e4c1b`），`07` R22 记账、C23 的形态依据随之更新（`c88f672`）。`push_log` 的 `detail` 文本一字未动。

**待本件落地的**：

- `07` **C23③**（主动推送待投队列）：新证据把形态收窄成一条——**纯时间退避无效，必须挂到该 peer 下次入站**。落地需要"上次入站时刻"：若 B 落地，宿主在入站回调里读 `outbound_state().context_token_age` 即可决定"现在补投会不会又白烧一次"；若 B 不落地，子木只能自己在 `channel_bindings` 加 `last_inbound_at`（schema v7）重造一个近似值——**能自建但明显是框架该有的数**，且自建版本对 QQ/飞书等不同步，违背"框架级缺口先改 robit"的约定。
- `07` **C23②**（wechat 屏如实露出最近一次主动推送结果与拒因）：等 A 的分族，界面才能把"等一等"和"请先跟它说句话"两种提示分开。
- 若 A 落地而本仓不改，**行为是安全的**：新变体不会命中 `is_rate_limited()`，宿主侧那条分支自然落到"永久失败"文案——只是少了一句更准的提示，不会误重试。

---

## 附录 A · 证据原文摘录

```
2026-12-07T08:01:09  INFO robit_ai::logging: Logging to file: /data/.robit/logs/robit-2026-12-07.log
2026-12-07T08:01:11  INFO robit_wechat::platform: Starting WeChat iLink Bot long-poll loop (state: /data/.robit/wechat-state.json)
2026-12-07T08:01:11  INFO zimu_server::wechat_channel: 微信通道出站预算 … throttle_enabled=true min_interval_ms=2000 window_sends=10 window_secs=180 cooldown_secs=120 max_wait_ms=180000 typing=true
2026-12-07T09:25:38  TRACE zimu_server::channel_push: 推送准备出站 … channel="wechat" kind="alert_push" subject="预警批次 10 条" targets=1 text_len=486 max_len=2000
2026-12-07T09:25:38  DEBUG robit_wechat::weixin_agent::api::client: POST url="…/ilink/bot/sendmessage" body="{…totalLen=1134}"
2026-12-07T09:25:39  DEBUG robit_wechat::weixin_agent::api::client: response status=200 OK body="{\"ret\":-2,\"errmsg\":\"prepare failed\"}"
2026-12-07T09:25:39  WARN robit_wechat::platform: WeChat outbound rejected by the server's anti-flood limit (ret=-2, 'prepare failed'): … chat_id=private:o9cq80_…@im.wechat segments_total=1 segments_sent=0 cooldown_secs_set=120 recent_sends_in_window=1 window_sends=10 context_token_present=true
2026-12-07T09:25:39  WARN zimu_server::channel_push: 推送被平台拒绝 … transient=true
2026-12-07T09:44:53  INFO robit_chatbot::manager: get_or_create_session …（用户入站，106 条历史）
2026-12-07T09:44:55  DEBUG robit_wechat::weixin_agent::api::client: response status=200 OK body="{\"message_id\":7535519683892176520}"
2026-12-07T09:45:07  DEBUG robit_wechat::weixin_agent::api::client: response status=200 OK body="{\"message_id\":7535519734408374792}"   # 同 peer，3243 字节 body
```

12-06（周日）整日日志内**零条** `sendmessage`、零条会话 spawn，末行 `23:00:44 子木服务已停止，再见`；12-07 首行 08:01:09 为全新启动序列。

## 附录 B · 为什么"宿主自己 `match` errmsg"不是替代方案

`AgentError` 的 `Display` 文本里 `errmsg` 是可见的，宿主理论上可以 `err.to_string().contains("prepare failed")` 自救。但：① 这是把平台协议知识抄进宿主，正是"不要写绕过 robit 的补丁"所反对的形态；② 各家平台（QQ/飞书）的同类"会话需激活"语义将各自被宿主字符串匹配一遍，规则永远无法单源化；③ 上游若改文案（0.11.0 那次就改了四处），宿主的分类当场失效且**零编译错**——与前件 L1 的静默失效同一形状。

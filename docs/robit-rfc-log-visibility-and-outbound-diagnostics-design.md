# robit 设计/实施记录 · 宿主侧日志可见性与出站诊断（对应需求件 R3 补记 / R21 / R20②⑥）

- **对应需求**：[`robit-rfc-log-visibility-and-outbound-diagnostics.md`](robit-rfc-log-visibility-and-outbound-diagnostics.md)（子木第九轮移交）
- **日期**：2026-12-04
- **基线**：robit 0.10.0 @ `f4b897f`（需求件行号已逐条复核，事实成立）
- **状态**：**L1 / L2 / L3.1 / L3.2 / L3.4 / L3.5 已实施**；**L3.3（`-2` 计数键）待真机探针**，本文 §5 给出探针设计与 interim 口径
- **发版**：0.11.0（minor，纯增补，零新依赖，无破坏性 API 变更；子木纯升版消费、零接线）

## 1. 方案拍板

| 项 | 采纳 | 理由 |
|---|---|---|
| L1 | **A+B 混合**：显式点名平台 crate ＋ 一条 `robit` 前缀兜底 | 显式名可读、可在 `EnvFilter` 的 Display 里断言、表意清楚；前缀根治「新增平台 crate 忘加」。纯 A 仍有回归风险，纯 B 让 Display 里 `robit_ai=info` 之类的断言失效 |
| L2 | **A（真做本地日期滚动）** | 仓库里「daily rotation」的承诺散在 6 处（`logging.rs` 三处 + `CLAUDE.md` + `architecture.md` 两处）与 CHANGELOG 0.1.27 历史条目。选 A 让它们自动变真话；选 B 要改 5 处文档且留着改不回的历史错误 |
| L3.1/3.2/3.4/3.5 | 全部采纳（措辞与 API 形状见下） | — |
| L3.3 | **缓做**，先发可观测性字段再探针 | 计数键读代码读不出来，且附录 A 数据与「纯账号级」模型存在张力（§5） |
| 需求件 L1-C-2（运行时探测进程内平台 target） | **不做** | tracing 不公开 callsite 枚举，做不到。A+B 落地后也不需要 |
| 需求件验收 5（mock 客户端返回 `ret=-2`） | **等价替换** | `WeixinClient` 是具体 SDK 类型、无 trait 缝；为可观测性造 mock 层成本失衡。改为「纯函数算字段 ＋ 真 fmt layer 落内存 buffer 断言渲染结果」（§3.2） |

## 2. L1 · 默认放行 robit 全部平台 crate

`robit-ai/src/logging.rs`：

- `ROBIT_CRATES = ["robit_agent", "robit_chatbot", "robit_ai", "robit_wechat", "robit_qq"]`
- `ROBIT_TARGET_PREFIX = "robit"`（**不带下划线**：`crates/robit-tui` 的 package/crate 名其实是 `robit`，其 target 是 `robit::…`，`robit_` 前缀会漏掉它）
- `build_log_filter` 内置指令先加、`additional_directives` 后加 ⇒ 宿主显式指令仍占优

**为什么这不会夺权**（tracing-subscriber 0.3.23 实测语义，已钉成单测）：

1. 指令按 target **长度倒序**排列（`filter/env/directive.rs:195-236`），命中取**第一条**（`filter/directive.rs:138-144`）⇒ 最长 target 优先，`robit_wechat=off` 压过 `robit=info`；
2. 同 target 重复 `add` 走替换（`directive.rs:94-96`）⇒ 后加的 `additional_directives` 覆盖内置值。

顺带修掉同族的第四个静默失效面：`RUST_LOG` **设为空字符串**（compose 里 `RUST_LOG=${RUST_LOG:-}` 很常见）原先被当作「宿主已配置」，robit 整套白名单不加载，而 EnvFilter 只剩 `ERROR` 地板 ⇒ 全 workspace 低于 ERROR 的日志无声消失。现在只有**非空**值才让位。

`RUST_LOG` 三态（写进 `logging.rs` 模块文档与 `architecture.md`）：

| `RUST_LOG` | robit 自身指令 | 未点名 target |
|---|---|---|
| 未设置 | 加载 | 只剩 `ERROR` |
| 设为空串 | 加载（本次修复） | 只剩 `ERROR` |
| 非空 | **完全不加载** | **全哑，连 `ERROR` 都没有**（EnvFilter 因已有指令而不再补 ERROR 地板） |

回归网（三层）：`robit-ai` 单测断言 Display 含 `robit_wechat=info`/`robit_qq=info`/`robit=info`；断言宿主覆盖仍有效；**`robit-wechat` 自带一条 `platform_crate_is_visible_in_default_log_filter`** —— 将来谁再删白名单，断的是平台 crate 自己的 CI，而不是六小时后生产里没人看见日志。

## 3. L2 · 文件日志按本地日期真滚动

新增 `RotatingLogFile`（自组 `MakeWriter`，不引 `tracing-appender`）：

- 稳态判定是整数比较（`Date::to_julian_day()`），只有跨日才 format 日期串、重开句柄；每事件一次 `Mutex` 持有到该事件写完，保证一条记录不会被切到两个文件；
- 跨日新建 `robit-YYYY-MM-DD.log`，**命名规则与 `cleanup_old_logs` 完全不变**（向后兼容）；同日重启仍 `append` 同名文件；
- 重开失败保留旧句柄继续写 + `eprintln!`，日志路径异常不拖垮进程；
- 顺带修两处既有缺陷：① `cleanup_old_logs` 原先只在启动时跑，长跑一个月的进程永不清理，现在每次轮转再清一次；② 三个入口（`init_logging` / `init_logging_silent` / `log_file_layer`）原先各自重复「算路径 + open + 清理」，现收敛为一个 `file_logger()`；
- **轮转边界行直接写入新文件**，不是 `tracing::info!`：逐层过滤（`Layer::with_filter`）的线程局部 `FILTERING` 状态不可重入，写路径里发事件会被**静默吞掉**（已用同 target 哨兵实测证实）。`log_file_layer` 走 `banner=true`，首次建层就把路径落盘——宿主自建 registry 时 subscriber 尚未安装，原先那条路径完全无人告知。

测试：注入时钟跨午夜 ⇒ 断言恰好两个日期文件、旧文件字节不增长、新文件含边界行；另测 `banner=false` 时首开不播报、同日二次打开仍追加同一文件。

## 4. L3 · 出站诊断自带变量

### 4.1 文案校准

- `platform.rs` 的 `-2` 事故 warn 去掉「account-level / self-heals within minutes」，改为「实测分钟级到小时级、服务端计数键未证实、持续被拒先查是否有其他进程共用该 bot 凭据（**每个实例只握有自己的本地预算，本地节流无法约束共享上限**），再考虑调 `[channels.wechat_bot.rate_limit]`」。散文句保持在字段之前、原关键词（`ret=-2`、`prepare failed`）不变，宿主 grep 不破。
- 恢复冷却那条 warn 补 `cooldown_remaining_secs` 字段，并明说「这是本地建议值，不代表服务端已恢复接受」。
- `AgentError::RateLimited::retry_after_secs` 文档写明：**本地退避建议值，非服务端恢复时刻**，并与 `-14` 互指（等待治不了它，重登才行）。
- `throttle.rs` 模块文档与 `DEFAULT_COOLDOWN` 注释同口径改写。

### 4.2 结构化字段

`map_send_error` 增加私有 `SendCtx { chat_id, segments_sent, segments_total, context_token_present }`，两个调用点（文本分段 / 媒体）各自穿参。一次事故仍只有一条 warn（`note_throttled` 的 `fresh` 闸不变）。字段集：

```
chat_id, segments_total, segments_sent, cooldown_secs_set,
recent_sends_in_window, window_sends, context_token_present
```

**token 值不可能落盘**：`SendCtx` 里根本没有承载 token 的字段，`context_token_present` 是布尔（因此无需复用 vendored `weixin_agent/util/redact.rs` 名单，也不该往「不得扩展」的 vendored 模块里加东西）。测试用真 fmt layer 落内存 buffer，断言七个键齐备 + 无任何 24 字符以上的连续串（凭据形状哨兵）。

`recent_sends_in_window` 含被拒那次尝试（`reserve()` 已扣槽），即运维拿来跟 `window_sends` 直接对比的那个数。

### 4.3 状态读接口

`robit-chatbot::throttle::SendLimiter` 新增只读 API（**`snapshot()` 逐位不变**，满足需求件验收 5「既有 throttle 单测不动」）：

```rust
pub async fn window_usage(&self) -> usize;      // 已按窗口剪枝
pub fn cooldown_remaining(&self) -> Option<Duration>;  // 原子量，无需 async
pub fn is_cooling_down(&self) -> bool;
```

为什么要新写 `window_usage` 而不是让宿主数 `snapshot().recent_ms.len()`：**快照只在 `reserve`/`restore` 时剪枝**，空闲一小时后那个长度会严重高报占用——正好是界面「还能不能推」最该准的时刻。

`robit-wechat` 侧：

```rust
pub struct OutboundState { enabled, cooldown_until_ms, cooldown_remaining,
                           sends_in_window, window_sends, window_len }
impl WechatPlatformAdapter { pub async fn outbound_state(&self) -> OutboundState }
```

`ChatbotManager::platform() -> Arc<T>` 一并加上，只留了 manager 的宿主也读得到。

**为什么不进 `PlatformAdapter` trait（含默认实现）**：默认方法对宿主侧装饰器/包装会**静默报「无预算」**——正是子木 R19 点名的同族失效形状。改为「约定 + 每个平台 crate 自带断言测试」，取舍写进 `adapter.rs` 的 trait 文档。QQ 目前**没有**节流器（无 `SendLimiter` 用法），故需求件验收 7 今天是约定与文档项，不是代码项。

### 4.4 `-14` 可观测

`on_token_stale` 的 error 补 `context_token_peers`（HashMap 条目数）与 `sync_buf_len`（长度），并把 `-2` / `-14` 的处置差异写进同一句话；新增 `ERRCODE_TOKEN_STALE = -14` 常量与并排对照表，让「等 / 重登」这对反向处置在代码里第一次同框。计数而非内容，可一步证伪「重扫码清空 context ⇒ 主动推送发不出」这类假设。

## 5. L3.3 · 待决：`-2` 的计数键

> **2026-12-07 更正（已定案，见 [`robit-rfc-outbound-error-families-design.md`](robit-rfc-outbound-error-families-design.md)）**：本节的问题问错了方向。`ret=-2` 不是"一个上限码、作用域待查"，而是**一族不同成因共用的参数错误码**——生产里那些"整天块"拒绝的主因是该 peer 的 `context_token` 过期（12-07 实测：当日首发、窗口占用 1/10、token 龄 66h、19 分钟后同 peer 3.2KB 秒过），与发送速率无关。协议文档亦把 `ret:-2` 列为"参数错误 / 检查请求体"，全表无限流码。
> 下面 P-A~P-D 建立在"`-2` 单族"之上，**已作废**：它们会把 token 族当突发族采样。剩余的真问题只有一个——**真突发族**（`prepare failed` 且本地窗口确已满）的服务端作用域，需要在分族落地后重新设计探针。0.11.0 的文案改口（"计数键未证实"）方向正确但不完整：该撤的不只是"account level"，还有"这就是反刷"这个标签本身。

**已做的诚实处理**：原先有三处代码注释直接断言「anti-flood is account level」（`platform.rs` 两处、`state.rs` 一处）+ `throttle.rs` 模块文档一处，现全部改成「服务端上限跨进程存续，但计数键未证实」。断言未证实的结论会把运维推向错误处置（去调本进程节流），比不写更坏。

**探针（沿用 [`robit-rfc-bot-typing-design.md`](robit-rfc-bot-typing-design.md) §11 的真机方法论），需两个可共用同一 `bot_token` 的实例**：

| 编号 | 做法 | 判定 |
|---|---|---|
| P-A | 单实例按 SDK 安全线（170s/10 条）连发 6h，采 §4.2 字段 | 基线：不应出现 `-2` |
| P-B | 双实例同凭据、各 ≤5 条/日（远低于安全线），任一方另开新 `working_dir`（各自 `wechat-state.json`，即各自独立本地预算） | 复现整天块拒 ⇒ 上限跨进程共享（账号 / 凭据级） |
| P-C | 触发 `-2` 后每 5 分钟探一条直至放行 | 自愈时长分布，校准 §4.1 文案与 `retry_after_secs` 语义 |
| P-D | 对 peer1 密集触发后，立刻对 peer2 发一条 | peer2 通 ⇒ per-peer 计数；peer2 也拒 ⇒ 支持 P-B 结论 |

**为什么必须做探针**：需求件附录 A 的数据并不唯一指向账号级——12-03 零入站却六发全绿、12-04 15:05 推送吃 `-2` 而 15:18 入站回复成功（相隔 13 分钟），这组事实与「per-peer / per-context 计数」同样相容。在证据补齐前，文档只能写「未证实」。

**探针结论落地后**：回写本文 §5、`[channels.wechat_bot.rate_limit]` 的 CLAUDE.md 注释、`platform.rs::ERRCODE_ANTI_FLOOD` 文档，并同步子木 `07` R14 补记 / R20，可能改变其 C23 的形态选择（延后补投 vs 单凭据约束）。

## 6. 验收对照

| 需求件验收 | 状态 |
|---|---|
| 1 单测含 `robit_wechat=info` | ✅ `build_log_filter_allows_platform_crates` + 平台 crate 自带守卫测试 |
| 2 真机出现 INFO / 构造 -2 看到 WARN | ⏳ 子木侧发版后验 |
| 3 单测跨日落新文件、不重复建目录 | ✅ `file_layer_rolls_at_local_midnight`（注入时钟） |
| 4 真机跨 00:00 长跑一夜 | ⏳ 子木侧发版后验 |
| 5 字段齐备 / 无 token 明文 / `snapshot` 单测不变 | ✅ 等价实现（§4.2 说明为何不用 mock 客户端）；`snapshot_restores_a_saturated_window` 未改动 |
| 6 文档（`retry_after_secs` 语义、`-2` vs `-14`） | ✅ `error.rs` + `platform.rs` 对照表；`-2` 计数键待 §5 |
| 7 全平台同款暴露 | ⏳ 约定已写进 `adapter.rs`；QQ 无节流器，暂无对象可接 |

## 7. 兼容性

- 三个入口的函数签名与返回类型**未变**；新增 `ChatbotManager::platform()`、`SendLimiter::{window_usage, cooldown_remaining, is_cooling_down}`、`OutboundState`、`WechatPlatformAdapter::outbound_state()` 全部是加法式 API。
- 行为变化仅两处，均为需求件所求：日志文件按日切开；未点名的 robit crate 由「只剩 ERROR」变为按 `app.log_level` 放行。
- 需要提醒的唯一噪声面：宿主把 `app.log_level` 设成 `debug` 时，`robit_wechat=debug` 现在会带出 vendored 协议层的每发送 debug 行（URL/body 已脱敏）。要压下去用 `additional_directives=["robit_wechat=info"]` 即可（§2 的最长 target 优先）。

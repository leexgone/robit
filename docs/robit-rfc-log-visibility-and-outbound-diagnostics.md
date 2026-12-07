# robit 需求文档 · 宿主侧日志可见性与出站诊断（子木第九轮移交 R3 补记 / R21 / R20②⑥）

- **来源**：子木 StockAgent `docs/07-backlog.md` — **R3 补记**（日志白名单不含平台 crate）、**R21**（文件日志不按日切）、**R20 ②⑥**（出站诊断不带自变量、自愈时长文案失真）
- **日期**：2026-12-04
- **读者**：robit 维护者（本文档可直接进 robit 仓库评审）
- **版本基准**：robit **0.10.0**（`main` @ `f4b897f`）——全部行号已于本日在 robit checkout 源码逐条复核
- **影响面**：`robit-ai`（`logging.rs`：`build_log_filter` / `log_file_layer` / `init_logging` / `init_logging_silent`）、`robit-wechat`（`platform.rs` 出站诊断与节流入口）、`robit-chatbot`（`throttle.rs` 状态导出）；`robit-qq` 与后续平台 adapter 同款排查
- **性质**：三组诉求 L1–L3，**全部是可观测性，不改任何运行时行为、不引新依赖**；方案选项列出后由 robit 拍板。含真实生产事故数据（子木 NAS 容器）。
- **状态**：**L1 / L2 / L3.1 / L3.2 / L3.4 / L3.5 已在 robit 0.11.0 落地**（拍板与实施记录 [`robit-rfc-log-visibility-and-outbound-diagnostics-design.md`](robit-rfc-log-visibility-and-outbound-diagnostics-design.md)）。
- **续集（重要）**：本件 §L3.3 留的"`-2` 计数键待证"问题，被 0.11.0 新交出的字段在第一天的数据里**改判**——`-2` 不是一个上限码，而是一族参数错误，主因是 `context_token` 过期。分族诉求与结论见 [`robit-rfc-outbound-error-families.md`](robit-rfc-outbound-error-families.md)（R22）；本件多处"反刷"表述以该件为准。
- **协作原则**：子木零绕过——不自写 rolling layer 替换 robit 文件层、不在宿主侧猜测 `-2` 的作用域、不在宿主复刻节流状态探针（同 R16/R17 的处置形态）。

> 回路记录：R3 已在 0.1.27 落地（`build_log_filter` + `log_file_layer` + `install_panic_hook` 可组合原语，宿主自组 registry）。本件是 R3 的**第二个失效面**：原语齐了，但**白名单内容本身**与**滚动语义**仍会让宿主静默失明。
>
> 触发事故（2026-12-04，子木生产）：微信通道全天五次主动推送被服务端 `errcode=-2 prepare failed` 全拒（09:25 起跨 6 小时），而**服务端日志零线索**——所有能定性的诊断行都落在被吞掉的 target 上。事故六小时后由用户来问才发现，排查过程中还因日志文件不按日切而差点误判（详见 §1.2）。三处缺口互不相干，但合成同一个后果：**故障正在吼，宿主听不见。**

---

## 1. 缺口

### 1.1 L1 · `build_log_filter` 内置白名单不含平台 crate，未点名 target 只剩 ERROR

**机制**（`robit-ai/src/logging.rs:148-176`）：

- `logging.rs:170`：`for robit_crate in &["robit_agent", "robit_chatbot", "robit_ai"]` —— **`robit_wechat` / `robit_qq` 不在清单内**。
- `logging.rs:148` 起点是 `EnvFilter::from_default_env()`；tracing-subscriber 0.3.23 的 `from_default_env`（`src/filter/env/mod.rs:289-293`）在 `RUST_LOG` 缺省时加的默认 directive 是 **`LevelFilter::ERROR`**。
- ⇒ 未被任何 directive 命中的 target，**INFO / DEBUG / WARN 全部静默，只剩 ERROR**。`logging.rs:141-142` 的文档只说"robit crates 总是加上"，没说这份名单**不包含平台 crate**，也没说"未点名 = 只剩 ERROR"。

**实证**（子木生产日志 `robit-2026-12-04.log`，全 89 行）：**零条 `robit_wechat` 行**——连 `platform.rs:284` 的 `Starting WeChat iLink Bot long-poll loop`（INFO，connect 成功必经之路）都没出现过；同文件里 `zimu_*` / `robit_agent` / `robit_chatbot` 行正常，可反证是 target 白名单问题而非"通道没启动"。

**被吞掉的恰是排障最需要的那几条**（行号为 `robit-wechat/src/platform.rs` 0.10.0）：

| 位置 | 事件 | 级别 | 本次事故中的后果 |
|---|---|---|---|
| `:411` | 服务端 `-2` 反刷事故（文案含 account-level / self-heals within minutes / 重启无效 / cooling Ns） | WARN | 当天五次被拒、日志零线索，只能翻 DB `push_log` |
| `:259` | `Restored WeChat outbound cooldown: ~Ns remaining` | WARN | 运维以为"重启后是干净状态"，实际仍在冷却 |
| `:384` / `:352` | 多段发送部分失败 / 被节流放弃余段 | WARN | `push_log ok=true` 与"只送达首段"不可分（即子木 07 R16 的残留观察） |
| `:459` / `:460` / `:471` | poll loop ended / exited with error / Restarting（退避重连） | INFO / WARN | 连接层抖动整天不可见 |
| `:170` | `[channels.wechat_bot].progress_hint` 取值非法回落 | WARN | 配置写错无人知晓 |

**矛盾点**：robit 自己的二进制看得见 —— `robit-wechat/src/main.rs:78` 是 `init_logging(config.app.as_ref(), "robit_wechat", &working_dir, &[])`，把平台名当作 `target_crate` 传了进去（`robit-qq/src/main.rs:54` 同理）。于是**同一段日志在"独立跑"时全见、在"被宿主嵌入"时全哑**。嵌入方没有任何类型约束或文档提示提醒它必须点名平台 crate；踩了之后表现是"日志正常、只是少了几行"，属于**无法自愈的静默失效**（与子木 07 R19「trait 默认方法对装饰器静默失效」同族形状：框架已落地的能力，宿主侧不生效且零提示）。

**子木已做的临时承接**（不是解）：`zimu-server` 侧把 `LOG_TARGETS` 补上 `robit_wechat` / `robit_qq`，并加守卫测试断言生成的 EnvFilter 串里必须有 `robit_wechat=info`。但这是**每个嵌入方各自点名**：robit 每发一个新平台 crate，所有宿主都要再踩一次，而且**踩了也不知道自己踩了**。

### 1.2 L2 · 文件日志按进程启动日命名、运行期不按日切，与文档承诺相反

**机制**：日志文件名在建层时算一次日期得出（`logging.rs:39-43`：`let now = OffsetDateTime::now_utc().to_offset(offset)` → `let date = now.format(...)` → `logs_dir.join(format!("robit-{}.log", date))`），随后 `OpenOptions::new().create(true).append(true).open(&log_path)`（`log_file_layer` `:253`；`init_logging` `:380`；`init_logging_silent` `:469`）**持有该句柄直到进程结束**。仓库内**没有 `tracing-appender`**（`crates/*/Cargo.toml` 命中 0 处），因此不存在任何滚动器。

**文档却这么写**：`logging.rs:209` "daily rotation by local date"、`:352` "(daily rotation)"、`:5` 模块注释同调；`:48-51` 还专门解释 `local_utc_offset()` 是"让日志时间戳 / 日志文件命名 / 日记文件都在本地午夜一致滚动"——**命名这一项其实没有滚动**。

**实证**（子木 NAS 生产，取下的四个日志文件）：

| 文件名 | 首行时间戳 | 末行时间戳 | 实际覆盖 |
|---|---|---|---|
| `robit-2026-12-01.log` | 12-01 08:52:51 | **12-02 18:36:23** | **跨 2 天**，内含 61 行属于 12-02 |
| `robit-2026-12-02.log` | 12-02 18:36:27 | 12-02 22:30:44 | 只有重启之后的 4 小时 |
| `robit-2026-12-03.log` | 12-03 08:01:33 | 12-03 22:30:43 | 当天两次重启（两个文件），12-04 零行 |
| `robit-2026-12-04.log` | 12-04 08:01:10 | 12-04 15:18:29 | 进程仍在跑 |

**后果不是洁癖，是排障正确性**：按日期取日志会拿到**空文件或错日文件**。本次子木只取 `robit-2026-12-02.log` 时得到的是"12-02 全天零调度轮、零预警触发"，几乎被当成事故事实——而真正的 12-02 白天记录（21 条调度轮、8 次预警）全在 12-01 那个文件里。另外 `log_retention_days` 的清理（`logging.rs` 尾部 `cleanup_old_logs`）按文件名与 mtime 判断，跨日长跑会让"昨天的日志"挂着前天的名字，清理窗口错位。

**放大效应**：容器形态下 `STOPSIGNAL SIGINT` + 一天 2–3 次重启很常见，每次重启都开新文件 ⇒ **一天的记录被切散在多个以启动日命名的文件**，比"不切"更难猜。

### 1.3 L3 · 出站失败诊断不带自变量，宿主读不到节流状态

子木当天拿到的全部信号只有：`AgentError::RateLimited { retry_after_secs: Some(120) }` + 字符串 `API error: errcode=-2, errmsg=prepare failed`。而 -2 的**作用域与时长**决定处置方向完全不同：

1. **时长**：12-02 自 10:15 起连败 6 次跨 **5 小时**、12-04 自 09:25 起连败 5 次跨 **6 小时** ⇒ `:411` 文案的 "self-heals within minutes" 与 `retry_after_secs = 120` **失真**。任何按"等两分钟再试"设计的补救都会失效。
2. **作用域**：12-04 生产实例全天只发了 5 条单消息（对照子木 07 R14 的实测触发线：34 秒内 18 条触发 / 170 秒内 10 条安全——差两个数量级），却整天被拒 ⇒ 强烈指向**预算按账号 / 凭据计，同一 bot 被第二个实例（调试环境 dev）共用时，对方的出站也算在同一头上**。而 `:411` 只说 "a burst of sends"，读者会去调**本进程**的节流——那是错的方向。
3. **与顶号不可混**：`-14` 才是"凭据被别处扫码顶掉"（12-02 17:29:08 `poll_loop` 三连 ERROR → `platform.rs:576` → manager `Platform disconnected` → 67 分钟后新 token 探测重建）。两个码处置相反（等 / 重登），但框架文档没有一处把两者并排说明。
4. **状态读不到**：`SendLimiter::snapshot()` 是 `pub async fn`（`throttle.rs:370`）返回 `ThrottleState`（含 `cooldown_until_ms` `:245`，且 `robit-chatbot/src/lib.rs:30` 已公开导出）——**但 adapter 没有暴露入口**，宿主持着 `WechatPlatformAdapter` 却读不到"还剩多少冷却 / 窗口内已发几条"，界面只能事后翻宿主自己的留痕表。

---

## 2. 诉求批 L1–L3

### L1 【核心 · 低风险】`build_log_filter` 默认放行 robit 全部平台 crate

方案选项（robit 定）：

- **A（子木倾向）**：内置清单补 `robit_wechat` / `robit_qq`（以及后续新增平台 crate），按 `app.log_level` 同值放行；`init_logging` 一侧同样自动包含平台 crate，使**嵌入方与独立运行看到同一组日志**（消除 §1.1 的矛盾点）。
- **B**：改为 `robit_` 前缀匹配（`EnvFilter` 的 target 前缀语义天然支持），一次性根治"新增平台 crate 忘加"；代价是 `robit_*` 全族无条件放行（个人规模部署无碍，服务端形态也无敏感内容）。
- **C（最低要求，若 A/B 都不做）**：
  1. 在 `logging.rs:137-147` 的文档与 CHANGELOG **明确写出**：未被任何 directive 命中的 target 默认只剩 ERROR；嵌入方必须把所用平台 crate 加进 `host_targets`。
  2. 并在 `build_log_filter` 里加一次性提示：若进程内存在 `robit_wechat` / `robit_qq` 的日志 target（可用 `tracing::metadata` 或简单的依赖探测）而清单未含，`warn!` 一句"该平台 crate 未放行，其 warn 级诊断将被吞掉"。

**兼容性**：三种方案都只是"多放行"，不改任何行为；`build_log_filter_reflects_configured_level`（`:575`）与 `build_log_filter_dedupes_and_passes_directives`（`:601`）两个既有单测补平台 crate 断言即可。

### L2 真做 daily rotation，或改文档 + 启动打当前文件路径

- **A（推荐）**：写入侧按本地日期滚动。无需引入 `tracing-appender`——`log_file_layer` 现在本就是自组 `fmt::Layer` + 手写文件句柄；把"取当前本地日期，与已打开文件的日期不同则重开句柄"放进写入路径即可（`local_utc_offset()` 已公开，`:48-51` 注释里那句"everything rolls at local midnight consistently"正好落地）。跨日新建 `robit-YYYY-MM-DD.log`，**命名规则与 retention 清理逻辑不变**（向后兼容）。
- **B**：接受现状，但把三处文档（`:5` / `:209` / `:352`）改成"文件名 = 进程启动日，长跑进程可跨多日；按日期排查请遍历 `logs/` 全部文件"，并在建层时 `info!("logging to {}", path)`（`init_logging` 侧同理）——让运维一眼知道当前文件覆盖区间，不必猜。
- **C（可选）**：配置项 `app.log_rotation = "daily" | "startup"`，缺省 `daily`（= A）。
- 附带确认（非阻塞）：同一进程同日重启多次会复用同名文件（现状 `append` 行为正确），若选 A 请保持该行为。

### L3 出站诊断自带变量 + 节流状态可读 + 文案校准

1. **文案校准**（`platform.rs:411-417`）：把 "self-heals within minutes" 换成区间事实，并加一句处置指引——"实测可持续分钟级到**小时级**；若持续被拒，先确认是否有其他实例共用同一 bot 凭据，再考虑调节流"。同时把 `RateLimited { retry_after_secs }` 的语义写进 trait / error 文档：**它是本地冷却建议值，不是服务端恢复时刻**（12-04 两次相隔 22 分钟的独立 -2 即证据）。
2. **结构化字段**（同一事件一条 WARN 足够，不新增噪声）：`chat_id`（或 peer 摘要）、`segments_total` / `segments_sent`、`cooldown_secs_set`、`recent_sends_in_window`、`context_token_present`（**布尔，绝不落 token 值**，`util/redact.rs` 的名单可直接复用）。有了这几个字段，宿主一行日志就能分因由——本次定性全靠"相邻日志行的毫秒差 + 全天首条入站时刻"人肉推断（子木 07 R20 记录的正是这套推理）。
3. **作用域说明**：在文档/changelog 写明 `-2` 的计数键（account / bot_token / 实例），并明确**同凭据多实例并存是受支持还是禁止**。若禁止，`connect` 时能否检测（服务端返回码或 session 冲突特征）？若支持，"预算共享"必须写进文档——否则宿主永远在错误方向上调节流参数。
4. **节流入口**：`WechatPlatformAdapter::outbound_state(&self) -> ThrottleState`（或 `cooldown_remaining() -> Option<Duration>`）。`ThrottleState` 已导出（`lib.rs:30`），成本仅一层 getter；宿主据此才能在界面如实显示"现在能不能主动推、还要等多久"。
5. **顶号可观测**（顺带，属 R13④ 面）：`-14` 终态那条 error 里补上 `context_tokens` 与 `sync_buf` 的**条数/长度**（不落内容）。子木 12-04 排查曾押"重扫码清空 context ⇒ 主动推送发不出"，一天后才被自己的数据否掉——如果有这个计数，那条假设当时就能一步证伪。

---

## 3. 验收标准（建议）

**L1**

1. 单测：`build_log_filter(None, &["host"], &[])` 的 Display 串包含 `robit_wechat=info` 与 `robit_qq=info`（或等价断言）；既有 `:575` / `:601` 两个单测补断言。
2. 真机（子木侧，发版后）：重启容器后日志里出现 `Starting WeChat iLink Bot long-poll loop`（INFO）——这是"平台 crate 已放行"的最小可观测证据；再构造一次 -2（短时间密集发送）应看到 `:411` 那条 WARN 落文件。

**L2**

3. 单测：把"当前本地日期"抽成可注入函数或用 `time` 的 project 机制，断言跨日后写入落到新文件名、且不重复建目录。
4. 真机（子木侧）：容器跨 00:00 长跑一夜，次日 `logs/` 下应有两个日期文件，**各只含当日记录**。

**L3**

5. 单测：mock 客户端返回 `{"ret":-2,"errmsg":"prepare failed"}` → 断言 warn 事件字段集合齐备且**不含任何 token 明文**；`note_throttled()` 后 `outbound_state().cooldown_until_ms` 在未来；既有 throttle 单测（`:622` snapshot 恢复）逐位不变。
6. 文档：trait 文档写明 `retry_after_secs` 语义；`-2` 作用域与 `-14` 区别并排说明；changelog 记名子木消费反馈（R9 先例）。
7. 全平台一致性：`robit-qq` 与后续平台的节流状态同款暴露（有节流就有读接口）。

---

## 4. 子木侧现状与消费计划

**已做（不等 robit，纯自家可见性；提交 `c562f54`）**

- `zimu-server` `LOG_TARGETS` 点名 `robit_wechat` / `robit_qq` + 守卫测试 `log_targets_cover_platform_crates`。
- `channel_push::push_to_bound` 对「无目标 / 通道未在线 / `-2` 类可重试 / 永久失败」逐目标 info/warn，**`push_log` 留痕文本逐位不变**（审计真值与契约样例不动）；TRACE 级打出站自变量（正文不落日志，含持仓数字）。
- `zimu-agent::scheduler` 的 `log_tick` 补 `pushed` / `summary_pushed` 字段，并在"判定成功但零送达"两处加 WARN（`alerts>0 && pushed=0` 从此一眼可见）。
- `wechat_channel` 连接后打出站节流与 typing 的**生效值**（只打非凭据字段，`bot_token` 永不入日志）。

**消费计划**

- L1 / L2 落地后子木**纯升版消费、零接线**（若选 C 才需宿主继续逐个点名，且子木守卫测试会立刻给出信号）。
- L3.4 落地后，子木在 `02` wechat 屏通道卡显示"最近一次主动推送结果 + 冷却剩余"——界面口径属子木侧另案（`07` C23），按子木流程先补 `02`/`03` 规格再实现。
- L3.1 / L3.3 的结论需回写子木 `07` R14 补记与 R20，并可能改变 C23 的形态选择（延后补投 vs 单凭据约束）。

**纪律与边界**：本文档不含任何宿主领域逻辑；方案取舍、发版节奏由 robit 拍板。行号基准 0.10.0 @ `f4b897f`，若 robit 侧已有漂移，以源码为准。

---

## 附录 A · 本次事故的原始证据（便于复核）

| 时刻（Asia/Shanghai） | 事实 | 出处 |
|---|---|---|
| 12-02 09:25 / 09:34 | 两次主动推送 `ok=1` 已送达 | 子木 `push_log` id 38 / 39 |
| 12-02 10:15 → 15:05 | 六次 `ok=0`，全部 `errcode=-2`，跨 5 小时 | 同上 id 40–44, 46 |
| 12-02 17:29:08 | `-14` 顶号：poll_loop ERROR + `Platform disconnected` + 宿主 error | `robit-2026-12-01.log`（**注意文件错位**） |
| 12-02 18:36:08 | 宿主 60s 探测发现新 token → 自动重建通道（ADR-0017 D4 生效） | 同上 |
| 12-02 18:37:31 | 入站被白名单丢弃（绑定随重扫码失配）→ 用户重绑，`bound_at=12-02 18:37` | 同上 + `/api/channel_bindings` |
| 12-03 全天 | **零入站**，六发主动推送全绿 ⇒ 证伪"主动推送需要新鲜 context" | `push_log` id 47–53 + `robit-2026-12-03.log` |
| 12-04 09:25 → 15:05 | 五发全 `-2`，跨 6 小时；当天生产自身仅这 5 次出站 | `push_log` id 54–57, 59 + `robit-2026-12-04.log` |
| 12-04 15:18:29 | 入站问答回合跑完、回复发送无 warn（即成功）——与 15:05 的 ❌ 相隔 13 分钟 | `robit-2026-12-04.log` |

**统计**：11-20 → 12-04 共 48 次主动推送，14 次失败 ≈ **29%**，失败呈"整天块"分布——即子木侧的微信主动推送长期只有约七成命中，而这件事**在日志里从未可见**，直到用户来问。

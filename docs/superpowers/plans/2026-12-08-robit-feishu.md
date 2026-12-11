# robit-feishu 飞书 Bot 前端 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 新增 `crates/robit-feishu`（实现 `PlatformAdapter` 的飞书 Bot 前端 + 独立二进制），长连接层 vendored 社区 crate `feishu-ws` 0.1.0，出站 `im/v1` REST 自写；并修正 `ChatbotFrontend` 的编辑语义使"一个回合 = 一条持续增长的消息"成立。

**Architecture:** 三层——vendored `feishu_ws`（只做长连接协议：endpoint 引导 / pbbp2 分帧 / ping / ACK / 分片重组 / 重连 / 关停）→ `robit-feishu` 平台 crate（`token` 缓存、`protocol` 卡片与限额、`dedup` 幂等、`platform` 适配器与出站预算）→ 既有 `robit-chatbot::ChatbotManager`（会话、命令、确认、优雅关停，全部复用不改）。唯一的基座改动是 `ChatbotFrontend` 增加回合级累积串。

**Tech Stack:** Rust（edition 2021）、tokio、reqwest 0.13（rustls）、tokio-tungstenite 0.30、prost 0.14（vendored 层）、serde/serde_json、thiserror、tracing、async-trait、wiremock（dev）、clap。

**Spec:** [docs/robit-rfc-feishu-bot-design.md](../robit-rfc-feishu-bot-design.md)（本计划所有取值/口径的出处；编号 G*、C*、§6.x 均指该文档）

## Global Constraints

- 设计文档 r3 已获批准；本计划不得改变其裁定（含 §6.6 基座改动、§6.3 只做卡片、§6.10 vendoring 纪律）。
- 全仓库统一版本，crate 用 `version.workspace = true`；**`robit-feishu` 不登记进 `[workspace.dependencies]` 内部 crate 三件套**（无 workspace 内依赖方，登记会触发 `unused_workspace_dependencies`）。
- 依赖一律走根 `[workspace.dependencies]`，成员里写 `x.workspace = true`；本次新增登记：**`prost = "0.14"`**、**`webpki-roots = "1"`**（**不加 `flate2`**）。
- 不引入 `protoc` 构建依赖（C15）。
- vendored 目录 = `crates/robit-feishu/src/feishu_ws/`，**只允许 VENDOR.md 列出的 delta**；`.rustfmt.toml` 必须 exclude 该目录。
- `robit-feishu` 的 `license = "Apache-2.0 AND (MIT OR Apache-2.0)"`（上游是 MIT **OR** Apache-2.0）。
- 出站内容必须过 `prepare_outbound`；`edit_message` 同样要过，且 **edit 失败不得回落成 send**（§2 反目标）。
- 长度闸门：`PlatformCaps::feishu().max_message_length = 7400`（字符），另有平台侧字节复核 `body.len() < 30000`。
- 事件幂等键：`payload.header.event_id` → 回落 `payload.header.uuid` → 都缺则不去重。
- 提交遵循仓库现有风格：`feat(feishu): …` / `fix(chatbot): …` / `docs: …` / `chore: …`，说明文字可用中文。
- 验证命令：`cargo check -p <crate>`、`cargo test -p <crate> --lib`、`cargo clippy -p <crate> --all-targets`；**不要**跑 `cargo fmt --all`（会重排 vendored 代码），要格式化只对自己的文件用 `cargo fmt -p robit-feishu -- --check` 前先确认 exclude 生效。

## Review Focus

规格里没有对应任务、但真会咬人的输入面，逐条已在下列任务里钉了测试（括号内是任务号）：

- **飞书"至少一次"重投与 >5 分钟长间隔重投**：同一 `event_id` 在 7 小时后仍可能被再推（15s/5min/1h/6h，最多 4 次），必须不产生第二个回合（Task 8）。
- **emoji / 4 字节标量 + 换行 + 引号混合文本的体积**：`chars().count()` 与"渲染后字节"永远不等，两层 JSON 转义会膨胀；投影后仍超 30KB 时必须按字节再切一次而不是把半个标量切出来（Task 6）。
- **并发出站撞 token 过期与并发编辑同一条消息**：两个工具结果几乎同时 flush 时，节拍器必须串行化到 250ms 且只有一个刷新者去打 endpoint（Task 4、Task 10）。
- **`230031`/`230072`/`230002`/`234004` 不是"等就行"**：它们与 429 的处置互斥，误判会让用户等一个永远不会恢复的机器人（Task 5、Task 10）。
- **入站事件缺字段**：`sender_id.user_id` 可为 null、`content` 可能是畸形 JSON、`post` 可能只有 `content` 没有 `content_v2`；单条脏事件不得打死事件泵或丢整个回合（Task 8）。
- **同一 app_id 多实例**：长连接是集群模式不广播，只有一台收到事件——`DirectoryLock` 挡不住跨目录并行部署（Task 9 的启动告警）。

---

### Task 1: workspace 成员与 crate 骨架

**Files:**
- Modify: `Cargo.toml:2-11`（members）、`Cargo.toml:20-58`（新增 prost / webpki-roots）
- Create: `crates/robit-feishu/Cargo.toml`
- Create: `crates/robit-feishu/src/lib.rs`
- Create: `crates/robit-feishu/src/main.rs`
- Modify: `.rustfmt.toml:2`（exclude 追加）

**Interfaces:**
- Consumes: 无
- Produces: crate `robit-feishu`（`[[bin]] name = "robit-feishu"`），`lib.rs` 后续导出 `FeishuConfig`、`FeishuPlatformAdapter`（Task 8/9 落地）；`src/feishu_ws` 模块占位（Task 2/3 填充）

- [ ] **Step 1: 建目录与 Cargo.toml**，照 `crates/robit-qq/Cargo.toml` 抄结构，差异项：`name = "robit-feishu"`、`description = "Feishu/Lark Bot platform frontend for the robit agent."`、`license = "Apache-2.0 AND (MIT OR Apache-2.0)"`（注释指向 `src/feishu_ws/VENDOR.md`）、`keywords = ["llm","agent","feishu","lark","bot"]`；依赖列 `robit-chatbot`/`robit-agent`/`robit-ai`/`tokio`(net,signal,rt-multi-thread,macros,sync,time,fs,io-util)/`tokio-util`/`reqwest`(workspace, features=["multipart"])/`async-trait`/`serde`/`serde_json`/`thiserror`/`tracing`/`tracing-subscriber`/`clap`(derive)/`prost`(workspace)/`webpki-roots`(workspace)/`base64`/`url`；dev-deps `toml`、`tokio`(test-util)、`wiremock`。
- [ ] **Step 2: 写 `src/lib.rs` 占位**：`pub mod protocol; pub mod token; pub mod dedup; pub mod platform;`（先各建空文件写 `//! 见 docs/robit-rfc-feishu-bot-design.md §6.x`）+ `pub(crate) mod feishu_ws;` 与 `mod fake_feishu;`（`#[cfg(test)]`）。
- [ ] **Step 3: 写 `src/main.rs` 占位**：只 `fn main() {}`（Task 9 补全）。
- [ ] **Step 4: 根 `Cargo.toml` 加 members 与两条 workspace 依赖**。
- [ ] **Step 5: `.rustfmt.toml` 的 `exclude` 追加 `"crates/robit-feishu/src/feishu_ws"`**（照现有 wechat 那行的写法）。
- [ ] **Step 6: 验证**：`cargo check -p robit-feishu --all-targets` 预期 **FAIL**（模块不存在）→ 建好空文件后预期 **PASS**；`cargo fmt -p robit-feishu` 后 `git status` 里**不得**出现 `src/feishu_ws/` 下任何改动。
- [ ] **Step 7: Commit**：`chore(workspace): 新增 robit-feishu crate 骨架与 prost/webpki-roots 依赖登记`

---

### Task 2: vendored `feishu_ws` 落地（edition delta + 自带测试跑通）

**Files:**
- Create: `crates/robit-feishu/src/feishu_ws/{mod.rs,client.rs,frame.rs,error.rs,tls.rs}`
- Create: `crates/robit-feishu/src/fake_feishu.rs`（上游 `tests/fake_feishu.rs` 迁入）
- Create: `crates/robit-feishu/src/feishu_ws/VENDOR.md`
- Create: `crates/robit-feishu/vendor-licenses/feishu-ws-LICENSE-{MIT,APACHE}`
- Modify: `crates/robit-feishu/src/lib.rs`（`#[cfg(test)] mod fake_feishu;`）
- Modify: `Cargo.toml`（`[workspace.dependencies]` 补 `rustls`；扩 `tokio-tungstenite` 的 feature）与 `crates/robit-feishu/Cargo.toml`

**Interfaces:**
- Consumes: Task 1 的 crate 骨架
- Produces（`crate::feishu_ws::*`，与上游同名同签名）：`Config::new(app_id, app_secret) -> Config`、`Config::domain(self, impl Into<String>) -> Config`、`Client::new(Config) -> Result<Client, Error>`、`Client::run<H: Handler>(&self, handler: &H, shutdown: impl Future<Output = ()>) -> Result<(), Error>`、`trait Handler { fn on_event(&self, event: Event); fn on_state(&self, state: State) {} }`、`struct Event { message_id: String, trace_id: String, payload: serde_json::Value }`、`Event::event_type(&self) -> Option<&str>`、`enum State { Connecting, Connected, Disconnected(String) }`、`FEISHU_DOMAIN`/`LARK_DOMAIN`

- [ ] **Step 1: 复制上游源码**（本机已有副本，无需联网）：源 `$env:TEMP\robit-feishu-spike-2026-12-08\vendor-src\feishu-ws-0.1.0\src\{client.rs,frame.rs,error.rs,tls.rs}` 与 `tests\fake_feishu.rs`、`LICENSE-MIT`、`LICENSE-APACHE`，按 Files 落位；两份 LICENSE 放 `vendor-licenses/`。
- [ ] **Step 1.5（r4 补，Task 1 子代理发现的缺口）: 补齐 vendored 层的依赖登记**。上游 `Cargo.toml.orig` 的依赖是 `prost 0.14`、`reqwest 0.13 (default-features=false, ["rustls-no-provider","json"])`、**`rustls 0.23 (default-features=false, ["std","tls12","logging"])`**、`serde`、`serde_json`、`thiserror 2`、`tokio 1 (["macros","net","sync","time"])`、**`tokio-tungstenite 0.30 (default-features=false, ["connect","rustls-tls-webpki-roots"])`**、`futures-util 0.3 (default-features=false, ["sink","std"])`、`tracing`、`url`、`webpki-roots 1`。要做：
  1. 根 `Cargo.toml` 新增 `rustls = { version = "0.23", default-features = false, features = ["std", "tls12", "logging"] }`；
  2. 根 `Cargo.toml` 既有的 `tokio-tungstenite` 条目 feature 扩成 `["rustls-tls-native-roots", "connect", "rustls-tls-webpki-roots"]`（**不要**加 `default-features = false`：cargo 的特性合并让全图共用同一份 `tokio-tungstenite`，robit-qq 用 `native-roots`、vendored 层用 `webpki-roots`，两者共存即可，见 `tls.rs` 与上游 `client.rs:269-277` 的 `Connector::Rustls`）；
  3. `crates/robit-feishu/Cargo.toml` 加 `rustls.workspace = true`，并把 `tokio-tungstenite.workspace = true` 用上；`futures-util`/`url`/`tokio` 已在 workspace，按需引用（`tokio` 需 `net` feature，Task 1 已带）。
  4. `reqwest` **不改**：workspace 的 `["json","multipart","rustls"]` 已覆盖上游要的 `json` + rustls 传输；差异只是 provider 选择（robit 侧带默认 provider），属 §8-5 待实测项，本步只记录不决策。
  5. 上游的 `aws-lc-rs` / `ring` 两个 feature **不镜像**：vendored 层靠进程默认 provider 工作，`tls.rs` 若拿不到 provider 会报错——把这一点写进 VENDOR.md（Step 5 的信任库说明旁）。
- [ ] **Step 2: 生成 `mod.rs`**（**r5：必须携带 wechat 那份完整 allow 头**，照 `crates/robit-wechat/src/weixin_agent/mod.rs:1-9` / `tools/revendor.ps1:51-61` 逐条包含 `#![allow(dead_code, unused_imports)]` 与 `#![allow(clippy::all, clippy::pedantic, clippy::missing_errors_doc)]`）：照 `tools/revendor.ps1:51-62` 的 header 范式（把 weixin 的措辞换成 feishu-ws、URL、并写明 **MIT OR Apache-2.0**），body = 上游 `src/lib.rs` 第 33 行起（`mod client;` 往下，含 `pub use` 两行）。
- [ ] **Step 3: 机械重写**：全部 `.rs` 里 `\bcrate::` → `crate::feishu_ws::`；`fake_feishu.rs` 里 `feishu_ws::` → `crate::feishu_ws::`。
- [ ] **Step 4: 记录两处非语义改动到 VENDOR.md**：① `mod.rs` 文档示例的 `//! ```no_run` 改为 `//! ```ignore`（doctest 在无 `feishu_ws` crate 名的上下文里无法解析）；② `client.rs` 的 let-chain（`if let Some(payload) = frame.payload.as_deref().filter(..) && ...`，上游 :421-422）展开成嵌套 `if let`。**除此之外不得有任何改动**——写完跑 `cargo test -p robit-feishu --lib`，预期 **8 passed**（vendored 层自己的 6 单测 + 2 端到端；r10 注：delta 5 之后该 2 条已确定性化，判据回到 8/8 必过，全 crate 数量另计）。
- [ ] **Step 4.5（r6 补，Task 2 评审 I-1）：记录共享 feature 的副作用**。workspace 的 `tokio-tungstenite` 被加 `rustls-tls-webpki-roots` 后，robit-qq 经 `.workspace = true` 一并继承，而它调的是**无显式 Connector** 的 `connect_async`（`crates/robit-qq/src/platform.rs:205`）→ 走 tungstenite 0.30 的自动装配路径，信任库变成 **native roots ∪ webpki roots**，且"OS 信任库为空即硬错"的保护（`tokio-tungstenite` 内部 `tls.rs` 的 `#[cfg(not(feature = "rustls-tls-webpki-roots"))]` 分支）被编译掉。本任务只补文档不做代码改动：在根 `Cargo.toml` 那段注释里写明"此副作用落在 robit-qq"，在 `VENDOR.md` 信任库一节同样写明；并在计划 Task 12 的 `docs/roadmap.md` 改动里加一条待办："给 robit-qq 显式 `Connector::Rustls(Arc<ClientConfig>)`（native roots），使 workspace feature 列表对它不再有影响"。
- [ ] **Step 5: 写 `VENDOR.md`**，结构照 `crates/robit-wechat/src/weixin_agent/VENDOR.md`：上游仓库 `https://github.com/sycamore792/feishu-ws`、baseline `v0.1.0`（commit/日期）、license（MIT OR Apache-2.0，包内两份）、delta 清单（上面 2 条 + 路径重写 + mod.rs 生成——**r6：这两条按 Task 2 实测的当前状态写：路径重写由脚本完成、`mod.rs` 生成目前是手工步骤**，见 VENDOR.md delta 4）、信任库说明（用 `webpki-roots`，与 robit-qq 的 `rustls-tls-native-roots` 故意不一致，vendored 层自包含）、revendor runbook（指向 `tools/revendor.ps1 -Package feishu-ws`）。
- [ ] **Step 6: 验证**：`cargo test -p robit-feishu --lib` → 8 passed；`cargo clippy -p robit-feishu --all-targets` 无新警告（vendored 层靠 mod.rs 顶部的 allow 兜住）；`git diff --stat` 只在 `feishu_ws/`、`fake_feishu.rs`、`VENDOR.md`、`vendor-licenses/`。
  `shortcut:` `fake_feishu.rs` 要 bind 本地 TCP 端口；本仓库已知沙箱禁 bind，若失败按 robit-wechat 的同类处理（记录为本地门禁，不阻塞 CI——仓库目前也只有 release workflow）。
- [ ] **Step 7: Commit**：`feat(feishu): vendored feishu-ws 0.1.0 长连接层（含上游测试）`

---

### Task 3: `revendor.ps1` 多包化

**Files:**
- Modify: `tools/revendor.ps1`（全文 89 行）

**Interfaces:**
- Consumes: Task 2 已落地的 vendored 目录
- Produces: `tools/revendor.ps1 -Package <wechat-agent|feishu-ws> [-Repo <path>] [-UpstreamRef <ref>]`；`-Package` 默认 `wechat-agent`（**现有调用零改动**）

- [ ] **Step 1: 写失败断言**（脚本级，不引 Pester）：新建 `tools/tests/revendor-package-table.ps1`，内容 = `& "$PSScriptRoot\..\revendor.ps1" -Package bogus -DryRun` 预期非零退出并打印可选包名列表。
- [ ] **Step 2: 跑它确认失败**：`pwsh -File tools/tests/revendor-package-table.ps1` → 预期 FAIL（当前无 `-Package`/`-DryRun` 参数）。
- [ ] **Step 3: 改脚本**：加 `[Package]`、`[Switch]$DryRun`；建 `$PACKAGES` 哈希表，每项五元组 `src`(上游 src 目录) / `dst` / `lic`(license 目录) / `crateName`(路径重写目标) / `header`(mod.rs 顶部说明)；`feishu-ws` 项：`dst = crates\robit-feishu\src\feishu_ws`、`crateName = feishu_ws`、license 取上游 `LICENSE-MIT`+`LICENSE-APACHE` 两份。
- [ ] **Step 4: 加 `-SourceKind dir` 支持**：`feishu-ws` 上游仓库**无 tag、只有一个 commit**，且我们的基线来自 crates.io 包，所以 `feishu-ws` 走"本地目录导入"而非 `git checkout`；参数 `-Repo` 允许指向已解包的目录，脚本按 `Test-Path (Join-Path $Repo '.git')` 分派。
- [ ] **Step 5: 加两条新重写规则**：`use feishu_ws::` → `use crate::feishu_ws::`、`feishu_ws::` → `crate::feishu_ws::`（**只对 feishu-ws 包启用**，wechat 包保持原规则，否则会误伤）；并把 `no_run`→`ignore` 变成脚本步骤（可重放，不算人工 delta）。
- [ ] **Step 6: 改末尾 checklist 输出**为按包插 `cargo test -p robit-feishu --lib` / `cargo test -p robit-wechat --lib`，并打印"git diff 必须只含 VENDOR.md 所列 delta"。
- [ ] **Step 6.5（r6 补，Task 2 实测结论落进脚本）**：把 `mod.rs` 生成规则改成与 Task 2 的手工产物一致——上游 `lib.rs` 的**模块文档块必须保留**（现规则从第一条 `^(pub )?mod ` 行起截，会丢 `feishu-ws/src/lib.rs:1-32` 那段 `//!` 文档，而 vendored 层的 delta 1 活在那段里）；header 模板里 "Lints are relaxed crate-wide" 改成 `module-wide`。同步在 wechat 包路径上跑一次 `-DryRun` 确认不会把既有 `weixin_agent/mod.rs` 改坏（它的上游 `lib.rs` 若无模块文档块，新规则须退化成与原行为一致）。
  **r11 订正（实现者取证，纠正控制器的派发前提）**：为手工 delta 取"行区间"时，**基线不是任何 git commit**，而是门禁沙箱内的**重放产物**（`undo(脚本输出)` 对齐上游）。原因：`f33fe3a` 是这两个文件唯一的提交，且落地时已含 delta 2/3，`git diff f33fe3a..HEAD` 为空 —— 拿它当"纯重写基线"会取到零区间。正确取法：`git diff --no-index -U0 <replay 产物> <hand 文件>`。另注意 `regions` 的坐标可能是**剥离后 kept 序列**的行号，外部引用前先 `Select-String` 核对实际行。
- [ ] **Step 6.8（r6 补，顺路修既有缺口）**：给 `crates/robit-wechat/src/lib.rs` 的 `pub(crate) mod weixin_agent;` 加 `#[rustfmt::skip]`（Task 1 已证实 stable 下 `exclude` 无效、skip 递归生效），并在 `crates/robit-wechat/src/weixin_agent/VENDOR.md` 补一行同样的 fmt 硬纪律。**只加守卫，不重排、不改任何 vendored 源文件**——该树历史上是否已被 fmt 漂移过，用 `cargo fmt -p robit-wechat -- --check` 的输出去数并写进报告，不要在本任务顺手"修干净"。
- [ ] **Step 7: 验证**：`pwsh -File tools/tests/revendor-package-table.ps1` → PASS；`pwsh -File tools/revendor.ps1 -Package feishu-ws -Repo "$env:TEMP\robit-feishu-spike-2026-12-08\vendor-src\feishu-ws-0.1.0" -DryRun` 打印将执行的 5 步且**不写文件**（`git status` 干净）；不带 `-Package` 跑一次 wechat 路径的 `-DryRun`，确认与原脚本行为一致。
- [ ] **Step 8: 验证 vendoring 可重放**：把 `crates/robit-feishu/src/feishu_ws/` 拷到 `$env:TEMP\feishu-vendor-check`，跑改造后的 `-Package feishu-ws -Repo "$env:TEMP\robit-feishu-spike-2026-12-08\vendor-src\feishu-ws-0.1.0"`，与真实目录做 `git diff --no-index` → 差异**只能**是 VENDOR.md 所列 delta（否则脚本重写规则不全）。
- [ ] **Step 9: Commit**：`chore(tools): revendor.ps1 支持多 vendored 包（新增 feishu-ws）`

---

### Task 4: `token.rs` — tenant_access_token 缓存

**Files:**
- Create: `crates/robit-feishu/src/token.rs`
- Modify: `crates/robit-feishu/src/lib.rs`

**Interfaces:**
- Consumes: `reqwest::Client`（注入，便于 wiremock）
- Produces: `pub(crate) struct TokenCache`、`TokenCache::new(http: reqwest::Client, domain: String, app_id: String, app_secret: String) -> Self`、`pub(crate) async fn bearer(&self) -> Result<String, AgentError>`、`pub(crate) fn invalidate(&self)`、测试用 `TokenCache::with_now(...)` **不要做**——用 `expire` 极小值触发刷新路径

- [ ] **Step 1: 写失败测试**（`#[cfg(test)] mod tests` 内，wiremock）：
  - `bearer_fetches_once_and_caches`：同一进程两次 `bearer()` 只打一次 `/open-apis/auth/v3/tenant_access_token/internal`（断言 `request_log().len() == 1`）。
  - `bearer_refreshes_before_expiry`：响应 `{"code":0,"msg":"ok","tenant_access_token":"t-1","expire":1}` → sleep 1.2s（`tokio::time::pause()` + `advance` 替代真实 sleep）→ 第二次请求换新 token。
  - `invalidate_forces_refetch`：`invalidate()` 后下一次 `bearer()` 再打 endpoint。
  - `concurrent_bearers_single_flight`：`tokio::join!` 10 个 `bearer()` → `request_log().len() == 1`。
  - `response_is_flat_not_data_wrapped`：断言解析器读的是**顶层** `tenant_access_token`/`expire`，喂 `{"data":{...}}` 形状必须报错而不是静默拿到空 token。
  - `missing_credentials_errors_at_call_not_hang`：`code != 0` 时返回 `AgentError::InternalError` 且消息里含飞书返回的 `msg`。
- [ ] **Step 2: 跑测试确认失败**：`cargo test -p robit-feishu --lib token` → 编译失败（`TokenCache` 未定义）。
- [ ] **Step 3: 实现**：`struct Inner { token: String, expires_at: Instant }` 存 `tokio::sync::Mutex`；刷新提前量 **300s**（`expire <= 600` 时取 `expire/3`，避免"提前量比有效期长"导致每次都刷）；请求体 `{app_id, app_secret}`、`Content-Type: application/json`；URL = `{domain}/open-apis/auth/v3/tenant_access_token/internal`。**注意 `reqwest` 的 feature：`rustls` 已在 workspace 里，multipart 不需要**；本文件不用 multipart。
- [ ] **Step 4: 跑测试确认通过**：`cargo test -p robit-feishu --lib token` → 6 passed。
- [ ] **Step 5: 加接口注释**（文件头 `//!`）：写明旧接口已被官方标"历史版本"，新版是 `https://accounts.feishu.cn/oauth/v3/token`（字段 `access_token`/`expires_in`，JWT 需预留 ≥4KB），迁移点见设计文档 §6.4。
- [ ] **Step 6: 验证 + Commit**：`cargo clippy -p robit-feishu --all-targets` 干净 → `feat(feishu): tenant_access_token 缓存与单飞刷新`

---

### Task 5: `protocol.rs` — 端点、消息体与错误分族

**Files:**
- Create: `crates/robit-feishu/src/protocol.rs`
- Modify: `crates/robit-feishu/src/lib.rs`

**Interfaces:**
- Consumes: 无（纯函数 + serde 结构）
- Produces:
  - `pub(crate) fn messages_url(domain: &str) -> String`
  - `pub(crate) fn message_url(domain: &str, message_id: &str) -> String`
  - `pub(crate) fn images_url(domain: &str) -> String`
  - `pub(crate) fn files_url(domain: &str) -> String`
  - `pub(crate) fn message_resource_url(domain: &str, message_id: &str, file_key: &str, kind: &str) -> String`
  - `pub(crate) fn receive_id_type_for(chat_id: &str) -> Result<&'static str, AgentError>`（r9 订正：plan 原写 `&'static str` 与同句"其他 → Err"自相矛盾；`user:`→`open_id`、`chat:`→`chat_id`、其他→`AgentError::InternalError`，Task 8/10 用 `?`）
  - `pub(crate) fn build_text_content(text: &str) -> String`、`pub(crate) fn build_card_content(text: &str) -> String`、`pub(crate) fn build_image_content(image_key: &str) -> String`、`pub(crate) fn build_file_content(file_key: &str) -> String`
  - `pub(crate) const CARD_BODY_BYTE_LIMIT: usize = 30_000;`
  - `pub(crate) fn fits_card_budget(content_json: &str) -> bool`（**r9**：doc 必须写死"量的是 L1（卡片 JSON 字符串）"；请求体口径见 Task 6 的 `body_over_limit`，不得让两个函数看起来在同一层）
  - `pub(crate) fn classify_reject(code: i64, http: u16, reset_hdr: Option<u64>) -> Reject`，`enum Reject { RateLimited { retry_after: Option<Duration> }, TokenInvalid, NotWritable(&'static str), Permanent(&'static str), Unknown }`
  - `pub(crate) fn send_uuid(turn_tag: &str, seq: u32) -> String`（≤50 字符）

- [ ] **Step 0（r8 补，Task 4 确立的秘密卫生纪律，Task 8/10 全程适用）**：任何把**飞书响应体 / `msg` / 远端可控字符串**拼进 `AgentError`、日志或出站消息的地方，一律走 `token::body_preview` 式的"截断 + 掩蔽（键名小写后含 `token`/`secret`/`ticket` 的值 → `***`）"，禁止裸 `{body}` / 裸 `msg={}`；并给每条这样的路径配一条"错误串不含该值"的反向断言。同时：`response.text()` 之前应有尺寸上限（Task 4 留的口子：160B 的 cap 只保护错误串、不保护内存）。
- [ ] **Step 1: 写失败测试**（同文件 `mod tests`，全部纯函数、无 HTTP）：
  - `build_card_content_is_json2_with_shared_update_flag`：解析回 `serde_json::Value`，断言 `schema=="2.0"`、`config.update_multi==true`、`body.elements[0].tag=="markdown"`、`content` 与输入逐字相等。
  - `card_envelope_overhead_is_under_120_bytes`：`build_card_content("").len() < 120`（钉住 §6.3 的算术前提）。
  - `receive_id_type_maps_prefixes`：`user:ou_x`→`open_id`、`chat:oc_x`→`chat_id`、`bogus`→错误。
  - `reject_splits_rate_limit_from_not_writable`：`99991400`/`11232`/`230020`（HTTP 429 或 400）→ `RateLimited`；`230031`/`230002`/`234004`/`230017`/`230072` → `NotWritable(_)`；`99991663`/`99991665` → `TokenInvalid`；`99991661` → `Permanent(_)` 且断言 **不是** `RateLimited`。
  - `reset_header_becomes_retry_after`：`classify_reject(99991400, 429, Some(3))` → `retry_after == 3s`。
  - `unclassified_code_is_unknown`：`classify_reject(77777, 400, None) == Reject::Unknown`。
  - `send_uuid_within_50_chars_and_stable`：同一 `(turn_tag, seq)` 两次结果相等、长度 ≤50。
- [ ] **Step 2: 跑测试确认失败**：`cargo test -p robit-feishu --lib protocol` → 编译失败。
- [ ] **Step 3: 实现**：`build_card_content` 用 `serde_json::json!` 构造后 `to_string`，**content 必须整体作为字符串**塞进外层 `{"content": "..."}` 由调用方（Task 6）拼请求体——即本函数返回的是**卡片 JSON 字符串**（对应飞书 `content` 字段），不是整个请求体。分族表的每个码旁注明来源 URL（设计文档 §3 的 C7/C8 链接）。
- [ ] **Step 4: 跑测试确认通过**：全部 PASS。
- [ ] **Step 5: Commit**：`feat(feishu): im/v1 端点、卡片 JSON 2.0 组装与出站拒绝分族`

---

### Task 6: 长度双闸门（字符闸门 + 字节复核）

**Files:**
- Create: `crates/robit-feishu/src/outbound_budget.rs`
- Modify: `crates/robit-feishu/src/lib.rs`

**Interfaces:**
- Consumes: `robit_chatbot::outbound::prepare_outbound`、Task 5 的 `build_card_content` / `CARD_BODY_BYTE_LIMIT`
- Produces: `pub(crate) fn shrink_to_card_budget(text: &str, caps: &PlatformCaps) -> String`（保证 `build_card_content(&out)` 的 **L1 字节** + `ENVELOPE_EXTRA < CARD_BODY_BYTE_LIMIT`，截断点**必须落在 char 边界**）；**r9 新增** `pub(crate) fn body_over_limit(request_body_json: &str) -> bool` —— 控制器裁定：字节复核的**权威分母是整个序列化后的请求体（L2）**，因为飞书原文是"卡片**请求体** ≤30KB"且"含样式标签时实际消息体长度会大于输入的请求体长度"，L1 ≤ 30000 **不蕴含** 线上 ≤ 30000（内层每个 `"`/`\` 在外层再翻一倍，最坏 2×）。`shrink_to_card_budget` 仍是第一道（按 L1 收敛候选），`body_over_limit` 是发前的最终闸门；`fits_card_budget` 的 doc 必须写清它量的是 L1 还是 L2，`<=` 与 `<` 的严格性与设计 §6.3（"> 30000 才回退"）统一为 **`<=` 通过**。

- [ ] **Step 1: 写失败测试**：
  - `pure_cjk_7400_chars_fits_budget`：`prepare_outbound` 后 `shrink_to_card_budget` 不改内容。
  - `emoji_heavy_text_is_shrunk_by_bytes_not_chars`：输入 7000 个 `🚀`（每字符 4B UTF-8）→ 输出满足字节断言，且 `out.chars().count() < 7000`。
  - `never_splits_a_scalar`：对 1..7400 全长度做一轮，断言 `out.is_char_boundary(out.len())` 且 `!out.is_empty()`。
  - `idempotent`：`shrink(shrink(x)) == shrink(x)`（与 `prepare_outbound` 的幂等前提对齐）。
  - `quotes_and_newlines_count_double`：输入含 `"`、`\`、`\n` 各 5000 个 → 断言结果字节数 < 30000。
- [ ] **Step 2: 跑测试确认失败**。
- [ ] **Step 3: 实现**：二分或线性回退——先按 `caps.max_message_length` 投影，再序列化测 `build_card_content(&candidate).len()`，超限则按 char 回退（一次砍掉 `overflow/4` 个字符的启发，避免逐字符循环）。省略号用 `robit_chatbot` 里既有的截断标记常量（grep `TRUNCATION_MARKER`），别自己造一套。
- [ ] **Step 4: 跑测试确认通过**。
- [ ] **Step 5: 注释 `shortcut:`** 写明"第二道闸门是平台侧例外，口径根治需 `prepare_outbound` 字节化（设计文档 §6.3 / roadmap）"。
- [ ] **Step 6: Commit**：`feat(feishu): 卡片字节预算复核（两层 JSON 转义口径）`

---

### Task 7: `FeishuConfig` + `[channels.feishu_bot]` 配置

**Files:**
- Modify: `crates/robit-ai/src/config.rs:337-341`（`ChannelsConfig` 加字段）、`:396-416` 附近（新增 `FeishuBotConfig`）
- Create: `crates/robit-feishu/src/config.rs`
- Modify: `crates/robit-feishu/src/lib.rs`

**Interfaces:**
- Consumes: `RobitConfig.channels`、既有 `${ENV_VAR}` 解析（`config.rs:542-548` 路径）
- Produces:
  - `robit_ai::config::FeishuBotConfig { app_id: String, app_secret: String, domain: Option<String>, rate_limit: RateLimitSection, edit_min_interval_ms: Option<u64> }`（全部 `#[serde(default)]` 可选字段除 app_id/app_secret）
  - `robit_ai::config::ChannelsConfig { qq_bot, wechat_bot, feishu_bot: Option<FeishuBotConfig> }`
  - `pub struct FeishuConfig { pub app_id: String, pub app_secret: String, pub domain: String, pub throttle: ThrottleConfig, pub edit_min_interval: Duration }`
  - `FeishuConfig::from_config(config: &RobitConfig) -> std::result::Result<Self, String>`

- [ ] **Step 1: 写失败测试**（`robit-feishu/src/config.rs` 的 `mod tests`，用 `toml` dev-dep 解析字符串，照 `crates/robit-qq/src/platform.rs` 的 `from_config_extracts_qq_section` 写法）：
  - `from_config_requires_section`：缺 `[channels.feishu_bot]` → `Err` 且文案含 `channels.feishu_bot`。
  - `from_config_applies_defaults`：只给 app_id/app_secret → `domain == FEISHU_DOMAIN 常量值`、`throttle == ThrottleConfig::from_section(&默认段)`、`edit_min_interval == 250ms`。
  - `from_config_honours_lark_domain_and_rate_limit`：给 `domain = "https://open.larksuite.com"` 与 rate_limit 子段 → 逐项生效。
  - `env_var_substitution_works_for_app_secret`：`app_secret = "${FEISHU_APP_SECRET}"` + `std::env::set_var`（测试里用 unique 变量名）→ 解析出真实值。
  - **关键断言**：`defaults_do_not_inherit_wechat_window`：默认解析出的 `throttle.min_interval` **不等于** `throttle::DEFAULT_MIN_INTERVAL`（2000ms），且 `throttle.window_sends` 是飞书自己取的值——防止误用 `ThrottleConfig::default()`（§6.3 的坑）。
- [ ] **Step 2: 跑测试确认失败**（`FeishuBotConfig` 未定义）。
- [ ] **Step 3: 在 `robit-ai/src/config.rs` 加 `FeishuBotConfig` 与 `ChannelsConfig.feishu_bot`**，doc comment 照 `WechatBotConfig` 风格写清每个字段默认值。
- [ ] **Step 4: 写 `robit-feishu/src/config.rs`**：飞书自己的默认常量集中在此——`FEISHU_SEND_MIN_INTERVAL = 250ms`、`FEISHU_SEND_WINDOW_SENDS = 20`、`FEISHU_SEND_WINDOW = 30s`、`FEISHU_COOLDOWN = 15s`、`FEISHU_MAX_WAIT = 5s`、`FEISHU_EDIT_MIN_INTERVAL = 250ms`；用 `ThrottleConfig::from_section` 但**先把这些默认填进一个 `RateLimitSection`**（即"缺省值来自 feishu，而不是来自 throttle 的微信口径默认"）。
- [ ] **Step 5: 跑测试确认通过** → `cargo test -p robit-ai --lib config` 也跑一遍（新增 serde 字段不得破坏既有解析）。
- [ ] **Step 6: Commit**：`feat(feishu): [channels.feishu_bot] 配置与飞书自己的出站预算默认值`

---

### Task 8: `dedup` + `platform.rs` 入站事件映射

**Files:**
- Create: `crates/robit-feishu/src/dedup.rs`
- Create: `crates/robit-feishu/src/platform.rs`（本任务只做入站侧）
- Modify: `crates/robit-feishu/src/lib.rs`

**Interfaces:**
- Consumes: Task 2 的 `crate::feishu_ws::{Event, Handler, State, Client, Config}`
- Produces:
  - `pub(crate) struct SeenEvents`、`SeenEvents::new(window: Duration, cap: usize) -> Self`、`SeenEvents::seen(&mut self, key: &str, now_ms: u64) -> bool`
  - `pub(crate) fn event_key(payload: &Value) -> Option<String>`（`/header/event_id` → `/header/uuid`）
  - `pub(crate) fn build_chat_message(event: &Value) -> Option<ChatMessage>`
  - `pub(crate) fn chat_id_of(event: &Value) -> Option<String>`
  - `pub(crate) fn map_content(msg_type: &str, content: &Value, post_v2: Option<&Value>) -> (String, Vec<MediaAttachment>)`
  - `pub(crate) enum OutboundKind { Card, Text }`（Task 10 的 edit 分派依据）
  - `pub(crate) struct InboundBridge { tx: mpsc::UnboundedSender<PlatformEvent>, seen: Arc<std::sync::Mutex<SeenEvents>>, state_tx: mpsc::UnboundedSender<State> }` + `impl feishu_ws::Handler for InboundBridge`（**用 `std::sync::Mutex` 而非 `tokio::sync::Mutex`**：`on_event` 是同步 fn，仓库里同类同步临界区已有先例，见 `crates/robit-chatbot/src/confirmer.rs:250`、`crates/robit-wechat/src/typing.rs:177`）
  - `FeishuPlatformAdapter::rx: Mutex<mpsc::UnboundedReceiver<PlatformEvent>>`、`recv_event()` 实现

- [ ] **Step 1: 写 dedup 的失败测试**：
  - `same_event_id_within_window_is_seen_once`；
  - `redelivery_after_6h_is_still_covered`（`now_ms` 推进 6h+1min 仍判 seen，钉住 C2 的 4 档重投）；
  - `keys_older_than_window_are_evicted`；
  - `cap_evicts_oldest_not_newest`（灌 4097 个 key，最后一个仍在）。
  - `event_key_prefers_event_id_then_uuid_then_none`。
- [ ] **Step 2: 写映射的失败测试**（喂真实形状的飞书 v2 事件 JSON 片段，从上游 `fake_feishu.rs` 或设计文档 §6.2 表取）：
  - `p2p_text_maps_to_user_open_id_chat_id`、`group_text_maps_to_chat_chat_id`；
  - `group_text_strips_at_placeholder_and_mentions`：`text = "@_user_1 帮我改 main.rs"` + `mentions:[{key:"@_user_1",…}]` → 结果不含 `@_user_1`、保留正文；
  - `post_prefers_content_v2_md`：有 `content_v2` 时用其中 `md` 原文（表格竖线不被破坏）；无 `content_v2` 时递归拼接；
  - `image_event_carries_image_key_attachment`（`url` 填 `image_key`、`content_type` 未知时留 `image/*` 由下载响应头纠正、`local_path: None`）；
  - `file_event_carries_filename`；
  - `malformed_content_does_not_panic`：`content` 不是合法 JSON 字符串 → 退化为原样文本 + 无附件，函数**不返回 None 也不 panic**；
  - `sender_id_user_id_null_is_tolerated`（缺字段时 `chat_id` 用 `chat_id` 兜底或返回 None，二选一并写进注释）；
  - `non_message_event_type_returns_none`（如 `im.chat.member.bot.added_v1`）。
- [ ] **Step 3: 跑测试确认失败**。
- [ ] **Step 4: 实现 `dedup.rs`**：`HashMap<String, u64>` + `seen(&mut self)` 内联清过期；`const DEDUP_WINDOW = 7h`、`const DEDUP_CAP = 4096`，旁注 `shortcut:`（§8-4 调参点）。
- [ ] **Step 5: 实现 `platform.rs` 入站侧**：
  - `pub struct FeishuPlatformAdapter` 字段先建：`config: FeishuConfig`、`http: reqwest::Client`、`tokens: Arc<TokenCache>`、`tx: mpsc::UnboundedSender<PlatformEvent>`、`rx: Mutex<mpsc::UnboundedReceiver<PlatformEvent>>`、`seen: Arc<Mutex<SeenEvents>>`、`last_inbound_msg: Mutex<HashMap<String,String>>`（chat_id → 触发消息 message_id，供媒体下载与 reply）、`edit_beat: Mutex<HashMap<String,u64>>`、`send_limiters: Mutex<HashMap<String, Arc<SendLimiter>>>`、`msg_kind: Mutex<HashMap<String, OutboundKind>>`、`shutdown: CancellationToken`。
  - **`Handler` 只实现在 `InboundBridge` 上，不实现成 `impl Handler for FeishuPlatformAdapter`**：`Client::run(&self, handler: &H, ..)` 把 `&H` 借给整个会话循环，若挂在适配器上会与适配器自身的 `Mutex` 可变方法形成借用冲突。
  - `on_event`（同步、不可 await，C2 的 3s 窗口）内部顺序：`event_key(&event.payload)` → `seen.lock()` 判重（**`try_lock()` 失败按"未见过"放行，宁重不丢**）→ `build_chat_message` → `tx.send(..)`；`build_chat_message` 返回 `None` 时只 `debug!`；投递失败（发送端已 drop）只 `warn!`。
  - `on_state` 把 `State` 投进 `state_tx`，供 Task 9 的 supervisor 观察与 `PlatformEvent::Disconnected` 生成。
  - `recv_event()` 照 robit-qq：`self.rx.lock().await.recv().await.ok_or_else(...)`。
  - `capabilities()` / `platform_name()` 先返回 `PlatformCaps::feishu()` / `"feishu"`（Task 11 调 caps 取值）。
- [ ] **Step 6: 跑测试确认通过** → `cargo test -p robit-feishu --lib` 全绿。
- [ ] **Step 7: Commit**：`feat(feishu): 长连接入站——事件幂等与消息/媒体映射`

---

### Task 9: `connect()`、main 接线与单实例告警

**Files:**
- Modify: `crates/robit-feishu/src/platform.rs`
- Modify: `crates/robit-feishu/src/main.rs`

**Interfaces:**
- Consumes: Task 2 `feishu_ws::Client`、Task 7 `FeishuConfig`、Task 8 `FeishuPlatformAdapter`
- Produces: `FeishuPlatformAdapter::connect(config: FeishuConfig, working_dir: PathBuf, max_media_bytes: u64, shutdown: CancellationToken) -> Result<Arc<Self>>`（**r13 订正**：Task 8 实测 `FeishuConfig` 不带 `working_dir`，而媒体必须落 `working_dir/media` 否则 `[app.bot.media]` 保留策略扫不到；`max_media_bytes` 真值在 `[app.context]`，与 `ChatbotManager` 同源）

- [ ] **Step 1: 写失败测试**：
  - `reconnect_backoff_grows_then_caps`（照 robit-qq 的同名测试，feishu 侧用于 **`Client::run` 返回非永久错误后的重启**：`Duration` 序列 2s→4s→8s→上限 60s）。
  - `run_loop_returns_on_shutdown`：`CancellationToken::cancel()` 后重启 loop 有限时间内退出（用 `tokio::time::timeout`）。
  - `permanent_refusal_stops_retrying`：`Client::run` 返回 `Error::Rejected{..}` 时不再重连，`recv_event()` 返回 `PlatformEvent::Disconnected`（C1/C3 的凭据错场景）。
- [ ] **Step 2: 跑测试确认失败**。
- [ ] **Step 3: 实现 `connect()`**：适配器持有一个 `Arc<InboundBridge>`（Task 8），`Client::run(bridge.as_ref(), async move { cancel.cancelled().await })`；spawn 重启 loop（`while !cancelled { match client.run(&bridge, cancel.clone()).await { Ok(_) => break, Err(e) if e.is_permanent() => {error + 发 Disconnected + break}, Err(_) => sleep(backoff) } }`）→ 启动时 `warn!` 一次"同一 app_id 的多实例只有其一收到事件（长连接为集群模式，C1）"。**两条通道都必须被取走并持续消费**（r13）：`take_pump_receiver()` + `spawn(run_inbound_pump)` —— 忘接泵不会报错，事件会在无界通道里堆到天荒地老、`recv_event()` 永久挂起；`take_state_receiver()` 同理（`on_state` 用 `let _ = send(state)` 且忽略失败，没人取就是第二条无界增长通道），Task 8 的 `take_pump_receiver` 现在带 `#[allow(dead_code)]`，本任务要改成 `.expect("泵通道必须被取走一次")` 并把 `on_event→recv_event` 全链路冒烟搬进 `connect()` 的用例。
- [ ] **Step 4: 写 `main.rs`**，逐条照 §6.1 的链条（含 `load_all_skills` → `filter_skills_by_config` → `SkillRegistry::new(.., &["read","bash","write","edit"])` → `log_skill_errors` → `SendFileTool` 注册 → `DirectoryLock::acquire(&working_dir, "robit-feishu")` → `init_logging(config.app.as_ref(), "robit_feishu", &working_dir, &[])` → `spawn_shutdown_watch` → `manager.run` → `shutdown_watch.abort()` → `sleep(200ms)`）。文件头注释照 robit-qq 的说明抄一段并改成 feishu 事实。
- [ ] **Step 5: 验证**：`cargo test -p robit-feishu --lib` 全绿；`cargo run -p robit-feishu -- --help` 打印 `--workdir`/`--global-storage`；无配置时启动报"飞书 Bot 配置未找到"类错误而不是 panic 在连接阶段（`expect` 消息文案明确）。
- [ ] **Step 6: Commit**：`feat(feishu): 长连接 supervisor、main 接线与单实例告警`

---

### Task 10: 出站 send / edit / 媒体与两个节流面

**Files:**
- Modify: `crates/robit-feishu/src/platform.rs`

**Interfaces:**
- Consumes: Task 5 protocol、Task 6 budget、Task 4 token、`robit_chatbot::throttle::SendLimiter`、`robit_chatbot::outbound::prepare_outbound`、Task 8 的 `OutboundKind`
- Produces: `PlatformAdapter` 的 `send_message` / `send_message_best_effort` / `edit_message` / `upload_file` / `send_media_message` 实现；`pub struct OutboundState { pub cooling_down: bool, pub cooldown_remaining_ms: u64, pub window_used: usize, pub window_capacity: u32, pub window_len_ms: u64 }`（宿主可读的出站预算快照；**形状与语义对齐 `robit-wechat` 的 `outbound_state()`，但字段自持一份，不跨 crate 引类型**）

- [ ] **Step 0（r13 补，Task 8 评审员的三条强制前置，必须在本任务第一个 commit 里做完）**：
  1. **`platform.rs` 四分拆（纯搬移、0 行为变更）**：`inbound_map.rs`（现 `platform.rs:89-499` 纯函数映射 + 用例）、`inbound.rs`（桥与 `InboundFrame`，`:495-575`）、`media.rs`（`save_inbound_media`/`sanitize_filename`/`extension_for`/`read_capped`，`:790-936` + `:1014-1064`）、`platform.rs` 留适配器与 trait。搬移时修 `include_str!("platform.rs")` 的源码形状断言路径（现 `:1742`）。理由：Task 8 落地后 `platform.rs` 已 2248 行，本任务还要加 send/edit/两个节流面（约 +400–600 行），先拆后写才不返工。
  2. **合并三处掩蔽复刻**：`token.rs` 的 `body_preview`/`capped`/`is_secret_key`/`mask_secret_values` 提成 `pub(crate)`，删 `platform.rs:971-1011` 那份复刻，并把 `platform.rs:1014-1023` 的 `read_capped` 一并上移到 `token.rs`（它补的是 Task 4 留的"读 body 前设上限"口子）。Task 8 与 Task 7 各有一份是"两份纪律实现"，本任务若再写第三份就必然漂移。
  3. **修 `read_capped` 的"分配前上限"**：循环 `while bytes.len() < 512` 在 `extend_from_slice` **之后**才复查，第一个 chunk 多大就吃多少（远端可一次推 64KB+）。改成先 `let take = (CAP - bytes.len()).min(chunk.len())` 再切。并在注释写明"截断可能取不到 `code`，故 401/403 兜底判 token-invalid"。
- [ ] **Step 0.5（r13 补）**：入站媒体下载命中 `Reject::TokenInvalid`（`platform.rs:820-841`）时**必须调 `self.tokens.invalidate()`**，否则 token 被提前作废后入站媒体会在整个 TTL 里全失败，且日志与"应用没进群"（234004）长得一样无法分辨。补一条用例：第一次下载 401/`99991663` → 断言发生了第二次 token POST。
- [ ] **Step 1: 写失败测试**（`mod tests` 内，用 wiremock 假飞书；`FeishuPlatformAdapter::for_test(server.uri(), ...)` 私有构造 + `#[cfg(test)]`）：
  - `send_message_creates_card_and_returns_msg_id`：断言路径含 `receive_id_type=chat_id`、body 的 `msg_type=="interactive"`、返回体 `data.message_id` 被塞进 `SendResult`，且 `msg_kind` 记录了该 id 为 Card。
  - `send_message_sets_idempotency_uuid_on_first_send`（Task 5 的 `send_uuid`）。
  - `edit_uses_patch_and_card_body`：断言 HTTP PATCH、body 只含 `content`。
  - `edit_never_falls_back_to_send`:让 PATCH 返回 429 + `{"code":99991400}`，断言**没有**第二次 POST 到 messages（§2 反目标 + Review Focus）。
  - `send_uses_per_chat_budget_and_edit_uses_per_message_beat`：连发 5 次 edit 同一条 msg → 只有第 1 次立即通过，其余被推迟 ≥250ms；同时另一个 chat_id 的 send 不受影响。**r14 订正（不要用 `tokio::time::pause/advance`）**：`SendLimiter::now_ms()` 与平台侧 `now_ms()` 都取 `SystemTime`，`start_paused` 只推进 tokio 虚拟时钟、`SystemTime` 不动 ⇒ `reserve(Final)` 的等待永不缩短，测试会空转或挂死。改法：节拍判定抽成**纯函数** `next_due(prev, now, min) -> Option<Duration>`，用 250ms 精确单测钉死（无时钟依赖）；集成侧用真实小间隔 + `tokio::time::timeout` 包住，断言"第二次 edit 晚于第一次"，并在报告里写清它证明了什么、没证明什么（不主张生产时钟下的 250ms 精度，只主张按 `config.edit_min_interval` 生效）。
  - `best_effort_returns_none_when_budget_saturated`：`reserve(BestEffort)` 被拒 → `Ok(None)` 且 `request_log` 零增长。
  - `rate_limited_response_sets_cooldown_from_reset_header`：429 + `x-ogw-ratelimit-reset: 7` → 后续 `Final` 发送在 7s 内被拒为 `AgentError::RateLimited`。
  - `not_writable_error_is_not_rate_limited`：`400 {"code":230002}` → `err.is_rate_limited() == false`，日志级别 warn 且含 message_id/chat_id/code（不打印 token）。
  - `upload_image_multipart_and_file_name_required`：图片走 `/im/v1/images`（字段 `image_type`、`image`）；文件走 `/im/v1/files`（字段 `file_type=stream`、**`file_name` 必发**、`file`），返回 `UploadResult.file_id == image_key/file_key`。
  - `send_media_message_uses_image_or_file_content`。
  - `oversized_answer_is_byte_bounded_before_send`：投 20000 字符中文 → 实际请求体 `content` 字段 UTF-8 字节 < 30000（串起 Task 6）。
  - `group_send_prefixes_at_mention`：`chat_id = "chat:oc_x"` 且 `last_inbound_msg` 里有发送者 open_id → 出站卡片正文以 `<at id=ou_x></at>` 开头；单聊不加（§6.3 群聊形态）。
  - `token_expiry_code_refetches_once`：第一次带过期 token 得 `{"code":99991663}` → `invalidate()` → 重取 → 重试一次成功；**总请求数 = 4**（token 2 + messages 2，且两次 messages 的 uuid 相同）。r18 订正：原写"= 3"漏数了被拒那次 messages；Task 10 已按 4 落地并同时钉 token=2 / messages=2 / total=4 三个可点数。
  - `need_a_token_code_is_our_bug_not_retry`：`{"code":99991661}` → **不重取 token**，直接 `InternalError`。
- [ ] **Step 2: 跑测试确认失败**。
- [ ] **Step 3: 实现出站**：统一走一个私有 `post_message(&self, chat_id, msg_type, content_json, uuid: Option<&str>) -> Result<SendResult>`；`edit_message` 按 `msg_kind` 选 PATCH；节流：send 侧 `HashMap<chat_id, Arc<SendLimiter>>`（`SendLimiter::new(cfg)` 懒建），edit 侧 `HashMap<msg_id, u64 unix-ms>` 上次编辑时刻 + `tokio::time::sleep` 补差（等待要 `select!` 上 `shutdown`）。
- [ ] **Step 3.5（r12 补，Task 6 评审员点名的假精度风险）**：出站发送路径**必须**用 `outbound_budget::request_body_for(...)` 构造请求体，并加一条 wiremock 断言 **"实际收到的 HTTP body == `request_body_for(...)` 的输出"**。原因：该函数硬编码 `msg_type="interactive"` 却取了个通用名，而 `L1 空信封 101B / outer 净增 147B / 净头寸 365` 三个测量值全靠它；Task 10 若自己手搓 `json!`，这些常数立刻变成"描述一条没人发送的请求体"。
- [ ] **Step 3.6（r12 补）**：`body_over_limit` 为真时的回退动作要真做（Task 6 实测 14000 个引号可过 L1=28101 却让请求体到 56244B）；但注释须写明这是**控制字符兜底路径而非常态**（`L2 ≤ 29848 < 30000` 在 caps=7400 后成立，见设计 §6.3 r5），当前高频触发只是因为 Task 11 未落地。
- [ ] **Step 4: 实现媒体下载 + 入站补全（C11/C12）**：`Task 8` 的映射产出 `image_key/file_key` 后，在**事件泵 worker 里**（不是 `on_event`！）调 `GET /im/v1/messages/{mid}/resources/{fk}?type=…`，`Authorization` 带 token；流式累加字节，超 `max_media_bytes`（`robit_agent::context::DEFAULT_MAX_MEDIA_BYTES`）拒收；文件名沿用 `robit-wechat` 的 `sanitize_filename` 思路（本地实现，别跨 crate 引私有函数）；填 `local_path`。`type=image` 不支持 Range，`file` 非 Range 只 <100MB——上传侧 30MB 上限已足够，无需分片。
- [ ] **Step 5: 跑测试确认通过** → `cargo test -p robit-feishu --lib` 全绿。
- [ ] **Step 6: 加"出站预算可见性"约定方法**：`pub async fn outbound_state(&self, chat_id: &str) -> OutboundState`（照 `robit-wechat` 的 inherent-async-method 约定，§6.3 说明引用它）+ 单测：预算满时 `cooldown_remaining().is_some()`。
- [ ] **Step 7: Commit**：`feat(feishu): 出站卡片、原地编辑、媒体与双预算面`

---

### Task 11: 基座改动 — `ChatbotFrontend` 回合级累积

**Files:**
- Modify: `crates/robit-chatbot/src/frontend.rs`（`ChatbotFrontend` 字段区 :103-142、`flush_buffer` :304-362、回合结束清理点 :499/:537/:550）
- Modify: `crates/robit-chatbot/src/adapter.rs`（`PlatformCaps::feishu()` :181-197）
- Modify: `crates/robit-chatbot/src/frontend.rs` 的 tests 区（现有 flush/edit 回归例）

**Interfaces:**
- Consumes: 无新外部接口
- Produces: `ChatbotFrontend.turn_text: Mutex<String>`（**私有字段**，同文件 tests 可直接访问）；`PlatformCaps::feishu()` 的新取值

- [ ] **Step 0（r18 补，Task 10 评审员的规模结论）**：先把**出站**搬进 `crates/robit-feishu/src/outbound.rs`（纯搬移、0 行为变更，与 `inbound.rs`/`media.rs` 同构）：搬 `platform.rs` 的出站生产码（`send_card`/`send_content`/`fire_once`/`edit_message`/上传/`OutboundState`/`OutboundKind` 一族）与其测试尾巴。理由：Task 10 之后 `platform.rs` 又长回 **3216 行**（生产 1376 + 测试 1839），生产侧与 qq(971)/wechat(949) 同量级尚可，**测试尾巴是主要增量**；Step 0 四分拆的立项理由就是"先拆后写才不返工"。搬完单独一个 commit，前后 `--lib` 名单与计数必须一致。
- [ ] **Step 1: 写 caps 的失败断言**（现有 pin 只断言 `supports_typing`/`supports_edit`，两条都要**新增**）：
  ```rust
  assert_eq!(PlatformCaps::feishu().max_message_length, 7400);
  assert_eq!(PlatformCaps::feishu().progress_hints, HintPolicy::BestEffort);
  assert_eq!(PlatformCaps::feishu().max_upload_size, 30 * 1024 * 1024);
  ```
- [ ] **Step 2: 跑测试确认失败**：`cargo test -p robit-chatbot --lib adapter` → 断言失败（30000/Always）。
- [ ] **Step 3: 改 `PlatformCaps::feishu()` 取值**，并把每个新值旁注释改成引用设计文档 §6.5 + 官方口径出处（C6/C7/C8）。
- [ ] **Step 4: 写累积语义的失败测试**（`frontend.rs` 的 `mod tests`，复用文件内既有的 mock `PlatformSender`；若没有就照 :1625-1690 的 mock 形状加一个记录 `edit` 调用的）：
  - `edit_platform_receives_monotonic_full_turn_text`：依次 append "A"、flush、append "B"、flush → 记录到 `edits[0] == "A"`、`edits[1] == "AB"`（**不是** "B"）。
  - `turn_complete_flush_is_final_and_full`。
  - `non_edit_platform_unchanged`：`supports_edit=false` 的 caps 下仍然按 segment 多次 `send`，与改前逐字节一致（QQ 回归 pin）。
  - `buffer_cleared_but_turn_text_kept_until_turn_end`：flush 后 `buffer` 为空、`turn_text` 非空；`TurnComplete` 后 `turn_text` 为空。
  - `error_flush_reuses_same_message`：`AgentEvent::Error` 路径编辑同一条 msg_id，不新增消息。
- [ ] **Step 4.5（r16 补，Task 10 实测发现——基座侧的 edit→send 回落仍在）**：`frontend.rs:335-345` 在 `edit_message` 返回 `Err` 时会**回落成新的一次 `send`**。Task 10 只做到了适配器侧（edit 自己不再降级重发），基座这一层没动，所以"一个快工具回合炸出十几条"这条 §2 反目标**依然会被基座触发**。本步要求：
  - 写失败测试 `edit_failure_does_not_fall_back_to_send`（mock sender 的 `edit_message` 返回 `Err(RateLimited)` → 断言 `sends.len()` 不增长，且后续 flush 仍走 edit 或安静放弃，**不得**新增消息）；
  - 处置改为"标记该回合编辑不可用 → 本回合剩余内容留在 `turn_text` 里，等下一次 flush 再试；若最终仍写不进，**回合结束时发一条兜底**（最多一条）"，而不是每次失败立刻 send；
  - 与既有 `non_edit_platform_unchanged`（QQ 回归 pin）共存：非编辑平台的 send 路径一个字节都不能变；
  - 这条改动是**行为变更**，必须写进 CHANGELOG（§6.8 已列）。
- [ ] **Step 5: 跑测试确认失败**。
- [ ] **Step 6: 实现**：`flush_buffer` 里 `let text = mem::take(&mut buffer)` 之后，`turn_text.lock().await.push_str(&text)`；`supports_edit` 分支用 `prepare_outbound(&turn_text_now, &caps)` 的 `segments[0]`；非 edit 分支继续用本次 `text`（**不改语义**）。回合结束（TurnComplete / Error）清空 `turn_text`；`last_msg_id` 被 send 类旁路更新（如 progress hint）时不清 `turn_text`——沿用现有"提示被编辑成答案"的行为。
- [ ] **Step 7: 跑全量基座测试**：`cargo test -p robit-chatbot` → 全绿；`cargo test -p robit-qq` → 全绿（证明 QQ 未受影响）。
- [ ] **Step 8: Commit**：`fix(chatbot)!: 编辑型平台的 flush 改为回合内全量（飞书需要；QQ 行为不变）`

---

### Task 12: 发版产物与文档触点

**Files:**
- Modify: `.github/workflows/release.yml:54-56`（`CRATES` 尾追）、`:200-260`（新增 `build-feishu` job）
- Modify: `CLAUDE.md`（包表、技术选型表、config 样例、产物命名、发版顺序说明）
- Modify: `README.md`、`README.cn.md`
- Modify: `docs/architecture.md:59`、`:88`（前端表 / 分层图）
- Modify: `docs/roadmap.md:105`
- Modify: `CHANGELOG.md`（`[Unreleased]`）
- Modify: `crates/robit-ai/src/logging.rs:64-70`（`ROBIT_CRATES` 加 `robit_feishu`）+ 该文件测试 :922-928 的 target 数组

**Interfaces:**
- Consumes: Task 1-11 的最终形态
- Produces: 文档与 CI 一致性

- [ ] **Step 1: 写日志可见性的失败测试**（`logging.rs` 既有测试形状）：断言 `build_log_filter(None, &["host"], &[])` 的 `to_string()` 含 `robit_feishu=info`，且 `robit_feishu=` 只出现一次。
- [ ] **Step 2: 跑它确认失败** → `cargo test -p robit-ai --lib logging`。
- [ ] **Step 3: 把 `"robit_feishu"` 加进 `ROBIT_CRATES`** 与测试 target 列表。
- [ ] **Step 4: `release.yml`**：`CRATES` 数组 `crates/robit-wechat:robit-wechat` 之后加 `crates/robit-feishu:robit-feishu`；`build-feishu` job 整段复制 `build-wechat`，替换 `robit-wechat`→`robit-feishu`（含 `robit-feishu-macos-aarch64.tar.gz` 等三个 archive 名）。
- [ ] **Step 5: `CLAUDE.md` 五处**：包表去掉"（计划）"并写成实描述（长连接 vendored feishu-ws + HTTP 发消息 + 卡片原地编辑）；技术选型表加"飞书协议 SDK = vendored feishu-ws 0.1.0（MIT OR Apache-2.0）"一行；配置样例加 `[channels.feishu_bot]`；产物命名加 `robit-feishu-*`；发版 crates 顺序说明里补 `robit-feishu`（尾位）。
- [ ] **Step 6: `README.md` + `README.cn.md` 四处**（特性列表 / crate 列表 / 运行章节 / 配置章节），**两版都要改**——微信当年漏了中文版，这次补上。
- [ ] **Step 7: `docs/architecture.md:59`**：`robit-feishu`（计划）→ 实装；**"确认方式"由"消息卡片按钮"改为"内联关键字（卡片按钮回调见设计文档 §2，后续）"**；分层图加 feishu 分支说明 vendored 层。
- [ ] **Step 8: `docs/roadmap.md:105`** → `[x]`，并新增三条待办：「卡片按钮式工具确认（长连接 `card.action.trigger`）」、「`prepare_outbound` 字节化口径（收编 feishu 的第二道闸门）」、「**给 robit-qq 显式 `Connector::Rustls(Arc<ClientConfig>)`（native roots）**，使 workspace 的 `tokio-tungstenite` feature 列表对它不再有语义（Task 2 I-1 的后端项）」（VENDOR.md 的指向以这条为准）。
- [ ] **Step 8.5（r6 补）：VENDOR.md 三处措辞收尾**：① `VENDOR.md:67` 那句"上游那边暂时是绿的"是无取证断言，改成"上游 `cargo test` 在负载低时通常为绿，本仓库按判据视为本地门禁"或删；② `crates/robit-feishu/src/feishu_ws/mod.rs:10` 头注释写的是 "Lints are relaxed **crate-wide**"，实为 mod 级 → 改成 `module-wide`（这行是我们自己加的 header，不算 vendored 上游内容，改它不破坏 delta 保真；同时同步 `tools/revendor.ps1` 的 header 模板以免下次 revendor 又写回）；③ 根 `Cargo.toml:47` 的 `src/tls.rs:95-123` 补上 `tokio-tungstenite-0.30.0/` 前缀（VENDOR.md 已用全称）。
- [ ] **Step 8.6（r11 补）**：VENDOR.md 的"验证记录"一节改为**只登记可点数的事实**（单次实测数字，或"逐次输出见报告 :N-M 行"），禁止累计次数（Task 5 四轮里数字口径被评审抓了 4 次）。同时给人工 delta 循环补一条**手产物字节级**断言（`Get-FileHash` 手产物 vs `undo(重放产物)` 的哈希，区域外部分）——行级比对看不见"尾部多空行/EOL 差异"。**r12 追加三项**：① `outbound_budget::never_splits_a_scalar` 的 `1..=9000` 逐长度扫描让套件墙钟从 0.55s 涨到 **20.19s**，非收紧区（len ≲ 7836）改大步长、收紧区保持逐条；② `request_body_for` 改名或加参数以带上卡片语义（现硬编码 `msg_type="interactive"` 却是通用名）；③ Task 6 报告补 M2/M5 两条变异的完整 `failures:` 块（评审员按其机制预测应有 2 与 ≥6 条红，报告写的是 3/3）并订正 4 处散文行号。
- [ ] **Step 8.7（r10 订正，落地做法由 Task 5 实现者论证并回推了我的原方案）**：修 vendored 端到端测试 `crates/robit-feishu/src/fake_feishu.rs:166` 的定长切片。**我原写的「`len>=5` + `windows`/子序列断言」单独用修不好**：缺的是第 5 个状态本身——上游 `client.rs:197` 的 `select!` 随机轮询，shutdown future 先就绪时 `run` 直接返回 `Ok(())`、`Connected` 从未产生；加长度守卫只是把 `range end index 5 out of range` 换成一句客气的失败。实际做法：**把 shutdown future 改成"再收状态直到看见第二个 `Connected`（带 10s 兜底）"**，三条位置断言逐字不动，登记为 **VENDOR.md delta 5**（含"上游 `ci.yml:19` 自己会撞同一竞态、建议提 issue"）。评审员判定此路"是三个真修法里唯一既不动 vendored 代码、又不动断言语义的那个"，且**明确拒绝**了我建议的子序列写法（更松、会放行乱序）。
- [ ] **Step 8.8（r17 补，本期记账的 roadmap 候选，写进 `docs/roadmap.md`）**：
  1. **`--global-storage` 回填或删除**：`robit-qq`/`robit-wechat` 声明了该 flag 却从不读（`robit-qq/src/main.rs:29`、`robit-wechat/src/main.rs:35`），`robit-feishu` 是唯一真生效的（`ChatbotManager` 读 `config.app.global_storage`）。
  2. **投影丢 raw HTML**：`robit-chatbot/src/markdown.rs` 的 `is_plain_text` 把 `<` 当 Markdown 触发字符，而 matcher **没有 `Event::Html`/`InlineHtml` 臂**（兜底 `_ => {}` 丢弃）⇒ 任何尖括号片段走投影都会被静默吃掉（本期靠"`<at>` 后于收缩拼接"绕开，见设计 §6.3 r15）。
  3. **`prepare_outbound` 字节化**：字符口径与"渲染后消息体字节"永远对不齐（C6），Task 6 的双闸门是平台侧 workaround，根治在基座。
  4. **空正文口径统一**：微信丢弃（`robit-wechat/src/platform.rs:1097-1099`）、QQ 与基座 `handle_message` 无判断（空串原样进模型）、飞书起回合 + 中文提示（用户裁定 r7）⇒ 三平台三样，需定一个全局策略。
  5. **vendored `token.rs:292` 的 `response.text()` 无界读**收口（`read_capped_to()` 已备好，是一行改动）；`msg_kind`/`send_limiters` 按会话无界增长（已留 `shortcut:`）。
  6. 仓库既有、与本特性无关但必须有人知道：**`release.yml` 不跑任何测试/clippy/fmt**，且 `robit-wechat` 有 1 条既有确定性失败测试 `weixin_agent::api::client::tests::send_message_surfaces_server_ret_as_api_error`（`api/client.rs:520`，早于本分支，我核过 `git diff main..HEAD` 对该文件为空）**+ 1 条既有 doctest 失败**（`outbound_run.rs:46` `unresolved import weixin_agent`，Task 11 实测改前改后一致）⇒ 建议加一个最小 CI 测试步骤并单独排查这两条。
  7. **给 `robit-qq` 补真 in-place 编辑**：现在 `edit_message` 忽略 `msg_id` 退化成再发一条（`robit-qq/src/platform.rs:397-403`），而 `PlatformCaps::qq()` 仍报 `supports_edit = true`；Task 11 为此新增能力位 `edits_in_place`（`adapter.rs:39-48`），QQ 补真编辑后**只需把这个位翻成 true**，基座的回合内全量语义会自动生效（设计 §6.6 r19）。
  8. **`ChatbotFrontend` 回合收尾可能对同内容卡片多打一次 PATCH**（Task 11 未加"内容未变则跳过"去重位，YAGNI）；真机若见 5 QPS 撞限，先查这里。

- [ ] **Step 9: `CHANGELOG.md` 的 `[Unreleased]`**：Added（robit-feishu 及其能力）+ **Changed 三项行为变更**（`PlatformCaps::feishu()` 取值、`ChatbotFrontend` 编辑语义、feishu 平台侧字节复核），并写"升级提示"给依赖 `robit-chatbot` 的外部宿主。
- [ ] **Step 10: 验证**：`cargo test -p robit-ai --lib logging` 全绿；`pwsh -c "Select-String -Path .github/workflows/release.yml -Pattern 'robit-feishu' | Measure-Object | Select -Expand Count"` > 6；`git diff --stat` 覆盖全部 §6.8 行。
- [ ] **Step 11: Commit**：`docs(feishu): 接入发版矩阵、文档五处与日志可见性`

---

### Task 13: 全量验证、真机冒烟清单与收尾

**Files:**
- Modify: `docs/robit-rfc-feishu-bot-design.md`（回填真机差异到 §8 / §3）
- Create: `docs/robit-plan-feishu-smoke-checklist.md`（真机冒烟清单，8 项来自 §6.9）

**Interfaces:**
- Consumes: 全部前序任务
- Produces: 可交付证据

- [ ] **Step 1:** `cargo check --workspace` → PASS。
- [ ] **Step 2:** `cargo test --workspace` → 全绿；记录 `fake_feishu` 的 bind 结果（若沙箱限制则注明"本地门禁"）。
- [ ] **Step 3:** `cargo clippy --workspace --all-targets` → 无新警告（尤其 `unused_workspace_dependencies` 不得因 prost/webpki-roots 触发）。
- [ ] **Step 4:** `cargo build -p robit-feishu --release` → PASS（Linux/macOS 由 CI 矩阵覆盖，本地记录 Windows 结果）。
- [ ] **Step 5:** `cargo tree -p robit-feishu -e features -i reqwest` → 结果写进 `src/feishu_ws/VENDOR.md` 的"provider 合并"一节（§8-5）。
- [ ] **Step 6:** 写 `docs/robit-plan-feishu-smoke-checklist.md`：§6.9 的 8 项真机清单 + 每项"预期观感"；其中"抓一次卡片回传帧的 `type` 头"单列（决定 §2 那条后续能否直接做）。
- [ ] **Step 7:** 冒烟差异回填设计文档 §3/§8（若有码值/上限与文档不符，改设计并同步代码常量）。
- [ ] **Step 8:** `git status` 确认无遗留临时文件；调用 `requesting-code-review`；按反馈走 `receiving-code-review`；最后 `finishing-a-development-branch`。

# Vendored: feishu-ws

| 项 | 值 |
|---|---|
| 上游仓库 | https://github.com/sycamore792/feishu-ws （**MIT OR Apache-2.0**，是 OR 不是 AND） |
| 基线 | crates.io `feishu-ws` **0.1.0**（发布 commit `eb1b27933cfcd3053d46abeb24009756437bb89f`，取自包内 `.cargo_vcs_info.json`） |
| 导入日期 | 2026-12-10 |
| 许可证副本 | `crates/robit-feishu/vendor-licenses/feishu-ws-LICENSE-MIT`、`crates/robit-feishu/vendor-licenses/feishu-ws-LICENSE-APACHE` |
| 落地文件 | `mod.rs`（= 上游 `src/lib.rs`）、`client.rs`、`frame.rs`、`error.rs`、`tls.rs`；上游 `tests/fake_feishu.rs` → `crates/robit-feishu/src/fake_feishu.rs`（`#[cfg(test)]` 模块，够得到私有层，故不进 `tests/`） |
| crate 许可 | `robit-feishu` 的 `license = "Apache-2.0 AND (MIT OR Apache-2.0)"` 即此双重许可 |
| 设计文档 | `docs/robit-rfc-feishu-bot-design.md` §6.10（vendoring 与 revendor）、§3 C1–C3（长连接官方约束）、§5.2（社区取证） |

## 硬纪律

- **禁止对 `src/feishu_ws/` 跑 `cargo fmt`**（包括 `cargo fmt --all`、`cargo fmt -p robit-feishu`、直接 `rustfmt` 单文件）。
  **`crates/robit-feishu/src/lib.rs` 里 `pub(crate) mod feishu_ws;` 上面那行 `#[rustfmt::skip]` 是唯一有效的守卫**——rustfmt 会递归护住该 `mod` 指向的所有子模块文件；`src/lib.rs` 的 `#[cfg(test)] mod fake_feishu;` 同样带 `#[rustfmt::skip]`，为的是上游测试代码逐字落地。
  `.rustfmt.toml` 里的 `exclude` **在 stable 下失效**：本仓库 rustfmt 1.11.0-stable 只报 `Warning: Unknown configuration option \`exclude\`` 然后照常格式化（`exclude` 是 nightly-only 选项），所以那行配置只是给未来 nightly 工具链的备注，不能作为防线，也不要在每个 vendored 文件里另加内层 `#[rustfmt::skip]`。
  守卫有效性取证（2026-12-10）：单独跑 `rustfmt --edition 2021 --check src/feishu_ws/client.rs` 报 **35 行**差异、`src/fake_feishu.rs` 报 **10 行**差异（两个文件都不是 rustfmt-clean），而 `cargo fmt -p robit-feishu -- --check` exit 0 —— 差值就是 `lib.rs` 那行 `#[rustfmt::skip]` 挡下来的。
  校验方式：`cargo fmt -p robit-feishu -- --check` 应 exit 0；若某天它开始抱怨 vendored 文件，说明守卫掉了，立刻回退格式化产物而不是接受它。
- 本目录内**禁止**新增上游没有的功能、抽象或 robit 业务逻辑（设计文档 §2 反目标）：新需求先提上游 PR，合并后经 revendor 同步。
- 任何改动都必须登记进下面的 delta 清单。`git diff` 里出现清单解释不了的 hunk = 违规，或说明上游变了需要重读本文。**这条纪律现在有机器背书的范围**：`tools/tests/revendor-package-table.ps1` 的 `Cut-Lines` 断言对 `client.rs` / `tls.rs` / `fake_feishu.rs` 三个带人工 delta 的文件逐一校验"登记区域之外，手产物必须与重放产物逐行相同"（剥离后两侧**行数相等**也是一条独立断言），区域见各条 delta 说明。记法 `(n, n-1)` 表示手产物侧的**空跨度** = 该段是删行：`Cut-Lines` 里 `Max(1, n) > Min(Count, n-1)`，for 循环零次迭代，被删的上游行不会误算进保留侧。

## Delta 清单（相对上游 0.1.0 的全部差异）

1. **文档示例代码块 ```` ```no_run ```` → ```` ```ignore ````**（`mod.rs`，上游 `src/lib.rs:9`）：doctest 在没有名为 `feishu_ws` 的 crate 的上下文里解析不了（`no_run` 仍要**编译**，`ignore` 既不编译也不运行）。纯文档层，不影响代码语义。这条 delta 是**必需的**，不是保险：`cargo test -p robit-feishu --doc` 确实会收到这个 `pub(crate)` 模块里的示例（输出 `src/lib.rs - feishu_ws (line 36) ... ignored`，exit 0）。**已脚本化**：`tools/revendor.ps1` 的 `feishu-ws` 行第三条重写规则自动做这个替换，无需人工重打。
2. **let-chain 展开成嵌套 `if let`**（门禁登记的跨度：**hand `421-428` ↔ 上游 `421-426`**，即 pong 分支的 let-chain guard 展开成嵌套 `if let` 外加 2 行 delta 注释；数字由 `git diff --no-index -U0 <重放产物> <手产物>` 量得，改这段必须同步改 `tools/tests/revendor-package-table.ps1` 的 `regions`）：let chains 只在 edition 2024 及以后合法（独立包在 edition 2021 下实测报 `error: let chains are only allowed in Rust 2024 or later`），workspace 现在是 `edition = "2021"`。展开后 guard 顺序与 body 逐字等价（先判 `type == pong`，再取非空 `payload`，再 `serde_json::from_slice::<ClientConfig>` 调参）。上游若迁到 edition 2024，本条删除。
3. **TLS crypto provider 门控拆除**（门禁登记的跨度三段：**hand `6-10` ↔ 上游 `6-7`**（删 `compile_error!` 门控，换成注释）、**hand `31-32` ↔ 上游 `28`**（`provider()` 改成无条件 `aws_lc_rs`）、**hand `35-34`（空跨度 = 纯删行）↔ 上游 `32-36`**（合并掉 `ring` 兜底分支）；数字同样由 `git diff --no-index -U0` 量得）：
   - **改了什么**：删掉 `#[cfg(not(any(feature = "aws-lc-rs", feature = "ring")))] compile_error!(...)`；把上游两个 cfg 变体的 `fn provider()` 合并为**无条件**的 `rustls::crypto::aws_lc_rs::default_provider()`（上游的 `ring` 兜底分支删除）。`pub fn config()` 本体**零改动**，`CryptoProvider::get_default()` 仍然优先。
   - **为什么**：vendored 层是 `robit-feishu` 的一个**模块**而不是 crate，没有自己的 cargo features，上游那两个 `#[cfg(feature = ...)]` 恒为 false → `compile_error!` 直接炸。上游独立包能编译，是因为它有 `[features] default = ["aws-lc-rs"]`；本目录**不镜像** `aws-lc-rs` / `ring` 两个 feature（见下面"信任库说明"）。
   - **前提**：正确性依赖"合并后的 rustls 确实带 `aws_lc_rs` feature"这一实测结论，见"provider 合并"。失败模式是显式的：`Client::new` 返回 `Error::Tls`（且 `is_permanent() == true`），不会静默降级。
   - **被删的 `ring` 分支在上游不是死代码**：上游 `ci.yml:18` 跑 `cargo clippy --no-default-features --features ring --all-targets -- -D warnings`，即 `ring`-only 是上游**支持的一个配置**；本 delta 等于放弃了这个配置（robit 依赖图里用不到它）。revendor 时若上游扩了 provider 选择（例如 `custom-provider`），需重评本条。
   - **陈旧的保留句**：`tls.rs:12-15` 的 `config()` 文档仍写 "else the one this crate's features pick" —— delta 3 之后它已不准确（模块没有 feature，兜底是硬编码 `aws_lc_rs`）。按**逐字保真**原则不改，靠其上方的 delta 注释解释。
4. **路径重写 + `mod.rs` 生成**（vendoring 机械变换，**现由 `tools/revendor.ps1 -Package feishu-ws` 自动执行**）：所有 `.rs` 里 `crate::` → `crate::feishu_ws::`（实际命中 `client.rs` 3 处：`use crate::Error`、`use crate::frame::{...}`、`crate::tls::config()`）；`src/fake_feishu.rs` 里 `feishu_ws::` → `crate::feishu_ws::`（2 个 `use`）；上游 `src/lib.rs` → `mod.rs`：vendoring 头注释 + allow 集（`#![allow(dead_code, unused_imports)]`、`#![allow(clippy::all, clippy::pedantic, clippy::missing_errors_doc)]`）+ 上游模块文档块保留（除 delta 1）+ 文档块之后的模块声明与两行 `pub use` 原样搬入。
   - **allow 集是"新增"而非"替换"**：上游 `src/lib.rs:1-39` 里**没有任何 crate 级属性**，这两行在 vendored 树里没有上游对应物——revendor 时不要去找"被替换掉的上游属性"。
   - **与脚本的截取规则（Task 3 已对齐）**：`tools/revendor.ps1` 现按包查表，本包 `keepDocs = $true`，规则是"头 + allow 集 + **上游 lib.rs 全文档块（含示例，除 delta 1）** + 文档块之后的原样内容 + 结尾换行"，与手工产物一致。`wechat-agent` 那条保持旧规则（从第一条 `^(pub )?mod ` 行起截取，连同上游文档块与 crate 级属性一并丢弃）——**两条规则故意不同，别互相"对齐"**。
   - **路径重写不碰 `mod.rs` 的文档块**：示例里的 `feishu_ws::`（上游 `src/lib.rs:10` / `:21`）保持原名。脚本的重写规则带 `skipDocs` 标记，只作用于代码文件与 `src/fake_feishu.rs`：文档示例已是 ```` ```ignore ````，改了只会无谓地偏离上游。
   - **头注释措辞（Task 12 已收尾）**：脚本模板按 Step 6.5 写的是 `Lints are relaxed module-wide`，本目录 `mod.rs:10` 此前手工落地为 `crate-wide`；Task 12 已把手工侧改成 `module-wide`，两边一致——`mod.rs` 现状与脚本重放产物**逐字节相同**，门禁对这一行的措辞豁免已随之收紧为全等断言（`tools/tests/revendor-package-table.ps1`）。

5. **端到端测试的收尾时机：等第二个 `Connected` 落地再结束 `run`**（`crates/robit-feishu/src/fake_feishu.rs` 三段：139-149 / 155-183 / 197-203，对应上游 `tests/fake_feishu.rs` 的 139 / 145-146 / 160-163 —— 数字即门禁里登记的区域，取自 `git diff -U0 901872d..HEAD`；上游 164-166 的三条位置状态断言在 hand 204-206，逐字未动。Task 5 评审 I-3）：
   - **改了什么**：① shutdown future 从 `async { let _ = reconnected_rx.await; }` 变成"收到 `reconnected_rx` 之后继续从 `states` 通道收状态，直到出现**第二个** `State::Connected`（或 10 s 兜底超时）"，收集容器改为 `Arc<Mutex<Vec<State>>>`；② 断言前加一条 `assert!(states.len() >= 5, …)`，把越界 panic 变成"打印实际状态序列"的可读失败。**三条位置断言（`states[..2]` / `states[2]` / `states[3..5]`）与上游逐字相同，一条都没放松。**
   - **为什么**：见下面"测试：本地门禁"里的竞态取证——`Client::run` 的 `select!` 分支轮询顺序随机（`client.rs:197`），而测试把"服务端 accept 成功"当作"客户端已重连完成"的代理信号，于是第 5 个状态有时根本没被记录，`states[3..5]` 就在约一半的运行里 panic（`range end index 5 out of range for slice of length 4`）。这条 delta 只动**测试自己的收尾时机**，不动被测代码、不动断言语义。
   - **为什么不算"新增上游没有的功能"**（硬纪律第 20 行）：它不是协议层能力，是把上游测试里一个已被自己文档承认的竞态消掉；登记在此而非静默修改，正是该纪律要求的做法。
   - **闸门同步（必做，否则 Task 3 的门禁会红）**：本 delta 让 `fake_feishu.rs` 从"纯重写文件"变成"人工 delta 文件"，`tools/tests/revendor-package-table.ps1` 已把它从前面的"零差异"清单挪进下面的"人工 delta"循环，回退比对的规则按本包第二条重写写成 `crate::feishu_ws::` → `feishu_ws::`（client.rs / tls.rs 用的是 `crate::feishu_ws::` → `crate::`）。三条断言各自约束的对象要分清：`gen != hand` 近乎恒真、`undo(gen) == upstream` **只约束重放产物**（对 `hand` 零约束，这是 re-review N-1 抓出的窟窿），所以补了第三条 `Cut-Lines` 比对——两侧各剔掉登记区域后逐行相等，即**手产物与重放产物都只偏离"上游 + 机械重写 + delta 5 登记区域"**。登记区域取自 `git diff -U0` 对 `901872d` 的实测：hand 侧 139-149 / 155-183 / 197-203 ↔ 重放侧 139 / 145-146 / 160-163；三条位置状态断言（hand 204-206）刻意落在区域之外。牙齿取证（两次变异都被第三条抓出，均已还原）：调换 `assert_eq!(states[..2], …)` 元素顺序 → `FAIL … first difference at line 157`；把另一个端到端用例的 `.expect(1)` 改成 `.expect(2)` → `FAIL … line 171`；还原后 `pwsh -NoProfile -File tools/tests/revendor-package-table.ps1` → **all assertions passed (0 skipped)**。同一断言在 fix round 3 已铺到 `client.rs`（区域 hand 421-428 ↔ replay 421-426）与 `tls.rs`（hand 6-10 / 31-32 / 35-34 ↔ replay 6-7 / 28 / 32-36，第三段 hand 侧为**空跨度**，因为 delta 3 是删行），两者的区域同样取自门禁内部的 `git diff --no-index -U0 <replay> <hand>`；牙齿取证用**只改大小写**的注释变异（`The`→`the`、`crypto`→`Crypto`），两条都被抓出（`first difference at line 18 / 8`）—— 这同时证明比对用的是 `-cne` / `-ceq`（大小写敏感），不是 PowerShell 默认的不敏感比较。**Task 12 追加字节级孪生断言**（行级比对看不见"尾部多空行 / 结尾换行有无 / 游离 CR"）：登记区域之外，两侧剔除登记跨度后的保留字节做 `Get-FileHash` 比对；比对前两侧统一 `CRLF→LF`（`core.autocrlf=true` 的 checkout 会让手产物工作区变 CRLF 而 blob 仍是 LF，不剥这一个环境变量断言就会随机器摆动——详见"Delta 清单"末段的口径说明）。
   - **残留窗口依赖（别把它读成纯确定性）**：delta 5 把随机性从"哪条 `select!` 分支先跑"移到"第二个 `Connected` 是否落在上游 fake 服务端的持连窗口内"——`tests/fake_feishu.rs:136`（上游行，不动）accept 后 `sleep(5)` 就结束任务、socket 随之 drop。若客户端这 5 s 内没完成握手，shutdown future 只能等自己的 10 s 兜底（小于外层 20 s 超时）后 break，再由 `assert!(states.len() >= 5, …)` 带完整状态序列失败。也就是说失败形态从"约一半运行随机越界 panic"变成"极端负载才可能、且带诊断"。**取证口径（自 fix round 4 起不再做累计）**：本文件只登记可逐条点数的**单次**实测——单跑该 e2e 12 连跑 `round4 e2e isolated x12: ok=12 failed=0`；全量 `cargo test -p robit-feishu --lib` 提交前一次 `running 51 tests` → `test result: ok. 51 passed; 0 failed`（两个端到端用例都在其中）。两条输出都在 `task-5-report.md` 的 Fix round 4 一节。**"共 N 次运行"这类累计数字一律不用**：它会把只有叙述、没有逐次输出的运行也计进去——本次 20 与可点数 12 的差额正是这么来的。
   - **上游同一竞态**：上游 `ci.yml:19` 的 `cargo test` 跑的就是这份测试，负载越高越容易撞；修法建议同上（accept 后等第二个 `Connected`，或给 `run` 的 `select!` 加 `biased;`）。**已建议向上游提 issue**（见下节），本仓库先以 delta 形式落地，revendor 时人工重打。

清单外的其余字节（含注释、措辞、`client.rs` / `frame.rs` 的测试代码、`unreachable` 分支、`tracing` 文案）与上游逐字一致；`src/fake_feishu.rs` 的端到端测试除 delta 5 登记的三段之外逐字一致。其中"**登记区域之外与重放产物逐行相同**"这一点由 `tools/tests/revendor-package-table.ps1` 的 `Cut-Lines` 断言机器校验（不靠人自觉，比较大小写敏感）。行级比对（`Get-Content`）看不见"尾部多空行 / 结尾换行有无 / 游离 CR"，Task 12 已给同一条比对补上**字节级孪生断言**：读原始字节、剔除登记跨度后做 `Get-FileHash` 比对。**口径说明（实测，非推测）**：手产物工作区在 `core.autocrlf=true` 下是 `w/crlf` 而 blob 为 `i/lf`（`git ls-files --eol` 实测 2026-12-12），逐字节的"两侧相等"会随机器的 checkout 配置摆动——所以比对前**只**剥掉 CRLF 对里的 `0x0D` 这一个环境变量；评审轮进一步把归一从字符串层下移到**字节层**（`[IO.File]::ReadAllBytes`，不经解码），BOM 字节与非 UTF-8 字节自此直接参与哈希，不再被 `Get-Content` 的解码悄悄抹平。归一之后尾部空行、结尾换行、游离 CR（旧 Mac 行尾、误入的 `\r`）与所有内容字节仍被钉死。"零差异"清单里的 `Get-FileHash` 整文件比对负责全文件口径。

## provider 合并（设计文档 §8-5 收尾实测，2026-12-10）

命令：`cargo tree -p robit-feishu -e features -i reqwest` 与 `-i rustls`。

- **reqwest 侧**：`reqwest v0.13.5` 带 feature `rustls` → `__rustls` + `__rustls-aws-lc-rs` + `__tls`；入口是 workspace 的 reqwest（`robit-ai` / `robit-agent` / `robit-feishu`）与 `async-openai` 的 `rustls` feature。
- **rustls 侧**：图里只有一个 `rustls v0.23.46`，被启用的 feature 集合是 `std`、`tls12`、`logging`（含 `log`）、`aws-lc-rs`/`aws_lc_rs`；**`rustls feature "ring"` 出现 0 次**。
- 结论：上游用 `reqwest/rustls-no-provider` 是为了"把 provider 选择留给宿主"；robit 侧 workspace 的 `reqwest` 带 `rustls`（= aws-lc-rs），合并后 rustls 里**只有一个** provider 可用，因此 delta 3 的无条件 `aws_lc_rs` 兜底既可用也不存在歧义（上游注释担心的"两个 provider 并存导致 rustls 无法选择"在本图不成立）。设计文档 §8-5 的"provider 翻倍"担忧同样不成立：`Cargo.lock` 里的 `ring v0.17.14` 依赖方是 `quinn-proto` 与 `rustls-webpki`，不是 rustls 的 provider feature。
- 副作用（记录，非问题）：`tokio-tungstenite` 的 `rustls-tls-webpki-roots` 带来 `webpki-roots v0.26.11`，与 workspace `webpki-roots = "1"`（`tls.rs` 建根证书库用的那份，v1.0.12）并存 → `cargo tree -p robit-feishu -d` 会列出 webpki-roots 双版本。0.26.11 在 `Cargo.lock` 里的唯一依赖就是 1.0.12（它已退化成再导出的兼容壳），所以增量近似为零；同理树里本就存在 base64 / getrandom / rand / syn / winnow 的双版本。
- **重测触发条件**：workspace 的 reqwest feature 改动（尤其换成 `rustls-no-provider`）、或 rustls 大版本变动、或新成员只带 `ring` provider 时，必须重跑上面两条命令并重评 delta 3。

### 复测（Task 13 全工作区验证，2026-12-11，各为单次运行）

本节把上面那条"收尾实测"从**单次叙述**升级为"可逐条点数"的复核，并**收紧两处口径**；上面一节的结论方向不变。

| 命令 | 单次实测输出要点 | 对上节的影响 |
|---|---|---|
| `cargo tree -p robit-feishu -e features -i reqwest` | `reqwest v0.13.5`，被列出的 feature 共 8 项：`__rustls`、`__rustls-aws-lc-rs`、`__tls`、`json`、`multipart`、`query`、`rustls`、`stream`；`__rustls-aws-lc-rs` 的来路是 `reqwest/rustls` ← `robit-agent` / `robit-ai` / `robit-feishu` / `async-openai/rustls` | 与上节一致（aws-lc-rs 经 workspace reqwest 带入） |
| `cargo tree -p robit-feishu -e features -i rustls` | 图内只有一个 `rustls v0.23.46`；被启用的 feature 去重后共 **7 项**：`std`、`tls12`、`logging`、`log`、`aws-lc-rs`、`aws_lc_rs`、`http1`；子串 `rustls feature "ring"` 匹配行数 = **0**（`(Select-String … \| Measure-Object).Count`） | 上节列的 feature 集**漏了 `http1`**，此处补全；"ring 出现 0 次"复核成立 |
| `cargo tree -p robit-feishu -i ring` | **`warning: nothing to print.`** —— `ring` 根本不在 `robit-feishu` 的解析树里 | **比"provider feature 数 0"更强的结论**：本 crate 图上 rustls 只有一个候选 provider，不存在"两个 provider 并存让 rustls 无法选择"的可能 |
| `cargo tree --workspace -i ring` | 同样 **`nothing to print`** | 上节"`Cargo.lock` 里 ring 的依赖方是 `quinn-proto` 与 `rustls-webpki`"仍然成立（lock 边：`Cargo.lock:4042`、`:4733`，包体在 `:4376`），但**在本机 target 下 ring 不参与构建**——那两条边是被 target 过滤掉的。读法应为"lock 有记录、树里没有" |
| `cargo tree -p robit-feishu -i webpki-roots@1.0.12` | `webpki-roots v1.0.12` 的直接消费者：`robit-feishu`（`tls.rs` 建根证书库用的那份）与 `webpki-roots v0.26.11`；`-i webpki-roots@0.26.11` 只有 `tokio-tungstenite v0.30.0` | 与上节"0.26.11 已退化成再导出兼容壳"一致 |

> 注：不带版本号的 `cargo tree -p robit-feishu -i webpki-roots` 会直接报 `error: specification \`webpki-roots\` is ambiguous`（树里两个版本），复测时必须带 `@` 版本号。
>
> **delta 3 的失败模式复核**：若将来 workspace 的 reqwest 换成不带 provider（`rustls-no-provider`），`tls.rs:33-34` 的 `rustls::crypto::aws_lc_rs::default_provider()` 会**编译失败**（找不到该模块），不是运行期静默降级——与"信任库与依赖登记说明"第 3 条同口径。触发时按上节"重测触发条件"重跑本表全部命令。

## 信任库与依赖登记说明

- **共享 feature 的副作用落在 robit-qq 上（重要）**：`rustls-tls-webpki-roots` 加进 workspace 的 `tokio-tungstenite` 后，robit-qq 经 `.workspace = true` 一并继承；而 robit-qq 调的是**不带显式 Connector** 的 `connect_async`（`crates/robit-qq/src/platform.rs:205`），走的是 tokio-tungstenite 的自动装配路径（`tokio-tungstenite-0.30.0/src/tls.rs:95-123`）→ 它的信任库从此是 **native roots ∪ webpki roots**，并且"OS 信任库为空即硬错"那条保护（同文件 `:110-113` 的 `#[cfg(not(feature = "rustls-tls-webpki-roots"))]`）被编译掉。实际无害（Mozilla roots 就是 web 信任基线，且并集只会更宽），但**这是对另一个平台的行为变更**，不属于本任务该决定的范围；根治办法（给 robit-qq 显式注入 `Connector::Rustls(Arc<ClientConfig>)`，native roots，让这份 feature 列表对它不再有语义）由控制器登记在 Task 12 的 roadmap 改动计划里，本任务**只记录事实、未改 robit-qq 代码**。
- vendored 层自建 `RootCertStore`：`webpki_roots::TLS_SERVER_ROOTS`（Mozilla 内置根），经 `tokio_tungstenite::Connector::Rustls(Arc<ClientConfig>)` 显式注入，HTTP 侧则经 `reqwest::ClientBuilder::tls_backend_preconfigured` 复用同一份 `ClientConfig`。这与 robit-qq 的 `rustls-tls-native-roots`（读系统根）**故意不一致**：vendored 层要自包含、跨平台行为一致（设计文档 §6.10）。
- 上游的 `aws-lc-rs` / `ring` 两个 cargo feature **不镜像**：模块没有自己的 features，provider 由"进程默认 provider 优先 + `aws_lc_rs` 兜底"决定（delta 3）。若合并后的 rustls 里没有 `aws_lc_rs`，`tls.rs` 会**编译失败**（找不到 `rustls::crypto::aws_lc_rs`），是显式错误。
  风险面收敛说明：`feishu_ws` 是 `pub(crate)`，且 `robit-feishu` 不对外暴露任何可选 provider 的 cargo feature（发布后外部宿主同样拿不到选择面），**外部宿主无法要求一份 ring-only 构建**，所以真正的触发条件只有 workspace 内部的 reqwest / rustls feature 变化（见上一节"重测触发条件"），不存在"第三方拿 ring 树来用会炸"这种外场风险。
- 依赖登记（Step 1.5）：根 `Cargo.toml` 新增 `rustls = { version = "0.23", default-features = false, features = ["std","tls12","logging"] }`，并把既有 `tokio-tungstenite` 的 feature 扩成 `["rustls-tls-native-roots","connect","rustls-tls-webpki-roots"]`（**不加** `default-features = false`：cargo 的 feature 合并让全图共用同一份 `tokio-tungstenite`，robit-qq 用 native-roots、vendored 层用 webpki-roots，两套并存）。`crates/robit-feishu/Cargo.toml` 相应引用 `rustls` / `tokio-tungstenite` / `futures-util` / `prost` / `webpki-roots` / `url` / `tokio(net)`。**`reqwest` 那一行不改**：workspace 的 `["json","multipart","rustls"]` 已覆盖上游要的 `json` + rustls 传输，provider 差异见上一节。

## 测试：本地门禁

8 个测试全在树内：`client.rs` 4 个 + `frame.rs` 2 个单测，`src/fake_feishu.rs` 2 个端到端。

- **两个端到端测试是本地门禁**：要 `bind` 127.0.0.1 临时端口并起 wiremock（本仓库有"沙箱禁 bind"的先例，见 `docs/robit-rfc-outbound-error-families-design.md:100`），且 `.github/workflows` 目前只有 `release.yml`——所以设计文档 §10 的"`cargo test --workspace` 全绿"在 CI 里跑不到，只能本地跑。本机的实测结果：bind 未被拒（2026-12-10，Windows 本地）。
- **上游测试竞态（已由 delta 5 消除）**：`fake_feishu::receives_acknowledges_pings_and_reconnects` 曾偶发失败于 `src/fake_feishu.rs:166`（**delta 5 之前的行号**；`range end index 5 out of range for slice of length 4`）。根因：`Client::run` 的 `tokio::select!`（`client.rs:197`）默认随机分支轮询顺序，而测试服务端在 `accept_async` 成功后**立刻** `reconnected_tx.send(())`（`fake_feishu.rs:134-135`）触发 shutdown；若该轮 shutdown 分支先被轮询且已 Ready，`run` 直接返回 `Ok(())`，客户端第 5 个状态 `Connected` 就不会被记录。取证：
  - 本仓库（vendored）空载连跑 8 次：**6 绿 2 失败**；
  - 上游原包独立工程（`edition = "2021"` + 同一条 let-chain 改动，`tests/fake_feishu.rs` 与上游逐字相同）连跑 12 次：**8 绿 4 失败**，同一断言同一行。
  - Task 5 复核期再测（delta 5 之前）：全量 `cargo test -p robit-feishu --lib` 连跑 10 次 **5 绿 5 失败**、单跑该用例 **3 次里 2 次失败**，panic 位置与消息完全相同；同一份改动加进来前后各测一轮，比例同量级 → 与该任务新增的纯函数模块无关，是调度敏感。
  每批都是一次性实测会话（不是跨会话累计）：前两条批次的表与失败原文见 `task-2-report.md` 竞态取证一节（:89-93），复核期两批见 `task-5-report.md` fix-round 对照表（:343-344）。
  → 失败与 vendoring 无关，是上游测试自身的竞态；机器越忙（并行编译/负载）失败率越高。上游修法：服务端 accept 后先等客户端第二个 `Connected`（或在 `run` 的 `select!` 上加 `biased;` 固定优先级）。**处置（delta 5）**：把"accept 成功"这个代理信号换成"客户端真的记录了第二个 `Connected`"，三条位置断言一字未放松。修后的一次实测见上面 delta 5 的"残留窗口依赖"子条。本目录的验收标准自 delta 5 起为 **8/8 必过**——注意"已确定性化"指的是消除了 `select!` 分支随机性，**残留的 5 s 持连窗口依赖见 delta 5 子条**，不是"任何负载下都必然绿"。
- **协议层语义没问题，别把它读成缺陷**：`Client::run` 的契约是"跑到 `shutdown` 完成为止"，shutdown 一到就返回 `Ok(())`，此时丢掉一个尚未落地的尾部 `Connected` 是**合法行为**；错的是测试用"accept 成功"当作"客户端已重连完成"的代理信号。
- **建议向上游提 issue**（其 `ci.yml:19` 的 `cargo test` 跑的就是这份测试，负载越高越容易撞同一竞态；上游自己是否已经看见过失败**未取证**——上面"暂时是绿的"这类无出处断言已删）。本任务**只登记、不联网提交**；真要提时把上面的复现比例与两处行号（`tests/fake_feishu.rs:134-135` 与 `src/client.rs` 的 `select!`）附上即可。

## 重新同步（revendor）步骤

目标形态是 `tools/revendor.ps1 -Package feishu-ws`（**Task 3 已落地**：多包查表 + 本地已解包目录导入 + `keepDocs` 保留上游文档块 + 三条重写规则）。脚本负责机械部分——`src/**` 复制、`tests/fake_feishu.rs` → `src/fake_feishu.rs`、`mod.rs` 生成、`crate::` / `feishu_ws::` 路径重写、```` ```no_run ```` → ```` ```ignore ````（delta 1）、两份 license 拷贝；**脚本永不写 `crates/robit-feishu/src/lib.rs`**（那里的 `#[rustfmt::skip]` 是唯一有效的 fmt 守卫，也是本目录不被重排的前提）。delta 2 / 3 / 5 按下面的步骤 4 人工重打。

```powershell
# 1) 取上游：crates.io 的 feishu-ws-<新版本>.crate 解包 —— 包表里 feishu-ws 行 ref 为空，
#    因为上游只有一个 commit、没有 tag，发布物才是基线。真要用 git clone，必须显式给
#    -UpstreamRef <sha/tag>（脚本会拒绝"无 ref 的 git 源"并这样提示，不会去猜 main/master）
# 2) 预演：pwsh -File tools/revendor.ps1 -Package feishu-ws -Repo <上游目录> -DryRun   # 只打印 5 步，不写任何文件
# 3) 执行：pwsh -File tools/revendor.ps1 -Package feishu-ws -Repo <上游目录>
#      （脚本会保留本文件：清空 src/feishu_ws/ 前把 VENDOR.md 备份到 %TEMP%、重建后原样
#       回位，字节与 mtime 都不变，所以未提交的 delta 标注不会被 re-vendor 毁掉）
# 4) 人工重打 delta 2 / 3 / 5（脚本故意不做，见各条说明）：
#      - client.rs 的 let-chain 展开成嵌套 if let（上游迁 edition 2024 后本条删除，let-chain 原样保留）
#      - tls.rs 的 provider 门控拆除 + ring 分支合并；改完重跑"provider 合并"两条 cargo tree
#      - fake_feishu.rs 的 delta 5：shutdown future 等第二个 Connected + 状态序列长度守卫（上游那份会带着竞态回来）
# 5) 更新本文件的 baseline / 日期行（其余内容不用重写），并把 tools/revendor.ps1 里
#    feishu-ws 行的 version 改成新发布号（它会写进 mod.rs 头注释）
# 6) git diff —— 每个 hunk 必须能落到本清单某一条（mod.rs 头注释自 Task 12 起与脚本
#    模板逐字一致，不再有"预期内差异"）
# 7) cargo test -p robit-feishu --lib        # 全绿（vendored 8 个都在其中；条数随 crate 现状，
#    最新单次实测见 task-12-report.md 门禁一节；delta 5 消除了 select! 分支随机性，
#    残留 5s 持连窗口见 delta 5 子条）
#    cargo clippy -p robit-feishu --all-targets
#    cargo fmt -p robit-feishu -- --check     # 守卫没掉则 exit 0
# 断言（含"脚本重放产物 vs 本目录现状"的逐文件比对）：pwsh -File tools/tests/revendor-package-table.ps1
# 局限：该断言脚本取 cargo registry 里的 feishu-ws-0.1.0 / weixin-agent-0.3.0 当 fixture；
#       两者不在本机时相关阶段会 SKIP 并打印 "degraded: N skipped"（exit 仍是 0）——
#       那表示重放比对没跑，先把 .crate 解进 registry 再跑一次才算数。
```

## 验证记录

**登记口径**：每条都是**一次运行的可点数事实**（命令 + 该次输出里的原样数字/字符串），不写"共跑 N 次"、不写"每次都绿"这类累计叙述。完整原样转录见 `.superpowers/sdd/2026-12-08-robit-feishu/raw/` 与 `task-13-report.md`。

### 2026-12-11 · Task 13 全工作区验证（HEAD `052f78b`，分支末态）

- `cargo test --workspace --no-fail-fast` 单次运行内，`robit-feishu` 的两个 target：
  - `Running unittests src\lib.rs (…robit_feishu-0cf752e9ec4af16e.exe)` → `running 175 tests` → **`test result: ok. 175 passed; 0 failed; 0 ignored`**（`finished in 2.40s`）。
  - `Running unittests src\main.rs (…robit_feishu-ffb7c7b59fb06f4f.exe)` → `test result: ok. 0 passed; 0 failed`。
  - 上面 175 里含本目录的 vendored 测试；两个端到端用例在该次运行里逐条出现为 ok：`test fake_feishu::refused_apps_stop_instead_of_retrying ... ok`、`test fake_feishu::receives_acknowledges_pings_and_reconnects ... ok` ⇒ **本机 127.0.0.1 临时端口 bind 未被拒**（"测试：本地门禁"一节的 2026-12-10 结论复现）。
- `Doc-tests robit_feishu` 同一轮：`test result: ok. 0 passed; 0 failed; 1 ignored`。那个 **1 ignored 就是 delta 1**（```` ```no_run ```` → ```` ```ignore ````）在起作用；若它变成 `1 passed` 或报 `unresolved crate feishu_ws`，说明 delta 1 掉了，按 delta 1 重打。
- `cargo clippy --workspace --all-targets` 单次：exit **0**；本 crate 无告警归属（输出里 `robit-feishu` 只出现为 `Checking robit-feishu …`）。根 `Cargo.toml` 新登记的 `prost` / `webpki-roots` **没有**触发 `unused_workspace_dependencies`（该字符串在本次输出中匹配行数 = 0）——原因是二者确有 workspace 内消费者：`cargo tree -p robit-feishu -i prost` → `prost v0.14.6 └── robit-feishu`；`-i webpki-roots@1.0.12` → 直接消费者含 `robit-feishu`（`tls.rs`）。
- `cargo fmt -p robit-feishu -- --check` 单次：**exit 0**（含 vendored 目录，全部靠 `lib.rs` 的 `#[rustfmt::skip]` 护住；见"硬纪律"第 15-19 行）。`cargo fmt --all -- --check` 整仓 exit 1 属既有状态，本 crate 贡献 **0 个 hunk**（详见 `task-13-report.md` 的 fmt 差集表）。
- provider 合并复测：见上一节"复测（Task 13…）"表格，5 条命令各为单次输出。
- revendor 门禁单次：`pwsh -NoProfile -File tools/tests/revendor-package-table.ps1` → exit **0**，原样尾行 **`all assertions passed (0 skipped)`**（阶段 [1]–[6] 全 `ok`、零 SKIP ⇒ 重放比对**确实跑了**，不是该节末尾警告的"降级绿"）。跑完 `git status --porcelain` 只剩本次两份交付改动（`M` 本文件、`?? docs/robit-plan-feishu-smoke-checklist.md`），脚本没往仓库里落临时文件。
- revendor 门禁单次：`pwsh -File tools/tests/revendor-package-table.ps1` 的结果与原样尾行登记在 `task-13-report.md` B.7。

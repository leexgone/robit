# Vendored: weixin-agent

| 项 | 值 |
|---|---|
| 上游仓库 | https://github.com/SpenserCai/weixin-agent-sdk-rs (MIT, © 2026 Spenser Cai) |
| 基线 | tag/commit `b9332db`（= crates.io **0.3.0**，2026-08-13） |
| 导入日期 | 2026-12-02 |
| 许可证副本 | `crates/robit-wechat/vendor-licenses/weixin-agent-LICENSE` |
| 设计文档 | `docs/robit-rfc-weixin-agent-vendoring.md`（同步/回退 runbook 见其 §9） |

## Delta 清单（相对上游 0.3.0 的全部差异）

1. **typing API 增补**（= 上游 [PR #4](https://github.com/SpenserCai/weixin-agent-sdk-rs/pull/4)，fork 分支 `typing-client-api` @ `b87cabe`，随上游合并而消失）：
   - `WeixinClient::send_typing / cancel_typing`（client 级入口）
   - `MessageSender::set_typing` 共享内部实现；`MessageContext::send_typing/cancel_typing` 改为委托
   - `messaging::send::build_typing_request` 请求构造 + 2 个线格式单测
2. **路径重写**（vendoring 机械变换）：所有 `crate::` → `crate::weixin_agent::`；`lib.rs` → `mod.rs`（crate 级 lint 属性替换为 mod 级 allow 集，doc 头改写）。脚本从**第一条 `^(pub )?mod ` 行**起截取 body，因此上游 `lib.rs` 的 `//!` 模块文档块与 `#![warn(...)]` 等 crate 级属性一并丢弃——这是本包**故意**的规则（doc 头由脚本模板重写），与 `feishu-ws` 那条"保留上游文档块"的规则不同，两边不要互相"对齐"。
3. **依赖对齐**（manifest 层，见 robit-wechat/Cargo.toml）：reqwest 改用 workspace 的 `default-features=false + rustls`（上游 manifest 含 default-tls）+ 显式 `gzip`；base64 0.22 → workspace 0.23（所用 API 相同）。
4. **typing 端点日志降级**（robit 侧日志策略，revendor 后需重新套用）：`api/client.rs` **纯新增** `post_raw_traced`/`post_json_traced`（tracing 宏调用点要求 const level，无法参数化，故以孪生函数替代；上游 `post_raw`/`post_json` 零修改），`sendtyping` 与 `getconfig` 两个调用点改走 traced 变体——请求/响应日志 DEBUG → TRACE，10s 刷新节奏不再刷 DEBUG 日志；其余端点行为不变，失败路径（`log_transport_failure` 与上层熔断 warn）不受影响。
5. **出站单测的假服务器需先读请求**（`api/client.rs` 测试 `send_message_surfaces_server_ret_as_api_error`；robit 侧测试卫生修复，**只改测试、不改被测代码**，revendor 后需重新套用）：上游版本 `accept()` 后直接写响应并关闭（原注释 "No need to drain the request; reply and close."）：客户端还没把请求写完，服务端就已经应答并断开，二者形成竞态——hyper 侧报 `Canceled`/`UnexpectedMessage`，`send_message` 返回 `Error::Http`，响应体根本没进 `validate_send_message_response`，被测的 ret 映射因此从未执行（Windows 上稳定复现）。修法照抄本仓库既有 mock（`robit-agent/src/media.rs::spawn_http_server`）：读到 `\r\n\r\n` 再应答，随后 `shutdown()`；并把 `assert!(matches!(...))` 改为带实际值的 `assert!(..., "actual result: {got:?}")`。被测行为本身经证明无误：`send_message_rejects_non_zero_ret_with_errcode_and_msg` 等纯函数单测（同一映射）一直绿。
6. **文档示例 ```` ```rust,no_run ```` → ```` ```ignore ````**（`messaging/outbound_run.rs` 的 `OutboundRun` doc 块；纯文档层，不影响代码语义，revendor 后需重新套用）：doctest 编译成独立的 extern-crate 二进制，只看得见宿主 `robit_wechat` 的**公开** API，而本目录在 `crates/robit-wechat/src/lib.rs:19` 是 `pub(crate) mod weixin_agent`。原示例 `use weixin_agent::{MessageContext, Result, ToolCallStatus};` 报 E0432（不存在名为 `weixin_agent` 的 crate）；改写路径成 `use robit_wechat::weixin_agent::{...}` 亦不行，报 E0603（`module weixin_agent is private`，且 `ToolCallStatus` 未公开再导出）。要么把 vendored SDK 变成公开 API 面（违背本文件"纪律"与设计文档 §7 双轨纪律），要么把示例挪进单元测试（就不再是文档）。`ignore` 既不编译也不运行，保留上游原路径与原说明，`cargo test -p robit-wechat --doc` 显示 `1 ignored`（同法见 `crates/robit-feishu/src/feishu_ws/VENDOR.md` delta 1）。

## 上游文档的一处不完整（**记录，非代码 delta**）

上游 README 把服务端 `{"ret":-2,"errmsg":"prepare failed"}` 叙述为"突发发送触发反刷限制"，并给出 34s/18 条触发、170s/10 条安全的实测线。这条**作为突发阈值仍然可用**，但作为 `-2` 的成因说明是不完整的：

- iLink 协议文档把 `ret:-2` 列为**参数错误 / 检查请求体**，全表没有限流码（<https://www.wechatbot.dev/zh/protocol>）；
- 服务端用 `errmsg` 区分具体原因，`prepare failed` 的主因是出站携带的 `context_token` 已失效（该 peer 需再发一条入站才会刷新），与发送速率无关；
- 独立印证：NousResearch/hermes-agent [PR #80152](https://github.com/NousResearch/hermes-agent/pull/80152)（修 [#80125](https://github.com/NousResearch/hermes-agent/issues/80125)）与 robit 侧 2026-12-07 真机数据（token 龄 66h、当日首发、窗口占用 1/10 仍被拒，19 分钟后同 peer 3.2KB 秒过）。

因此 robit 在**自有层**（`crates/robit-wechat/src/platform.rs::classify_reject`）按 `errmsg` 分族，本目录代码**零修改**——不产生 delta，revendor 无冲突。上游若日后修正 README 或提供 `Error::Api` 的语义分级，可回收这段逻辑并删除本条。需求背景见 `docs/robit-rfc-outbound-error-families.md`。

## 纪律

- **禁止对 `src/weixin_agent/` 跑 `cargo fmt`**（包括 `cargo fmt --all`、`cargo fmt -p robit-wechat`、直接 `rustfmt` 单文件）。
  **`crates/robit-wechat/src/lib.rs` 里 `pub(crate) mod weixin_agent;` 上面那行 `#[rustfmt::skip]` 是唯一有效的守卫**——rustfmt 会递归护住该 `mod` 指向的所有子模块文件；`.rustfmt.toml` 里的 `exclude` **在 stable 下失效**（rustfmt 1.11.0-stable 只报 `Warning: Unknown configuration option \`exclude\`` 然后照常格式化），那行配置只是给未来 nightly 工具链的备注，不能作为防线。与 `crates/robit-feishu/src/feishu_ws/VENDOR.md` 同一条硬纪律。
  取证（2026-12-10）：加守卫**前** `cargo fmt -p robit-wechat -- --check` 报 65 处差异、涉及 16 个文件，其中 **10 个是本目录的 vendored 文件**（历史漂移：本树此前被 `cargo fmt` 扫过，import 顺序/换行已是新版 rustfmt 风格，与上游逐字保真冲突）；加守卫**后**本目录文件数归 **0**（余下差异全在 robit 自有文件，源于 rustfmt 1.11 默认 style edition 变更，属另一件事，本任务未动）。
  守卫有效性核验：`cargo fmt -p robit-wechat -- --check` 的报告里**不应**再出现 `src/weixin_agent/**` 任何文件名。若某天出现，说明守卫掉了——回退格式化产物，不要接受它。
- 本目录内**禁止**新增上游没有的功能；新需求先提上游 PR，合并后经 `tools/revendor.ps1 -Package wechat-agent` 同步。
- 上游 0.4.0（含 PR #4）发布到 crates.io 后，按设计文档 §9.2 回退到 registry 依赖并删除本目录。

## 重新同步（revendor）步骤

```powershell
# 1) 更新上游克隆：git -C E:\GitHub\weixin-agent-sdk-rs fetch --all --tags
# 2) 预演：pwsh -File tools/revendor.ps1 -Package wechat-agent -UpstreamRef <新tag或commit> -DryRun   # 只打印 5 步，不写文件（也不检出 clone）
#    运行：同上去掉 -DryRun（-Package 缺省即 wechat-agent；robit 侧 delta 用 -DeltaRef 指向 fork ref 的树）
#    （脚本会保留本 VENDOR.md：清空 src/weixin_agent/ 前把它备份到 %TEMP%、重建后原样
#      回位，字节与 mtime 不变——包括尚未提交的手工标注；也永不写 ../lib.rs 的 #[rustfmt::skip]）
# 3) 人工审阅 git diff，确认仅含 delta 清单所列差异（baseline 行按新 ref 更新即可，无需重写本文件）
# 4) cargo test -p robit-wechat（含上游随迁单测）
```

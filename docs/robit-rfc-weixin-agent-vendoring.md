# robit 设计文档 · weixin-agent 源码内嵌（vendoring 形态 B）

- **日期**：2026-12-02
- **版本基准**：robit **0.6.0**（`main` @ `535cd6f`）；`feat/wechat-typing` 分支 @ `bd7e137`（现为 `[patch.crates-io]` 指向本地 SDK 克隆的形态）
- **上游基线**：`weixin-agent` 0.3.0（crates.io / GitHub `SpenserCai/weixin-agent-sdk-rs` @ `b9332db`，MIT）+ 我们的 typing delta（fork 分支 `typing-client-api` @ `b87cabe` = 上游 [PR #4](https://github.com/SpenserCai/weixin-agent-sdk-rs/pull/4) 内容）
- **定位**：`docs/robit-rfc-bot-typing-design.md` §7（路径 B）的演进——把「feature 分支等上游」升级为「vendored 自包含、可立即合 main 发布」；PR #4 继续挂起，上游发版后按 §9.2 回退
- **决策依据**（2026-12-02 维护者确认）：①不切换 wechatbot（评估结论：-2 静默吞 + 无 Unknown 韧性 + TLS 栈冲突，见 wechatbot 评估记录）；②接受 vendoring；③选形态 B（内嵌模块，非独立 crate）——**robit-wechat 的 crates.io 发布链不中断，zimu 等库依赖下游零影响**

## 1. 目标与非目标

**目标**
1. robit-wechat 不再依赖 registry `weixin-agent`，协议层代码进入主仓库（含 typing delta），`feat/wechat-typing` 摆脱 `[patch.crates-io]` 与邻居目录依赖，可合入 main。
2. 发布链完整保留：robit-wechat 0.6.x 继续正常发布 crates.io 与三平台二进制（vendored 期间与之后都不需要 skip 任何 job）。
3. MIT 合规落地（声明保留 + 来源可溯 + license 字段正确）。
4. 上游 0.4.0 合并发布后的回退是十分钟级机械操作。

**非目标**
- 不改 robit-wechat 公开 API（`WechatPlatformAdapter`/`WechatConfig` 签名逐位不变）。
- 不借 vendoring 之机重构协议层代码（vendored 目录与上游保持可 diff 的最小距离；robit 侧改进一律走上游 PR）。
- 不动 chatbot 层、QQ/飞书、以及任何 typing 生命周期语义（设计文档 v2 的 F1-F4/M1-M4 照旧）。
- 不迁移上游 examples/（e2e 探针流程继续用 SDK 克隆仓库，不进 robit）。

## 2. 形态 B 的结构定义

```
crates/robit-wechat/
├── Cargo.toml                  # 删 weixin-agent 依赖；+新增协议层依赖；license 覆写
├── src/
│   ├── lib.rs                  # + `pub(crate) mod weixin_agent;`
│   ├── typing.rs               # 已有；SdkTyping 引用改 crate::weixin_agent
│   ├── platform.rs / login.rs / state.rs / main.rs
│   └── weixin_agent/           # ★ vendored 目录（上游 src/ 全镜像）
│       ├── mod.rs              # ← 上游 lib.rs（裁剪，见 §3.2）
│       ├── api/  cdn/  media/  messaging/  monitor/
│       ├── qr_login/  client.rs  config.rs  error.rs  types.rs  util/
│       └── VENDOR.md           # 来源、基线、delta、同步/回退 runbook 指针
└── vendor-licenses/
    └── weixin-agent-LICENSE    # 上游 MIT LICENSE 原样拷贝
```

- 模块可见性 `pub(crate) mod weixin_agent;`——**不进 robit-wechat 公开面**。核查过无泄漏：`WechatConfig::sdk_config` 返回的上游 `WeixinConfig` 仅内部使用（platform.rs 私用）、`impl MessageHandler for WechatHandlerBridge` 的 trait 只出现在私有类型的 impl 块、错误出参统一为 `AgentError`。
- `Cargo.toml.orig` 信息并入 VENDOR.md；上游 `[[example]]`/dev-dependencies 不带入。

## 3. 代码迁移规则（机械、可复审）

### 3.1 路径重写（唯一语义性修改类别）

| 模式 | 规则 | 依据 |
|---|---|---|
| 上游源码内 `use crate::xxx` / `crate::xxx::` 路径 | 前缀改为 `crate::weixin_agent::`（正则 `\bcrate::` → `crate::weixin_agent::`，仅作用于 `src/weixin_agent/` 目录） | 全部 128 处内部引用均为 `crate::` 根（已 grep 核实，无 `weixin_agent::` 自引用） |
| robit 侧（platform.rs/typing.rs/login.rs 等）`weixin_agent::` | 改 `crate::weixin_agent::` | 当前直接引用点集中在三个文件 |
| `pub(crate)` / `pub` 可见性标记 | **不动** | 语义从「上游 crate 内部」扩大为「robit-wechat 内部」，仍在私有 mod 之下，无公开泄漏面；避免逐文件审查 |
| doc 示例中的 `` ```rust,no_run `` 代码块 | 保留不改（doc 不编译） | 上游 lib.rs/client.rs 各 1 处 |
| `#[cfg(test)]` mod（随迁的上游单测，118 个） | 随 §3.1 规则改写后保留运行 | 上游测试即 vendored 行为回归钉 |

### 3.2 mod.rs（原 lib.rs）处理

上游 crate 级属性 `#![warn(clippy::pedantic)]` + 3 条 allow → mod.rs 头部改为：

```rust
//! Vendored from weixin-agent 0.3.0 (MIT) — see VENDOR.md. Do NOT edit beyond
//! the recorded deltas; upstream improvements go via crates.io + §9 runbook.
#![allow(dead_code, unused_imports)]        // vendored 全量镜像，robit 未必用满
#![allow(clippy::all, clippy::pedantic, clippy::missing_errors_doc)]
```

（vendored 代码的 lint 目标从"优雅"变为"忠实"；显式 allow 优于逐条修复造成与上游 diff 扩大。）

### 3.3 edition 适配（唯一潜在真风险）

上游 `edition = "2024"`，vendored 代码将按 robit-wechat 的 **edition 2021** 编译。已知差异与本例评估：
- **RPIT 生命周期捕获**（2024 捕获所有参数生命周期，2021 仅首参）：上游 4.3k 行中公开面以 `async fn` 为主，返回 `impl Future` 的函数 grep 为零——预计无触发点；若编译报 lifetime 错，按最小改动加显式 `+ Captures<'a>`/`'a`，并记入 VENDOR.md delta 清单。
- `gen` 等 2024 新关键字、unsafe-blocks 属性：上游无使用。
- **验收锚**：`cargo test -p robit-wechat` 需包含全部 118 个上游随迁测试通过——edition 差异若有语义影响必然在此暴露。

## 4. 依赖治理（robit-wechat / workspace）

上游 manifest（已读）→ 映射表：

| 上游依赖 | 处置 | 说明 |
|---|---|---|
| tokio（macros/fs/time/rt） | `workspace = true` | workspace tokio 已含全部所需 feature |
| reqwest 0.13（**含 default-tls** + rustls/json/gzip） | `reqwest = { workspace = true, features = ["gzip"] }` | workspace 声明是 `default-features=false + rustls`——**净收益：vendored 后依赖树不再并入 default-tls（openssl/schannel）**，与 workspace rustls 铁律归一；gzip 显式补上（上游响应解压依赖）。记 delta：与上游唯一依赖面差异，VENDOR.md 说明 |
| serde / serde_json / tracing / async-trait / thiserror / tokio-util / base64 | `workspace = true` | base64：上游 0.22、workspace 0.23；用到的 API（`engine::general_purpose::STANDARD` + `Engine` trait）两版本一致，统一 0.23（fallback：若编译异常则 wechat 局部引 0.22，双版本共存合法但记录在案） |
| serde_repr / aes / ecb / cipher / md-5 / rand 0.9 / dashmap 6 / url 2 / urlencoding 2 | **workspace 新登记**（版本照上游），各 crate `workspace = true` | 全部只被 robit-wechat 用（qrcode 已是 wechat 直接依赖，保持） |

- 净效果：`cargo tree -p robit-wechat` 不再出现 `weixin-agent`；单 reqwest/单 base64；rand 首次进 workspace（上游 0.9 API `rand::rng()` 钉 0.9）。
- `[workspace.dependencies]` 登记 ≠ 发版 bump 清单（CLAUDE.md 三处流程不受影响——外部依赖不随 robit 版本 bump）。

## 5. 许可合规落位

1. `crates/robit-wechat/vendor-licenses/weixin-agent-LICENSE`：上游 MIT 全文原样。
2. `src/weixin_agent/VENDOR.md`：上游仓库 URL、基线 tag/commit（0.3.0 @ `b9332db`）、**delta 清单**（typing API b87cabe 的文件级摘要 + §3.1 路径重写 + §4 reqwest 特性差异）、导入日期、同步/回退 runbook 指针。
3. robit-wechat `Cargo.toml`：`license = "Apache-2.0 AND MIT"`（覆盖 workspace 的 Apache-2.0；同包混合许可的正确 SPDX 表达）。
4. 每个 vendored 源文件头部**不加**额外声明（上游文件本无逐文件版权头，LICENSE+NOTICE 模式即符合 MIT 的"保留声明"要求；VENDOR.md 提供"实质部分"溯源）。
5. zimu 分发 robit 产物：MIT 声明随 robit 仓库/包传递即合规；无 zimu 侧动作。

## 6. 工具链卫生

- `.rustfmt.toml`（新建）：`exclude = ["crates/robit-wechat/src/weixin_agent"]`——vendored 代码永不被本地 rustfmt 重排，保证与上游 diff 干净。
- clippy 豁免见 §3.2（mod 级 attrs，无需配置文件）。
- `.gitattributes`：`crates/robit-wechat/src/weixin_agent/** linguist-generated=true`（GitHub 统计/PR diff 折叠，不强制折叠仍可审）。
- CI：release.yml 无需改动（无新增 job；publish-crates 全链保留 robit-wechat）。

## 7. 发布链与分支策略

1. **改动全在 `feat/wechat-typing` 分支**：删 `[patch.crates-io]` → 落 vendored 目录与依赖治理 → 修 import/测试。本地克隆 `E:\GitHub\weixin-agent-sdk-rs` 退为"上游同步工具仓"。
2. 验证通过后**合 main**（typing 缺省开——真机探针已定案阳性，见 typing 设计 §11.1；vendored 协议层与上游 0.3.0 等价 + typing 纯增补）。
3. 发版（0.6.1 或并入下个计划版本）：publish-crates 正常——robit-wechat 无任何非 registry 依赖。
4. **双轨纪律**：上游 PR #4 继续等待；**vendored 内禁止新增上游没有的功能**（typing delta 是唯一例外且已有 PR 在途），新需求一律先上游后同步。

## 8. 对下游（zimu）的影响结论

| 维度 | 影响 |
|---|---|
| robit-wechat 公开 API / 构造 / 错误语义 | 零变化（`AgentError` 面、`is_anti_flood`/`-2`/`-14` 类型化、SendLimiter 全保留） |
| crates.io 版本可用性 | 无中断（形态 B 的核心动机） |
| 运行时行为 | typing 关 = 逐位一致；typing 开 = 新增 sendtyping 调用（独立端点，不占反刷预算；`-2` 联动按探针结论） |
| state 文件 / 重扫码 | 不需要（协议同源，wechat-state.json 格式不变） |
| 依赖树 | 少一个外部 crate；reqwest TLS 栈统一（若上游构建此前带入 default-tls，则 zimu 二进制反而更干净） |
| 合规 | 无 zimu 侧动作（§5.5） |

## 9. Runbook

### 9.1 上游 0.3.x 修复的同步（若上游发 patch 版）

`git -C E:\GitHub\weixin-agent-sdk-rs fetch && diff v0.3.0..<新tag> src/` → 逐文件套入 vendored 目录 → 重跑 §3.1 路径重写（脚本：`scripts/revendor.ps1`，随本设计落地，固化三步：复制、`crate::` 前缀 sed、diff 报告）→ 全量测试。

### 9.2 回退（上游 0.4.0 发布到 crates.io 后，十分钟级）

1. 删 `src/weixin_agent/` 与 `vendor-licenses/`，还原 robit-wechat `license` 字段；
2. 依赖行改回 `weixin-agent = "0.4"`（workspace 登记处 bump，与内部 crate 三处流程无关）；
3. import 前缀还原（与 §3.1 反向 sed）；
4. `cargo check` + 全测试 + publish dry-run；
5. CHANGELOG 记「vendored 临时态结束」，VENDOR.md 归档至 docs/。

### 9.3 长期滞留（上游 >3 个月无响应）

维持 vendored 不视为负债（PR #4 + 每季度复查一次上游状态；协议演进服务端变化时 vendored 改起来反而更快）。

## 10. 验收标准

1. `cargo check/test --workspace`：chatbot 132 / qq 21 / wechat **28 + 上游随迁 118** 全绿。
2. `cargo publish --dry-run -p robit-wechat` 通过（无 path/git 依赖）。
3. `cargo tree -p robit-wechat`：无 `weixin-agent`；reqwest/base64 各单版本；无 native-tls/openssl 进入依赖树。
4. `cargo clippy --workspace --all-targets`：vendored 目录零告警输出（allow 生效）、robit 自有代码不劣于基线。
5. 行为等价钉：typing 关状态下，platform.rs 既有单测（-2 类型化、peer 解析、配置解析）逐位通过。
6. VENDOR.md / LICENSE / license 字段三项齐备（人工检查）。
7. git diff 审查：vendored 目录除 §3 规则列明的重写外无人为改动（`revendor.ps1` 的 diff 报告为零意外）。

## 11. 风险表

| 风险 | 缓解 |
|---|---|
| edition 2024→2021 语义差 | §3.3 评估无触发点 + 118 上游测试回归钉；出现即显式修 + 记录 |
| base64 0.22→0.23 API 漂移 | 用点已核对一致；fallback 局部锁 0.22 |
| reqwest gzip/解压行为差异 | 显式补 gzip feature；真机冒烟（收发消息/媒体一轮） |
| 上游后续 diverge（我们等 PR、上游改了 sendtyping 周边） | §9.1 季度同步 runbook；VENDOR.md delta 清单使合并冲突可见 |
| vendored 被顺手改坏（生态惯性） | §7.4 单源纪律 + revendor diff 报告入 PR 检查 |
| 依赖树新增 9 crate 的攻击面 | 全部为上游既有传递依赖（此前经 weixin-agent 引入），实际增量≈0；Cargo.lock diff 审查 |

## 12. 实施步骤（PR 内提交切分）

1. **提交 1 — 镜像导入**：上游 0.3.0 src 全量复制入 `src/weixin_agent/` + mod.rs 裁剪 + §3.1 路径重写 + LICENSE/VENDOR.md + `.rustfmt.toml`/`.gitattributes`；依赖治理（§4 新增登记）。此提交后 vendored 可独立编译（robit-wechat 仍依赖 registry weixin-agent——短暂共存，`cargo tree` 允许双源，验证 vendored 自身）。
2. **提交 2 — 切换**：robit-wechat 删 registry 依赖，import 全量替换（platform/login/typing + tests）；`[patch.crates-io]` 删除；全测试绿。
3. **提交 3 — 验证与文档**：§10 验收项逐条跑（含 publish dry-run、cargo tree 断言）；CLAUDE.md（robit-wechat 行 + 技术选型"微信协议 SDK"行更新为 vendored 说明）、CHANGELOG（Unreleased：`robit-wechat 协议层内嵌 weixin-agent 0.3.0+typing（MIT，见 VENDOR.md），发布链不变`）。
4. 分支合 main 由维护者决定时点（默认关保证合并即安全）。

预估工作量：提交 1-2 为机械操作 + 回归，1 天内；主要耗时在编译排错（edition/依赖，预期少量）与全量测试。

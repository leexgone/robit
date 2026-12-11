# robit-feishu 飞书 Bot 前端 · 设计文档

> 状态：**待批准**（已含 builder-check 与官方文档核查两轮修订）
> 日期：2026-12-08
> Related: [[PlatformAdapter trait]] · [[robit-chatbot]] · [[robit-qq]] · [[robit-wechat]] · [[weixin-agent vendoring RFC]]
> 取证材料：本机临时归档 `%TEMP%\robit-feishu-spike-2026-12-08\`（**非仓库内容，仅本机存在**：spike-A/B/C/D/G/H 的 Cargo.toml 与已编译通过胶水代码、`cargo check` 日志、`logs/dep-analysis.csv`、`logs/timings.csv`、`vendor-src/` 上游源码副本；下表结论的证据均已摘要进本文档）
> 修订记录：
> - r1 初稿（含三条路线评估）
> - r2 builder-check 采纳 B1–B13（§6.8 触点补漏、revendor 脚本真实形态、edition delta、算术口径）
> - r3 官方文档核查：**删除**"长连接收不到卡片回调"这一错误论据（官方支持，改为范围判断）；幂等键改 `header.event_id`；C4 的"14 天"归属修正到 PATCH；补"至少一次投递 + 重投最多 4 次"、"集群模式不广播"、"post 消息的 `md` 标签也能渲染表格"等官方口径

---

## 1. 意图与背景（为什么做）

`robit` 已有两个消息平台前端的同构范式：`robit-chatbot` 提供平台无关的多会话 Bot 基座（会话路由、工具确认、出站投影、优雅关停），`robit-qq` 与 `robit-wechat` 各自只实现 `PlatformAdapter` 的协议层并产出独立二进制。飞书在仓库里**只有预留位、零实现**：

- [PlatformCaps::feishu()](../crates/robit-chatbot/src/adapter.rs#L181-L197) / [MarkdownFeatures::feishu()](../crates/robit-chatbot/src/adapter.rs#L128-L145)（已声明 "reserved for future use"）
- `sessions.source = "feishu"` 的归档读写已有测试覆盖（[storage.rs:1814-1865](../crates/robit-agent/src/storage.rs#L1814-L1865)）
- [roadmap §多平台接入](roadmap.md#L105) 的待办项

目标：新增 `crates/robit-feishu`，实现 `PlatformAdapter`，产出 `robit-feishu` 二进制，让飞书单聊/群聊成为 robit Agent 的一个宿主，**形态与 qq/wechat 同构**。

为什么优先社区组件（本次评估的原始诉求）：飞书真正难写对的是**长连接协议**（protobuf 分帧 + 每事件 ACK + 分片重组 + 按服务端参数重连），而飞书官方只维护 Go/Java/Python/Node SDK，Rust 侧全是社区实现。评估结论见 §4–§5。

## 2. 目标 / 非目标 / 反目标

### 目标

| 编号 | 目标 | 验收 |
|---|---|---|
| G1 | 无公网地址接入：飞书**长连接**收事件 | 内网机器起 `robit-feishu`，飞书里发消息/@机器人能得到回复 |
| G2 | 流式近似体验：一个回合的回复是**一条消息在增长** | 多工具回合全程只见一条卡片，内容单调变长，终态等于完整回复 |
| G3 | Markdown 真实呈现（表格、代码块、加粗、链接、标题） | 模型输出的表格在飞书里是表格而非竖线文本 |
| G4 | 入站媒体落盘交给 Agent；出站图片/文件可发送 | 发图能被识别（配 `read_image` 出文字描述）；`send_file` 能推文件 |
| G5 | 事件幂等：飞书"至少一次"投递不产生重复回合 | 单测：同一 `event_id` 重复投递只出一个回合输入 |
| G6 | 与 qq/wechat 同构：同样的 main 骨架、同样的接线点、同样的发版产物 | §6.8 触点清单逐项落地 |
| G7 | 关停可控：`Ctrl+C`/SIGTERM 走 `CancellationToken` + `spawn_shutdown_watch` | 一次优雅、二次强退（与 robit-qq 一致） |

### 非目标

- **不做卡片按钮式工具确认**（`card.action.trigger`）。
  理由（r3 修订，替换原错误论据）：**官方明确支持长连接接收新版卡片回传交互**（仅"卡片回传交互（旧）"`card.action.trigger_v1` 不支持长连接），所以按钮在无公网形态下**技术可行**——不做它是**范围判断而非约束**：`robit-chatbot` 的 Confirmer 是关键字语义（内联回复 确认/取消 + 超时），按钮要新增卡片按钮 schema、回调→Confirmer 桥接、3 秒内响应（超时用回调 `token` 延时更新，有效期 30 分钟/最多 2 次），是一条独立的能力线。**已登记为快速跟进项**（§7 之后），且 `docs/architecture.md` 里"确认方式：消息卡片按钮"的既有描述在本次仍不改（改为"内联关键字（卡片按钮为后续）"）。
  另需真机确认一件事（社区 crate 与官方 Go SDK 源码都在 `type != "event"` 时**不分发也不 ACK**，而官方又称卡片回传走长连接）：卡片回传帧在 WS 上的 `type` 头取值。详见 §8-7。
- **不引入 CardKit 流式更新卡片**（`cardkit/v1` 打字机接口）。本期"流式"= 整卡替换式编辑（`PATCH`，单条消息 5 QPS）。
- **不做飞书其余 API 面**（群管理、云文档、多维表格…）：只用 `im/v1` + `auth/v3`。
- **不改 `ChatbotManager` 的会话/命令/确认逻辑**，不新增 `PlatformAdapter` trait 方法。
- **不做多实例外的凭据托管**：`app_secret` 走 `config.toml` + `${ENV_VAR}`。

### 反目标（做成了也不算成功）

- 引入与 robit 并行的第二套 HTTP 栈或第二套 TLS 后端，只为"少写 300 行"。
- 把飞书全家桶 SDK（56+ 服务模块）拖进 bot 二进制，让 `cargo check` 时间翻倍。
- 为 Markdown 把一条回复拆成多条消息（飞书有编辑能力，拆分是倒退）。
- 在 vendored 目录里写 robit 业务逻辑，导致下次 revendor 冲突。

## 3. 约束（官方口径，均已核实到文档页）

| 编号 | 约束 | 出处 |
|---|---|---|
| C1 | 长连接**仅企业自建应用**支持；每应用**最多 50 条连接**；推送为**集群模式不广播**（同 app 多实例只有一个 client 收到事件）→ **同一 app_id 不得并行跑两个 robit-feishu** | [使用长连接接收事件](https://open.feishu.cn/document/server-docs/event-subscription-guide/event-subscription-configure-/request-url-configuration-case) |
| C2 | 收到事件须 **3 秒内处理完且不抛异常**，否则触发重推；重推节奏 **15s / 5min / 1h / 6h，最多 4 次**；且**成功也可能重发**（至少一次语义），幂等键是 **`header.event_id`**（1.0 事件用 `uuid`） | [事件概述](https://open.feishu.cn/document/server-docs/event-subscription-guide/overview) |
| C3 | 建连：`POST {domain}/callback/ws/endpoint`（**无 `/open-apis` 前缀**），请求体 `{"AppID","AppSecret"}` 首字母大写；响应 `data.URL` + `data.ClientConfig{ReconnectCount,ReconnectInterval,ReconnectNonce,PingInterval}`（秒；负数=无限）。无公开接口文档页，权威来源为官方 Go SDK 源码 | [oapi-sdk-go ws/model.go](https://raw.githubusercontent.com/larksuite/oapi-sdk-go/master/ws/model.go)、[ws/const.go](https://raw.githubusercontent.com/larksuite/oapi-sdk-go/master/ws/const.go) |
| C4 | **卡片回调在长连接上是被官方支持的**（新版 `card.action.trigger`；旧版 `card.action.trigger_v1` 不支持）；回调需 3 秒内 HTTP 200，超时可用回调 `token` 延时更新（30 分钟 / 最多 2 次） | [使用长连接接收回调](https://open.feishu.cn/document/event-subscription-guide/callback-subscription/step-1-choose-a-subscription-mode/configure-callback-request-address)、[处理卡片回调](https://open.feishu.cn/document/uAjLw4CM/ukzMukzMukzM/feishu-cards/handle-card-callbacks) |
| C5 | `msg_type=text` **不渲染 Markdown**；但**富文本 `post` 消息的 `md` 标签支持 CommonMark 0.31 + GFM（含表格、任务列表、删除线、自动链接）**；卡片 JSON 2.0 的 `markdown` 组件支持除 HTMLBlock 外几乎所有标准语法（含表格，单组件内 ≤4 张表、除表头外每表最多 5 行分页） | [发送消息内容结构](https://open.feishu.cn/document/server-docs/im-v1/message-content-description/create_json)、[富文本（Markdown）JSON 2.0](https://open.feishu.cn/document/feishu-cards/card-json-v2-components/content-components/rich-text) |
| C6 | **体积**：请求体 ≤150KB（text）/ ≤30KB（卡片与富文本），单位**字节**，按**渲染后消息体**计（样式标签与 `template_id` 数据都计入，"实际消息体长度会大于输入的请求体长度"）；超限 `400 / 230025`。卡片 JSON 2.0 另有**单卡 ≤200 元素**（`300305`）与"转换后 ≤100KB"（`100000`） | [发送消息](https://open.feishu.cn/document/server-docs/im-v1/message/create)、[卡片 JSON 2.0 结构](https://open.feishu.cn/document/uAjLw4CM/ukzMukzMukzM/feishu-cards/card-json-v2-structure) |
| C7 | **编辑**：`PUT`（text/post）——最多 **20 次**（`230072`）、仅自己发的消息（`230071`）、时限由**企业管理员设定**（`230075`，**不是固定 14 天**）；`PATCH`（卡片）——仅 **14 天**内发送的消息（`230031`）、**单条消息 5 QPS**、需 `config.update_multi=true`（JSON 2.0 里仍是顶层 `config.update_multi`，默认 true 且仅允许 true）。体积上限与发送一致 | [编辑消息 PUT](https://open.feishu.cn/document/server-docs/im-v1/message/update)、[更新卡片 PATCH](https://open.feishu.cn/document/server-docs/im-v1/message-card/patch) |
| C8 | **频控**：`im/v1/messages` 接口级 1000 次/分、50 次/秒（**每 API × 每应用 × 每租户**）；向**同一用户 5 QPS**、向**同一群组为群内机器人共享 5 QPS**、**单卡片更新 5 QPS**；触发时 HTTP **429**（部分旧接口 400），码 `99991400` / `11232` / im 侧 `230020`；响应头 `x-ogw-ratelimit-reset` 给出恢复周期；**消息域不支持申请提频** | [频控策略](https://open.feishu.cn/document/ukTMukTMukTM/uUzN04SN3QjL1cDN)、[发送消息](https://open.feishu.cn/document/server-docs/im-v1/message/create) |
| C9 | 出站必须走 `prepare_outbound`（内容投影 + 长度闸门），这是 `PlatformAdapter` 契约；而 `ChatbotFrontend::flush_buffer` 每次 flush **`mem::take` 清空缓冲**——编辑型平台因此只会显示"自上次 flush 以来的新增片段" | [adapter.rs:343-371](../crates/robit-chatbot/src/adapter.rs#L343-L371)、[frontend.rs:304-362](../crates/robit-chatbot/src/frontend.rs#L304-L362) |
| C10 | 长度闸门按 **`chars().count()`** 判定，而飞书限额是**字节**，且文本要穿**两层 JSON 字符串**（卡片 JSON 的 `content` 字段 → 请求体的 `content` 字符串字段，`"` `\` 换行二次转义膨胀） | [outbound.rs:119/153/170](../crates/robit-chatbot/src/outbound.rs#L108-L204) |
| C11 | 入站媒体必须由适配器自己下载并填 `local_path`（飞书资源下载要带 `Authorization`，且要求**机器人在该会话内**，否则 `234004`）；manager 见到 `local_path` 会跳过通用 URL 下载 | [manager.rs:504-533](../crates/robit-chatbot/src/manager.rs#L504-L533)、[获取消息中的资源文件](https://open.feishu.cn/document/server-docs/im-v1/message/get-2) |
| C12 | 媒体额度：图片上传 ≤**10MB**（非 GIF ≤12000×12000，GIF ≤2000×2000，不支持 0 字节）；文件上传 ≤**30MB**，`file_name` **必填**，`file_type ∈ {opus,mp4,pdf,doc,xls,ppt,stream}`；下载 `type` **必填**（image/file），非 Range 仅 <100MB，`file_key` 必须是 bot 自己上传的（否则 `230017`） | [上传图片](https://open.feishu.cn/document/server-docs/im-v1/image/create)、[上传文件](https://open.feishu.cn/document/server-docs/im-v1/file/create)、[获取消息中的资源文件](https://open.feishu.cn/document/server-docs/im-v1/message/get-2) |
| C13 | `PlatformCaps` 是 `#[non_exhaustive]`（加字段非破坏），但改既有构造器取值是**行为变更**需进 CHANGELOG；且 `T::capabilities()` 是 **associated fn（无 self）**，`ChatbotManager::new` 只在构造时取一次快照存进 bridge → **caps 只能按类型定，运行期切不了** | [CHANGELOG 0.6.0 提示](../CHANGELOG.md#L208)、[adapter.rs:335](../crates/robit-chatbot/src/adapter.rs#L335)、[manager.rs:187](../crates/robit-chatbot/src/manager.rs#L187) |
| C14 | 发版按 `release.yml` 的 `CRATES=(...)` 依赖序发布 + 三平台矩阵（linux-x86_64 / windows-x86_64 / macos-**aarch64**）；第三方依赖登记在根 `[workspace.dependencies]`；vendored 协议层需 `VENDOR.md` + `vendor-licenses/` + `tools/revendor.ps1` + `.rustfmt.toml` exclude | [release.yml:48-56](../.github/workflows/release.yml#L48-L56)、CLAUDE.md、robit-wechat 范式 |
| C15 | 本机/CI 工具链 rustc 1.100（本地）；**无 `protoc` 依赖**的组件才可上 CI（spike-C 实测 `larkoapi` 无 protoc 直接编译失败） | spike 实测 |

## 4. 方案选择（已定，用户确认）

| 方案 | 做法 | 取舍 |
|---|---|---|
| **C（选定）** | **vendored `feishu-ws`（659 行）作长连接协议层** + 自写 `im/v1` REST（约 250–350 行，用 robit 现有 reqwest 0.13） | ✅ 零依赖冲突、零编译代价、协议代码在树内可控可改、与 robit-wechat 同构 / ⚠️ 多养 659 行 vendored 源码 + 1 行 edition delta |
| B | `feishu-ws` 作 registry 依赖 + 同一批自写 REST | ✅ 零重复、白拿上游修复 / ⚠️ bot 唯一入站命脉挂在 1 commit / 0 star / 无 release 的新作者 crate；锁 edition 2024 |
| A | 整套 `larksuite-oapi-sdk-rs` | ✅ 最省事（`ChannelMessaging` 与 `PlatformAdapter` 近乎 1:1） / ⚠️ **+132.9s 冷编译 / +109 crate / 17 项重复依赖**、自带 aioduct 第二套 HTTP、两套 crypto、MSRV 抬到 1.95 |

决定性理由：① 用户已定"与 qq/wechat 同构"，两个既有平台的协议层都在树内，A 会让三个 bot crate 形态分裂；② C 的可行性是**实测**而非推断——把 `feishu-ws` 原包在本仓库 edition 2021 下编译，唯一障碍是 1 处 let-chain（`client.rs:422`），改成嵌套 `if let` 后它自带 8 个测试全过（含分片重组逐字节校验、ACK 帧体、重连状态序列、关停返回 `Ok`）；③ A 的"省事"被高估：`PlatformCaps`、投影、会话归档这些无论如何都要自己接。

被排除的第四种（全手写长连接）：`feishu-ws` 实现干净（非测试代码零 `unwrap/panic!/todo!`、分片带 5s TTL、握手错误码分族、pong 调参会生效），重写的唯一收益是少一份 VENDOR.md，风险是把已测过的边角重新踩一遍。

## 5. 社区组件评估结论（取证）

### 5.1 候选横向对比

| | **feishu-ws 0.1.0** | larksuite-oapi-sdk-rs 0.3.14 | openlark 0.22.0 | larkoapi 0.5.2 |
|---|---|---|---|---|
| 定位 | 只做长连接 | 官方 Go SDK 语义完整移植 | 企业级全 API 面 | 轻量 bot 客户端 |
| 长连接六件事 | endpoint 引导 / 分帧 / ping / pong 调参 / ACK / 分片+TTL / 按服务端参数重连 / 优雅关停 **全有**；无去重 | **全有** + 生命周期回调 + `close_and_wait`；无去重 | 会话层最讲究（panic 隔离、有界队列反压、重复 seq 不虚增）**但完全不实现重连**（`client.rs:161-169` 明示 #421） | 有基础循环；**pong 调参是死代码**、**分片缓存永不回收**、**无关停**、无永久错误分类、主循环有 `.expect`；**自带去重** |
| IM REST | ❌ 无 | ✅✅ 56+ 模块 | ✅ 齐全 | ⚠️ 无 file 上传、无媒体下载 |
| 依赖代价（对 robit 基线） | **+25 crate / +0.6s**；1 项同名异版本（`windows-link@0.101.0`，空平台 crate） | +109 crate / **+132.9s** / 17 冲突 | +78 crate / +18.8s / 15 冲突 | +76 crate / 16 冲突（含 **reqwest 0.12 与 robit 0.13 并存**） |
| license | **MIT OR Apache-2.0**（包内两份 LICENSE 齐全） | MIT | Apache-2.0 | MIT |
| MSRV / edition | 1.85 / 2024 | **1.95** / 2024 | 1.88 / 2024 | 未声明 / 2024 |
| protoc | 不需要 | 不需要 | 不需要 | ❌ **需要** → 违反 C15 |
| 活跃度 | 1 commit / 0 star / 无 release / 2026-10-29 建仓，作者新号 | 13 star，节奏快，仍在修 ws | 117 star / 31 fork，持续维护，但 v0.22 含 **Breaking**、flat 再导出已 `#[deprecated]` | 0 star，最后 commit 2026-06-17（stale） |
| 实测 `cargo check` | PASS（154.4s vs 基线 153.8s） | PASS（286.7s） | PASS（172.6s） | 无 protoc **FAIL**；装 protoc 后 PASS |

两处对 README 自述的纠正：① `openlark` README 说"WebSocket 功能完善中"**已过时**，其 `ws_client` 约 3700 行带约 2000 行行为测试，真正缺的只有**重连**；② `feishu-ws` 丢弃非 `event` 帧是**有意对齐官方 SDK**（且见 §3-C4 的存疑：官方 Go SDK 同样在 `type != event` 时不分发，而卡片回传据官方文档是走长连接的——需真机抓帧确认，§8-7）。

### 5.2 结论

- **长连接**：`feishu-ws`，**vendored** 进 `crates/robit-feishu/src/feishu_ws/`（`pub(crate)`）。
- **出站 REST + token**：自写，用 workspace 现有 `reqwest 0.13`（rustls）——robit-qq 已有同构代码（token 缓存 + multipart + 错误映射）。
- **全家桶 SDK 一律不用**：为一个 `im/v1` 子集吞 56+ 模块，代价（编译时长、依赖面、MSRV 地板）与收益（少写约 300 行）不成比例。

## 6. 设计

### 6.1 crate 形态

```
crates/robit-feishu/
├── Cargo.toml              # [[bin]] name = "robit-feishu"
│                           # license = "Apache-2.0 AND (MIT OR Apache-2.0)"（SPDX 必须准确，cargo publish 校验）
│                           # description/readme/keywords/categories 照 robit-wechat 补齐
├── src/
│   ├── main.rs             # 与 robit-qq/src/main.rs 同骨架
│   ├── lib.rs              # pub 导出 FeishuConfig / FeishuPlatformAdapter；
│   │                       # #[cfg(test)] mod fake_feishu;  ← vendored 自带的端到端测试落这里
│   │                       # pub(crate) mod feishu_ws;      ← vendored 层，不进公开 API
│   ├── platform.rs         # FeishuPlatformAdapter: impl PlatformAdapter + 事件映射 + 去重 + 频控
│   ├── protocol.rs         # 请求/响应结构体 + URL 常量 + 卡片 JSON 组装 + 字节复核
│   ├── token.rs            # tenant_access_token 缓存与刷新
│   ├── feishu_ws/          # vendored feishu-ws 0.1.0（client/frame/error/tls/mod.rs）
│   │   └── VENDOR.md       # 基线 0.1.0 + delta 清单 + revendor runbook
│   └── fake_feishu.rs      # 上游 tests/fake_feishu.rs 迁入，import 改 crate::feishu_ws::
└── vendor-licenses/
    └── feishu-ws-LICENSE-{MIT,APACHE}
```

`main.rs` 逐条对齐 robit-qq（r2 补：skill 装配链，否则 `ChatbotManager::new` 缺参编译不过）：
`clap`（`--workdir/-w`、`--global-storage`）→ `DirectoryLock::acquire(working_dir, "robit-feishu")` → `load_config` → `init_logging(config.app, "robit_feishu", &working_dir, &[])` → `LlmClient::from_config` → `load_all_skills` → `filter_skills_by_config` → `SkillRegistry::new(.., &["read","bash","write","edit"])` → `create_tools_from_config` → `register(SendFileTool)` → `log_skill_errors` → `FeishuConfig::from_config` → `FeishuPlatformAdapter::connect(cfg, CancellationToken)` → `ChatbotManager::new(...)` → `spawn_shutdown_watch` → `manager.run(shutdown)` → 收尾 `sleep(200ms)`。

### 6.2 入站（长连接）

- `feishu_ws::Client::run(handler, shutdown future)`；`Handler::on_event` 是**同步 fn**，ACK 在它返回后才发——handler 体内**只做通道投递，绝不 await**（C2 的 3s 窗口）。
- **投递通道：`mpsc::unbounded_channel`**（用户裁定，取代 r1 的"有界 + 满则丢"）。理由：`Handler` 返回 `()` 无失败通道，`feishu-ws` 在 handler 返回后**无条件**回 `{"code":200}`，所以有界队列满时的丢弃=已 ACK=**永久丢消息**（表现为"机器人在线、日志一条 warn、用户等不到回复"）。无界队列永不丢；风险（极端刷屏下内存无界增长）在"每 app ≤50 连接 + 人类输入速率"下可忽略。**不设 vendored 第 2 个 delta**。
- `shutdown future` = `async move { cancel.cancelled().await }`，复用现有 `CancellationToken`。
- 只处理 `event_type == "im.message.receive_v1"`，其余 `debug!` 忽略。
- **去重（G5）**：适配器层 `HashMap<String, u64 /*unix-ms*/>` + 插入时顺带清过期，窗口 **≥7 小时**（覆盖 C2 的 15s/5min/1h/6h 四档重投），容量上限 4096 满则清最旧。键取 `payload.header.event_id`，**缺失时回落 `payload.header.uuid`（1.0 事件），再缺失则不去重直接放行**（宁重不丢）。窗口容量都写成带注释的常数，`shortcut:` 标注"若真机观察到 >6h 重投或高并发群，需换时间轮"。
- `chat_id` 约定：单聊 `"user:{sender_id.open_id}"`；群聊 `"chat:{chat_id}"`（与 robit-qq 的 `"group:…"/"user:…"` 同风格）。`platform_name()` → `"feishu"`；`instance_id` 命名空间沿用 `[app.bot]`。
- 内容映射（`content` 是 JSON 字符串，按 `msg_type` 分派；r3 补：入站 `post` 优先读 `content_v2`，`md` 标签原文保留）：

  | 飞书 msg_type | text 来源 | attachments |
  |---|---|---|
  | `text` | `content.text`（剥离 @ 占位，见下） | — |
  | `post` | 优先 `content_v2` 的 `md` 原文；否则递归拼接 `text` + `a.text(url)`，代码块加围栏 | `img` 节点 → image 附件 |
  | `image` | `"[图片]"` | `image_key` → 下载 |
  | `file` | `"[文件: {file_name}]"` | `file_key` → 下载 |
  | `media` | `"[媒体]"` | `file_key` → 下载 |
  | 其他 | 原样 `content` 字符串 + `debug!` 记类型 | — |

  @ 剥离只处理入站 `text` 里形如 `@_user_N` 的占位（`@_user_\d+`）与 `mentions[].key` 逐字删除；不对入站做通用 `<at>` 处理（真实 `<at>` 不出现在入站 text）。
- **媒体下载（C11/C12、G4）**：`GET /open-apis/im/v1/messages/{message_id}/resources/{file_key}?type=image|file` + `Authorization`；**成功是二进制流不是 JSON**，`content_type` 取响应头；写入 `{working_dir}/media/{filename}`（沿用 `media_retention` 策略）；填 `local_path`；累加字节超 `max_media_bytes` 拒收并 best-effort 提示；`234004`（机器人不在会话内）与 `234003`（key/message_id 不匹配）按不可写族记日志。
  **空正文口径（r7 用户裁定）**：只 @ 机器人没有正文、或只有图片/文件时，**照常起一个回合并给一条中文提示**（`AT_ONLY_HINT`），不丢弃。理由：用户可见的"我在线，但需要你说明要做什么"比省一次模型调用重要。**已知不统一**：微信是"空正文且无附件直接 `return`"（`robit-wechat/src/platform.rs:1097-1099`），QQ 与基座 `handle_message` 都没有空文本判断（空串会原样进模型）⇒ 三平台三样，统一需另开基座任务，已记 roadmap 候选。
- **supervisor 的重连语义要把 `Unreachable` 与"被拒"分开（r9 裁定）**：vendored 层的 `Error::is_permanent()` 把 `Unreachable(_)`（语义是"按服务端下发的 `ReconnectCount` 试尽"，`client.rs:214-219`）也算永久（`error.rs:29`），照它一刀切会让**长断网（约 30min）恢复后进程永久离线**并投 `Disconnected`。裁定：**不改 vendored 层**（改它 = 新 delta），在 supervisor 侧为 `Unreachable` 单开一条可重试臂（每轮重进 `client.run` 时上游 `failures` 从 0 重新开始 = 重置服务端重连预算），并**在"连上过"之后清零本地退避计数**（否则放宽后每次抖动都等满封顶；借状态消费者已有的 `State::Connected` 分支置原子标志）；永久错误路径必须以**非 0 退出码**收场并在 `return` 前 `shutdown.cancel()`，否则运维侧无法把"死了"和"Ctrl+C 优雅停止"区分开。
- 单实例告警（C1）：启动时 `warn!` 一次"同一 app_id 的多实例只会有一台收到事件"——`DirectoryLock` 只锁同 workdir，锁不住跨目录并行部署。

### 6.3 出站

**唯一形态：interactive 卡片 + 卡片 JSON 2.0 的单个 `markdown` 组件**（用户裁定 r2：MVP 不做 text 回退开关）。理由：C5——`text` 不渲染 Markdown，而 Agent 输出以 Markdown 为主；`post`+`md` 虽也能出表格，但编辑走 `PUT`，受**最多 20 次编辑**上限（C7），长回合会静默降级成新消息；`PATCH` 卡片无次数上限、只受 5 QPS，更贴 G2。

- 首条：`POST /open-apis/im/v1/messages?receive_id_type=chat_id`（单聊用 `open_id`），`msg_type="interactive"`，
  `content = {"schema":"2.0","config":{"update_multi":true},"body":{"elements":[{"tag":"markdown","content": <text>}]}}`。
  - 群聊回复形态（MVP 判断，可推翻）：统一 `create`（不挂 thread）+ 群聊前缀 `<at id=open_id></at>`。若真机观感串话严重，再切 `reply`（改动只在 `send_message` 一处）。
  - **`<at>` 前缀的两条硬边界（r15，Task 10 实读代码发现）**：① 前缀**必须在 `shrink_to_card_budget` 之后**再拼——`robit-chatbot/src/markdown.rs` 的 `is_plain_text` 把 `<` 当作 Markdown 触发字符，而投影 matcher **没有 `Event::Html`/`InlineHtml` 臂**（兜底 `_ => {}` 丢弃），先拼进正文会被投影**静默吃掉**；前缀字节计入 L2 终闸复核（约 30B，`REQUEST_ENVELOPE_ALLOWANCE = 512` 装得下，但净头寸算式须点名"不含出站 at 前缀"）。② **编辑必须复用同一条前缀**：PATCH 是整卡替换，edit 不带 `<at>` 会让第一次原地刷新就把 @ 弄丢；前缀在发送时确定并存进该 `msg_id` 的元数据，**不得在 edit 时重查 `last_inbound_msg`**（期间同会话可能又来新消息 ⇒ @ 错人）。回归用例 `edit_preserves_the_at_prefix`。
  - 同一条发现暴露基座更宽的问题：**任何 raw HTML/尖括号片段走投影都会被丢**（不只 `<at>`）——属基座待办而非本特性缺陷，已记 roadmap 候选。
- 编辑：`PATCH /im/v1/messages/{msg_id}` 整卡替换。
  - **适配器记住每条出站 msg 的 msg_type**（`HashMap<msg_id, Kind>`），不把类型塞进 `SendResult`——避免动 `robit-chatbot` 公共类型。
  - **`edit_message` 同样必须调 `prepare_outbound`**（"有 `max_message_length` 宣称就要强制"的既有纪律）；重复投影幂等，所以 send/edit 两侧各调一次是字节级 no-op。默认 trait 实现会把 edit 退化成 send（多一条消息），**必须覆写**。
- **长度（C6 + C10）**：`PlatformCaps::feishu().max_message_length = 7400`（**字符**）。
  算术（r2 修正 r1 的 9000）：卡片文本穿两层 JSON——信封（`schema`/`config.update_multi`/`body.elements[].tag` ≈100B）+ 逐字符 L2 成本按 **UTF-8 scalar 上限 4 字节**（CJK 3B、emoji 4B、`\n`→`\\n` 3B、`"` 4B、`\` 4B）计，最坏 `7400×4 + 100 ≈ 29.7KB < 30KB`。（r1 的 `9000×3` 有两处错：scalar 上限是 4 不是 3，且完全没算 JSON 转义。）
  另外 **`protocol.rs` 在序列化出请求体后实测 `body.len()`，> 30000 字节则按字节回退重切一次**（约 15 行 + 1 个用例）——这是本平台的**第二道闸门**，与"长度闸门只在 `prepare_outbound` 收口"的叙事构成一处**明示例外**，理由：字符口径与"渲染后消息体字节"永远对不齐（C6）。§6.9-3 的"投影后字节 < 30KB 黄金例"钉的是第二道。
  **r5 补充（Task 6 实测，采纳评审员结论）**：两道闸门的量纲分别是 **L1 = 卡片 JSON 字符串**（`outbound_budget::shrink_to_card_budget` 保证 `L1 ≤ 30000 − 512`）与 **L2 = 整个序列化后的请求体**（`body_over_limit` 作发前终闸）。**512 头寸不调大**，理由：`max_message_length = 7400` 落地后任意混编正文满足 **`L2 ≤ 101 + 147 + 4 × 7400 = 29848 < 30000`**，只有"每标量占 6 字节的控制字符"（`serde_json` 把 0x00–0x1F 除 `\n\r\t` 编为 `\u00XX`）才可能越过终闸 ⇒ **L2 回退是控制字符兜底路径，不是常态**；但今天 caps 仍是 30000（Task 11 未落地），过渡期内代码式长回复会高频触发，Task 10 不要据此把二次回退设计成主路径。若将来要把"第二道过 ⇒ 终闸过"变成硬性质，便宜做法是加一个直接量 L2 的 `shrink_to_request_budget`，而非加大常数。
  `shortcut:` 字符/字节口径错配是 `robit-chatbot` 层面的真问题（QQ/微信侧也存在，只是限额宽松撞不到）。本期用"保守常数 + 平台侧字节复核"绕过；`prepare_outbound` 字节化另立 RFC 进 roadmap，不在本特性改公共函数语义。
- **出站节流（C7/C8，用户裁定）**：**两个独立预算面**——
  - `send_message` / `send_message_best_effort`：**per-chat 令牌桶**（`HashMap<chat_id, Arc<SendLimiter>>`；`SendLimiter` 不可 Clone），对齐"同一用户/同一群组 5 QPS"。
  - `edit_message`：**per-message 250ms 节拍器**（`HashMap<msg_id, Instant>`，对齐"单条卡片更新 5 QPS"），不计条数窗口。
  - 不复用 wechat 的 `ThrottleConfig::default()` 整套语义（那会把"10 条/180s 窗口 + 180s 排队"继承进来，群里第 11 条出站就排队 5s 后 `RateLimited` → 用户看见 ❌）。feishu 默认 `min_interval_ms=250`、窗口按 §6.7 单独取值。
  - 撞 429/`99991400`/`11232`/`230020` 时读 `x-ogw-ratelimit-reset` 设冷却并指数退避；**edit 失败的兜底是"本回合后续暂停编辑、下一次 flush 再试"**，而不是回落成新消息——回落 send 会让一个快工具回合炸出十几条，正踩 §2 反目标。
- 媒体出站（G4）：`upload_file(chat_id, path, "image")` → `POST /im/v1/images`（multipart，`image_type=message` + `image`）→ `UploadResult{file_id: image_key, url: image_key}`；`"file"` → `POST /im/v1/files`（`file_type=stream` + **`file_name` 必填** + `file`）→ `file_key`。`send_media_message` → `create` with `msg_type=image`（`{"image_key":…}`）/ `file`（`{"file_key":…}`）；非 bot 上传的 key 会撞 `230017`。

### 6.4 鉴权与错误分族

- `token.rs`：`POST /open-apis/auth/v3/tenant_access_token/internal`（`{app_id, app_secret}`）→ 响应**平铺无 `data` 包装**：`{code,msg,tenant_access_token,expire}`，`expire` 单位秒、上限 2h；剩余 <30 分钟时调用返回新 token。内存缓存 + 提前 300s 刷新 + `Mutex` 单飞（并发只发一次）。不持久化。
  未来迁移提醒（官方已把该接口标"历史版本，不推荐使用"）：新版 `POST https://accounts.feishu.cn/oauth/v3/token`，字段变 `access_token/expires_in/token_type`，且是 **JWT，长度显著变长（官方要求至少预留 4KB）**；本期用旧接口（仍可用，官方未给下线时间），`token.rs` 顶部注释登记迁移点。
- 失效码分族（**处置互斥**，遵循 CLAUDE.md「出站拒绝分族」纪律）：
  - `99991663`（invalid access token：过期或该接口不支持 tenant token）、`99991665`（invalid tenant code）→ **清缓存重取并重试一次**；重取后仍报 → 判为 token 类型/权限问题。
  - `99991661`（Need a token）→ **不重取**：这是"没带/带错 Header"，属我们的拼装 bug，直接 `InternalError` + `error!`。
  - `99991662`（app not in use）、`99991664`（invalid app token）→ **`Permanent`（不进 Unknown）**：应用被停用或 app token 非法，重试与重取 tenant token 都无用，文案提示"检查应用状态与凭据类型（自建 vs 商店）"。 *（r4 修订：原设计把这两个码交给"其余一律 Unknown → 按频控上报"，实现阶段被指出处置不当——Unknown 的默认动作是"等一会儿再试"，而这两条等永远不会好。）*
  - 频控（`429` 或旧接口 `400` + `99991400`/`11232`/`230020`）→ `AgentError::RateLimited`，读 `x-ogw-ratelimit-reset`。
  - 会话不可写（`230002` 机器人不在群、`234004` 下载时会话外、`230017` 非本人上传的 key、`230031` 卡片超 14 天、`230072` 编辑超 20 次）→ 非 `RateLimited`，走 `ConversationNotReady`/`InternalError` 语义并留可诊断日志。
  - 未识别 code → 按频控上报但 `warn!` 明说是猜。
  - HTTP 状态与 code 双条件判定（文档未给鉴权类码的状态码，真机校准）。
- 发送幂等红利：`im/v1/messages` 支持 `uuid`（≤50 字符，**同 uuid 1 小时内至多成功发送一条**）——我们在 `send_message` 里对"同一回合首次发送"填 uuid，等于让服务端也帮我们挡一次重复。

### 6.5 `PlatformCaps::feishu()` 的调整（C13 行为变更）

| 字段 | 预留值 | 设计值 | 依据 |
|---|---|---|---|
| `supports_edit` | true | **true** | C7 PATCH |
| `returns_msg_id` | true | **true** | create 返回 `message_id` |
| `supports_markdown` | true | **true** | 卡片成立（C5） |
| `markdown_features` | 全开 | **保持全开** | 卡片 JSON 2.0 `markdown` 组件；表格单组件 ≤4 张、每表除表头 ≤5 行分页（C5）——投影侧无需改动 |
| `max_message_length` | 30000 | **7400** | C6 + C10 算术（§6.3） |
| `supports_images` / `supports_files` | true / true | true / true | C12 |
| `max_upload_size` | 50MB | **30MB**（图片另按 10MB 在 upload 处单独校验） | C12 |
| `progress_hints` | Always | **BestEffort** | 有 per-chat 预算，提示可丢不可占额度 |
| `supports_typing` | false | **false** | 无 typing API |

因 `capabilities()` 是 associated fn 且 manager 只在构造时取一次快照（C13），**caps 只描述卡片这一形态**——本期不做 text 形态，所以不存在"caps 与实际行为不一致"的窗口（r1 的这段矛盾随 `card_mode` 删除而消失）。

### 6.6 基座改动（G2 前置，用户裁定）

`ChatbotFrontend::flush_buffer` 现在的语义是"取走缓冲、整块替换同一条消息"，因此编辑型平台只会显示"自上次 flush 以来的新增片段"。今天没暴露，是因为**唯一的编辑型平台 robit-qq 的 `edit_message` 忽略 msg_id、退化成再发一条**（[platform.rs:397-403](../crates/robit-qq/src/platform.rs#L397-L403)）——每段都成独立消息，一条不丢。飞书一旦实现真编辑，多工具回合的前面几段就会从可见面消失（数据库仍是全文）。

**改动**：`ChatbotFrontend` 增加 **turn 级累积串**，`flush_buffer` 在 `supports_edit` 分支改为"编辑同一条消息 = 本回合累积全文"，`mem::take` 只清"自上次 flush 起新增的部分"，累积串保留到回合结束（`TurnComplete`/`Error`/回合切换时清）。

- **r19 前提订正（Task 11 实测推翻本节上一句的判据）**：本节的**前提**（:221）早就写明 QQ 的 `edit_message` 忽略 `msg_id` 退化成再发一条，但**判据**却写"在 `supports_edit` 分支"——这两句自相矛盾：`PlatformCaps::qq()` 正是 `supports_edit: true`。照字面实现会让 QQ 每帧重印前文（把"一条不丢"变成"复读机"），与本节 :225 的"QQ 观感不变"直接冲突。落地改法：**新增公开能力位 `PlatformCaps::edits_in_place`**（`feishu = true`；`qq`/`wechat = false` 走 `Default`），基座只在 `edits_in_place` 为真时走"回合内全量累积"；`supports_edit` 继续只管"要不要走编辑通道"这一旧语义。**零回归判据据此重述**：`edits_in_place = false` ⇒ 与今天逐字节同路。日后给 QQ 补真 in-place 编辑，**翻这一个位即可**（已记 roadmap 候选）。
  **落地位置（我逐条 `Select-String` 实测）**：能力位在 `crates/robit-chatbot/src/adapter.rs:53`，门控判定在 `frontend.rs:343`（`caps.supports_edit && caps.edits_in_place`；基座生产码内**无任何平台名字面量**），提示跳过判定在 `frontend.rs:568`，`PlatformAdapter::edit_message` 的默认实现（`_msg_id` 未用 → 发送并吞掉错误）在 `adapter.rs:460`，值 pin 在 `frontend.rs:1915-1917`（三条 `assert!(…edits_in_place)`）。第三方只置位不覆写会每帧多出一张卡，这个坑已写进字段文档。

- **QQ 观感不变**：它的 `edit_message` 仍是"再发一条新增片段"（不改 robit-qq），所以每段照旧独立成消息——除非日后给 QQ 补真编辑能力，那时它自动继承正确的全量语义。
- 影响面：`frontend.rs` 的 buffer 生命周期 + `PlatformSender::capabilities` 使用点；需重写/新增回归例（现有 `frontend.rs` 的缓冲与 flush 测试）；**CHANGELOG 记为行为变更**。
- 这是本设计中**唯一动基座**的项，且是被 C9 逼出来的：不改基座则 G2 与 §2 反目标互斥（用户明确选择"改基座"）。

### 6.7 配置

```toml
[channels.feishu_bot]
app_id = "cli_xxxxxxxxx"
app_secret = "${FEISHU_APP_SECRET}"      # 支持 ${ENV_VAR} 替换（robit-ai 侧逐字段接线，非递归）
# domain = "https://open.larksuite.com"  # 缺省取 vendored 层常量 feishu_ws::FEISHU_DOMAIN（勿另写第二处常量）
# edit_min_interval_ms = 250             # per-message 编辑节拍器，对齐"单条卡片更新 5 QPS"（**顶层键**，不在子段里）

[channels.feishu_bot.rate_limit]         # 全部可选，缺省即启用；键名复用 RateLimitSection 原生名
# enabled = true
# min_interval_ms = 250                  # per-chat：对齐"同一用户/群组 5 QPS"
# window_sends = 20                      # per-chat 窗口条数
# window_secs = 30                       # per-chat 窗口长度（秒）
# cooldown_secs = 15                     # 真机报频控时的本地冷却建议值
# max_wait_ms = 5000                     # 必达出站最长排队
```

**键名与位置按实现落地（r6 订正）**：原草案自创的 `send_*` 前缀键**不存在**，而 `RateLimitSection` 没有 `deny_unknown_fields` —— 照旧草案抄会**静默失效**（不报错也不生效）。仓库惯例是所有 channel 都不加该 attribute（`QqBotConfig`/`WechatBotConfig` 同样如此），加它反而会让新 channel 成为唯一硬失败的、并把已有按草案写的配置从"忽略"变成"崩溃"。所以修文档，不动代码。

**`window_sends = 0` / `window_secs = 0` 会被拒绝并回落**：`ThrottleConfig::from_section` 对 0 值有防死锁回退（`robit-chatbot/src/throttle.rs:134-164`，会 `warn!` 点名键名），此时拿到的是**微信口径常量**。飞书默认值由 `with_feishu_defaults` 先填满再交 `from_section`，因此"`None` 走飞书默认、`Some(0)` 走基座防死锁回落"——"飞书绝不继承微信默认"只对未配置的字段成立，对显式非法值不成立。

落点：`crates/robit-ai/src/config.rs` 的 `ChannelsConfig` 加 `FeishuBotConfig`（+ `rate_limit` 子结构），env 替换走既有解析路径；`FeishuConfig::from_config(&RobitConfig) -> std::result::Result<Self, String>` 与 qq/wechat 同签名，缺段时报明确错误。

### 6.8 触点清单（"同构"落到文件级，r2 补全）

| 文件 | 改动 |
|---|---|
| `Cargo.toml` | `members += "crates/robit-feishu"`；`[workspace.dependencies]` 新增 **`prost = "0.14"`** 与 **`webpki-roots = "1"`**（上游 `tls.rs:18` 直接用；robit `Cargo.lock` 现无）；**不加 `flate2`**（上游依赖清单里没有）；`robit-feishu` **无 workspace 内依赖方 → 不登记进内部 crate 三件套**（同 `robit-web`/`robit-wechat`，避免 `unused_workspace_dependencies`） |
| `.rustfmt.toml` | `exclude += ["crates/robit-feishu/src/feishu_ws"]`——**r21 订正：`exclude` 是 nightly-only 选项，stable rustfmt 1.11 只报 `Unknown configuration option 'exclude'` 并照常格式化（取证见 `crates/robit-feishu/src/feishu_ws/VENDOR.md` 硬纪律节），所以这行只是给未来 nightly 的备注，不是防线。真守卫是 `src/lib.rs` 里 vendored 模块声明上的 `#[rustfmt::skip]`（Task 2/5 两轮实测证明它会递归护住子模块文件）**。先例 `exclude = ["crates/robit-wechat/src/weixin_agent"]` 同样只是备注；**两侧的 `#[rustfmt::skip]` 现均已就位**（`robit-wechat/src/lib.rs:23` 与 `robit-feishu/src/lib.rs:18/:27`，后者两处分别护 vendored 模块与测试模块）。 |
| `.github/workflows/release.yml` | `CRATES` 尾追 `crates/robit-feishu:robit-feishu`；新增 `build-feishu` job（三平台矩阵，macOS aarch64，整段照 `build-wechat` 复制） |
| `crates/robit-ai/src/config.rs` | `ChannelsConfig` 加 `feishu_bot`（`FeishuBotConfig` + `rate_limit`）；确认 env 解析覆盖新字段 |
| `crates/robit-ai/src/logging.rs` | 平台 target 白名单加 `robit_feishu`（照 wechat 那两行） |
| `crates/robit-chatbot/src/adapter.rs` | 只改 `feishu()` 构造器取值（§6.5）+ 文档注释（C13 行为变更） |
| `crates/robit-chatbot/src/frontend.rs` | §6.6 turn 级累积串；**新增**（不是"更新"）两条 caps 回归 pin：`max_message_length == 7400`、`progress_hints == BestEffort`（现有 pin 只断言 `supports_typing`/`supports_edit`） |
| `CLAUDE.md` | 包表 `robit-feishu` 去掉"（计划）"；技术选型表加一行"飞书长连接协议层 = vendored feishu-ws 0.1.0（MIT OR Apache-2.0）"；**`config.toml` 样例段加 `[channels.feishu_bot]`，键名/位置必须照 §6.7 r6 落地版**（`min_interval_ms`/`window_sends`/`window_secs` 在 `[channels.feishu_bot.rate_limit]`、`edit_min_interval_ms` 在顶层；写错会被**静默忽略**，仓库惯例不加 `deny_unknown_fields`）；"发版流程"两处：crates.io 发布顺序尾追 `robit-feishu`、产物命名加 `robit-feishu-{linux,windows,macos}-x86_64.{tar.gz,zip}`；**版本号三处清单本身不用改**（feishu 无 workspace 内依赖方，不进"内部 crate 三件套"） |
| `README.md` + `README.cn.md` | 特性列表 / "Run the Feishu Bot" / 配置段（**两版都改**：微信当年漏了中文版，这次补上） |
| `docs/architecture.md` | 前端表 `robit-feishu（计划）` → 实装；**确认方式改为"内联关键字（卡片按钮回调为后续，见本设计 §2）"**（原表写的是"消息卡片按钮"，与本期范围不符）；分层图加 feishu 分支 |
| `docs/roadmap.md` | `- [ ] 飞书前端` → `- [x]` 并链接本设计；新增待办**若干条，以 `docs/roadmap.md` §多平台接入 为准**（原写"两条"已被 Step 8.8 / r17 的记账项取代，重叠项如 `prepare_outbound` 字节化只登记一次，别再往本设计写死条数） |
| `CHANGELOG.md` | 新增 robit-feishu；**三项行为变更**：`PlatformCaps::feishu()` 取值调整、`ChatbotFrontend` 编辑语义改为回合内全量、`prepare_outbound` 契约不变但 feishu 侧多出字节复核 |
| `tools/revendor.ps1` | 见 §6.10——脚本现在是**单包硬编码、且没有 delta 应用机制**，改造量比"加个开关"大 |
| `.gitignore` | 无需新增（`media/`、`.robit/` 已覆盖）。注意仓库历史踩过"目录名撞被全局 ignore 的 `media`"（`.gitignore:42`），`src/feishu_ws/` 下别建同名目录 |

### 6.9 测试策略（TDD；CI 不依赖真机）

**CI 可跑**：
1. **vendored 自带测试全部保留并跑通**：6 个单测 + `fake_feishu.rs` 2 个端到端（引导、分片重组、ACK 内容、重连状态序列、拒绝型 app 不重试）——落在 §6.1 的 `src/fake_feishu.rs` + `lib.rs` 的 `#[cfg(test)] mod fake_feishu;`。
   `shortcut:` 该测试要 `bind` 本地 TCP 端口。**r22 订正：原记的"沙箱禁 bind 会失败"在本机已被证否**——Task 13 的 `cargo test --workspace` 里两条 `fake_feishu` 端到端同轮通过（`docs/robit-plan-feishu-smoke-checklist.md` 前置 P 节亦按"可 bind"写）。所以这条 caveat 只在**受限沙箱**（如 DSH 未授权写/网络时的 confined 模式）成立，不是仓库常态；但结论不变：`.github/workflows` 目前只有 `release.yml`，**不跑任何测试/clippy/fmt**，所以 §10 的"`cargo test --workspace` 全绿"实际是**本地门禁**，CI 里跑不到。
2. `platform.rs`：`chat_id` 约定；六种 `msg_type` 内容与附件映射（含 `post` 走 `content_v2` 的 `md` 原文）；@ 占位剥离；非 `im.message.receive_v1` 帧被忽略；**同一 `event_id` 重复投递只出一个 `PlatformEvent::Message`**（G5 回归 pin）。
3. `protocol.rs`：卡片 JSON 2.0 黄金例（含顶层 `config.update_multi`）；`receive_id_type` 选择；`domain` 覆盖；**超长中文 + emoji + 换行混合文本经投影与字节复核后 `body.len() < 30000`**（钉住 C6/C10）。
4. `token.rs`（wiremock）：首取、缓存命中、`expire-300s` 触发刷新、`99991663` 清缓存重试一次、`99991661` **不重取**直接报错、并发单飞只发一次。
5. 错误分族：频控码→`RateLimited` 且读 `x-ogw-ratelimit-reset`；`230031`/`230002`/`234004`→非 `RateLimited`（`is_rate_limited()==false`）；未识别码→按频控但 WARN。
6. 节流两个预算面：per-chat 桶满时 `send_message_best_effort` 返回 `Ok(None)` 且零 HTTP；per-message 节拍器在 250ms 内合并连续 edit；**edit 失败不回落 send**（反目标回归 pin）。
7. `from_config`：缺段错误文案、`${ENV_VAR}` 替换、`rate_limit` 默认值与逐项覆盖。
8. 日志可见性：`robit_feishu` target 在默认过滤下可见（照 robit-wechat 同名测试形状）。
9. 基座改动（§6.6）：多 flush 回合下编辑内容**单调变长且终态等于全文**；`TurnComplete` 后累积串清空；QQ 路径行为逐字节不变（回归 pin）。

**真机冒烟（不进 CI，写进 README 验收清单）**：收文本 → 收图并能成功下 resource → 长回答观察"单条卡片单调增长"（**r23 订正**：`max_message_length = 7400` 落地后，超过约 7400 字符的回合不再"单条"——按裁定改为**最多 3 张「（接上条）」续卡**，首张仍是原地编辑对象，超出 3 张会打 `warn!` 并丢弃尾巴；故本项观感应写成"首张卡单调增长 + 必要时 1–2 张续卡"，见 `outbound.rs::deliver_overflow` 与 `outbound_budget::MAX_TURN_CARDS`）→ 群聊 @ 与串话观感（**注意：纯文本帧也必须记录触发者**，否则 @ 前缀会静默变空，见修复轮 I-4 复验）→ 连续编辑撞 429 时日志形状 → 断网 60s 自动恢复 → 一次 `Ctrl+C` 优雅、二次强退 → **抓一次卡片回传帧的 `type` 头**（§8-7）。

### 6.10 vendoring 与 revendor（r2 按脚本真实形态重写）

现状：`tools/revendor.ps1` 全文 89 行，只有 5 步（checkout → 清空+复制 → `lib.rs`→`mod.rs` → `crate::` 前缀重写 → 拷 LICENSE），**路径全硬编码，且没有"事后打 delta"机制**——wechat 是靠 `-UpstreamRef` 指向"已含 delta 的 fork ref"绕过去的。飞书不建 fork，因此：

- 脚本改为 `-Package` 查表（五元组：`dst` / `license 目录` / `模块名` / `import 重写规则` / `落地后检查清单`）。
- 新增第 4 条重写规则：`use feishu_ws::` → `use crate::feishu_ws::`（现脚本只处理 `crate::`）。
- **let-chain 那一行 delta 由 VENDOR.md 规定为人工步骤**：revendor 后 `git diff` 应**恰好**出现这一处改动，多一条即视为上游有变化需重读。
- VENDOR.md 内容照 `crates/robit-wechat/src/weixin_agent/VENDOR.md` 结构：上游仓库/ref/版本、license（**MIT OR Apache-2.0**，注意是 OR 不是 AND）、delta 清单（1 条）、信任库说明（vendored 层用 `webpki-roots`，与 robit-qq 的 `rustls-tls-native-roots` **故意不一致**，为自包含）、revendor runbook。

## 7. 规模与顺序

**规模：项目级**。新 crate + vendored 包 + 一次基座语义修正 + 配置/文档/CI 触点；约 1500–2000 行 Rust（其中 659 行 vendored）+ 基座改动约 100–200 行含回归例。

顺序（详细计划由 `writing-plans` 产出）：

1. workspace / CI 骨架 + `.rustfmt.toml` + 空 crate 先 `cargo check -p robit-feishu` 绿
2. vendored `feishu_ws` 落地（edition delta + 自带测试跑绿 + VENDOR.md + revendor 脚本改造）；末尾跑 `cargo tree -p robit-feishu -e features -i reqwest` 确认 rustls provider 合并结果
3. 基座 §6.6 回合累积串改动（先测后码，含 QQ 回归 pin）
4. `token.rs` → 5. `protocol.rs`（卡片/长度双闸门/URL）→ 6. `platform.rs` 入站映射 + 去重 → 7. 出站 send/edit/媒体 → 8. 两个节流面 → 9. `main.rs` 接线 → 10. `PlatformCaps::feishu()` + chatbot 侧 pin → 11. 文档六处 + CHANGELOG → 12. 真机冒烟

## 8. 留给 builder / 真机的开放点

1. 群聊是否切 `reply`（挂 thread）：取决于真机串话观感（§6.2/§6.3）。
2. `post` 富文本精确拼接规则（代码块围栏语言标记、图片 alt、链接是否保留 URL）。
3. 飞书各类限额的真机校准：30KB 是 1000 还是 1024 字节、分母是 `content` 还是整个请求体、鉴权类错误码的 HTTP 状态、PUT"可编辑时长"的租户默认值（官方说"由企业管理员设定"，未给默认）。
4. 去重容器容量与淘汰策略调参（§6.2 已给保守值）。
5. rustls provider：`aws-lc-rs` 与 `ring` 在 robit 依赖树里**现在就并存**（`Cargo.lock:267` / `:4353`），feishu 不构成翻倍；需实测的是上游 `reqwest` 用 `rustls-no-provider`、workspace 用 `rustls` 合并后是否仍有可用 provider（顺序 2 的收尾动作），结果记进 VENDOR.md。
6. 新版卡片 JSON 2.0 的 `markdown` 组件对 GFM 表格的分页限制（除表头最多 5 行）是否需要在投影层提示"表格已分页"。
7. **卡片回传帧的 WS `type` 头取值**（§2 非目标的存疑项）：官方 Go SDK 与 `feishu-ws` 都在 `type != "event"` 时不分发不 ACK，而官方文档说卡片回传走长连接——推断是卡片回传以 `type=event` + payload 内 `card.action.trigger` 二级路由，**属推断非原文，需真机抓帧证实**。结论决定后续"按钮式确认"是纯上层功能还是需改 vendored 层。

## 9. 我替用户做的判断

| # | 判断 | 依据 |
|---|---|---|
| J1 | 不捆整仓 edition 2024 迁移，留 1 行 delta 在 VENDOR.md | 用户说"可以考虑"未定；把 workspace 迁移（含 Tauri GUI 验证）挂到 bot 特性上是耦合两件事；同期迁 2024 则 revendor 时删该 delta，成本≈0 |
| J2 | 出站只做卡片（`card_mode` 砍掉） | 用户裁定；C5/C7 使 text 与 post 各有硬伤 |
| J3 | 两个节流面（per-chat send + per-message edit） | 用户裁定；C7/C8 服务端就是按这两个维度限 |
| J4 | 无界入站通道，不做 vendored 第 2 个 delta | 用户裁定；C2 + §6.2 的 ACK 语义分析 |
| J5 | `progress_hints` Always→BestEffort | 同 C8，提示不该吃出站额度 |
| J6 | 去重、媒体下载、频控全部写在 vendored 目录之外 | 保 revendor 无冲突（§2 反目标） |
| J7 | 按钮确认推迟，但**已纠正**"长连接收不到卡片回调"的错误论据 | C4 官方口径；推迟是范围判断，已进 roadmap |
| J8 | 9000 → **7400 字符** + 平台侧字节复核 | C10 算术（r2）；两层 JSON 转义 + scalar 上限 4B |
| J9 | 群聊 MVP 用 `create` 不用 `reply` | 会话是 chat 级不是消息级；切换成本集中在一个函数 |
| J10 | vendored 层 `pub(crate)` | 用户裁定；将来回退 registry 依赖（方案 B）不构成破坏性变更 |

## 10. 完成定义

- `cargo check --workspace`、`cargo test --workspace`（本地）全绿，含 vendored 8 个测试
- §6.9 CI 侧 9 组测试逐项有对应断言（尤其 G5 去重、字节闸门、edit 不回落、基座全量编辑）
- `cargo build -p robit-feishu --release` 通过；`release.yml` feishu job 三平台矩阵与既有 job 同构
- §6.8 触点清单全部落地；`CLAUDE.md` 里 `robit-feishu` 不再标"（计划）"；`docs/architecture.md` 的"消息卡片按钮"表述已更正
- §6.9 真机冒烟清单跑完，差异回填 §8；`$env:TEMP\robit-feishu-spike-2026-12-08/` 归档或清理后说明
- 经 `requesting-code-review` → `finishing-a-development-branch`

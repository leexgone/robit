# robit-feishu 真机冒烟清单（Task 13 产出）

> 设计权威：`docs/robit-rfc-feishu-bot-design.md` §6.9（真机冒烟 8 项）、§8（存疑项 1–7）、
> §3（约束 C1–C15）、§10（DoD）。本文件把 §6.9 的 8 项与逐任务记账攒下的待核项合并为
> **16 项可执行条目**（编号 S1–S16；S1–S8 = §6.9 原序，S9–S16 = 补记）。
>
> **不进 CI**。§6.9 已注明本清单是"真机冒烟（不进 CI，写进 README 验收清单）"，
> 且 §6.9 的 `shortcut:` 说"沙箱禁 bind 会让 vendored 端到端测试失败、全绿只是本地门禁"——
> **该担忧在本机已被实测证否**：`cargo test --workspace --no-fail-fast` 在本 Windows 工作区
> 跑通了 `fake_feishu::receives_acknowledges_pings_and_reconnects` 与
> `fake_feishu::refused_apps_stop_instead_of_retrying` 两条本地 TCP bind 用例（见 Task 13 报告 B.2 原样输出）。
>
> 所有行号均为 Task 13 交付前用 `Select-String` 实核过的**当前 HEAD** 位置；若你重读时发现偏移，
> 以常量名/函数名为准搜索，不要信行号。

---

## 0. 前置准备（跑任何一项之前）

| 步骤 | 动作 | 判据 |
|---|---|---|
| P1 | 建**企业自建应用**（长连接仅自建应用支持，C1） | 应用类型必须是"企业自建应用"，商店应用直接不通 |
| P2 | **添加"机器人"应用能力** | 缺这一步**根本收不到** `im.message.receive_v1`——事件订阅页勾上也没用。README 目前**没有**这一步（见 S13） |
| P3 | 开通权限：`im:message`、`im:message.group_at_msg`（群 @）、`im:resource`（读消息资源，S2 用）、媒体上传所需 `im:resource` 写侧 | 缺 `im:resource` 时下载会返回权限类错误，**不是** 234004。S17 的回执表情**不新增权限**（官方写"开启任一权限即可"，`im:message` 已覆盖）——这是待真机确认的前提 |
| P4 | 「事件与回调」→ 订阅方式选 **使用长连接接收事件** → 添加事件 `im.message.receive_v1` | 无需公网地址 |
| P5 | `.env` 放 `FEISHU_APP_SECRET`；`config.toml` 写 `[channels.feishu_bot] app_id / app_secret = "${FEISHU_APP_SECRET}"` | 见 `README.cn.md:127-134` |
| P6 | 打开日志文件：`[app] log_file = true`，日志落 `.robit/logs/robit-YYYY-MM-DD.log`（本地日期轮转） | 本清单每条"观测点"都指向日志行；无文件日志就只能靠控制台 |
| P7 | 确认 `robit_feishu` target 在默认过滤下可见（`crates/robit-ai/src/logging.rs:70` 已登记白名单） | 若日志一条不见，先查这里，别误判"没触发" |
| P8 | 建一张结果记录表（见文末 §附录 A），每条填 实测值 / PASS / FAIL+差异 | 回填设计文档要拿这些数 |

**统一约定**：`working_dir` = 启动时 `--workdir` 传的目录；下文 `<WD>` 指它。

---

## S1. 收文本消息 → 单聊出现一张卡片且被**原地编辑**

（§6.9 第 1 项；验 G1 / G2）

- **操作步骤**
  1. 单聊机器人发一句需要多步才答完的话，例如：「用 bash 列出当前目录，然后把结果总结给我」（强制产生工具调用 → 多次 flush）。
  2. 全程盯住聊天窗口，不要滚动、不要刷新。
- **预期观感**
  - 只出现**一条**卡片；它的内容逐次变长；回合结束时终态等于完整回复。
  - **不得**出现两条及以上来自本回合的消息。
  - 首帧是"建卡"，之后全是编辑：自动批准模式下首个工具调用前**可能**另有一条进度提示（见 S3 注），工具确认走内联关键字。
- **观测点**
  - `TRACE [chatbot] card created: chat_id='...', msg_len=...`（`crates/robit-chatbot/src/frontend.rs:513-517`）——**本回合应只出现一次**。
  - `TRACE [chatbot] flush_buffer(in_place): chat_id='...', delta_len=..., turn_len=...`（`frontend.rs:472-477`）——`turn_len` 必须**单调不减**；出现回退即为全量累积串被重置的 bug。
  - 出站 HTTP 侧：`PATCH .../im/v1/messages/{message_id}` 的条数 = 建卡后的 flush 次数。
- **若不符要改哪里**
  - 出现多条消息（不是编辑）→ 先确认 caps 走的是飞书构造器：`PlatformCaps::feishu()` 的 `edits_in_place: true`（`crates/robit-chatbot/src/adapter.rs:203-209`）；若为 `false` 则 `flush_in_place` 不会走编辑分支（`frontend.rs:456` 起）。
  - 内容回退/丢字 → `frontend.rs:465-467` 的 `turn_text` 跨 flush 累积逻辑（Task 3 基座改动）。
  - 卡片建了但从未编辑 → `edits_in_place` 快照只在 `ChatbotManager::new` 取一次（C13），检查是否被别的 caps 构造器覆盖。

---

## S2. 收图片 → 资源下载成功、落 `<WD>/media/`、`local_path` 被填

（§6.9 第 2 项；验 G4 / C11）

- **操作步骤**
  1. 单聊发一张 PNG/JPG 图片 + 一句话（「这是什么？」）。
  2. 收完后立刻看 `<WD>/media/` 目录内容与 mtime。
  3. 配 `default_vision_model` 且主模型 `supports_images = false` 时再发一次，验证 Agent 真能读到本地文件（出文字描述即算通）。
  4. 另配 `[app.bot.media] retention_days = 1` 与 `max_files = 1`，重启后等一轮 cleanup tick（≤5 分钟）看是否扫到。
- **预期观感**
  - `<WD>/media/` 里出现图片文件，文件名来自消息里的资源名经 sanitize 后的结果。
  - Agent 拿到的是**本地路径**，不是飞书 CDN URL；不出现 `Failed to download media <url>` 这类基座 WARN。
  - 保留策略生效后，超龄/超量文件被删。
- **观测点**
  - 下载 URL 形状：`GET {domain}/open-apis/im/v1/messages/{message_id}/resources/{file_key}?type=image`
    —— 构造在 `crates/robit-feishu/src/protocol.rs:64-71`（`message_resource_url`，`type` query **必填**，C12）；黄金断言 `protocol.rs:433-437`。调用侧 `crates/robit-feishu/src/media.rs:64-76`。
  - 落盘目标：`media.rs:154`（`self.media_dir.join(&name)`）→ `local_path` 填入 `media.rs:196-203`。
  - 基座因此**跳过通用下载**：`crates/robit-chatbot/src/manager.rs:504-533`（`att.local_path.is_some()` 则 `clone` 并跳过 `robit_agent::media::download_media_with_opts`）。**这条是本项的核心机制**：若飞书侧没填 `local_path`，基座会拿飞书 URL 去走通用下载并**失败**（要鉴权），日志会打出 `Failed to download media ...`（`manager.rs:525`）。
  - 目录一致性：`platform.rs::connect` 传 `working_dir.join("media")`；契约注释在 `platform.rs::FeishuPlatformAdapter::new 的 media_dir 契约注释` 与 `platform.rs 的 media_dir 字段注释`，对端 `manager.rs:494`。
  - 保留策略扫描点：`manager.rs:1518`（`rotate_media`）、`manager.rs:1519-1521`（`retention_days == 0 && max_files == 0` 直接不做事）、`:1542`（按 mtime 年龄）、`:1553-1556`（按数量保留最新 N 个）；触发节奏 `manager.rs:1463-1464`（`CLEANUP_INTERVAL` = 300s，`manager.rs:40`）。
- **若不符要改哪里**
  - 报 `234004` → 机器人不在该会话内（C11）；换单聊或先拉机器人进群。这不是代码问题。
  - 下载 4xx 权限类 → P3 缺 `im:resource`。
  - 超 20MB 被拒 → `[app.context] max_media_bytes`（缺省 `DEFAULT_MAX_MEDIA_BYTES`，接线在 `main.rs 取 [app.context] max_media_bytes 那段`、透传 `platform.rs::connect 的透传段`），流式累加判定 `media.rs::attach_media`。
  - **`local_path` 填了但 `<WD>/media` 为空** → `media_dir` 与 manager 的目录不同名，改 `platform.rs::connect`（**必须**保持与 `manager.rs:494` 同式）。
  - 保留策略扫不到 → 同样先查 `platform.rs::connect` 是否等于 `manager.rs:494`。

---

## S3. 长回答 → 单条卡片**单调增长**；超过单卡预算才溢出续卡

（§6.9 第 3 项；§2 反目标"把一条回复拆成多条消息"；评审 C-1 之后口径已改，见下）

- **操作步骤**
  1. 发一句会产出长 Markdown 的话：「写一份 3000 字的技术方案，含表格、代码块、有序列表」。
  2. 再发一句会触发多工具回合的：「先 ls，再 grep 一下 TODO，然后汇总」（≥2 次 flush）。
  3. 全程计数聊天窗口里本回合新增的消息条数。
  4. **溢出专项**（C-1 新增，别漏）：发一句必然超过单卡预算的——例如「把《归去来兮辞》全文列出来，每句一行，重复 3 遍」，或直接问一个会输出 >7400 字的问题。3000 字方案通常**不会**触发溢出，所以它验不到这条路径。
- **预期观感**
  - 步骤 1/2：**只有一条**卡片在增长；终态是完整回复（含表格被渲染成表格，不是竖线文本 → 顺带验 G3/C5）。
  - 步骤 4：**首张卡 + 至多两张「（接上条）」续卡**（`MAX_TURN_CARDS = 3`，与非编辑平台的 `MAX_OUTBOUND_SEGMENTS` 同源）。续卡首行必须写着"（接上条）"；把首卡与续卡的正文按顺序拼起来（去掉闸门贴的 `…` / "已截断"标记）**必须等于完整答案**，一个字都不能少。
  - **不得**出现"答案说到一半就没了、末尾一个 `…` 就完事"——那是 C-1 修掉前的缺陷形状。若仍如此，记 §附录 A。
  - 多工具回合**不刷屏**：续卡只在真的溢出时出现，同一回合反复 flush 必须**复用**同一批续卡（原地 PATCH），不是每次 flush 再冒一列新卡。
  - 注：自动批准关掉的会话里，工具确认会以内联关键字提示出现在同一卡片或紧随其后——那是确认流，不算"拆条"。进度提示在 `edits_in_place` 平台上卡片已存在时**应当被跳过**（`frontend.rs:26` 的表格说明），若仍额外发一条独立提示消息，记进 §附录 A 并核对 `hint_policy`（`frontend.rs:135-137`）。
- **观测点**
  - `card created` 出现次数 / 回合（未溢出时期望 1）。
  - `PATCH` 请求数 / 回合（未溢出时期望 = flush 次数 − 1）。
  - `TRACE ... turn_len=` 序列单调不减（`frontend.rs:476`）。
  - 溢出时日志应出现 `WARN feishu: 回合正文超出单卡预算，N 标量改发续卡`（`outbound.rs` 的 `deliver_overflow`）与基座的 `WARN [chatbot] 回合正文超出单卡预算…`；若还出现 `WARN feishu: 回合正文超过 3 张卡，仍有 N 标量放不下` ⇒ 答案确实超过 3 张卡的容量，记进 §附录 A（这是设计上的封顶，不是回归）。
  - 若出现第二条 send：`WARN [chatbot] 编辑不可用，回合收尾补发一条兜底`（`frontend.rs:531-535`）—— 有这条说明中途编辑被判死，转 S15 分析原因。
- **若不符要改哪里**
  - 溢出却没出续卡（末尾只剩一个 `…`）→ `outbound_budget::undelivered` 没算出尾巴：检查它是否按**线上交付的 `card_text`**（而非按第一道闸门推算）量已送标量数；用例 `overlong_turn_delivers_the_tail_as_continuation_cards`。
  - 续卡每次 flush 都在增加 → `OutboundMsg::continuations` 链没被复用：`deliver_overflow` 的 `chain.get(slot)` 命中时必须 PATCH 而不是 POST；用例 `repeated_flush_reuses_the_continuation_chain`。
  - 续卡上出现了 `<at …>` → 前漏到了第二张：`deliver_overflow` 调 `bounded_card_body` 时 `at_prefix` 必须传空串；用例 `overflow_keeps_the_at_prefix_on_the_first_card_only`。
  - 多条 send 且**未**溢出、也无兜底日志 → 分片来自 `prepare_outbound` 的多段输出：若上游出现 `segments.len() > 1` 说明长度闸门在拆条（`crates/robit-chatbot/src/outbound.rs`），配合 S9/S10 的字节界一起看。
  - 表格没渲染成表格 → 卡片 JSON 2.0 的 `markdown` 组件是否真被用上（`crates/robit-feishu/src/protocol.rs` 卡片构造）；GFM 表格分页限制见设计 §8-6（除表头每表最多 5 行），要否提示回填 §8。

---

## S4. 群聊 @ 观感、串话，且 `<at id=…></at>` 在**编辑之后仍然在**

（§6.9 第 4 项；设计 §8-1）

- **操作步骤**
  1. 建群、拉机器人，群里 @机器人 提问（内容含工具调用以便产生第二次编辑）。
  2. 群内**两个不同成员**先后 @ 提问，问题彼此无关（如 A 问天气、B 问代码）。
  3. 观察 A 的回复卡片是否 @ 了 B（串话），以及**编辑之后** @ 前缀还在不在。
  4. 同群连发 3 条不同人的提问，看卡片归属。
- **预期观感**
  - 每条回复卡片头部带 `<at id=ou_xxx></at>`，**渲染成蓝色 @提问人**。
  - **回合内后续每次编辑，@ 前缀仍在**（不是只在首帧有）。
  - 会话按 chat 级隔离：不同人的提问落在各自卡片，不出现"A 的卡片里回 B 的内容"。
- **观测点**
  - 前缀拼接：`crates/robit-feishu/src/outbound.rs:296`（`Some(open) if is_safe_at_id(&open) => format!("<at id={open}></at>\n")`）。
  - 前缀字符集/长度守卫：`outbound.rs:151-157`（**注意：在 `outbound.rs`，不在 `platform.rs`**）。
  - 编辑路径是否重新拼前缀：`crates/robit-feishu/src/outbound.rs` 的 `edit_message` → 与 send 共用投影/预算路径（`outbound_budget.rs`）。
  - 已有单测 `edit_preserves_the_at_prefix`（`outbound.rs:1615`，断言 `outbound.rs:1643`）——**但它跑的是假飞书 wiremock**，只证明"我们把带前缀的串发出去了"，**没有**证明真机 PATCH 后客户端仍渲染 @。本项就是补这一刀。
  - 入站侧 @ 占位剥离（避免把自己的 @ 又读进上下文）：`crates/robit-feishu/src/inbound_map.rs`（六种 `msg_type` 映射与 @ 剥离，§6.9 第 2 组）。
- **若不符要改哪里**
  - 真机 PATCH 后 @ 丢了 → 是飞书服务端行为（编辑覆盖卡片导致 at 解析失效），**必须**回填设计 §8-1 并把群聊改走 `reply`（挂 thread）的裁定重开；切换成本集中在一个函数（J9）。
  - 串话 → `chat_id` 约定问题：`platform.rs` 的 chat_id 生成（§6.9 第 2 组断言集），以及基座会话键 `[app.bot] instance_id` 命名空间（CLAUDE.md `[app.bot]`）。
  - 群聊不想带 @ → 前缀唯一出处 `outbound.rs:296`。

---

## S5. 连续编辑撞 429 时的日志形状

（§6.9 第 5 项；验 C7/C8、§8-3）

- **操作步骤**
  1. 让模型产出一段会分很多次 flush 的长回复（或把 `[channels.feishu_bot] edit_min_interval_ms` 临时调到 `50`，缺省 250ms，`crates/robit-feishu/src/config.rs:35`），逼出单卡片 > 5 QPS。
  2. 另一台机器用同 app 凭据狂发 `PATCH` 到同一条消息（可选，更直接）。
  3. 撞到 429 后**立刻**看日志，并把响应头全量抓下来（`curl -i` 或加一层代理）。
  4. 429 之后马上**再发一条新消息**（同会话），看它是否被冷却挡住。
- **预期观感**
  - 一条 429/频控族的 WARN/ERROR，带归因标签（`what=edit`）。
  - **关键**：edit 的 429 **不得**冷却 per-chat 发送桶 —— 第 4 步的新消息应当**照常立刻发出**，不排队、不 `RateLimited`。
  - 本地节拍器按 `x-ogw-ratelimit-reset` 起退避（若该头真存在）。
- **观测点**
  - 头名常量：`outbound.rs:118` `RATELIMIT_RESET_HEADER = "x-ogw-ratelimit-reset"`；读取与夹紧 `protocol.rs:282-306`，`MAX_RETRY_AFTER_SECS = 3600`（`protocol.rs:288`，夹紧点在 `protocol.rs:306`）。
  - 冷却是否只作用于发送桶：`outbound.rs:212-218` 的 `arms_send_bucket` 字段与其上的注释（Task 10 变异测试 M1 抓的就是这个）；执行点 `outbound.rs:436-447`（`arm_cooldown`），`outbound.rs:467-485`。
  - edit 走 per-message 节拍、从不碰 per-chat 桶：`outbound.rs:632`；回归单测断言 `outbound.rs:2151`（注释）与 `outbound.rs:2189`（`assert_eq!(state.cooldown_remaining_ms, 0)`）。
  - 宿主可读快照：`adapter.outbound_state()`（`outbound.rs:867-880` 的 `cooldown_remaining_ms`）。
- **若不符要改哪里（本项同时产出三个待回填数据）**
  1. **`x-ogw-ratelimit-reset` 是否真存在**：若真机 429 响应里**没有**这个头 → 我们永远走配置缺省（`config.rs:31` `FEISHU_COOLDOWN = 15s`），回填 §8-3。
  2. **秒数语义**：确认它是"**相对**剩余秒数"还是"**绝对**时刻（epoch）"。我们按 `Duration::from_secs(secs)` 当**相对秒**用（`protocol.rs:306`）；若真机给的是 epoch 时刻，`MAX_RETRY_AFTER_SECS = 3600` 的夹紧会把每次冷却夹到 1 小时——**这是会导致长时间静默的错误解释**，必须改 `protocol.rs:294-306` 的换算并回填 §8-3。
  3. **`3600` 是否合理**：真机若观测到 reset > 3600，夹紧会把退避低估、我们更早再撞一次；按实测值上调 `protocol.rs:288`。
  4. 若 edit 的 429 冷却了发送桶 → `outbound.rs` 里 `arms_send_bucket` 被错误置 `true`，改调用点（这是回归，不是存疑）。

---

## S6. 断网自动恢复 + **超过服务端 `ReconnectCount` 的长断网**

（§6.9 第 6 项；Task 9 关键回归）

- **操作步骤**
  1. **短断**：机器人正常连上后，拔网线/禁网卡 **60 秒**，再恢复。
  2. **长断（本项重点）**：恢复后重启进程，再断网**超过** `ReconnectCount × ReconnectInterval`（默认 `-1` = 无限、`120s` 间隔：`crates/robit-feishu/src/feishu_ws/client.rs:125-127`；真机服务端下发的值会覆盖缺省，`client.rs:144-146`，**先抓下真实值再算时长**，一般断 **15–25 分钟**）。恢复网络。
  3. 两种情况都不重启进程，断网期间**不要** Ctrl+C。
  4. 恢复后单聊发一条消息看能否得到回复。
- **预期观感**
  - 短断：掉线 → 自动重连 → 恢复后无需人工干预即可正常对话。
  - **长断：进程活着，网络回来后自己重连成功**。这是 Task 9 把 `Error::Unreachable` 从"永久"改成"可重试"之后**唯一能证明生效**的场景——一刀切按永久处理的旧行为是：`return` + 投 `Disconnected`，永久离线只能靠 systemd 拉起。
  - 长断期间 `reconnect_count` 试尽时会看到 `Unreachable` 归类的日志，但**不**看到"不再重连"。
- **观测点**
  - vendored 层试尽点：`feishu_ws/client.rs:214-219`（`reconnect_count >= 0 && failures >= reconnect_count` → `Error::Unreachable(failures)`）；**注意** `is_permanent()` 把 `Unreachable` 算作永久（`feishu_ws/error.rs:29`），是宿主侧改判的前提。
  - 宿主改判臂：`crates/robit-feishu/src/platform.rs::supervisor_loop 的 Unreachable 臂`（`Err(err @ WsError::Unreachable(_))` → `retry_with_backoff(...)`，臂上注释 `platform.rs::supervisor_loop 该臂上的注释` 写明"必须排在永久守卫之前"）；每轮重进 `client.run` 会重置服务端重连预算（`platform.rs::supervisor_loop 的预算重置注释`，对端 `client.rs:204-208`）。
  - 永久臂（对照组，**长断不该走到这里**）：`platform.rs::supervisor_loop 的 is_permanent 永久臂`，日志原文 `feishu: 长连接被拒绝且不再重连（检查 app_id/app_secret 与连接数上限）`。
  - 状态抖动日志：`platform.rs::observe_states 的 Disconnected 分支`（`State::Disconnected(reason)` → `warn!("feishu: 长连接状态 → Disconnected: {reason}")`）。瞬时抖动**故意不**投 `PlatformEvent::Disconnected`（`platform.rs::observe_states 的"不投事件"注释`），否则每次抖动都会拆会话。
  - 建连成功标记：`client.rs:227`（`connected to feishu`）、掉线 `client.rs:232`（`feishu connection ended`）。
  - 服务端下发参数（算 `ReconnectCount` 真实值的地方）：`client.rs:111-115` 字段、`client.rs:136-146` 覆盖、`client.rs:591-597` 的解析形状（`{"PingInterval":90,"ReconnectCount":3}`）。
- **若不符要改哪里**
  - 长断后进程已退出 / 再也收不到消息，但日志没有"不再重连" → 检查 `platform.rs::supervisor_loop 的 Unreachable 臂` 那条臂是否被 `platform.rs::supervisor_loop 的 is_permanent 永久臂` 的永久守卫抢先（顺序错 = 回归）。
  - 短断能活长断不能 → 每轮没重置预算：核对 `run_once` 是否每轮新建 `Client::run`（`platform.rs::supervisor_loop 的 run_once`）。
  - 长断网恢复后**会话全丢** → 有地方把瞬时 `Disconnected` 也投给了 manager（违反 `platform.rs::observe_states 的"不投事件"注释`）。

---

## S7. 一次 `Ctrl+C` 优雅退出、二次强退；**退出码 1 的二义性**

（§6.9 第 7 项；验 G7）

- **操作步骤**
  1. 真控制台里跑 `robit-feishu`，`Ctrl+C` **一次**，等它收尾，立刻 `echo $LASTEXITCODE`（cmd 用 `%ERRORLEVEL%`）。
  2. 再启动，`Ctrl+C` **两次**（间隔 <1s）。
  3. 制造一次致命失败（故意把 `app_secret` 改错 → 永久拒绝，见 S12），启动后等它自己退出，记录退出码。
  4. 补测 VS Code 内嵌终端 / ConPTY 场景各一次 `Ctrl+C`。
- **预期观感**
  - 一次：进程在有限窗口内收尾退出（在途回合被打断而不是僵死）。
  - 二次：立刻强退。
  - ConPTY 场景 **Ctrl+C 也有反应**（`main.rs:196-204` 说明共享 `spawn_shutdown_watch` 同时认 0x03 字节）。
- **退出码分流（评审 M-3 已落地，本节按最终事实写）**
  | 码 | 含义 | 出处 | 重启有用吗 |
  | --- | --- | --- | --- |
  | `0` | 正常停止（一次 Ctrl+C / SIGTERM，优雅收尾） | `main.rs:239` 之后自然返回 | 不适用 |
  | `1` | 第二次 Ctrl+C 强退 | 基座 `spawn_shutdown_watch`（robit-chatbot，平台宿主不得复用） | 无用——有人主动要求的 |
  | `111` | 工作目录被另一实例锁住 | `main.rs:75-79` → `exit_code::LOCK_HELD` | 无用——另一实例还在跑 |
  | `112` | 缺配置 / 配置非法 / 首次连接失败 / manager 构造失败 | `main.rs:94`、`:118`、`:146`、`:170`、`:188` → `exit_code::CONFIG` | 无用——要改 config.toml |
  | `203` | 长连接被永久拒绝，supervisor 已放弃重连 | `main.rs:215`、`:232-236` → `exit_code::LINK_FATAL` | **可能有用**——换凭据或平台恢复之后 |
  - 常量定义在 `main.rs:38-45`（`mod exit_code`）；分诊与两条日志在 `main.rs:215-236`。
  - 首次运行没配 `config.toml` **不再以 panic 收场**：那是一条人话提示 + `112`（`main.rs:83-96`）。
    改前实测过的 `101`（`.expect()` 的 panic 退出码）已不复现，旧转录不要再引用。
- → **systemd `Restart=` 的选择因此定了**：`Restart=on-failure` 会把 `111`/`112` 也当崩溃反复拉起
  （配置没填对时就是一场纯粹的重启风暴），而 `203` 重启**可能**有意义。推荐
  `Restart=always` + `RestartSec=5`，或用 `ExecStopPost` 按码分诊；**不要**用
  `Restart=on-failure` 配 `112`。详见 README「运行飞书 Bot」的部署一节与 CLAUDE.md 的退出码表。
  - **未取证**：`0` / `1` / `111` / `112` / `203` 五档的真机实测退出码**本轮没有做过**——
    本任务无真机凭据，S7 全部步骤留待冒烟。真机要逐档确认：一次 Ctrl+C → `0`；
    两次 → `1`；同目录双实例 → 第二个 `111`；删掉 config.toml → `112`；
    故意写错 `app_secret`（见 S12）→ `203`，且日志有"进程以退出码 203 结束"。
- **观测点**
  - `main.rs:206`（`spawn_shutdown_watch`）、`main.rs:215`（`supervisor_fatal()`）、
    `main.rs:216-236`（分诊 + 两条日志 + `exit_code::LINK_FATAL`）、`main.rs:238`（收尾留 200ms flush）、
    `main.rs:196-204`（终止请求由基座统一收口，同时认 0x03 字节）。
  - 优雅收尾标志：`INFO robit-feishu bot has stopped`（`main.rs:239`）——**只在非致命路径出现**
    （`main.rs:232-236` 先 `exit(203)`）。这是"优雅 vs 致命"最省事的判别行。
  - supervisor 自己 cancel 的痕迹：`platform.rs::supervisor_loop 的关停 debug`（`feishu: supervisor 收到关停信号`）、`platform.rs::supervisor_loop 的随关停 debug`（`feishu: 长连接已随关停退出`）。
- **若不符要改哪里**
  - 一次 Ctrl+C 僵住不退 → `manager.run` 的 `drain_agents` 窗口（`main.rs:206` 上方注释所指）或 `shutdown` token 未传给 `connect`。
  - ConPTY 无反应 → 基座 `spawn_shutdown_watch`（`robit-chatbot`，禁改，交控制器）。
  - ~~需要可区分退出码~~ **已完成（M-3）**：`111`/`112`/`203` 三个专用码已落地（`main.rs:38-45`），
    各自的行为变更已进 CHANGELOG。若真机测出某档仍是 `1`，说明那条路径没接上分诊。

---

## S8. 【决定性】抓一次卡片回传帧的 WS `type` 头

（§6.9 第 8 项；设计 §2 非目标 / **§8-7**）

- **为什么单列**：设计 §8-7 明写"属推断非原文，需真机抓帧证实"。官方 Go SDK 与 `feishu-ws` 都在 `type != "event"` 时**不分发也不 ACK**，而官方文档说卡片回传走长连接。**这个结论决定"按钮式工具确认"能否纯上层实现**：
  - 若 `type == "event"`（推断成立）→ 后续按钮确认是**纯上层功能**，vendored 层不用动。
  - 若 `type` 是别的取值 → 卡片回传**当前被 vendored 层直接丢弃且不 ACK**（会触发服务端重推），必须加 **vendored delta** 才能做按钮确认，§7 之后的快速跟进项代价大幅上升。
- **操作步骤**
  1. 临时给应用挂一张带按钮的卡片（可用飞书卡片搭建工具或另写脚本走 `im/v1/messages` 发送，`card_mode` 已砍掉，J2——所以这一步**不走 robit 代码**，只要同一 app 凭据即可）。
  2. 同时让 `robit-feishu` 在跑（同 app 只能一个连接收事件，C1——脚本发送、robit 接收）。
  3. 在飞书客户端**点击卡片按钮**触发 `card.action.trigger` 回传。
  4. 抓 vendored 层的分诊日志：把 `robit_feishu` 的 `debug` 级打开即可看见 `client.rs:470` 那行（`ignoring feishu data frame`，带 `%kind`）。
  5. **记下 `kind` 的确切字符串取值**（我们要的是这个）。
- **预期观感**
  - 理想（推断成立）：**看不到** `ignoring feishu data frame`，而是看到 `debug ... "feishu event"`（`client.rs:476`），即回传以 `type=event` + payload 内 `card.action.trigger` 二级路由进来。
  - 反之：看到 `ignoring feishu data frame` 且 `kind=<非 event 的取值>` → 推断被否。
- **观测点**
  - 分诊点：`crates/robit-feishu/src/feishu_ws/client.rs:469-472`（`if kind != "event" { tracing::debug!(%message_id, %kind, "ignoring feishu data frame"); return None; }`），注释在 `client.rs:468`。
  - 头名常量：`feishu_ws/frame.rs` 的 `frame::TYPE`（读头点 `client.rs` 分诊处）。
  - 旁证：帧的 `type` 头与分片/`message_id` 同源（`client.rs:458-467`）。
- **若不符要改哪里**
  - 非 `event` → 需要 vendored delta（改 `client.rs:469` 的分诊允许回调族 + 3 秒内 ACK + 回调 `token` 延时更新，C4）。**这是新增 delta，必须走 VENDOR.md delta 清单 + `tools/revendor.ps1` 的重写规则同步**，且要回填设计 §2/§8-7。**不要在本任务里动 vendored 代码**（禁改）。
  - 抓不到任何回传帧（点按钮后日志全静默）→ 说明应用未订阅卡片回传方式或长连接回调模式没配（回"事件与回调"页检查回调订阅方式），先把配通再重测。

---

## S9. `230025` 的 30KB 分母：1000 还是 1024 进制？分的是哪个体？

（设计 **§8-3**；影响两个常量）

- **操作步骤**
  1. 用真实 `app_id/secret` 走 robit 自身路径发超长卡片：让模型输出恰好若干 KB 的长文本，逐步加码（例如 28KB、29KB、29.5KB、30KB、30.5KB、31KB 各一条），直到服务端回 `400 / 230025`。
  2. 更可控的做法：临时把 `[channels.feishu_bot]` 之外的字节闸门绕过不方便，所以**用 `curl` 直接发**同一 app 的 `im/v1/messages`，body 里 `content` 逐字节加长，二分找到真实边界（记 `N*` = 最后一个成功的**请求体字节数**，以及**卡片 `content` 字段自身字节数** `C*`）。
  3. 同一条长内容再用 `PATCH` 编辑一次，看是否同一分母（C6/C7 说"体积上限与发送一致"，需证实）。
  4. 用**中文 + emoji + 大量引号/反斜杠/换行**各来一轮（转义膨胀），确认边界随转义数变化 → 证实分母算的是**序列化后**的字节。
  5. 顺带核 `230025` 的 HTTP 状态码是否真为 `400`（§8-3 也问鉴权类错误的 HTTP 状态）。
- **预期观感**
  - 存在一个稳定边界；缺省实现假定**卡片 `content` JSON 自身 ≤ 30000 字节（1000 进制）**，并给外层信封留 512 字节头寸。
- **观测点**
  - 常量：`crates/robit-feishu/src/protocol.rs:160` `CARD_BODY_BYTE_LIMIT: usize = 30_000`；一级判定 `protocol.rs:173`（`content_json.len() <= CARD_BODY_BYTE_LIMIT`，`fits_card_budget`）。
  - 外层信封头寸：`crates/robit-feishu/src/outbound_budget.rs:99` `REQUEST_ENVELOPE_ALLOWANCE: usize = 512`；可用预算 `outbound_budget.rs:102`（`L1_BYTE_BUDGET = 30000 - 512 = 29488`）；二级终闸 `outbound_budget.rs:374-378`（`request_body_json.len() > CARD_BODY_BYTE_LIMIT`；注释 `outbound_budget.rs:374-376` 自己就标注了"这里复用的常量在 C6 里说的是**请求体**"这一分母歧义）。
  - 单测把当前口径钉死：`protocol.rs:521-523`（`card_body_byte_limit_is_30_000`）、`outbound_budget.rs:728-748`（`request_envelope_allowance_covers_the_measured_outer_layer`，实测外层 512 的一半以内）。
  - 实测请求字节数：抓 outbound HTTP（代理或 `RUST_LOG` trace 里的 body 长度；send 走"已量过的字符串当 body"，见 `outbound.rs:122-124`）。
- **若不符要改哪里**
  - 若真机分母是 **30720（1024 进制）**：上调 `protocol.rs:160` → `30_720`；同步核对 `outbound_budget.rs:102` 的 29488 与 `outbound_budget.rs:337` 注释里的 `29848 < 30000` 算式（注释会变旧，一起改）。
  - 若分母算的是**整个请求体**而非 `content`：把 `protocol.rs:173` 的一级判定改为按请求体口径，或直接收紧 `outbound_budget.rs:99` 的 512 到真实外层大小（实测外层大小 = 第 2 步记的 `N* - C*`）。
  - 若 `230025` 的 HTTP 状态不是 400：改错误分族的 HTTP 判定（`outbound.rs` 的 `classify` / `Attempt` 归族路径 `outbound.rs:412` 起），并把真实状态码回填 §8-3。
  - 若 PATCH 与 POST 分母不一致：需要给 edit 单列预算常量（现共用 `CARD_BODY_BYTE_LIMIT`，见 `outbound.rs:1491-1492`、`:1530-1535`）。

---

## S10. `open_id` 真实长度上限 → 校核 `is_safe_at_id` 的 64 保守界

（设计 §8-3 派生；官方只给了**自定义 `user_id`** 的 64）

- **操作步骤**
  1. 收一条消息，从事件 payload 里把发送者 `open_id` 原样打出来，记 `len()`。
  2. 换不同身份各测一次：本租户普通成员、租户管理员、外部联系人（若有）、同群里的另一个用户。
  3. 若可跨租户/跨企业联调，取一个外部 `open_id` 再量一次。
  4. 顺带记 `union_id` / `user_id`（若有）长度，便于区分官方那条 64 到底说的是谁。
- **预期观感**
  - 官方 open_id 示例是 `ou_` + 32 hex = **35 字符**；实现取 **64** 作保守上界，应当全部放过。
- **观测点**
  - 守卫本体：`crates/robit-feishu/src/outbound.rs:151-157`——`!open_id.is_empty() && open_id.len() <= 64`（**64 在 `outbound.rs:153`**）+ 字符集白名单 `[A-Za-z0-9_-]`（`outbound.rs:154-156`）。
  - 唯一消费点：`outbound.rs:296`（不通过守卫就**不加 @ 前缀**，静默降级——见下）。
  - 文档注释自己已声明"64 是保守上界不是官方口径"（`outbound.rs:142-146`）以及"防挂死下限已移到 `shrink_to_card_budget` 的预算夹取，不依赖本函数"（`outbound.rs:149-150`，对端 `outbound_budget.rs:173`、`:996` 的回归说明）。
  - 注入面单测：`outbound.rs:2421`（I-4 注释）、`outbound.rs:2429`（`"newline"` 用例把 `\n` 塞进 open_id 验被拒）。
- **若不符要改哪里**
  - 真机出现 **>64 字符的合法 open_id** → 群聊会**静默丢失 @ 前缀**（`outbound.rs:296` 的 guard 落到"不加前缀"分支），观感是"回复里没有 @ 人"。上调 `outbound.rs:153` 的 `64` 到实测上界 + 余量，并同步 `outbound.rs:142-146` 的注释口径。
  - 若真机 open_id 出现白名单外的字符（如 `.`）→ 改 `outbound.rs:154-156` 的字符集；**注意**这条白名单是挡住"远端可控 open_id 往我们主动发出的卡片里塞标签"的**唯一防线**，放宽必须同时保留 `<`、`>`、`"`、`\n` 被排除。
  - 无论是否命中，都要把"实测最长 open_id 长度 + 是否跨租户"回填设计 §8-3。

---

## S11. 上传限额的进制口径：图片 10MB / 文件 30MB 现按 **1024²**

（设计 C12 未给进制；`outbound.rs` 现按 1024²）

- **操作步骤**
  1. 造两张图：一张 `10,485,761` 字节（刚过 1024²×10）、一张 `10,000,500` 字节（刚过 1000²×10 但**没**过 1024²×10）。
  2. 各发一次让 bot 回图（或直接触发 `send_file` 路径）。
  3. 同样造两个文件：`31,457,281` 字节（刚过 30×1024²）与 `30,500,000` 字节（过 30×1000²、未过 30×1024²）。
  4. 记录：哪些被**本地预检**挡下（零请求）、哪些发了出去但被飞书拒。
  5. 边界内侧各发一张合法文件（例如 9.9MB 图 / 29MB 文件）确认能真发成功。
- **预期观感**
  - 本地预检按 **1024²** 判定；`10,000,500` 字节的图**放过本地**、然后由服务端定生死。
  - 若服务端按 1000 进制，就会看到"本地说合规、飞书说超限"的错位——这正是本项要暴露的。
  - 超限时**一个上传请求都不发**（设计意图见 `outbound.rs:748-752`）。
- **观测点**
  - 图片常量：`outbound.rs:134-138`（`IMAGE_UPLOAD_MAX_BYTES: u64 = 10 * 1024 * 1024`，**在 `:138`**）。
  - 选择哪个上限：`outbound.rs:753-757`（图片用上面常量；文件读 `<Self as PlatformAdapter>::capabilities().max_upload_size`，**不另抄 30MB 字面量**）。
  - 文件侧权威值定义在 caps：`crates/robit-chatbot/src/adapter.rs:203-222`（`PlatformCaps::feishu()` 的 `max_upload_size: 30 * 1024 * 1024`，**禁改**，交控制器）；本 crate 的断言镜像 `platform.rs 的测试 platform_identity_is_feishu`（`assert_eq!(caps.max_upload_size, 30 * 1024 * 1024, "C12：文件 30MB")`）。
  - 预检错误文案（本地挡下时用户看到的话）：`outbound.rs:760-766`（"…体积超过上传限额（{}B > {}B），未发送上传请求（C12）"）。
  - GIF/像素维度（非 GIF ≤12000×12000、GIF ≤2000×2000、不支持 0 字节，C12）**当前本地不校验**——真机若报"图片格式/尺寸类"错误，先在这里加，而不是调字节数。
- **若不符要改哪里**
  - 真机报"体积超限"而本地放过了 → 飞书按 1000 进制：改 `outbound.rs:138` 为 `10 * 1000 * 1000`；文件侧要同步 `adapter.rs:222`（禁改 → 交控制器），并把"两处必须一起改"写进 CHANGELOG。
  - 真机报"文件类型不支持" → `file_type ∈ {opus,mp4,pdf,doc,xls,ppt,stream}`（C12）的映射缺项，改 `outbound.rs` 的上传 `file_type` 推断。
  - 若 caps 与 `IMAGE_UPLOAD_MAX_BYTES` 出现"两个数"漂移 → 以 `adapter.rs:222`（文件）/ `outbound.rs:138`（图片）为唯一出处，别加第三处。

---

## S12. 凭据错误的形状：**不会**在 `connect()` 同步失败

（Task 9 已知观感差异；验是否需要新 delta）

- **操作步骤**
  1. 把 `app_secret` 改成一个明显错的值（保留 `app_id`）。
  2. 启动 `robit-feishu`，**掐表**记录从"启动"到"进程退出"的耗时。
  3. 看日志是否出现"启动成功"迹象（`INFO robit-feishu bot is running`）后才报错。
  4. 只把 `app_id` 写错（缺 `cli_` 前缀 / 空串）各测一次。
  5. 再用**有权限但没开长连接**的应用凭据测一次（对照）。
- **预期观感（当前实现就是这个形状，本项是**确认它可接受**）**
  - `connect()` **同步不报错**（vendored 层没有"只试一次"的接口，`Client::run` 内部自带重连循环）→ 进程继续走到 `INFO robit-feishu bot is running`。
  - 随后**一次** `POST {domain}/callback/ws/endpoint` 往返（C3；请求体 `{"AppID","AppSecret"}` 首字母大写、无 `/open-apis` 前缀）被判永久拒绝 → 日志 `feishu: 长连接被拒绝且不再重连（检查 app_id/app_secret 与连接数上限）`（`platform.rs::supervisor_loop 的 is_permanent 永久臂`）→ 投 `PlatformEvent::Disconnected` → **进程以退出码 203 结束**（`main.rs::exit_code::LINK_FATAL`，分诊段见 S7 的表）。
  - **endpoint 只被打一次**（不重试）——这条已被单测钉住：`platform.rs 的测试 connect_reports_endpoint_rejection_as_disconnected_without_retrying`（`connect_reports_endpoint_rejection_as_disconnected_without_retrying`）+ `platform.rs 的测试 permanent_refusal_stops_retrying`/`permanent_refusal_marks_fatal_and_cancels_shutdown`（永久错误只投一条 `Disconnected`）。所以真机上"一次往返"的观感与测试一致。
  - 用户/运维观感：像"起来了但立刻死了"。
- **观测点**
  - 永久分类臂：`platform.rs::supervisor_loop 的 is_permanent 永久臂`；`Error::is_permanent()` 取值集 `feishu_ws/error.rs:26-31`（`Rejected` / `Unreachable` / `Tls`）。
  - endpoint 往返：`feishu_ws/client.rs:255-256`（`connect()` 首步 `self.endpoint(settings)`）。
  - vendored 层的拒绝日志（对照）：`client.rs:237-240`（`feishu refused the connection`，`warn!`）。
  - 致命标志 → 退出码链：`platform.rs::supervisor_fatal`（`supervisor_fatal`）→ `main.rs:215` → `main.rs:232-236`（`exit(203)`）。
- **若不符要改哪里**
  - 若出现"反复重试 endpoint" → 违反 `Error::Rejected` 应判永久；先确认 `is_permanent()` 的 `Rejected` 臂是否真覆盖到本例。
  - 若观感不可接受（需要"凭据错立刻失败、零噪音启动"）→ 需要给 vendored 层加**新 delta**（暴露一次性 `fetch_endpoint()` 供宿主预检），或在本 crate 侧 `connect()` 之前先用 `token.rs` 打一次 `auth/v3/tenant_access_token/internal` 做凭据自检（后者不碰 vendored，优先）。选定后回填设计 §6.2/§8 并进 CHANGELOG。
  - 若耗时过长（endpoint 请求挂很久才判死）→ 传输层超时归 vendored 层 `tls`/reqwest 配置（`feishu_ws/tls.rs`、`client.rs` 的 client 构造），记下实测秒数再决定。

---

## S13. README 控制台页面名 + **缺"添加机器人应用能力"这一步**

（文档缺陷，本任务只登记不改；定稿后回填 `README.md` / `README.cn.md`）

- **操作步骤**
  1. 打开飞书开放平台后台，逐字记录：订阅事件那个页面的**确切名称**（"事件订阅" 还是 "事件与回调"）、订阅方式开关的**确切文案**（是否为"使用长连接接收事件"）。
  2. 记录"应用能力"页面里"机器人"能力的**确切入口文案**。
  3. **在一个全新应用上按 README 现有步骤从零走一遍**，看在哪一步卡住（预期卡在 P2）。
- **预期观感 / 已知缺口**
  - 当前 README 两处都写的是 **「事件与回调 / Events & Callbacks」** 并自带"两种叫法、以实际页面为准"的免责括注：`README.cn.md:120`、`README.md:138`。
  - 当前 README 的应用准备步骤里**没有"添加机器人应用能力"**这一步（`README.cn.md:117-120`、`README.md:135-138` 只讲订阅方式与事件）。缺它**收不到** `im.message.receive_v1`——这是**新用户的第一个卡死点**，必须补。
- **观测点**：控制台页面文案 + 空应用按 README 走一遍的实际结果。
- **若不符要改哪里**
  - 页面名定稿 → 改 `README.md:138` 与 `README.cn.md:120`，**删掉"两种叫法"的括注**，改成确定的一个名字。
  - 补步骤 → 在 `README.md:135-138` 与 `README.cn.md:117-120` 的准备列表里插入"应用能力 → 添加机器人"一条（含权限名，见 P3）。
  - 本任务**不改 README**（授权范围仅两份文件）→ 结论交控制器落笔。

---

## S14. `--global-storage` 真生效 + 单实例 WARN 必须出现

（feishu 是**唯一真读该 flag** 的 bot crate）

- **操作步骤**
  1. 在 A 目录不带 flag 启动，确认会话库落在 `A/.robit/memory/robit.db`。
  2. 停止，同一目录带 `--global-storage` 启动，确认库变成 `~/.robit/memory/robit.db`（**且 A 目录里的旧库不再被读写**）。
  3. 对话几句后停止，检查全局库里确有本次会话。
  4. **跨目录双实例**：`robit-feishu --workdir A` 与 `robit-feishu --workdir B`（同一 `app_id`）同时起，看两边的启动日志。
  5. **同目录双实例**：`--workdir A` 起两次，看第二次是否被目录锁挡住。
  6. 分别给 A、B 配**不同**的 `[app.bot] instance_id` 再双实例跑一轮（验证会话命名空间，见 CLAUDE.md `[app.bot]`）。
- **预期观感**
  - 步骤 2 的库路径切换**真的生效**（三宿主现已同口径：`robit-qq` / `robit-wechat` 的
    `--global-storage` 也已接线，见提交 `ece7ed9`；改前那两个是 inert flag，本 crate 当时是唯一生效的）。
  - 步骤 4：**两个进程都启动成功**（目录锁锁不住跨目录），但**两边日志里都必须出现单实例 WARN**；实际只有其一收到事件（发消息只有一边动）。
  - 步骤 5：第二次启动**直接失败退出**，退出码 **`111`**（`无法锁定工作目录 …`，
    `main.rs:75-79` → `exit_code::LOCK_HELD`；M-3 之前是 `exit(1)`，已不适用）。
- **观测点**
  - flag 接线：`main.rs:57-59`（声明）、`main.rs:97-103`（落到 `config.app.global_storage = Some(true)`）。
  - 目录锁：`main.rs:75`（`DirectoryLock::acquire(&working_dir, "robit-feishu")`）与其上的注释 `main.rs:72-74`（只锁同 workdir）。
  - 单实例 WARN 出处：`platform.rs::connect 的 C1 注释`（"启动时 `warn!` 一次 C1 单实例告警"）与文案体 `platform.rs::connect 的单实例 WARN 文案`（"只有其一收到事件（长连接为集群模式，不广播）… DirectoryLock 只锁同一工作目录"）；同处还有 `DirectoryLock::acquire` 字面量的引用 `platform.rs 的测试 main_wires_the_bootstrap_chain_in_order`。
  - 库路径实际消费者在 `robit-agent::memory` / `storage`（本清单只需看结果路径，不必读其码）。
- **若不符要改哪里**
  - 步骤 2 库仍在 A → flag 落空：查 `main.rs:99-103`（`get_or_insert_with(Default::default)` 是否真被 `ChatbotManager` 读到）与 `[app] global_storage` 在配置里的优先级。
  - 步骤 4 没 WARN → `platform.rs::connect 的 C1 告警段` 的 warn 调用被条件挡住或位置在 `connect()` 之后（必须启动就提示）。
  - 步骤 6 两个实例会话互相劫持 → `instance_id` 未生效（`[app.bot] instance_id` 命名空间，CLAUDE.md）；跨目录双实例本就不被支持（C1），WARN 是唯一防线，别试图"修好"它。

---

## S15. 回合收尾是否对同一内容卡片**多打一次 PATCH**；编辑中途失败后用户的观感

（Task 11 未加去重位；§2 反目标边缘）

- **操作步骤**
  1. 发一句**极短**的问题（答案只有一段，模型不再产生后续 delta），观察回合收尾时是否**额外**多一次 PATCH（内容未变也要看请求是否发出）。
  2. 让答案在倒数第二次 flush 后**内容不再变化**（例如末段是空白），看收尾 flush 是否仍发请求。
  3. 中途制造编辑失败：在回合进行中把网络切断（或用假凭据起第二个连接挤掉，或让答案触发 230031 超 14 天时限——后者难造，可用旧 msg_id 的会话）。然后观察**已经发出去的那张卡片**最终停在什么状态、多久才恢复。
  4. 记录第 3 步里"用户盯着旧提示卡"的时长。
- **预期观感**
  - 收尾 flush **当前没有"内容未变则跳过"的去重位**（Task 11 未加），因此同一内容会被再 PATCH 一次——本项先量代价：多一次请求吃掉 5 QPS 头寸里的一格，但用户无感。**只有当真机因此频繁撞 429 时才需要修**。
  - 第 3 步是**真正的用户观感风险**：编辑一旦被判死（`edit_broken`），剩余内容**安静等待**回合收尾才兜底补发一条 —— 用户在回合剩余时间内看到的是**停在旧内容的卡片**，最后突然多出一条完整消息（§2 反目标的"部分形态"）。
- **观测点**
  - 收尾无去重：`crates/robit-chatbot/src/frontend.rs:456-471`（`final_flush` 时即使 `text.is_empty()` 也继续；`frontend.rs:460` 的早退条件是 `text.is_empty() && !final_flush`）→ 每次收尾都会拿 `full` 再走一遍 `edit`（`frontend.rs:490-496`）。
  - "判死后安静等待"臂：`frontend.rs:484-489`（`DEBUG [chatbot] 本回合编辑已判死，剩余 N 字随回合累积等待收尾`）。
  - 判死落点：`frontend.rs:497-505`（`WARN [chatbot] in-place edit failed（不回落 send）`）；一次失败即 `*broken = true`。
  - 兜底 send：`frontend.rs:527-536`（`WARN [chatbot] 编辑不可用，回合收尾补发一条兜底`），且一回合最多一条（`frontend.rs:454-455` 注释 + 收尾处 `turn_text` 清零）。
  - 适配器侧"判死后零请求"：`crates/robit-feishu/src/outbound.rs` 的 msg_id 不可用标记（判死依据说明 `outbound.rs:229-232`）。
- **若不符要改哪里**
  - 真机确认多余 PATCH 有代价 → 加"上次已写内容"去重位；**但 `frontend.rs` 属 `robit-chatbot`（禁改）** → 交控制器，或退一步在 `crates/robit-feishu/src/outbound.rs` 的 `edit_message` 里做同串短路（本 crate 可改，代价是基座语义仍在）。
  - 用户被卡在旧提示卡太久 → 缩短"判死后仍等收尾"的策略：同样是基座改动（`frontend.rs:484-489`）→ 交控制器。
  - 若发现"一次网络抖动就把卡片永久判死" → 违反 `outbound.rs:229-232` 的判死依据（传输层失败不该带 `Option<Reject>`），那是**本 crate 的 bug**，可直接修。

---

## S16. 多实例 / 多 app 共存：同 app_id 起两个实例，只有其一收到事件

（C1；与 S14 步骤 4 互补——本项验的是**事件投递归属**，不是 WARN 文案）

- **操作步骤**
  1. 同 `app_id`、不同 workdir（A/B）起两个实例，两边日志分别开 `DEBUG`。
  2. 单聊发一条消息 → 看哪一边收到 `feishu event`。
  3. **连发 6 条**（长连接每应用最多 50 条连接，但集群投递不广播，C1）：记录每条落在哪边。
  4. 起**第三个**实例 C，重复第 3 步，看投递是否在三者间漂移。
  5. 换**不同 app_id**（两个应用）各自起实例，向两个机器人分别发消息 → 应当互不干扰、各自都收到。
  6. 杀掉收到事件的那个实例，再发消息 → 存活实例应当**接手**（验证是"连接选路"而非"粘死"）。
- **预期观感**
  - 同 app_id 多实例：**每条事件只有一个实例收到**，且**不保证同一实例**（可能随连接漂移）→ 结论是"同一 app_id 不得并行跑两个 robit-feishu"（C1），不是"其中一个永远收不到"。
  - 不同 app_id 完全隔离。
- **观测点**
  - 入站事件到达标记：`feishu_ws/client.rs:476`（`debug! ... "feishu event"`，带 `%trace_id`）；ACK 处理紧随其后（`client.rs:473-479`）。
  - 连接建立标记（数连接数）：`client.rs:227`（`connected to feishu`，带 `device_id`）——**记下两边的 `device_id`**，这是"哪条连接在收"的唯一句柄。
  - 单实例告警文案（应出现两次，两边各一）：`platform.rs::connect 的单实例 WARN 文案`。
  - 去重面（同 `event_id` 重推不产生重复回合，G5）：`crates/robit-feishu/src/dedup.rs:21`（`DEDUP_WINDOW = 7h`）、`:24`（`DEDUP_CAP = 4096`）；真机若看到同 `event_id` 两个回合即为 bug。
- **若不符要改哪里**
  - 观察到"一条事件被两个实例都收到" → **推翻 C1 的集群不广播口径**，必须回填设计 §3-C1 与 CLAUDE.md 的单实例告警文案（`platform.rs::connect 的单实例 WARN 文案`），并重新评估 §6.8 触点里所有基于 C1 的裁定。
  - 观察到"第二个实例永远收不到任何事件" → 与 C1 一致（集群选路），无需改码；但要在 README 单实例警告里加一句"多实例不会负载均衡，只会随机丢消息"（`README.md:163`、`README.cn.md:145`）。
  - 同 `event_id` 出两个回合 → `dedup.rs` 窗口/容量或键取值（1.0 事件用 `uuid` 而非 `event_id`，C2）；`inbound_map.rs` 的键提取。

---

## S17. 回合回执表情（`typing`）：加得上、撤得掉、TTL 收得住

（新增于 2026-12-12，实现见 `crates/robit-feishu/src/ack.rs`，设计见 `docs/robit-rfc-bot-typing-design.md` §15）

- **实测结论（2026-12-12，操作者真机，缺省配置）**
  - ✅ **权限前提成立**。没有为回执新增任何权限，沿用已有的 `im:message` 就贴得上、也撤得掉 ⇒ README 里"零新增权限"那句从**推断**升级为**实测**。`im:message.reactions:write_only` 不需要写进前置步骤。
  - ✅ **核心路径正常，收尾无残留**。徽章在提问后立即出现、回合结束后消失，未观察到挂着的徽章 ⇒ 通道单写顺序与 `reaction_id` 追踪成立，`typing_hold_secs` 那条 TTL 在本轮里没被需要过（它仍是兜底，不是主路径）。
  - ⬜ **本次未隔离 / 未构造，仍算待钉**：步骤 3（群聊 A/B 交错下徽章各归各的）、4（写错键名的熔断 WARN 形状）、5（TTL 真的触发一次）、6（`typing = false` 零请求）、7（**硬 `kill` 残留**）、8（会话级码归属），以及"同一条消息重复加同一 emoji 的语义"与"三端渲染差异"。
    其中 4/5/6 在单元层已有 wiremock 用例钉住等价形状（`bad_emoji_key_latches_off` / `ttl_clears_badge_without_turn_end` / `config_switch_gates_the_whole_feature`），真机要补的是**观感**；7/8 是本地造不出来的平台侧行为，保持未钉状态，roadmap 那两条**不因此关闭**。

- **操作步骤**
  1. 缺省配置（`typing` 不写 = 开）发一句会想几秒的话，**立刻**看自己那条消息下面是否出现 ⌨️ 徽章，以及答案卡片出现后徽章是否消失。
  2. 数一次回合的请求数：日志里应有且仅有 **1 发 POST + 1 发 DELETE**（`reaction-add` / `reaction-del` 两类归因）。
  3. 群聊里让 A、B 先后各发一句：确认徽章分别挂在**各自那条**消息上，且 A 的回合结束不会把 B 的徽章撤掉（表按 chat 一份，群是同一个 chat ⇒ 观察实际行为是否可接受）。
  4. 手动 `typing_emoji = "TYPING"`（故意写错大小写）重启：应看到**一条** WARN 点名键名并停用回执，之后日志里不再出现 `reaction-add`，且**收发一切正常**。
  5. 配 `typing_hold_secs = 20`，发一句长任务（>20s），观察徽章是否在 20s 后被自己摘掉（此时回合还没结束）。
  6. 配 `typing = false`：应零表情请求。
  7. **残留实验**：回合进行中 `taskkill /F`（Windows）或 `kill -9`，重新进来后看那枚徽章是否还挂着（预期：**挂着**，这是已承认的边界，见 roadmap）。
  8. 用户侧设置检查：用一个把机器人屏蔽/不在可用范围的账号发一句，看回的是哪个码。
- **要钉死的事实**
  - ~~**只有 `im:message` 够不够**（我们的前提）~~ → **已实测确认：够**（2026-12-12，未新增任何权限）。若别的租户仍报 `231002`，那是可用范围/外部群配置差异，不是权限表缺项。
  - `Typing` 键名在 **PC / 移动 / 网页版**三端各自的渲染与 tooltip 文案（我们假定它是"正在输入"语义）。
  - 同一条消息被同一 app **重复加同一 emoji**：计数 +1、幂等覆盖、还是报错（本地靠表去重，但真机行为决定"两个回合贴在同一句话上"会不会看起来像没撤干净）。
  - 群聊里给**别人**的消息加表情是否撞 `231018`（消息对操作者不可见）。
  - **哪些码属于会话级**（每回合都会白撞一次并 WARN）：`231019` / `231020` / `231021` / `231022` 实测归属，决定要不要做 roadmap 里那条"会话级抑制表"。
  - `typing_hold_secs = 600` 是否够用：真实长回合（`max_steps = 20` + 慢工具）实测最长多久。
  - 600s 兜底与"回合仍在跑"撞车的观感：TTL 先摘了、回合 30 秒后才结束——用户会不会以为机器人停了。
- **观测点**
  - 加/撤请求：日志归因串 `feishu reaction-add` / `feishu reaction-del`（`RejectCtx::what`）。
  - 熔断（配错键名）：`WARN feishu: 加回执表情失败，判定为我们的配置/拼装问题，停用回执表情: ... emoji_type=...`。
  - TTL 摘除：`DEBUG feishu: 回执徽章挂满 ... 主动撤除`。
  - 下线清扫：`DEBUG feishu: shutdown 前清扫 N 枚回执徽章`。
  - 加成功但没回 id（撤不掉的极端形态）：`WARN feishu: 加表情成功但响应里没有 reaction_id`。
- **若不符要改哪里**
  - 权限前提不成立 → 改 README 两处权限步骤 + CLAUDE.md 该段注释（不是改码）。
  - 键名/渲染与预期不符 → 改 `config.rs` 的 `FEISHU_ACK_EMOJI` 缺省值（一行），并在 §15.2 表里订正。
  - 600s 不合适 → 改 `FEISHU_ACK_HOLD`。
  - 群聊"一个 chat 一枚徽章"不够用（要按消息分）→ 把 `ack.rs` 的表键从 `chat_id` 换成 `message_id`，并在 `handle_request` 里改判重口径；这是**本 crate 可自改**的，但要先想清楚基座只给了 `chat_id`（`set_typing(chat_id, ..)`），换键意味着同会话多回合各自贴徽章，观感更吵。
  - 真机发现 `POST` 成功但 `DELETE` 常撞 `231003`（消息已撤回）→ 属正常竞态，`drop_reaction` 已按 debug 处理，别升级成 WARN。

---

## 冒烟后回填责任

### ① 要改**代码常量**的（本 crate 可自改，`robit-chatbot`/`robit-wechat` 的交控制器）

| 触发条件 | 常量 / 位置 | 出处条目 |
|---|---|---|
| 真机 30KB 是 1024 进制，或分母是整请求体 | `CARD_BODY_BYTE_LIMIT`（`protocol.rs:160`）、`REQUEST_ENVELOPE_ALLOWANCE`（`outbound_budget.rs:99`） | S9 |
| 真机 `x-ogw-ratelimit-reset` 是**绝对时刻** | `protocol.rs:294-306` 的换算（不只是常量值） | S5 |
| 真机 reset 可 > 3600s | `MAX_RETRY_AFTER_SECS`（`protocol.rs:288`） | S5 |
| 真机合法 open_id 长 > 64 或含白名单外字符 | `is_safe_at_id`（`outbound.rs:151-157`，64 在 `:153`） | S10 |
| 飞书按 1000 进制判 10MB / 30MB | `IMAGE_UPLOAD_MAX_BYTES`（`outbound.rs:138`）＋ caps `max_upload_size`（**`adapter.rs:222`，禁改 → 交控制器**） | S11 |
| 多余收尾 PATCH 真撞 429 | `frontend.rs:456-471` 加去重位（**禁改 → 交控制器**）；或 `outbound.rs` 的 `edit_message` 同串短路 | S15 |
| 凭据错"先成功后立死"不可接受 | 新增 delta（vendored 暴露一次性 endpoint）或本 crate 侧先打一次 `tenant_access_token` 自检 | S12 |
| ~~致命退出码与二次强退同值不可区分~~ **已解决（M-3）** | `main.rs:38-45` 的 `111`/`112`/`203` 三档已分流；真机只需逐档实测确认 | S7 |

### ② 要改**设计文档**的（**全部由控制器落笔**，本任务不动 `docs/robit-rfc-feishu-bot-design.md`）

| 条目 | 回填位置 | 性质 |
|---|---|---|
| S5 的三项（头是否存在 / 秒数语义 / 夹紧是否合理） | §8-3 | 真机数据替换存疑 |
| S9 的 30KB 进制与分母、`230025` 的 HTTP 状态 | §8-3 | 真机数据替换存疑 |
| S10 的 open_id 真实长度界 | §8-3（新增子项）| 官方口径缺口 |
| S8 的卡片回传帧 `type` 取值 | **§8-7**，并连带 §2 非目标的论据强度 | **决定性**：定"按钮确认是纯上层还是需 vendored delta" |
| S4 群聊 PATCH 后 @ 是否存活、串话观感 | §8-1（群聊是否切 `reply`） | 裁定 reopen |
| S6 服务端真实 `ReconnectCount / ReconnectInterval / PingInterval` | §3-C3 | 用实测值补全"负数=无限"的实际下发形状 |
| S13 控制台页面名、机器人能力步骤 | §6.8 触点 / 文档清单 | 文档缺陷 |
| S16 若推翻 C1 不广播口径 | §3-C1 | 约束级修正 |
| §6.9 `shortcut:` "沙箱禁 bind，全绿只是本地门禁" | §6.9 | **本任务已实测证否**（本机两条 fake_feishu 用例通过）→ 该 caveat 可降级或删除 |

### ③ 要进 **CHANGELOG** 的

- 冒烟过程中任何**用户可感知行为变更**（S7 退出码、S15 加去重位、S12 凭据自检）——按仓库惯例：行为变更必须进 `[Unreleased]`。
- S11 若改动上传限额**进制口径**：这是一次对外可见的阈值收紧/放宽，必须写清"图片 10MB / 文件 30MB 现按 XXXX 进制"。
- 设计 §13 若因 S8 结论改变"按钮式确认"的实施路径描述，同步 roadmap 措辞。

### ④ 责任边界（本次交付时已确立）

- 本任务**未**修改：`docs/robit-rfc-feishu-bot-design.md`、`docs/superpowers/**`、
  `crates/robit-chatbot/**`、`crates/robit-ai/**`、`crates/robit-qq/**`、`crates/robit-wechat/**`、
  任何 `Cargo.toml`、`crates/robit-feishu/src/feishu_ws/*.rs`、`README*.md`。
- 本任务**只**新建/修改：本文件 + `crates/robit-feishu/src/feishu_ws/VENDOR.md` 的
  "provider 合并"与"验证记录"两节。

---

## 附录 A：结果记录表（冒烟时逐行填）

| 条目 | 实测值 / 观感 | PASS | FAIL 差异摘要 | 要改的常量/文档节 |
|---|---|---|---|---|
| S1 收文本 → 原地编辑 | `card created` 次数=___ / `PATCH` 次数=___ | ☐ | | |
| S2 收图 → media + local_path | 文件数=___，大小=___ | ☐ | | |
| S3 长回答单条增长 + 溢出续卡 | 回合内消息条数=___，`turn_len` 单调? ___，溢出时续卡数=___ 且拼回完整? ___ | ☐ | | |
| S4 群聊 @ 编辑后存活 | @ 仍在? ___，串话? ___，`open_id` len=___ | ☐ | | |
| S5 edit 429 日志形状 | 头存在? ___，值语义=___，夹紧合理? ___ | ☐ | | |
| S6 断网恢复（短 / 超 ReconnectCount） | 服务端 `ReconnectCount`=___，断网时长=___，自愈? ___ | ☐ | | |
| S7 一次优雅 / 二次强退 / 致命 | 退出码=___/___/___，`has stopped` 出现? ___ | ☐ | | |
| **S8 卡片回传帧 `type`** | **`kind`=___** | ☐ | | §8-7 |
| S9 30KB 分母 | `N*`=___B，`C*`=___B，外层=___B，HTTP=___ | ☐ | | `protocol.rs:160` |
| S10 open_id 长度界 | 最长=___ 字符，字符集=___ | ☐ | | `outbound.rs:153` |
| S11 上传进制 | 本地挡/服务端挡 矩阵：___ | ☐ | | `outbound.rs:138` |
| S12 凭据错误形状 | 启动→退出耗时=___s，endpoint 次数=___ | ☐ | | `main.rs` / delta |
| S13 控制台页面名 | 确切页面名=___，缺步骤=___ | ☐ | | README 两处 |
| S14 `--global-storage` + 单实例 WARN | 库路径=___，WARN 出现=___边 | ☐ | | `main.rs:97-103` |
| S15 收尾多余 PATCH / 旧提示卡 | 多余 PATCH=___ 次，卡住时长=___s | ☐ | | `frontend.rs:456-471` |
| S16 同 app 双实例投递归属 | 每条事件落在=___，漂移? ___，`device_id`=___ | ☐ | | §3-C1 |

**建议顺序**：S13 → S1 → S3 → S2 → S4 → **S8（优先，决定性）** → S5 → S6 → S7 → S9 → S10 → S11 → S12 → S14 → S15 → S16。
S13/S1/P2 先做，否则后面全收不到事件。

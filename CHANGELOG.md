# Changelog

本项目所有重要变更记录于此文件。

格式基于 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/)，版本号遵循 [语义化版本](https://semver.org/lang/zh-CN/)。

> 历史版本（v0.1.16 及更早）未回溯记录，自 v0.1.17 起维护。发版流程见 `CLAUDE.md` 的「发版流程」一节。

## [Unreleased]

## [0.17.0] - 2026-12-20

### Added


- **`[app.subagent] dump_transcripts`（缺省 false）：把每个子智能体的完整过程落成 JSONL**。开启后写 `<working_dir>/.robit/subagents/<yyyymmdd>/<子id>.jsonl`，**行序即事件真实顺序**：`meta`（终态、归属键、报告字节数）→ `dispatch`（父给的原文）→ 交错的 `text` / `thinking` / `tool_call` / `tool_result` → `turn_complete`。存在的理由：子的实时视图只有封顶 20 条里程碑，一份看着不对的报告否则无从解释——尤其远程部署无法复现时。
  **缺省关是有意的**：它有写盘副作用，走仓库常规的「不配置行为逐字节不变」，**不适用** `enabled` 那次 D4 破例；`dump_transcripts_is_off_by_default` 直接断言未开启时**不在工作区建任何目录**。过期日期目录在每次写入后按**目录名**（不是 mtime——跨盘/容器下 mtime 不可靠）清理，保留 14 天，只认 8 位纯数字目录名，同级其他内容一律不碰。
  两个实现要点都是**被测试逼出来的、不是设计时就想到的**：① 收口点必须放在 `run_child` 末端**一处**，completed / failed / timeout / cancelled 四条路径都过它——分散写必漏，而最可能漏的恰是最需要看过程的 timeout；② **正文要在 `build_report` 之前记录**，因为 `build_report` 会 `take_text()` 把缓冲搬空，之后什么也折不进来。第 ② 条做过变异验证：删掉那次记录，`dump_transcripts_writes_jsonl_in_event_order` 即以「子的正文要落进去」变红。记录点同理从 `execute` 移到 `run_child`——`drive_child` 绕过 `execute`，放上面测试路径就漏采。
- **子智能体（subagent）：把自包含的子任务派给一个独立运行的内层 Agent 在后台执行**（`robit-agent::tool::subagent`，设计见 [`docs/robit-rfc-subagent.md`](docs/robit-rfc-subagent.md)）。四个新工具：`subagent`（派发，立即返回 id）、`subagent_status`（查状态，含**已触碰文件**清单）、`subagent_wait`（等并直接取回完整报告）、`subagent_kill`（终止在途子并回收并发额度）。
  - **买的是什么**：主价值是**上下文隔离**——子的中间过程（读 20 个文件、跑三轮测试）不进父窗口，父只收到一份带执行痕迹的报告；其次是**不阻塞**（派发后父继续工作，完成时在回合边界收到通知）与**并行**（连着派几个就是并发）。
  - **实现形状**：子在工具内部构造一个真 `Agent` 实例并**把它当作 `select!` 的一支来驱动**（不 spawn——`AsyncTaskRunner::submit` 取消时直接 drop work future，spawn 出去会留下一个仍在写文件的孤儿；不 drop 则 `Agent::Drop` 的级联取消自动生效）。整条主循环（压缩、重试、步数闸门、取消检查点）原样复用，**没有新增第二份回合循环**——`run_skill_turn` 已经示范过那样做的漂移成本。终局报告走既有的 `pending` + `handle_async_done` 通路，即 `docs/roadmap.md` 当年点名留给子智能体的那条路。
  - **隔离是三层**：子的 `MemoryMode::Off`（`memory.md` 一个字都不注入）+ 四件记忆工具与 `search_history` 从工具面剔除 + `custom_prompt` 绕过父的 `AGENTS.md`/宿主人格。决策 D2「彻底隔离」。
  - **能力是分身而非无界**：子的工具面 = 父 registry 的**镜像** − 排除集（16 件，六组：`subagent*`×4 结构上杜绝孙智能体、记忆×4、`search_history`、`schedule_*`×4、**`send_file`**、**`generate_image` + `query_task`**——后三件是决策 D7「子不与用户交互、只有一个可交付回合」推出来的）。镜像而非重建，是因为重建会**丢掉宿主自己注册的工具**。为此 `ToolRegistry` 内部从 `Box<dyn Tool>` 改为 `Arc<dyn Tool>` 并新增 `mirror_excluding` / `get`（**公开 API 零破坏**：`register` / `register_boxed` 签名不变）。决策 D3「子必须有写能力」、D6「调度仅主智能体可用」、D7「子不面向用户、不碰异步产物」。
  - **确认**：子的确认姿态**继承父的 `auto_approve`**（不新增配置）。手动模式下子的确认冒泡给同一个真人，来源标在新增的 `ToolCallInfo.origin` 上——**`name` 字段刻意不携带来源**，因为前端按 `name` 查 registry 决定要不要渲染确认按钮。
  - ⚠️ **`[app.subagent] enabled` 缺省为真**，这是对本仓库「新能力一律缺省 off、不配置行为逐字节不变」惯例的**有意破例**（决策 D4，用户拍板）。后果：所有现存部署的系统提示词多出四个工具 schema 与一段委派纪律。**要回到旧行为，显式写 `[app.subagent] enabled = false`**——四个工具全部不注册、提示词段也不追加。
  - **配置面只有四个键**（D5「无角色、无配置」的口径下唯一开口）：`enabled`、`max_parallel`（在途子智能体上限，缺省 4；`0` 视为未配置、超过 16 钳到 16 并 WARN）、`timeout_secs`（单个子的墙钟上限，缺省 900；**`0` = 不限时**）、`dump_transcripts`（过程转写落盘，缺省 **false**——它是本表里唯一走「不配置即关闭」的键，因为要往工作区写文件，**不适用** `enabled` 那次 D4 破例）。报告 16KiB、里程碑 20 条仍是编译期常量。
    `timeout_secs` 的 `0` 与 `max_parallel` 的 `0` 语义**相反**（这里 0 = 不限，那里 0 = 未配置），是刻意跟随仓库对**限制类键**的既有口径（`max_output_bytes` / `max_media_bytes` / `typing_hold_secs` 皆 0 = 不限）——若把 0 当未配置，用户会得到 900 秒却以为自己关掉了上限，这是最容易被误解的行为；`resolve_timeout_maps_unset_zero_and_explicit` 钉住这个相反方向。
    `max_parallel` 的语义是**每 Agent 实例**（每会话/每 chat），进程内总上界为 `活跃会话数 × max_parallel`；封顶理由是 `done_tx` 容量 32 且其 `send().await` 会阻塞生产方，而 Agent 退出时的 drain 只有 5 秒窗口——超配会得到一个**静默丢结果**的配置，所以宁可钳住并说明。缺省与钳位都在 `SubAgentGroup::with_capacity` 收口（robit-ai 只回原值，遵守"解析面不放策略"的既有分工）。所有面向模型的文案（拒绝原因、状态表的"并发上限 N"）读**生效值**而非常量——有变异验证钉着：把文案改回读常量，`rejection_and_status_report_the_effective_capacity_not_the_default` 立刻以"真实上限 2、文案却说 4"变红。
  - **配置化顺带补上一条原本无法覆盖的测试**：超时还是编译期常量时，"子卡住 → 超时收手 → 状态 `timeout` → 报告点名超时"这条路径进不了单测（900 秒），当时只能记进"仍未覆盖"清单。`timeout_secs` 可注入后，`timeout_terminates_the_child_and_reports_it` 用 1 秒超时配 30 秒延迟的 mock 把它变成了常规用例。**变异验证**：把定时分支改成永不就绪，该用例以"应在 1 秒超时附近收手，实际用了 30.03s"变红。
  - **顺带消灭了一条静默不变式**（不改配置面，但影响宿主接线的正确性）：`Agent::with_subagent` 原本在调用那一刻把父的 `max_loop_iterations` 烘焙进子的回合步数，于是宿主必须"先 `with_max_steps` 后 `with_subagent`"——写反了**不报错、不警告**，子的步数悄悄退回默认 20，而 `subagent` 字段是私有的、外部连断言入口都没有，三处宿主只能靠注释互相警告（注释挡不住重构）。现改为**使用点继承**：`Agent::subagent_context_for_call()` 在每次构造 `ToolContext` 时现取父当前的值，builder 顺序彻底无含义。测试 `subagent_child_step_cap_is_independent_of_builder_order` 双向（正序 / 反序 / 未覆盖）断言，且**不需要新增公开 API**（`agent.rs` 的测试模块在同一文件内，可读私有字段）。
    附带纠正一处设计文档的错误：RFC §10-14 原本计划写"源码形状 grep 钉子"去守 `child.turn_cancel()` 必须早于 `child.run(..)` ——那是**不存在**的风险（move 之后再用是 E0382，编译器本来就拦）。RFC 已就地标注纠正，三处宿主的"顺序是硬要求"注释同步改写为事实。
  - **`/stop` 掐不断阻塞中的 `subagent_wait`——这条致命路径现在有测试了**（`stop_interrupts_a_blocking_wait_and_returns_the_claim`，RFC §10-8）。要紧是因为设计文档把"父回合会冻结"判为**可接受**的唯一理由就是"`/stop` 仍能生效"，而那句话此前只是断言。机制：父在跑工具期间 `run()` 的顶层 select 不读 `message_rx`，取消信号走不到工具内部，等待循环里唯一的逃生口是 `ToolContext::turn_token`。**双向变异验证**：拔掉 `select!` 的该分支，用例等满 30.11 秒（正是子响应落地的时刻）变红；拔掉 `release_claim`，用例以"要归还预约"变红。第二条不变式是写用例时才想到的，且比第一条更要紧——`subagent_wait` 是"先占后等"，若在取消这条退出路径上漏掉归还，子的报告日后完成时会被当成"已交付"而**永久静默丢弃**：父被打断、子写完的东西再也不见，两头都不报错，比卡住三十秒难查一个量级。
    同一次补测顺手删掉**两句"看着像在测"的死语句**：`tools_report_unavailable_without_context_handle` 与 `status_tool_surfaces_touched_paths_for_conflict_checks` 末尾各有一句 `ctx.turn_token.cancel();`，后面没有任何断言（早期草稿试探取消路径留下的）。危害不在于多跑一行，而在于后来人 grep `turn_token` 会命中这两处、误以为取消已有覆盖——而当时全仓确实没有任何用例测过这个。无断言的语句比没有语句更坏：它在搜索里长得像覆盖，实际是零。
    另核对出设计文档 §10-13 描述的是一个**没被实现的机制**（写了 `activity_tx` 满则 `try_send` 丢弃，实现却是 `SubAgentFrontend::emitted` 计数器封顶，全文件 `try_send` 零命中）。按原文去测会测一个不存在的东西，已在 RFC 就地划掉并写明实况；顺带记下真实语义的边界：反压靠的是"最多只发 20 次"而非"发送不阻塞"，每次 `on_event` 仍是 `.await`，故父前端拖住时子会等它（最多 20 次）。本次未补该测试（超出 §10-8 范围）。
  - **真机首跑修正（纯文案）**：TUI 实测发现父模型**自己**连着调两次 `subagent_status` 再调 `subagent_wait`，把回合钉住 **103.7 秒**，于是"后台执行、完成时主动通知"这条主价值在实际使用里根本没出场——不是链路坏（日志证实派发 386µs 返回、子的里程碑正常渲染、`handle_async_done` 也确实无需用户输入就自动起了回合），是**给模型的激励写反了**。三处措辞已掰回来：派发返回的占位符从"你可以继续别的工作；也可以随时用 subagent_status / subagent_wait 查它"（前半句弱建议、后半句把轮询并列成同等选项）改成命令式的"**现在请收尾本回合**"并明写冻结代价与"别轮询"；系统提示词 `SUBAGENT_PROMPT_SECTION` 补一条 **Once you dispatch, wrap up the turn**（这一段原本五条纪律讲完"该派什么、不该派什么、别撞文件、报告不是结论"，**独独没有一条讲派发之后该干什么**）；`subagent_status` 的 description 补"**用途是撞车检查，不是进度轮询**"，并把两处"要串行就先 `subagent_wait` 等它完成"改成"等完成通知到了再派下一个"——原句把副作用当成了唯一手段，而通知路径本来就能串行。教训记进 RFC §13-20：**把选择权交给模型的机制，文案就是它的一半实现**，这一半此前只被当作说明书写，27 条用例加十道变异一条都抓不到它。
  - **紧接着把 `subagent_wait` 的缺省等待从 300 秒降到 60 秒**（用户批准），并把**所有行为指导从工具返回值收回到系统提示词**（用户纠正分层）。60 秒的作用是**冻结时长的上界**——即使模型仍选择当场等，回合最坏也只停 60 秒而非 300 秒；到点返回的是事实（"等待结束，仍在途：X。子完成时你会收到通知。"），下一步怎么做由 `SUBAGENT_PROMPT_SECTION` 决定。
    **分层纠正的由来**：第一版我把纠正指令写进了超时返回值（"**现在请结束本回合**、别再调 wait 或轮询 status"）并为此写了断言。用户指出这是错的分层——返回值是"发生了什么"的信源，把"你该怎么做"塞进来会让策略散落在四个工具的文案里、彼此不同步，且没有单一真相源可审。已删净：派发占位符、超时/取消返回值、`subagent`/`subagent_status`/`subagent_wait` 三处 description 里的祈使句全部去掉，只留事实（阶段、代价、通知会到、配套工具各是什么）。
    **诊断仍成立**：`subagent_wait` 的 description 原本就写着"通常**不需要**它 / 只在下一步决策依赖报告时才等 / 代价是本回合停住"——机制、劝退、代价三样齐全，模型照样查两次 status 再 wait 满 103.7 秒。所以病因不是"模型不知道"：schema 属于冷读，派发返回的占位符属于热读，后者一句"也可以随时用 subagent_status / subagent_wait 查它"就压过了前者。另一层也不是文案能解释的：那次是单目标任务，派发后父确实无事可做，日志显示它在两次 status 之间各播报 74 / 65 字、到 wait 那步 0 字直接调工具——形态是"我在替你盯着"，不是"我以为没人会通知我"。所以提示词新增那条 `Once you dispatch, wrap up the turn` 不是在补知识，是在**指定动作优先级**。
    **真机验证（18:34–18:36，模型 qwen4-max）**：派发 529.7µs（`content_len=653` 证明新占位符生效）→ 父 1.3 秒后结束回合（130 字、**0 个工具调用**）→ 子 `ls`+`read`×2 → 18:35:40.220 子停止 → 18:35:40.221 `[async] task done` → **无用户输入自动起回合**、18:35:43.544 送达 817 字报告。全程 `subagent_status` **0 次**、`subagent_wait` **0 次**。✅ **该结论已在删除祈使句之后重新验证**（19:14–19:20，宿主 **`robit-qq`**，非 TUI）：三轮会话共 3 次派发、`subagent_status`/`subagent_wait`/`subagent_kill` **合计 0 次**；其中 19:18:15 **同一批连派两个**（`41ebb876` + `8542b314`）后父在 **2 秒**内以 261 字收尾，两个子 19:18:25 / 19:18:31 分别完成并各自触发一个**无用户输入的通知回合**（2157 字、1049 字汇报）。附带在真机确认了镜像机制（**D7 之前的观测**）：bot 会话的 `child_tools` 含宿主自己注册的 `send_file`（同一行在 18:35 的 TUI 会话里没有它），证明镜像读的是各会话的父 registry 而非全局表；当时那 13 件排除项一个都没漏进去。D7 之后子清单缩为 8 件，见下一条。
  - **决策 D7：子只完成父分派的后台工作，不与用户交互；能力面据此收口**（用户拍板）。排除集从 13 件增至 **16 件**，新增两组：⑤ `send_file`（三个 Bot 宿主在 `main.rs` 自己注册的出站通道，会把文件/图片**直接推给真人**，绕过父对时机与措辞的判断）；⑥ `generate_image` + `query_task`（子在它唯一的可交付回合内**拿不到任何异步结果**）。子因此只剩 `[bash, edit, find, grep, load_skill, ls, read, write]`。
    **这一条同时纠正了本 RFC 自己写错的一处**：§5.3 原文写"`query_task` 保留——子只能看见自己的后台任务，这是隔离不是泄漏"。核对实现后确认方向就错了：全仓只有 `handle_async_done`（`agent.rs`:1941-1942）会把 `TaskRegistry` 写终态，而它只在 `run()` 顶层 select 被调用，`done_rx` 进回合前已被 move 出 `self`（`agent.rs`:672-675），`run_turn` 根本读不到 ⇒ **子在回合内查自己刚提交的任务永远是 `Pending`**；再加子的报告在 `TurnComplete` 就被 `finalized` CAS 冻结（`subagent.rs`:973-985），于是 `generate_image` 只有两种收场——图先完成则落盘但路径进不了报告（产物成孤儿），图没完成则收口时被 drain 取消（压根没生成）。**两种都白烧额度。**
    **为什么"可见但必错"必须剔干净而不是留着算了**：`send_file` 在子里因空 `extensions`（`build_child` 传 `HashMap::new()`）必然返回"send_file is only available on chat platforms"——一个跑在 QQ 上的子拿到这句话纯属误导；`query_task` 更糟，它每次都返回格式合法的 `Pending`，模型很可能据此判定"生图卡住了"并写进报告。**死工具不是无害的，它喂给模型假信号。** 由此归纳出一条判据（写进 §5.3）：宿主新加工具时问两句——能不能把东西直接推到用户眼前、结果要不要跨回合才拿得到，任一为是就不给子；但闸门仍是排除表，判据靠人执行。
    **三段口径钉在一起**：父侧 `SUBAGENT_PROMPT_SECTION` 补 **Design goal** 与 **Capability scope** 两条（明写不能向用户出站、不能生图、不能查异步进度，并解释生图连"等一会儿"都不成立的机制原因）；子侧 `SUBAGENT_SYSTEM_PROMPT` 重写能力边界并删掉那句已经错的"异步任务结果会自己回来唤醒你"；新增 `both_prompts_state_the_child_capability_boundary` 同时断言排除表 / 父提示词 / 子提示词说的是同一批能力，防"改了表忘了提示词"。`SUBAGENT_PROMPT_SECTION` 为此从私有改为 `pub(crate)`（仅测试可见，公开 API 不变）。镜像测试补的是**落地断言**而非名字断言：把三件塞进父 registry 后要求镜像结果里三者全无、名字集合精确等于四项。**变异验证**：从父提示词删掉 "generate images"，该用例以「父侧提示词缺了能力边界的一项」变红。
    按 A 方案实施（只排除，不改终局判定）。若将来要让子会用异步工具，前置条件是把终局改成"子在途异步任务未清时 `TurnComplete` 不算收口，等它的 done 回灌再跑一轮"——已记 RFC §13-23 与 roadmap。
  - **两段子智能体提示词从 Rust 字面量搬进 `crates/robit-agent/prompts/`**：`subagent.md`（子的 system prompt）与 `subagent-delegation.md`（父侧 Subagents 纪律段），代码侧只剩 `include_str!`，与 `default.md` / `system.md` / `memory.md` 同目录同惯例（编译期内嵌、随 crate 发布、不读文件系统、用户不可覆盖；crate 无 `[package] include`，整目录天然发布）。**搬移刻意保持行为中性**：先按 Rust 字面量规则（`\<LF>` 吃掉换行与其后前导空白、`\"` 还原为 `"`）程序化求值出运行时真实文本再写文件，手打的那份也做了逐字节 `-ceq` 比对；唯一差异是段尾多一个换行。搬移带来的三个新失败面各配一条断言：正文不得含反斜杠残留（防把 Rust 字面量原样贴进 .md，那会让模型看见 `\n` 与 `\"`）、`subagent-delegation.md` 首行仍须是 `## ` 节标题（去重锚点由它推导）、两段长度下限（文件被清空时 `include_str!` 静默返回 `""`，编译照过而整段纪律消失）。`with_subagent` 原先硬编码 `const MARKER: &str = "## Subagents (子智能体)"`，与正文是两份字面量——正文外移后改标题忘改锚点会**静默**地重复追加或永不追加，现改为从常量首行推导（`with_schedule` 那边仍是硬编码，但其正文还在同文件字面量里，不构成跨文件漂移，未动）。配套补上 `with_subagent_appends_prompt_section_idempotently`——**这条此前根本不存在**，而 `with_schedule` 的同形用例早就有了；**变异验证**：短路去重条件后以 `left: 2 / right: 1` 变红。顺带纠正两处过期文档：RFC §5.5 曾把子提示词**又抄了一遍**且抄成三条（实际已是四条、D7 边界全缺），改为指向文件只留摘要——抄副本正是本次要根治的毛病；M1 清单里"`with_subagent` 在这里烘焙父的 `max_loop_iterations`"是 `341975e` 就废掉的说法，改指 §13-17。**待用户定**：`prompts/` 现有文件一律英文（memory 重构方案明文要求"模板与运行时文本一律用英文"），而 `subagent.md` 是中文（此前活在 Rust 字面量里没撞上该惯例）；翻译属模型可见文本的实质变更、需重跑真机，本次没顺手做。`docs/architecture.md` 新增内置提示词清单表（五个文件 + 可否被用户覆盖）。
    **测试**：`wait_timeout_reports_still_running_and_returns_the_claim`（上限生效 + 超时分支也 `release_claim` + **只断言事实句、不断言任何指令**）、`wait_wording_states_the_effective_default`（防文案与常量分头演化：参数说明改用 `format!` 插值，`description()` 返回 `&str` 插不了值故留字面量由测试守；变异验证把常量改 90 → 插值处自动跟上、字面量处变红），并把 §10-8 那条的"卡住的子"夹具抽成公用 `spawn_stalled_child`（`MockServer` 必须随返回值存活，否则子瞬间拿到连接错误落终态、两条用例双双退化成"测了个已完成的子"）。**已知缺口（按批准范围只调缺省）**：模型显式传 `timeout_secs: 600` 时仍只受子墙钟（缺省 900）约束，照样能钉住十分钟；真机若看到模型学会传大数，再收一道 `WAIT_MAX_SECS` 钳位。RFC §6.3 的两处过时描述（`timeout_secs` 的缺省口径、以及"取到报告时才 CAS"其实已改成"先占后等"）一并按实现改正，分层纠正与真机数据记在 RFC §13-21。
  - 已知不足（不是 bug，是设计边界，详见 RFC §12）：多个子并写同一文件**无锁保护**（靠 `subagent_status` 暴露已触碰清单 + 委派纪律把编排责任交回主智能体）；`subagent_wait` 期间父回合冻结、用户消息排队（`/stop` 掐得断，已验证；模型主动去调它这个更麻烦的前提，已用文案劝退，见上两条）；子随父 Agent 被 drop 而终止且报告不可恢复。
  - **验证**：`cargo test --workspace` **1050 passed / 0 failed / 3 ignored**（基线 983，净 +67 条）；`cargo check --workspace --all-targets` 0 warning 0 error。关键不变式做了**十六道变异验证**（不只是"跑绿了"）：把子的 `TextDelta` 改成转发给父前端，`child_stream_never_leaks_into_parent_channel` 立刻以 `子事件泄漏进父通道：["TextDelta"]` 变红；把 `ToolContext::turn_token` 改成一个新建令牌，`sync_tool_observes_turn_cancellation_mid_batch` 在 4 秒后变红（其余取消测试全照绿——这条钉子买到了别处买不到的覆盖）；把 `FinalizeOnDrop` 的落定调用注释掉，`cancel_via_async_runner_...` 以"实际仍是 Running"变红；把配额文案改回读常量，`rejection_and_status_report_the_effective_capacity_not_the_default` 以"真实上限 2、文案却说 4"变红；把定时分支改成永不就绪，`timeout_terminates_the_child_and_reports_it` 以"应在 1 秒超时附近收手，实际用了 30.03s"变红；去掉使用点的步数继承，`subagent_child_step_cap_is_independent_of_builder_order` 在第一条断言变红；把确认来源拼进 `name`，`child_confirmation_bubbles_once_tagged_and_with_name_untouched` 以"name 不得携带来源（GUI 按它查 registry）"变红；把 TUI 入队退回直接赋值，两条确认队列用例同时变红；拔掉 `subagent_wait` 的 `turn_token` 分支，`stop_interrupts_a_blocking_wait_and_returns_the_claim` 等满 30.11 秒变红，拔掉同一条路径上的 `release_claim` 则以"要归还预约"变红（两处各拔掉一次，分别只让对应那条断言变红，互不掩盖）；把 `WAIT_DEFAULT_SECS` 改成 90，`wait_wording_states_the_effective_default` 以"description 要写出生效缺省 90 秒"变红——而 `format!` 插值的那处参数说明自动跟上、不报，恰好证明这条测试盯的是字面量那半边；把 TUI 的退出拦截短路掉，`bare_exit_and_quit_quit_locally_without_reaching_the_agent` 以「整行 "exit" 应触发本地退出」变红，而 `exit_inside_a_sentence_is_still_a_message` 照绿——两条各守一半；把 `with_subagent` 的去重条件短路掉，`with_subagent_appends_prompt_section_idempotently` 以 `left: 2 / right: 1` 变红（这条用例此前根本不存在，而 `with_schedule` 的同形用例早有）；从父侧提示词删掉 `"generate images"`，`both_prompts_state_the_child_capability_boundary` 以「父侧提示词缺了能力边界的一项」变红；删掉 `TurnComplete` 臂里那次正文记录，`dump_transcripts_writes_jsonl_in_event_order` 以「子的正文要落进去」变红——**这一道是先红后修**发现的真实缺陷（`build_report` 会 `take_text()` 把缓冲搬空），不是事后补的装饰。**一道已作废的验证要点名**：上一版还有"把超时返回里的纠正指令换回中性文案 → `wait_timeout_hands_control_back_...` 变红"，随着指令按分层要求删除、那条断言一并删除，**这道验证不再成立，不计入十二道之内**（用例也已改名为 `wait_timeout_reports_still_running_and_returns_the_claim`）。Bot 侧的 FIFO 修复另有实证：同形状 key 三次独立进程的 `HashMap` 顺序各不相同、三次都没答最早那条，故 `concurrent_inserts_drain_in_seq_order` 在旧实现下约 1/8! 概率通过。
  - **一处未归因的观察（诚实记录）**：本次收尾期间，`cargo test --workspace` 出现过 **2 次** `robit-chatbot` 内 1 条用例失败，两次都是紧随"我用脚本原地改写源文件做变异验证"之后发生的。事后单独跑 `robit-chatbot` 12 轮、全工作区 4 轮**全部为绿，无法复现**。最合理的解释是原地重写与 cargo 的 mtime/构建缓存竞争（编译到了被改过的那一刻的源码），但**没有证据**，所以不当作已排除。若日后 CI 加测试步骤，这条应作为第一个观察对象。§10-8 那轮变异改用定点替换、不再整文件原地重写，随后一次全量（1042）与一次 `--all-targets` 检查皆绿——**样本量 1，不构成排除**，只是把可疑变量从这次操作里摘掉了。

### Changed


- **运行时喂给模型的文本统一为英文**（接上一条发布前的 `i18n(prompts)`，把 (a) 批做完）。**关键不是翻译而是分类**：判据只有一条——**这串文本会不会进 `session.history` / 请求体**。按最初粗估的"约 48 处"逐条定性后，真该翻的只有 **13 处**：
  - 翻了：`subagent.rs` 的报告模板（状态行、`touched` 清单、截断标记）与四个工具的全部 `ToolResult` 文本、`async_runner.rs` 的取消与 panic 文案、`generate_image` 的 pending 占位、`agent.rs` 注入进历史的 3 处（`[Async task completed]`、`[Images returned by tool]`、历史图片降级占位）、`schedule/mod.rs` 的触发前缀。
  - **没翻（刻意的 (b) 类）**：`[⏹ 已取消本回合]`、步数上限提示、`/context` 未识别子命令、连接与 SSE 超时文案——它们只是 `TextDelta` / `AgentError` 直达前端，不进模型；以及**子的里程碑文本**（`emit(...)` 与 `status_label`），它们走 `SubagentUpdate` 给 UI 显示，而 C1 本来就要求子事件不得原样进父流。若按粗估一把梭，中文界面会凭空冒出一堆英文。
  - **`schedule` 触发前缀是唯一的跨 crate 契约**：`wrap_prompt` 生成的 `[Scheduled task "…" (id=…)]` 被 `agent.rs` 的调度纪律段引用、被 `robit-web` 与 `robit-chatbot` 各一处断言匹配、被 `docs/robit-rfc-scheduled-tasks.md` 记为格式示例——四处同一提交内改完，只改一边的症状是"模型把计划任务触发当成用户发言"。四处已互相点名。
  - 测试口径同步 12 处（`上限（2）`→`limit (2)` 等）。另外修掉一处翻译时发现的视角错误：`generate_image` 占位原文写"完成后**我**会收到通知并告知你"，而读它的是模型——已改第二人称。
- **提示词与工具说明统一为英文**（对齐 `prompts/` 既有惯例：`default.md` / `system.md` / `memory.md` 本就是英文，memory 重构方案亦明文要求"模板与注入系统提示词的运行时文本一律用英文"）。
  - `prompts/subagent.md`（子的 system prompt）全文重写为英文，四条纪律语义逐条对齐，未借翻译增删内容。
  - `prompts/subagent-delegation.md` 首行 `## Subagents (子智能体)` → `## Subagents`。**这一步的安全性正是"去重锚点从常量首行推导"换来的**：锚点若仍是硬编码副本，改标题会让 `with_subagent` 的幂等判定静默失效。
  - `subagent` / `subagent_status` / `subagent_wait` / `subagent_kill` 四个工具的 `description()` 与 `parameters_schema()` 全部英文化。
  - `with_schedule` 的纪律段首行去掉中文后缀 → `## Scheduled tasks`（同步改其锚点常量与幂等用例断言）。该段正文里 `A message starting with [计划任务…触发]` **刻意保留中文**：它引用的是 `schedule/mod.rs`:169 生成的运行时前缀字面量，两处必须同一次改完，只改一边会让提示词去指一个不再存在的标记——已在常量上留 ⚠ 注释钉住这条耦合。
  - `generate_image` 的 `negative_prompt` 示例 `'低分辨率，肢体畸形'` → `'low resolution, deformed limbs'`（整句说明本就是英文，夹中文示例反而不一致；负面提示词中英文皆有效）。
  - `read_image` 发给视觉模型的 `DEFAULT_PROMPT` 改为英文（此前是最后一处藏在提示词常量里的中文；调用方仍可用 `prompt` 参数传任意语言覆盖）。
  - **核对口径**：扫描必须先剔除 `//` 注释再数 CJK，否则会把仓库惯例的中文代码注释误算进来（我第一次扫就误报 90/43）。剔注释后全仓所有 `description()` / `parameters_schema()` / `prompts/*.md` 的中文为 **0**。测试 needle 同步换英文（其中一项刻意避开 `**subagent**` 的加粗星号，防假失败）。
  - **未做，需另行拍板**：运行时喂给模型的约 48 处中文字面量——子的报告模板与四个工具的返回文本（39 处）、`[后台任务完成通知]`、`[⏹ 已取消本回合]`、步数上限提示、`[历史图片已省略：…]`、`async_runner` 的取消/panic 文案。它们与纯 UI 文本（`/context` 报告 50 处、`/schedule` 帮助、超时错误）**处置相反**：前者属行为变更、需重跑真机，且会连带把 TUI/GUI 工具卡片里的中文换成英文；后者本就该是中文。分类与清单见 `docs/robit-rfc-subagent.md` §13-25 与 §14-6。
- **收掉 edition 2024 解锁的全部 `collapsible_if`：40 处嵌套 `if` 合成 let 链（`style` 提交，零行为变更、零 API 变更）**。把 `if let P = x { if Q { … } }` 写成 `if let P = x && Q { … }`，取值与校验挤在同一行，读起来是一句完整的前置条件而不是两层缩进。
  **数字更正**：`[0.16.0]` 的 Notes 里写的「41 条 / 2021 基线只有 1 条」**两个数都不准**。实测是 **40 条唯一位置、2021 基线 0 条**——把根 `Cargo.toml` 临时改回 `edition = "2021"` 跑全量 clippy，`collapsible_if` 归零，而其余 9 类 lint 的数量与分布**逐项一字未变**（39 raw ↔ 39 raw；2024 下的 120 raw 里正好多出 81 条 `collapsible_if`，那是 `--all-targets` 把同一份源码按 lib/bin/test 重复编译所致，去重后 40）。40 条里有 4 组是同一个三层嵌套被外层、内层各报一遍（`agent.rs:324/325`、`media.rs:138/139`、`tool/write.rs:86/87`、`ai/stream.rs:163/164`），所以真实合并机会是 36 处。散布：`robit-agent` 23、`robit-feishu` 6、`robit-ai` 4、`robit-qq` 3，`chatbot`/`gui`/`tui`/`web` 各 1，共 23 个文件。
  **为什么必须手工整形而不能 `cargo fmt`**：`cargo clippy --fix` 只把条件合上、**不会把 body 往前减一层缩进**，产出语法合法但格式全歪。而这个仓库**根本不是 rustfmt-canonical 的**——在 HEAD 的独立 worktree 上跑 `cargo fmt --all --check` 报 **634 个文件、8499 行 diff**，主因是 `reorder_imports`（大括号内 import 未排序）和 rustfmt 1.100 新增的长属性字符串折行；23 个受影响文件里 21 个本身就有漂移（`agent.rs` 单文件 66 处）。所以跑 fmt 会把几千行无关 churn 掺进一个 style 提交。做法是照 rustfmt 的 let 链约定手写每一处（100 列内单行写完；塞不下则每个 `&&` 起一行、续行缩进 +4、`{` 独占一行），**验证方式**：对每个改动文件单独跑 `rustfmt --edition 2024 --check`，把报出的 hunk 行号与本次 diff 的行号区间求交集——交集为空，即我改过的每一行 rustfmt 都无异议，且没顺手动别人的行。
  **一处判断修正**：原计划跳过 body 超过 15 行的 4 处（`tui/ui.rs:544` 47 行、`agent.rs:2318` 34 行、`agent.rs:2267` 25 行、`context/mod.rs:215` 22 行）以免空白 churn 打死 `git blame`，实做后改为**全部转换**：这 4 处全是「同一个值连续解构两次」这一 let 链的教科书场景，且与已转换的同形代码必须一致——留成「36 改 4 不改、又不写 `#[allow]` 说明」是最糟的混合状态。空白改动用 `git blame -w` 可穿透。也没加任何 `#[allow]`：CI 无 clippy / `-D warnings` 门禁，压制注释在这里纯属噪音。
  **vendored 层零改动**：`crates/robit-feishu/src/feishu_ws/` 与 `crates/robit-wechat/src/weixin_agent/` 一条都没命中（`git diff --name-only` 过滤确证），与上游的逐字可比性完好。
  **验证**：`cargo check --workspace --all-targets` 0 warning 0 error；`cargo clippy --workspace --all-targets` raw 39 条、`collapsible_if` 归零、九类计数与 edition 2021 基线逐类相同；`cargo test --workspace` **983 passed / 0 failed / 3 ignored**，与发版基线完全一致。净 `+76 / −117`。

- **事件与确认面的两处扩展**（都是 additive，旧前端加一臂即可）：
  - `AgentEvent::SubagentUpdate { parent_tool_call_id, subagent_id, label, phase, summary }`——子智能体进展的**唯一**合法出口。存在理由是 `AgentEvent` 不带会话归属字段：子的 `TextDelta`/`TurnComplete` 原样进父事件流会让 GUI 把父正文拼上子的话、并把父会话状态打成「已空闲」。`parent_tool_call_id` 因此是必须保留的归属键。不渲染子过程的端可安全忽略（与 `ScheduledTaskFired` 同纪律）。`robit-web` 侧对应新帧 `subagent_update`、`confirm_request` 帧新增可选 `origin`（见 `docs/protocol.md`）。
  - **并发待批**：引入后台运行的子之后，一个会话可以同时挂多条待确认，而三处实现原本都隐含「一条串行确认流」。因此 Web 的 `ConfirmSlot` 从单槽改为按 `tool_call_id` 索引的 map（只有重复同 id 才顶替旧的）；Bot 的确认文案加 `[N/M]` 序号与来源、答复支持「裸关键词 = 最早一条 / `确认 2` = 第 N 条 / `确认 <id前缀>` = 唯一前缀」；`robit-web` 的 `resolve_confirm` / `reject_pending_confirms` **签名未变**，宿主无需改代码。详见 `docs/architecture.md` 工具确认一节。

### Fixed


- **GUI：异步工具的卡片在"刚提交"时就被显示成"已完成"**（`robit-gui`）。这不是观感问题而是假信息：`agent.rs` 在工具返回后**无条件**发 `ToolCallResult`（该处没有 `is_pending` 门），生图与子智能体派发返回的 pending 占位因此被当成终态，卡片立刻变绿；而真正的结果几分钟后才到。根因是 `UiEvent::ToolCallResult` **没带 `is_pending`**，前端无从判断。现三处补齐：Rust 帧带字段（`events.rs` / `frontend.rs`）、**落库对 pending 写 `running`**（否则实时是 running、切回会话又变 success，比不修更糟）、前端由单一 `resultStatus()` 推导状态而不是两处各写一遍三元。同批接上 `App.tsx` 此前完全没有分支的 `SubagentUpdate`（子活动挂到对应父卡片下、新建可折叠过程区）与 `AsyncToolCompleted`，`types.ts` 一并补上这个既有缺口（Rust 早在发、联合类型里没有，帧到即被静默丢弃）。
  **验证**：`npx tsc --noEmit` 与 `npm run build`（vite，2957 modules）均通过、`cargo check -p robit-gui --all-targets` 零告警；`subagents` 轨迹**只存在于实时流、不回档**（`SubagentUpdate` / `AsyncToolCompleted` 在 `state.rs` 命中兜底臂，只转发不写库），这一点写进类型注释而没有假装能复原。**同型缺口未修**：`WebEvent::ToolResult` 也只有三键、同样丢 `is_pending`，补它属帧契约变更，记进 roadmap 与 RFC §14-7。
- **GUI：需确认的工具在界面上没有可点按钮、回合永久卡死**（`robit-gui/src/frontend.rs`）。根因是把「哪些工具要确认」在 GUI 侧**又写了一遍**——硬编码 `matches!(name, "bash" | "write" | "edit")`，而注册表里 `generate_image` / `forget` / `schedule_create` / `schedule_edit` 四者的 `requires_confirmation()` 都返回 `true`。于是 Agent 侧阻塞等确认、React 侧因 `requires_confirm=false` 把卡片直接标成 `running`、按钮条不渲染。改为读同一份 `Arc<ToolRegistry>::requires_confirmation(name)`，判定与 Agent 侧严格同源。**这是用户现在就能踩到的缺陷，与子智能体无关**，随手修在本次 M0 里。
- **GUI：确认等待没有超时**（同上文件）。原 `rx.await.unwrap_or(false)` 在 WebView 断线/关闭时永久挂起，且 `confirmations` map 里的 responder 不会自愈。现包一层 60s 超时（具名常量，与 Bot `confirm_timeout_secs` 缺省同口径；GUI 暂无该配置项），并在答复/失效/超时三条路径统一摘 key，避免僵尸条目单调增长。超时后新增 `UiEvent::ConfirmationExpired` 帧把卡片收口为 `rejected`，不再依赖上游「Agent 随后会发一条 ToolCallResult」这条不变式。
- **TUI：父与后台子智能体同时请求确认时，前一条被静默判为"拒绝"**（`robit-tui`）。`InputMode::Confirmation` 只有**一格**（`tool_call_id` + `Option<oneshot::Sender>`），主循环收到新请求时直接赋值 ⇒ 前一条的 sender 被 drop ⇒ `TuiFrontend::request_tool_confirmation` 把 `rx.await` 的错误分支写成 `Ok(false)`。后果是：**用户从未看见那个提示、从未按过任何键**，父 Agent 的历史里却留下一句 `User rejected this tool call`，模型据此以为用户不同意。子智能体之前不可能发生（单 Agent + 工具串行执行 ⇒ 结构上没有并发确认），是 D1 后台执行 + D3 子可写第一次让它成为常态。现改为 FIFO 队列（`App::pending_confirms` + `enqueue_confirmation` / `close_current_confirmation`），并在状态行显示 `[Y/N·还有 N 条待确认]`——否则用户答完当前条会以为已处理完，而下一条其实还堵着。**不在子一侧排队**是因为碰撞的另一方是父自己的待批，`SubAgentFrontend` 看不见它，锁放不到正确位置。新增 3 条用例（`robit-tui` 的 `app.rs` 此前无任何测试），核心断言是"还没轮到的那些 responder 必须都活着"；**变异验证**：把入队退回直接赋值，两条用例同时变红。
- **TUI：输入裸 `exit` / `quit` 不退出程序，只能 Ctrl+C**（`robit-tui/src/app.rs`）。`/exit`、`/quit` 一直都在（`handle_slash_command`），但 `handle_user_input` 只认以 `/` 开头的输入，其余一律当消息发给 Agent——于是终端里的肌肉记忆换来一次 LLM 往返（真机实测 qwen4-max，3.9k tokens、87 字回答教用户"请用 /exit"），而程序照旧不退（日志 18:20:13 发送 → 18:20:17 回答 → 18:20:22 才释放目录锁，锁是 Ctrl+C 放的）。现在 `handle_user_input` 入口拦截，**只认整行恰好等于**这两个词（大小写与首尾空白不敏感）。不做前缀/包含匹配是刻意的：那会把"怎么在 bash 里 exit 一个循环"这类真话吃掉，是比"退不出去"更糟的失败模式，故 `exit_inside_a_sentence_is_still_a_message` 专门守这条边界；**变异验证**：把拦截条件短路掉，正向用例以「整行 "exit" 应触发本地退出」变红、边界用例照绿。代价：想真把单词 `exit` 发给模型时得带上别的字。
- **Bot：多条并发待批时，答复命中哪一条是随机的**（`robit-chatbot/src/confirmer.rs`）。原实现用 `HashMap::keys().find(前缀匹配)` 取「第一个」，而 `HashMap` 迭代顺序**每进程重新播种**——实测三次独立进程分别命中 `call_02` / `call_01` / `call_01`，都不是最早那条。现给待批加单调 `seq`，FIFO 只按 `seq` 排，注册与算 `[N/M]` 在同一次持锁内完成（提示词上的位置与解析器看到的位置不会不一致）。裸关键词行为逐字兼容。顺带修掉两处同文件缺陷：`chat_id` 含 `:` 时前缀匹配会**跨会话串答复**（`group` 抢走 `group:1` 的待批），改为精确匹配；极端情形下旧代码会删掉条目却返回 `None`（槽位静默消失）。

_维护提示：新变更按 `### Added` / `### Changed` / `### Fixed` 分组记在本节，发版时整节改名成 `## [X.Y.Z] - YYYY-MM-DD`，再在文件头补回一个空的 `[Unreleased]`、并把底部 compare link 块加上本版那一行——漏了那行，版本标题在 GitHub 上就渲染成字面量而不是链接（0.2.x ~ 0.15.x 曾这样断掉，见 `bfb4db9`）。流程见 `CLAUDE.md` 发版步骤 2。_

## [0.16.0] - 2026-12-19

> ⚠️ 本批只有一个变更，但它改的是**下游构建门槛**而非 API：edition 2024 要求 cargo ≥ 1.85，而本仓库的实际 API 下限是 1.91（见下）。嵌入 `robit-ai` / `robit-agent` / `robit-chatbot` / `robit-web` 的第三方宿主，工具链低于 1.91 就取不到本版；**公开 API 零破坏**，无需改调用代码。这也是按 minor 而非 patch 发版的原因。

### Changed

- **全仓库 Rust edition 2021 → 2024**：9 个成员 crate 全都写 `edition.workspace = true`，所以切换只落在根 `Cargo.toml` 的 `[workspace.package]` 一行。CI 与 `rust-toolchain` 均无钉版（`release.yml` 用 `dtolnay/rust-toolchain@stable`），本机 `rustc 1.100.1`，门槛天然满足。
  **编译器报出来的破坏点只有一类**：`std::env::set_var` / `remove_var` 在 2024 是 `unsafe fn`（环境变量是进程级全局状态，与其它线程的并发读、尤其 C 侧 `getenv` / FFI 构成数据竞争）。14 处调用逐个包 `unsafe { }`，并按各自的真实前提写 `SAFETY:` 注释，不是一句「我知道我在干什么」：生产代码只有一处——`robit-ai/src/config.rs` 的 `load_env_from` 用 dotenvy 灌 `.env`（原 :667），它的依据是**只在各宿主启动最早期被调用一次**（`load_config` 第一步，:582；四个 bot/TUI 宿主都在 `main` 开头调，GUI 在 `fn main` 里），此刻只有 tokio 运行时骨架、无第三方库读环境。`robit-ai/src/logging.rs` 四处（`RUST_LOG` 相关）的依据更强：这些用例本就持 `env_guard()` 互斥锁串行化整个函数体，**正是该规则要求的「无并发读写方」前提**（锁的由来见 :832 注释）。`robit-feishu/src/config.rs` 两处（含 `EnvFixture::drop` 的清理）的依据是变量名在本模块内用例独占、只删自己设过的那一个。
  其余 2024 破坏面**在本仓库不存在**，已逐条核过而非「大概没有」：无 `gen` 标识符（2024 保留字）、无 `static mut`（`static_mut_refs`）、无 `unsafe fn`（`unsafe_op_in_unsafe_fn` 转 warn 会污染 vendored 层）、RPIT 隐式生命周期捕获规则的改动没撞上（`feishu_ws/client.rs:195` 的 `impl Future` 在参数位置，不受该规则约束）。
- **新增 `[workspace.package] rust-version = "1.91"`，9 个成员经 `rust-version.workspace = true` 继承**：写 1.91 而不是 edition 2024 自身的门槛 1.85，是因为代码早已使用 `str::floor_char_boundary`（`robit-agent/src/image_gen.rs:617`，1.91 才稳定）——**换句话说这次升级没有提出任何新的工具链要求，真实 MSRV 早就在 1.91**，edition 2024 的 1.85 不是约束项。若按 1.85 声明，clippy 的 `incompatible_msrv` 会逐条点名 4 处（`image_gen.rs:617`、`lock.rs:205/214`、`robit-tui/src/ui.rs:92`）；写实际值后归零。另外成员必须显式继承，否则 `[workspace.package]` 里这个字段是「unused field」警告。crates.io 从此展示真实 MSRV 元数据，cargo < 1.85 的下游拿到的也是一句人话而不是「feature `edition2024` is required」。

### Notes

- **一类编译器抓不到的静默语义变化，已人工复核**：2024 起 `if let` / `while let` 的 scrutinee **临时量在条件求值完即析构**，不再活到整个 block 末尾（2021 会延到语句结束）。仓库有 9 处 `if let … = …lock()` 形态，逐个核过：绑定的都是 owned 值（如 `robit-chatbot/src/manager.rs:1776` 的 `pop_front()` 返回 `Option<Event>`），或 guard 本身由模式绑定（`if let Ok(mut guard) = …`，两版一致），因此不存在「借用了临时量里的数据」这种 2024 下会编译失败的形状，行为最多是锁更早释放。**后续再加这类写法时留意**：若 `reason()` 一类返回引用到被 guard 守护的数据，2024 会直接拒编译，那是正确信号，别用 `#[allow]` 绕。
- **let 链解锁了 41 条 clippy `collapsible_if` 建议**（2021 基线只有 1 条）：`if let x { if let y { … } }` 现在可以合成 `if let x && let y`。这是新 edition 带来的**可选清理机会**，不是回归，本次刻意没做——41 处散布在 7 个 crate，混进本批会让「一行 edition + 一类 unsafe」的审查面膨胀成一次大重构。**一个有用的巧合**：这 41 处一条都不落在 vendored 的 `crates/robit-feishu/src/feishu_ws/` 与 `crates/robit-wechat/src/weixin_agent/` 目录内，所以将来跑 `cargo clippy --fix` 不会破坏与上游的逐字一致性（vendored 层是按 diff 维护的，见各自 VENDOR.md）。
- **验证**：`cargo check --workspace --all-targets` 干净（0 warning 0 error）；`cargo test --workspace` 全绿；clippy 与 edition 2021 基线**逐条对比**（同 flag、按消息去重），12 条老警告原样保留、无新增错误。`release.yml` 无 clippy / `-D warnings` 门禁，故上述 41 条建议不会红 CI。

## [0.15.0] - 2026-12-19

### Changed

- **robit-agent / 自定义 Agent 提示词文件改名为 `AGENTS.md`（旧名 `agent.md` 仍兼容）**：文件名从 `<scope>/.robit/prompts/agent.md` 改为 `<scope>/.robit/prompts/AGENTS.md`，与业界通用的 `AGENTS.md` 约定对齐，用户在项目里放的那个文件更可能被别的工具同样认出。查找按**目录作用域**逐个尝试两个名字（公开常量 `robit_agent::prompt::AGENT_PROMPT_FILE` / `LEGACY_AGENT_PROMPT_FILE`，见 `prompt.rs` 常量头注释）：项目本地先于全局，同一目录内新名先于旧名。**刻意不是**「新名在两个作用域上都压过旧名」——那样用户在全局目录新增一个 `AGENTS.md`，会悄悄盖掉项目里原有的 `agent.md` 人格，而覆盖关系本应由目录决定。只有旧名的安装行为逐字节不变（读到旧名时记一条 `INFO` 提示改名，不是 `WARN`：旧名没有坏，只是过时）；大小写不敏感的文件系统（Windows、macOS 默认卷）上两个名字本就是同一个文件，迁移等于重命名。`[app.bot] system_prompt` / `system_prompt_file` 的优先级链不变，仍高于文件查找。pin `custom_prompt_overrides_file_lookup_and_keeps_system_part`、`legacy_agent_md_is_still_loaded`、`prompt_files_are_read_from_the_prompts_dir_only`，以及只在 Linux 跑的 `agents_md_wins_over_legacy_agent_md_in_the_same_scope`（大小写敏感才谈得上同目录内谁优先）。

## [0.14.0] - 2026-12-12

> 本批含**基座能力位取值变更**（`robit-chatbot`）。设计 C13：caps 是类型级快照、运行期切不了，嵌入方必读本节。

### Added

- **robit-feishu / 回合回执表情（飞书端的"正在处理"状态）**：飞书开放平台**没有**输入状态接口（[官方 im/v1 方法列表](https://open.feishu.cn/document/server-docs/im-v1/introduction) 里逐条没有 typing 端点，证据链与一条被否决的假文档线索见 `docs/robit-rfc-bot-typing-design.md` §15.1），所以 `PlatformAdapter::set_typing` 在这一端渲染成**触发本轮的那条用户消息上的一枚表情回复**：回合开始 `POST /im/v1/messages/{msg_id}/reactions`（缺省 `Typing`），回合结束 `DELETE /im/v1/messages/{msg_id}/reactions/{reaction_id}`。撤销**必须**凭 POST 回来的 `reaction_id`——官方限制写着"只能删除由自己添加的表情回复"，不存在按 emoji 名撤的写法。权限**零新增**（`im:message` 已覆盖，README 要求它已有一版）；也**不占** per-chat 发送额度（reactions 是第四个配额域：接口级 1000 次/分、50 次/秒）。
  生命周期整个搬进"一条通道 + 单写任务"：`set_typing` 只做一次 `send`（回合关键路径上零 await、零 HTTP），加/撤/TTL/下线清扫全在那条工作任务里顺序发生。单写者把交错问题直接消掉——`Set(true)` 排在 `Set(false)` 前面就必然先拿到 `reaction_id` 再撤，因此不需要代际号、取消令牌，也不需要给状态加锁。
  与微信原生 typing 的三点差别写在 [`crates/robit-feishu/src/ack.rs`](crates/robit-feishu/src/ack.rs) 模块头。其中"**表情不会自己过期**"（微信 sendtyping 是客户端侧临时态，进程死了自然消失；这一枚是持久装饰）由 `typing_hold_secs` 兜底扫描 + 优雅下线清扫收口；硬 `kill` / 断电仍会留残留，要根治得持久化 id 后下次启动补撤（已登记 roadmap）。
  pin `ack_lights_on_turn_start_and_clears_on_turn_end`（连请求体逐字与撤销 URL 里的 `reaction_id` 一起核）、`repeated_turn_start_adds_exactly_one_badge`、`no_inbound_anchor_sends_nothing`、`config_switch_gates_the_whole_feature`、`ttl_clears_badge_without_turn_end`、`shutdown_sweeps_lit_badge`、`bad_emoji_key_latches_off` + `barred_message_does_not_latch_off`（一对**反例**：`231001` 是配置 bug ⇒ 熔断，`231003` 是这条消息的问题 ⇒ 下一条照试。已做变异对照——把两族对调，两条同时红）、`reaction_quota_never_arms_the_send_bucket`（已做变异对照——`arms_send_bucket` 改 `true` 即红，与 PATCH 侧变异测试 M1 同一纪律）。点亮走**真实入站链路**取 `message_id`（桥 → 泵 → 车道 → `record_inbound`），不手工插表：`media.rs` 那条纪律的由来正是手工注入掩盖过一个真 bug。
  **真机已确认（2026-12-12，操作者租户，缺省配置）**：徽章随回合出现、随回合结束消失且无残留；且**全程未新增任何权限**——`im:message` 单独就够加/撤表情，README 的前提从推断转为实测。**未测**的是硬 `kill` 残留与 TTL 实际触发（roadmap 那两条不因此关闭）。
- **robit-ai / `[channels.feishu_bot]` 三个新键**：`typing`（缺省**开**）、`typing_emoji`（缺省 `Typing`；官方表情表大小写混排，`Typing`/`OnIt`/`THUMBSUP` 是真值而 `TYPING` 不是）、`typing_hold_secs`（缺省 600，`0` = 不过期）。空白值与未解析的 `${ENV_VAR}` 回落缺省并 `WARN` 点名键名，**不**为这种装饰性配置挡住启动（与 `domain` 的占位符处置刻意不同，理由见函数头）。
- **robit-feishu / 表情回复族的错误码分族**：`classify_reject` 补入官方 reactions 页错误码表 18 条，按**处置**而非按端点分组——`230110/231003/231005/231018`（消息没了/不可见）、`231002/231008/231021/231022`（机器人没资格）、`231019/231020`（用户设置或租户管理员禁止）、`231004/232009`（会话没了）、`231017`（该消息类型不支持）进 `NotWritable`；`231001`（emoji 键名不在表里）、`231013/231014`（请求拼装）进 `Permanent`；`231015`（重复请求处理中）进 `RateLimited`。`231006`/`231012` **刻意不映射**（官方只说"请重试"，语义不明 ⇒ 落 `Unknown` 比瞎猜诚实）。同一批码对发送/编辑路径同样成立，所以复用既有三族，没有另立一族。

### Changed

- **`PlatformCaps::feishu().supports_typing` `false` → `true`（C13 行为变更）**：改前那颗钉子（`platform_caps_default_baseline_and_constructors` 里断言 `!supports_typing`）挡的是"顺手打开一个没实现的钩子"，现在这一端有了真实渲染，钉子改成断言 `true`；它的对应物转移到 `typing_enabled()` 的配置门上。基座侧**零改动**：`set_typing` 的点亮/收尾/等确认暂停/硬 abort 兜底灭灯是 `robit-rfc-bot-typing-design.md` 那批已完成的工作，微信已经吃到了。
- **`PlatformCaps::supports_typing` 与 `PlatformAdapter::set_typing` 的文档改为描述"钩子有没有效果"，不再描述某一种 UI**：原措辞是"native ephemeral typing status"，而飞书这一枚既非原生输入框状态也不 ephemeral。新口径：`true` = 调用 `set_typing` 有可见效果（微信发原生 sendtyping；飞书贴/撤表情，因而**必须**自己负责 TTL）；`false` = 钩子是 no-op（QQ）。

## [0.13.0] - 2026-12-11

飞书/Lark Bot 前端接入发版矩阵与全部文档触点（设计 [`robit-rfc-feishu-bot-design.md`](docs/robit-rfc-feishu-bot-design.md)）。`crates/robit-feishu` 是与 QQ/微信同构的第三个平台前端：长连接收事件（无需公网地址，仅企业自建应用）、卡片 JSON 2.0 交互卡回复（完整 Markdown 含表格）、**回合内 `PATCH` 整卡原地编辑让一条消息单调增长**、媒体收发、`event_id` 幂等去重、两个独立节流预算面（send 侧 per-chat 最小间隔 + 滑动窗口，edit 侧 per-message 250ms 节拍器——同一 `ThrottleConfig` 键面，不同粒度）。长连接协议层 vendored（`src/feishu_ws/`，feishu-ws 0.1.0，MIT OR Apache-2.0，五条 delta 见其 VENDOR.md）。

### Added

- **robit-feishu / 新 crate + 二进制**：入站 `im.message.receive_v1` 映射（同一 `event_id` 重复投递只出一个回合；媒体先下载到 `media/` 填 `local_path` 再进 Agent）、出站卡片请求单一生产者（`card_request_body_for` / `media_request_body_for`，msg_type 语义进函数名）、群聊 `<at id=open_id></at>` 前缀（拼在字节收缩**之后**、编辑复用发送时定稿的前缀，防投影吞 `@`、防 PATCH 丢 @）、tenant_access_token 缓存 + 提前刷新 + 失效码分族（设计 §6.4，处置互斥）、supervisor（服务端 `ReconnectCount` 耗尽后的 `Unreachable` 仍按可重试接手——长时间断网不再永久放弃本进程；致命形态退出进程时用**非 0 码**，供 systemd 类外部监督判活）、启动一次性 C1 单实例 WARN（同一 app_id 多实例只有其一收到事件）、关停走 `CancellationToken` + `spawn_shutdown_watch`（一次优雅、二次强退，与 robit-qq 一致）。`--global-storage` 真实生效（`ChatbotManager` 读 `config.app.global_storage`）。
- **robit-chatbot / `PlatformCaps::edits_in_place`（新公开能力位）**：把"能不能编辑"（`supports_edit`）与"编辑是否整条原地替换"分成两位——基座只在它为真时启用"回合内全量累积"语义（飞书 `true`；`qq()`/`wechat()` 走 `Default=false`）。`PlatformCaps` 本就是 `#[non_exhaustive]` + `Default`，**对既有第三方实现非破坏**；但语义必须写清：**只置位而不覆写 `PlatformAdapter::edit_message` 是错的**——trait 默认实现"发一条新消息并吞掉错误"，那样基座每帧多出一张卡且永不触发编辑判死。日后给 QQ 补真 in-place 编辑只需把该位翻 true（已登记 roadmap；`qq()` 的 alias-edit 现状见 §6.6 r19）。
- **robit-feishu / 建卡失败后的重试复用同一个幂等 uuid（评审 I-3，缺陷修复）**：`next_send_uuid` 原来是每次调用 `send_seq.fetch_add(1)`，所以基座在"首帧建卡失败 → 下一次 flush 再 send 一次"时拿到的是**全新** uuid，而 §6.4 的幂等键（飞书"同 uuid 一小时内至多成功一条"）唯一要挡的就是这一格——"POST 到了飞书、回包丢在路上"。改前那个场景会实打实地发出两张一模一样的卡片。现在适配器按 chat 记住**上一次失败的** `(正文指纹, uuid)`（`failed_creates`，每 chat 一格、成功即清），同一 chat 再交同样的正文就复用那个 uuid；正文变了、或上一次是成功的，一律换新 uuid（不这么区分的话用户连发两遍"在吗"会被服务端当重复丢掉第二条）。**没动 `PlatformAdapter` 签名**，`PlatformSender` 与 QQ/微信侧零影响。断言的是两次 POST 请求体里的 `uuid` 字段本身（pin `failed_create_reuses_the_same_uuid_on_retry` / `a_different_body_after_a_failure_gets_a_fresh_uuid` / `a_successful_create_clears_the_reuse_slot`）。
- **robit-feishu / 入站媒体不再阻塞整个事件泵（评审 I-4）**：改前 `run_inbound_pump` 是一条串行任务，`attach_media` 的 HTTP 流 + 落盘**就地 await**，所以一次 20MB 下载会让**所有**会话一起停摆；而 `[app.context] max_media_bytes = 0`（配置样例与 CLAUDE.md 写的口径是"不限"）在这条路上等于没有上限——一个巨型资源可以永久占住入站面并把磁盘写满。现在泵只做"取帧 + 派单"，下载移进**按会话串行的车道**：同一会话的回合顺序不变（已排队的纯文本也照排队，不许插到媒体前面），不同会话互不拖累；全局同时在飞 3 条，每条下载（含排队）有硬超时 120s，超时/排队超界的附件按"无附件"转发而**正文照送**；这条路不接受 `0 = 不限`，`0` 一律取硬上限（显式配的值原样生效）。车道在队列排空后于锁内自我摘除，不留常驻任务。per-chat 串行 + 无界通道是既有裁定，本次没有改成全局并发。pin `slow_download_does_not_stall_another_chats_text`、`same_chat_keeps_order_across_two_attachments`、`timed_out_media_still_forwards_the_text`、`zero_max_media_bytes_still_caps_inbound_media`、`media_lanes_drain_back_to_zero_after_processing`。
- **robit-feishu / `OutboundState::enabled` 字段**（`FeishuPlatformAdapter::outbound_state()` 的返回结构，`crates/robit-feishu/src/outbound.rs:91`——注意 **`OutboundState` 不是 robit-chatbot 的类型**，飞书/微信各自持有一份同名结构，`outbound_state()` 也是 inherent 方法而非 trait 方法）：宿主读节流预算面时，`enabled=false` 意味着 `cooling_down` / `window_used` 只是参考记账（节流并未真的挡发送）——消除"读侧误报：界面显示冷却中，实际发送不受阻"。记账本身不变（`note_throttled` 照写原子值）。
- **robit-ai / `[channels.feishu_bot]` 配置段**：`app_id` / `app_secret`（`${ENV_VAR}` 替换，逐字段非递归）+ 可选 `domain`（缺省取 vendored 层常量 `feishu_ws::FEISHU_DOMAIN`）+ **顶层** `edit_min_interval_ms`；`[channels.feishu_bot.rate_limit]` 子段键名复用 `RateLimitSection` 原生名（`enabled`/`min_interval_ms`/`window_sends`/`window_secs`/`cooldown_secs`/`max_wait_ms`）。飞书默认值（250ms / 20 条 / 30s / 15s / 5000ms）由 `with_feishu_defaults` 先填满再交 `from_section`——**显式配 `window_sends = 0` / `window_secs = 0` 会触发基座防死锁回落**（WARN 点名键名），拿到的是**微信口径常量**：「未配置走飞书默认、显式 0 走微信回落」（设计 §6.7 r6）。
- **robit-ai / 日志白名单加 `robit_feishu`**（`ROBIT_CRATES`）：飞书适配器的 WARN/INFO（含 C1 单实例告警、重连、频控冷却）在嵌入方默认过滤下可见，宿主无需点名；显式 `robit_feishu=off` 一类覆盖依旧有效。
- **发布链**：`release.yml` 的 `CRATES` 尾追 `robit-feishu`（crates.io 发布序：robit-ai → robit-agent → robit-chatbot → robit-web → robit → robit-qq → robit-wechat → robit-feishu），新增 `build-feishu-bot` 三平台矩阵 job（linux/windows x86_64 + macOS aarch64）；`robit-feishu` 的 `publish = false` 随接入移除。`CLAUDE.md`/README 两版的包表、技术选型、配置样例、产物命名同步登记（robit-feishu 无 workspace 内依赖方，**不进**版本号"三处清单"的第 2 处，同 robit-web/robit-wechat）。

### Changed

- **robit-feishu / 退出码分流（评审 M-3）**：改前四种终局里有两条落在 **1**（工作目录锁被占、supervisor 致命放弃），另两条以 **101** 收场（缺 config / LLM 初始化失败，都是 `.expect()` 打出一屏 panic 回溯）。运维按退出码分不出"我配错了、重启无用"和"平台把我们踢了、值得重启"，而 `Restart=on-failure` 对两者一视同仁地拉起——配置没填对时就是一场纯重启风暴。现在：`111` 锁被占、`112` 缺配置/配置非法/首次连接失败/manager 构造失败（五处 `.expect()` 全换成一句人话 + 该码）、`203` 长连接致命放弃；三者**刻意避开 `1`**，因为 `spawn_shutdown_watch` 的"第二次 Ctrl+C 强退"用的就是 1，人为停止不该看起来像崩溃。真二进制实测：无配置 → `112`、锁被活实例占住 → `111`、凭据被永久拒 → `203`。README ×2 与冒烟清单同步改了 `Restart=` 建议（清单原来那句"两者同值只能靠日志区分"已不成立）。pin `exit_codes_are_split_apart_and_first_run_does_not_panic`（新增）与 `main_turns_a_fatal_supervisor_into_a_nonzero_exit_code`（改钉 `LINK_FATAL`）。
- **robit-feishu / `edit_min_interval_ms` 有了下限 50ms（评审 M-4）**：改前无下限，`edit_min_interval_ms = 0` 一路走到 `Duration::ZERO`，节拍器等于关掉——一次回合每帧 flush 都立刻打一发 PATCH，直接撞穿 C8 的"单卡片更新 5 QPS"；而编辑侧按裁定 5 不回落 send，用户看到的是卡片冻在半途而不是报错。现在低于 50ms 一律钳到 50ms 并 `warn!` 点名键名与实际生效值（与 `rate_limit.min_interval_ms` 同一处置形状）；上界不动，把节拍调慢是合法诉求；缺省仍 250ms。pin `from_config_clamps_edit_min_interval_floor`。
- **robit-ai / `[channels.feishu_bot] domain` 接上 `${ENV_VAR}` 替换（评审 M-5）**：改前 `app_id`/`app_secret` 做了替换、`domain` 漏做，于是 `domain = "${FEISHU_DOMAIN}"` 被原样当成主机名，失败点跑到 TLS/URL 解析里（`invalid peer certificate` 一类），完全看不出根因是配置没填。现在三个字段同口径；变量确实没设时，`robit-feishu` 的 `from_config` 直接拒绝未解析的占位符并点名 `channels.feishu_bot.domain`（不回显取值，占位符里可能夹着内网主机名）。pin `test_feishu_bot_domain_resolves_env_var`、`test_feishu_bot_domain_keeps_placeholder_when_env_missing`、`from_config_rejects_unresolved_domain_placeholder`。
- **robit-feishu / 同内容 PATCH 不再重复发出（评审 M-1）**：基座在回合收尾会拿同一份 `turn_text` 再刷一次，内容与上一次成功上线的那帧逐字节相同——这一发 PATCH 对用户零可见变化，却白烧一格"单卡片 5 QPS"的编辑额度。去重落在适配器（`OutboundMsg::last_wire` 存 `(字节长度, FNV-1a 64)` 指纹，不存整条体，因为只有适配器知道自己往线上写了什么串）；**失败不登记**，否则一次 500 会把后续同样的重试误吃掉。pin `identical_patch_payload_is_sent_only_once`、`a_failed_patch_is_not_treated_as_already_sent`。


> ⚠️ 本批含**基座行为变更**（`robit-chatbot`）。设计 C13：`T::capabilities()` 是 associated fn 且 `ChatbotManager::new` 只在构造时取一次快照——**caps 无法运行期切换**，它描述的是"卡片形态"这一类型级事实。嵌入 `robit-chatbot` 的外部宿主必读本节与文末升级提示。

- **`PlatformCaps::feishu()` 三项取值落地**（0.6.0 的预留值 → 设计 §6.5 实值）：`max_message_length` **30000 → 7400**（字符；飞书限额按**字节**计且卡片正文要穿两层 JSON 转义，UTF-8 scalar 最坏 4 字节——`101 + 147 + 4×7400 = 29848 < 30000`，C6/C10 算术）、`progress_hints` **Always → BestEffort**（提示可丢不可占 per-chat 发送额度）、`max_upload_size` **50MB → 30MB**（C12 文件上限；图片另按 10MB 在 `upload_media` 入口本地预检——超限**连上传请求都不发**，`IMAGE_UPLOAD_MAX_BYTES` 常量 + caps 字段自此互为文件/图片两级真守卫，Task 12 评审轮补）。该构造器此前"reserved for future use"，凡按旧预留值做假设的宿主需重看。
- **`ChatbotFrontend` 编辑路径改为携带回合全文**（设计 §6.6，G2 前置）：此前 flush 的语义是"取走缓冲、整块替换同一条消息"——真·原地编辑平台上多工具回合的前几段会从可见面消失（库里是全文，用户只见尾段）。现在 `edits_in_place=true` 平台每帧 PATCH 的都是**本回合累积全文**；`mem::take` 只清"自上次 flush 起新增的部分"，累积串活到回合结束（`TurnComplete` / `Error` / 回合切换 / 硬中止清）。**零回归判据**：`edits_in_place=false`（QQ/微信/第三方）与改动前逐字节同路（回归 pin `qq_alias_edit_keeps_per_flush_increment`）。
- **原地编辑平台上，编辑失败不再回落 send**：`flush_buffer` 旧行为是 edit `is_err()` 就 `send()` 并换 `last_msg_id`——一个快工具回合可能炸出十几条重复消息（设计 §2 反目标）。新口径：编辑失败**绝不当场补发**，内容留在回合累积里，只在回合收尾时按下面的分族处置兜底一条。QQ 的"编辑失败即重发一次"老路**原样保留**（它的 edit 本身就是 send，改动属另一平台的行为修正，留待其补真编辑时随能力位一并收编；pin `edit_failure_does_not_fall_back_to_send`）。
- **`ChatbotFrontend` 的编辑失败处置改为按错误族分流**（评审 I-2，行为变更）：旧实现 `frontend.rs:497-499` 对**任何** `Err` 一律 `broken = true`，与设计 §6.3:186 / plan Task 11 Step 4.5 写下的"下一次 flush 再试"直接矛盾；而且 `final_flush` 的兜底重发的是**整段回合全文**，已经贴在屏幕上的前缀会被再印一遍。新口径三族：
  - `is_rate_limited()` ⇒ **瞬态**：不判死，本次 PATCH 作废，下一次 flush 继续试（pin `transient_edit_failure_is_retried_on_the_next_flush`）；
  - `is_conversation_not_ready()` ⇒ **这条写不进去**：判死本回合编辑，之后不再对同一条刷 PATCH（pin `refused_edit_failure_marks_broken_and_stops_patching`）；
  - 其余（internal / 未知 / 传输层）⇒ 一律按瞬态处理，与飞书适配器自己 `Attempt::Rejected(err, None)` "绝不判死"的选择对齐（pin `internal_edit_failure_is_treated_as_transient`）。
  回合收尾的兜底改为**只补还没上屏的那一段**（新增 `displayed` 记账：一次成功的 send/edit = 交出去的那一段全部上屏），全都在屏幕上就一条都不发（pin `final_fallback_sends_only_the_not_yet_displayed_remainder`）。**顺带修掉 M-2**：`broken` 分支不再是"debug 一行然后安静放弃"——它现在必然走到收尾的 `warn!` 兜底，或者证明无内容可补。QQ / 微信零影响（`edits_in_place=false` 不进这条路径，回归 pin `non_edit_platform_unchanged` + `qq_alias_edit_keeps_per_flush_increment` 仍绿）。
- **robit-feishu 的"写不进去"族改用 `AgentError::ConversationNotReady`**（配套上面那条，行为变更）：`Reject::NotWritable`（230002 / 234004 / 230031 / 230072 …）此前报成 `InternalError`，适配器主动拒绝编辑的三个分支（未知 `msg_id` / 媒体消息 / 已判死的卡）也是——宿主因此无法把它与"我们的传输抖动"分开，基座只会每帧白撞一次零请求的拒绝。现在统一报 `ConversationNotReady { reason: SessionExpired }`（`is_rate_limited()` 仍为 `false`，诊断文案与 `not-writable` 标签逐字保留），正是设计 §6.4 早就写明、实现时没做到的那一条。第三方宿主凡按 `is_rate_limited()` 二分处置的，需要补上 `is_conversation_not_ready()` 分支（pin `refused_edits_surface_as_conversation_not_ready`、`not_writable_error_is_not_rate_limited`）。
- **飞书长回答不再静默丢尾巴（评审 C-1，行为变更）**：`max_message_length = 7400` 是从字节预算推导出来的（C6/C10），落地时没有与 DoD **G2「终态等于完整回复」**对账——基座 `flush_in_place` 取 `prepare_outbound(...).segments[0]`，而编辑型 caps 上 `prepare_outbound` 是**截断不分段**，于是 >7400 字的回合末尾直接被 `…` 收尾，丢掉的部分既没有第二条消息也没有任何日志。现在飞书适配器把装不下的尾巴**改发成续卡**：每张首行标「（接上条）」，最多 3 张（`MAX_TURN_CARDS` 与非编辑平台的 `MAX_OUTBOUND_SEGMENTS` 同源，不另立常数），同一回合后续 flush 原地 PATCH 这批续卡而不是再冒一列新卡；群聊 `<at>` 前缀只落首卡；每一次溢出都 `warn!` 点名剩余标量数，触顶仍装不下也 `warn!`，**不再有静默路径**。**宿主可见差别**：一条长答案可能是 1–3 条消息（此前恒为 1 条但内容不全）。尾巴长度按**线上真正交付了什么**回读（`outbound_budget::undelivered` 量的是 `bounded_card_body` 产物的剥标记标量数），所以第二道（L1 字节）与终闸（L2）砍得比第一道狠时——emoji / 控制字符正文——也不会漏字。pin：`overlong_turn_delivers_the_tail_as_continuation_cards`（对收到的 wire body 断言拼接后逐字等于原文）、`turn_within_cap_stays_one_card_with_no_extra_sends`、`overflow_keeps_the_at_prefix_on_the_first_card_only`、`repeated_flush_reuses_the_continuation_chain`、`in_place_flush_hands_the_adapter_the_untruncated_turn_text`。**基座侧配套**：`flush_in_place` 仅在 `prepare_outbound` 真的截断时才把未截断全文交给适配器（未溢出时载荷与改动前逐字节相同），长度闸门仍然只在 `prepare_outbound` 收口——适配器侧 `shrink_to_card_budget` 本来就要再过一遍同一个函数。
- **内容卡已存在 ⇒ 本回合不再发进度提示**（评审轮 Important-1 修正）：整卡替换平台上，"提示"与"内容卡"共存会多出一条永不被改写的垃圾卡（或抢走内容卡的编辑指针，把后续 PATCH 打到提示卡上）。现在 `edits_in_place` 平台在回合内已有内容卡时**整个跳过提示**。
- **`progress_hint_sent` 复位口径变化**：此前只有 `TurnComplete` 清它——硬中止回合之后的所有回合**永远**没有进度提示。现在 Error 与硬中止（`notify_turn_aborted`）路径统一经 `reset_turn_state()` 复位。**QQ 有可观察差别**：硬中止后的下一回合恢复有提示（这是把旧缺陷修好，非回归；Error 路径同样走 `reset_turn_state()`，`frontend.rs:781`，由 `hint_flag_resets_after_error_turn` 钉住——先前版本这里写着"Error 只修到硬中止口径"，与本条第一句自相矛盾，实为已修）。
- **飞书平台侧新增字节复核闸门（第二道）**：`prepare_outbound` 公共契约不变，但卡片出站走 `outbound_budget` 的单一生产者 `bounded_card_body`（`crates/robit-feishu/src/outbound_budget.rs:310`）——`card_request_body_for` 拼出完整请求体（L2）后由 `body_over_limit`（:377）终闸复核，> 30000 字节按字节回退重切再发（L1 = 卡片 JSON ≤ 30000−512 由 `shrink_to_card_budget` 保证；L2 = 整个请求体由终闸兜底。`protocol.rs` 只留常量 `CARD_BODY_BYTE_LIMIT` 与 L1 谓词 `fits_card_budget`，实际回退不在那边）。7400 落地后触发终闸的基本只剩控制字符路径——注意量纲：一个控制字符在 **L1** 是 `\u00XX` 6 字节，在 **L2** 外层再转义一次是 `\\u00XX` **7** 字节。这是对"长度闸门只在基座收口"叙事的**明示例外**：字符口径与"渲染后消息体字节"永远对不齐（C6/C10），根治的 `prepare_outbound` 字节化已登记 roadmap。

### Fixed

- **robit-feishu / 群聊纯文本回合不再丢失 `<at>` 前缀，同会话顺序也不再被纯文本插队（评审 I-4 的回归）**：I-4 把下载挪进 per-chat 车道时，`run_inbound_pump` 的 `match` 只把**带附件**的帧交给车道，其余（也就是最常见的一条纯文本）走"零排队直接转发"那条腿。而 `record_inbound`（登记 `chat_id → 触发者 open_id + message_id`）**只存在于车道里**，于是文本消息根本不再更新那张表：文档与 CHANGELOG 承诺的"群聊回复带 @提问人"**静默消失**（`group_at_prefix` 产出空前缀）；更糟的是同会话此前那条媒体消息的登记会**留在表里**，回复于是 @ **更早的那个人**；`reply_msg_id` 同样返回过期值，把 uuid 的回合标签降级成 `chat_id`。另一半是同会话顺序：文本插到正在下载的车道前面，正是本文件 I-4 那条明写"不许"的行为（`platform.rs` 的泵注释也这么承诺，代码却到不了那条腿）。现在**每一条** `PlatformEvent::Message` 都走该会话的车道——无附件时不占下载并发闸门、不发下载请求，只过一遍 `record_inbound`，所以既恢复了 @ 记录与回合顺序，也没有让文本为一次空下载排队。
- **robit-feishu / 车道任务死了不再静默吞帧**：派单处原来写 `let _ = existing.0.send(frame)`，依据是"条目在表里就意味着 tx 还活着"——这条推论只覆盖**正常退出**（正常退出前会在锁内自己摘条目）。车道 panic 时条目仍挂着而收端已没，send 必然失败，失败被吞 ⇒ 该会话之后每一条附件消息都**无日志消失**。现在 send 失败即摘除该条目并重新派活（一条 WARN 点名会话）。
- 覆盖洞本身也补了：此前 at 前缀的用例全部**手工注入** `last_inbound_msg`，而泵的用例只检查"事件到达了"，所以这个回归无人可挡（`cargo test --lib -- record_inbound` 匹配 0 条测试）。新增 `same_chat_text_waits_behind_an_inflight_media_turn`、`group_text_turn_gets_at_prefix_from_the_pump_alone`（**不注入**，触发者只能由 `on_event` 经泵登记出来）、`dead_lane_entry_is_dropped_and_work_reattached`。三条在修复前均为红：第一条实测"先到的是纯文本"，第二条实测请求体里没有 `<at>`。
- **robit-wechat / vendored 出站单测的假服务器先读请求（`VENDOR.md` delta 5，只改测试、不改被测代码）**：上游那个假服务器 `accept()` 后直接写响应并关闭（原注释 "No need to drain the request; reply and close."），客户端请求还没写完对端就已应答断开，二者形成竞态——hyper 侧报 `Canceled`/`UnexpectedMessage`，`send_message` 返回 `Error::Http`，响应体根本没进 `validate_send_message_response`，所以 `send_message_surfaces_server_ret_as_api_error` **从未真正测到它断言的 ret 映射**（Windows 上稳定复现红）。修法照抄本仓库既有 mock（`robit-agent/src/media.rs::spawn_http_server`）：读到 `\r\n\r\n` 再应答、随后 `shutdown()`，并把 `assert!(matches!(..))` 换成带实际值的 `assert!(…, "actual result: {got:?}")`。被测行为本身无误——同一映射的纯函数单测（`send_message_rejects_non_zero_ret_with_errcode_and_msg`）一直是绿的。
- **robit-wechat / `OutboundRun` 文档示例改 `ignore`（`VENDOR.md` delta 6，纯文档层，不影响代码语义）**：示例写的是上游自己的路径，而 doctest 编成独立的 extern-crate 二进制、只看得见宿主 `robit_wechat` 的**公开** API，本目录在 `crates/robit-wechat/src/lib.rs:19` 是 `pub(crate) mod weixin_agent`——`use weixin_agent::{…}` 报 E0432（不存在名为 `weixin_agent` 的 crate），改写为 `use robit_wechat::weixin_agent::{…}` 报 E0603（模块私有，且 `ToolCallStatus` 未公开再导出）。要么把 vendored SDK 提升成公开 API 面（违背双轨纪律），要么把示例挪进单元测试（就不再是文档）；`ignore` 既不编译也不运行，保留上游原路径与原说明，`cargo test -p robit-wechat --doc` 现为 `1 ignored`（同法见 `crates/robit-feishu/src/feishu_ws/VENDOR.md` delta 1）。
- **tools / revendor 产物不再取决于这个脚本自己被怎么检出**：本仓库 `core.autocrlf=true` 且没有 `.gitattributes` 钉 LF，`tools/revendor.ps1` 的工作副本是 `w/crlf`（`git ls-files --eol`），而 `$pkg.header` 是该文件里的 here-string——于是它生成的每个 `mod.rs` 都夹带 CR，vendored 内容与 registry 里的 LF 原件只差行尾。门禁 `tools/tests/revendor-package-table.ps1` 有 6 条断言（5 条 hand-vs-replay + 1 条 legacy-vs-current）把 git 的换行转换当成了内容漂移，同一份树在"被 git 重新物化过"与"从未被物化过"两种工作区状态下给出不同结论。现在 `$header` 落盘前统一成 LF，门禁的 `Compare-Files` 也只忽略 CRLF 里的那个 CR（仍是**字节层**摘要：BOM、非 UTF-8 字节、落单 CR、尾随空行、末行换行照旧钉住）。变异对照证明归一没把门禁看瞎：把 `src/feishu_ws/error.rs` 的 `Unreachable(u32)` 改成 `UnreachableX(u32)`（字节 1480→1481、**CR 数保持 38**，即差异与行尾无关），门禁只报 `zero diff: error.rs` 一条 FAIL，还原后哈希逐字节复原。

### 升级提示

> **升级提示（依赖 `robit-chatbot` 的外部宿主）**：**纯升版零行为变化**——你嵌入的平台 `edits_in_place` 恒为 `Default=false` 时，基座编辑/提示/回合收尾逐字节走旧路；`PlatformCaps` 加位经 `#[non_exhaustive]` + `Default` 不构成源码或语义破坏。**自己实现 adapter 并想用整卡替换式流式的**：置 `edits_in_place=true` 的前提是覆写 `edit_message` 为**真**原地编辑（默认实现会"每帧多一张卡 + 永不判死"）；`send` 与 `edit` 两侧都必须调 `prepare_outbound`，且编辑载荷要携带回合全文。**读出站预算面做界面装饰的**：`outbound_state()` 是 `robit-feishu::FeishuPlatformAdapter` 与 `robit-wechat` 各自的 **inherent 方法**（返回各 crate 自持的同名 `OutboundState`，**不是** robit-chatbot API，trait 上没有这个方法）——先判 `enabled` 再解释 `cooling_down` / `window_used`，否则节流关闭时会误报"发送被挡"。**按 `PlatformCaps::feishu()` 旧预留值写死假设的**：`max_message_length` 30000→7400 会让分段更碎、`progress_hints` Always→BestEffort 意味着提示可能被丢——两处都是为对齐飞书真限额（后者同时是 robit-chatbot 内置行为，飞书宿主升级即得）。**依赖"每回合必有进度提示"这一旧保证的**：整卡替换平台上提示让位内容卡；硬中止后的下一回合现在恢复提示（QQ 侧可观察）。

## [0.12.0] - 2026-12-07

出站拒绝的错误分族（需求件 [`robit-rfc-outbound-error-families.md`](docs/robit-rfc-outbound-error-families.md) · 子木第十轮移交 R22；robit 侧拍板与设计 [`robit-rfc-outbound-error-families-design.md`](docs/robit-rfc-outbound-error-families-design.md)）。**这是 0.11.0 可观测性批的直接续集**：那一批交出的判据变量，第一次拿到数据就把 0.11.0 自己写下的"反刷"标签判掉了。

一句话：**微信 iLink 的 `ret=-2` 从来不是限流码**——协议文档把它列为"参数错误 / 检查请求体"（全表无限流码），真实成因靠 `errmsg` 区分，而主因是该 peer 的 `context_token` 过期：等待、重启、重试同样无效，只有对端再发一条消息才治得好。robit 此前只看 `errcode`、把整族塞进 `AgentError::RateLimited`，而该变体自己的文档明写"**不**是因为内容或凭据有误"——分类错了，宿主所有退避与补投设计都建在错的前提上。

**⚠️ 本件唯一的宿主可见行为变更**：`is_rate_limited()` 覆盖面收窄（新族返回 `false`）。全仓核实 robit 内部零消费者，影响面只在宿主分支——宿主那条"transient ⇒ 可重试"的分支自此不再对会话不可写触发无效重试。`AgentError` 是 `#[non_exhaustive]`，穷举 match 不破。

### Added

- **robit-agent / `AgentError::ConversationNotReady { reason }`**：平台拒绝中"等也没用"的那一族，`reason: NotReadyReason` 三态——`NeedsInbound`（该 peer 须先发消息）/ `SessionExpired`（对端重新激活或操作员重登）/ `MalformedRequest`（请求体被拒，是我们的 bug）。`is_conversation_not_ready()` 同步提供。**`#[non_exhaustive]` 加在枚举上而非变体上**（加在变体上会连别的 crate 都无法构造，实测 E0639）。
- **robit-wechat / `classify_reject(errcode, errmsg)`**：取代原先只看 errcode 的 `is_anti_flood`。`prepare failed` → token 族、`unknown error` → 会话过期、`invalid arguments` → 请求体、**其余未识别 errmsg → 仍按限流上报但 WARN 明写"这是猜的"**，不再静默继承旧标签。分族零管道成本——`errmsg` 本来就在 SDK 的 `Error::Api` 字段里，被 `..` 丢掉了。
- **robit-wechat / not-ready 闸门**：会话族被拒后该 peer 置位，后续出站**在扣发送槽之前**快速失败（`Final` → `Err(ConversationNotReady)`、`BestEffort` → `Ok(None)`，保持"可选消息从不挤占必达消息"的既有契约），一条状态翻转 WARN 而非每发一条刷一行；该 peer 新入站即清除并 INFO 一条"conversation reopened"；`-14` 重登终态清空。刻意**不持久化**——跨重启的真值由 token 年龄承担，旧闸门会在新入站已解锁之后继续封杀会话。
- **robit-wechat / `conversation_state(chat_id) -> ConversationState`**：`token_present` / `token_age: Option<Duration>` / `not_ready: Option<NotReadyReason>`。**与 `outbound_state()` 分开**是因为两者维度不同：前者答"这个人能不能收"，后者答"我能不能发"——合成一个结构会让宿主以为存在全局 token 龄。
- **robit-wechat / `context_token` 从布尔升级为年龄**：`state.rs` 增**平行 map** `context_token_ms`（`#[serde(default)]`），`context_tokens` 在 JSON 里仍是 `{peer: "token"}` 纯字符串——旧卷照常加载、新字段缺失读作 `None`（不把 unknown 报成 0），旧二进制也仍读得到新文件。WARN 字段并列新增 `context_token_age_secs`。
- **robit-wechat / 多段发送部分失败 WARN 补结构化字段**（`chat_id` / `segments_total` / `segments_sent`）：0.11.0 记为残留观察的"`push_log ok=true` 与只送达首段不可分"自此可分（返回语义未变，不破坏 `SendResult` 契约）。

### Changed

- **robit-wechat / 只有真突发族才动发送预算**（本件最要紧的一条，需求件未点出）：`map_send_error` 原先对**任何** `-2` 一律 `note_throttled(120s)` 并落盘——一次"该 peer token 过期"会把**整个进程的出站预算**压停两分钟，包括此刻正要回复的、完全可写的其他会话。现在冷却只由突发族触发。12-07 那天没造成观感伤害纯属运气（09:25 被拒、09:44 才有下一次发送）。
- **`prepare failed` 用本地窗口做仲裁**：真突发返回的也是 `prepare failed`（R14 那次 34s/18 条就是），所以 errmsg 不足以分族——`recent_sends_in_window` 与 `window_sends` 由"诊断辅助"升级为**分类输入**：窗口未满 ⇒ 会话不可写（挂闸门、不起冷却）；窗口已满 ⇒ 按突发（起冷却、`RateLimited`、**不挂闸门**，反向误判会把本来可写的会话封到下次入站）。这是 0.11.0 那批变量的第二次兑现。
- **`ERRCODE_ANTI_FLOOD` 更名 `ERRCODE_REJECTED`**，`-2` / `-14` 对照表扩成五行（含"窗口满 / 窗口空"两种 `prepare failed`）；事故 WARN 排查顺序改为「① token 多老 ② 是否有第二实例抢 `getupdates` ③ 本地窗口是否真发满 ④ 都不是 ⇒ 报未识别 errmsg」。`ret=-2` / `prepare failed` 等原关键词仍居句首，宿主 grep 不破（0.11.0 立的兼容约定）。
- 文档：`architecture.md` 新增"出站拒绝的分族"小节（两变体对照 + 三码处置表）、`CLAUDE.md` rate_limit 段改写、vendored `VENDOR.md` 增"上游文档不完整"记录节（**只记不改 vendored 代码**，revendor 零冲突）；0.11.0 design 件 §5 的 P-A~P-D 探针标注作废并说明为何（单族假设不成立）。
- `SendLimiter` 缺省参数（2s / 10 条 / 180s / 冷却 120s）**不改**：它们对齐的是真实突发线，分族不推翻那个阈值。

### Fixed

- **四处代码/文档把 `ret=-2` 断言为反刷**（`platform.rs` 常量文档、`throttle.rs` 模块头与 `DEFAULT_COOLDOWN` 注释、`state.rs` 快照注释、`AgentError::RateLimited` 文档里"observed runs range minutes to hours"那条证据）——后者其实出自 token 族，作为限流时长证据无效，已撤并改为指向分族。
- 附带环境性修复：`robit-wechat` 的 9 个用例改用可写临时目录（优先 `CARGO_TARGET_TMPDIR`，回退 `<workspace>/target/test-tmp`），此前在任何禁写系统 temp 的环境里都以"拒绝访问"失败，掩盖真实回归。

## [0.11.0] - 2026-12-04


宿主侧日志可见性与出站诊断落地（需求件 [`robit-rfc-log-visibility-and-outbound-diagnostics.md`](docs/robit-rfc-log-visibility-and-outbound-diagnostics.md) · 子木第九轮移交 R3 补记 / R21 / R20②⑥；robit 侧拍板与实施记录 [`robit-rfc-log-visibility-and-outbound-diagnostics-design.md`](docs/robit-rfc-log-visibility-and-outbound-diagnostics-design.md)）。三组诉求全部是可观测性改动：**零新依赖、无破坏性 API 变更、函数签名不变**，宿主纯升版消费、零接线。

触发事故（子木生产，2026-12-04）：微信通道全天五次主动推送被服务端 `ret=-2` 全拒、跨 6 小时，而服务端日志零线索——所有能定性的诊断行都落在被 target 白名单吞掉的 crate 上；排查过程又因日志文件不按日切而差点误判（真正的当日记录挂着前一天的文件名）。三个缺口互不相干，合成同一个后果：**故障正在吼，宿主听不见**。

### Added

- **robit-ai / 日志白名单默认放行平台 crate（L1）**：`build_log_filter` 的内置清单从「核心三 crate」扩到 `ROBIT_CRATES`（补 `robit_wechat` / `robit_qq`），并追加一条 `robit` 前缀指令兜住后续新增平台 crate。此前未点名的 target 只剩 `ERROR`（`EnvFilter::from_default_env()` 缺省地板），于是 `platform.rs` 的 `-2` 事故 WARN、恢复冷却 WARN、多段发送部分失败 WARN、poll loop 抖动 INFO **在嵌入方全部静默**，而同一段代码独立跑 robit 自家二进制时又全可见（`main.rs` 把平台名当 `target_crate` 传入）——一个无法自愈的静默失效。现在嵌入方与独立运行看到同一组日志，宿主无需再逐个点名。放行方向单一（只多不少）：`EnvFilter` 取最长 target 命中、同 target 后加者替换，故宿主 `additional_directives=["robit_wechat=off"]` 之类显式覆盖依旧有效（钉成单测防后人调整加载顺序悄悄破掉）。`init_logging` / `init_logging_silent` 经同一函数一并受益。
- **robit-wechat / 出站诊断自带变量（L3.2）**：`-2` 事故 WARN 新增结构化字段 `chat_id` / `segments_total` / `segments_sent` / `cooldown_secs_set` / `recent_sends_in_window` / `window_sends` / `context_token_present`，宿主一行日志即可分因由——本次定性全靠「相邻日志行毫秒差 + 全天首条入站时刻」人肉推断。散文句保持原关键词在前（宿主 grep 不破），一次事故仍只有一条 WARN。`context_token_present` 是布尔且 `SendCtx` 无任何 token 字段：能回答「是不是冷 context 首发」这个问题，而 token 值在类型上就不可能落盘（单测以 24 字符连续串作泄漏哨兵）。
- **robit-chatbot / 节流状态只读 API（L3.4）**：`SendLimiter::window_usage()`（按窗口剪枝后的占用数）、`cooldown_remaining()`（同步、原子量读，供 UI 轮询）、`is_cooling_down()`；`snapshot()` 语义逐位不变。不直接让宿主数 `snapshot().recent_ms.len()` 的原因：快照只在 `reserve`/`restore` 时剪枝，空闲一小时后那个长度严重高报占用——恰是界面最该准的时刻。
- **robit-wechat / `outbound_state()` 状态入口（L3.4）**：`WechatPlatformAdapter::outbound_state() -> OutboundState`（`enabled` / `cooldown_until_ms` / `cooldown_remaining` / `sends_in_window` / `window_sends` / `window_len`，全为计数与时长），宿主据此在界面如实显示「现在能不能主动推、还要等多久」，不必事后翻自家留痕表。刻意**不做**成 `PlatformAdapter` trait 默认方法：默认值会对宿主侧装饰器静默报「无预算」——与子木 R19 同一失效形状；改为写在 trait 文档里的约定 + 各平台 crate 自带断言。另加 `ChatbotManager::platform() -> Arc<T>`，只留了 manager 的宿主也读得到。
- **robit-wechat / `-14` 顶号可观测（L3.5）**：终态 error 补 `context_token_peers` 与 `sync_buf_len`（计数，不落内容），新增 `ERRCODE_TOKEN_STALE` 常量与 `-2` / `-14` 并排对照表（等 / 重登，处置完全相反且都跨重启存续，此前框架文档无一处同框）。子木排查时押过「重扫码清空 context ⇒ 主动推送发不出」，一天后才被自家数据否掉——有这个计数当时就能一步证伪。
- **robit-wechat / L1 自带守卫测试**：`platform_crate_is_visible_in_default_log_filter` 断言默认过滤串含 `robit_wechat=info`。将来谁再删白名单，断的是平台 crate 自己的 CI，而不是六小时后生产里没人看见日志。

### Changed

- **robit-ai / 文件日志按本地日期真轮转（L2，选 A）**：新增自组 `RotatingLogFile`（`MakeWriter`，不引 `tracing-appender`），写入侧发现本地日期变了就重开 `robit-YYYY-MM-DD.log`。原实现文件名在建层时算一次、句柄持有到进程退出，长跑进程把多日记录堆在启动日命名的文件里（子木实测 `robit-2026-12-01.log` 内含 61 行 12-02 记录），按日期取日志会拿到空文件或错日文件，且 `log_retention_days` 的清理窗口随之错位；容器形态一天 2–3 次重启时更乱。命名规则与清理逻辑不变（向后兼容），同日重启仍追加同名文件，稳态判定是整数比较（Julian day）故每事件开销近乎为零。三个入口（`init_logging` / `init_logging_silent` / `log_file_layer`）原先各自重复「算路径 + open + 清理」，现收敛为单一 `file_logger()`。顺带修：清理不再只在启动时跑（每次轮转再清一次），长跑一个月的进程自此真会回收旧日志。
- **robit-wechat / `-2` 文案与既有断言校准（L3.1）**：去掉「account-level / self-heals within minutes」，改为「实测分钟级到小时级、服务端计数键未证实、持续被拒先确认是否有其他进程共用该 bot 凭据（每实例只握有自己的本地预算，本地节流约束不了共享上限），再考虑调 `[channels.wechat_bot.rate_limit]`」；恢复冷却那条 WARN 补 `cooldown_remaining_secs` 并明说它是本地建议值。原先有四处代码/文档在替一个未证实的结论背书（`platform.rs` 两处、`state.rs` 一处、`throttle.rs` 模块头一处），全部改为「上限跨进程存续、计数键未证实」——写死账号级会把运维推向错误方向。`AgentError::RateLimited::retry_after_secs` 文档补明是**本地退避建议值、非服务端恢复时刻**，并与 `-14` 互指。
- 文档同步：`architecture.md` 日志系统一节（白名单覆盖范围、`RUST_LOG` 三态、轮转语义、宿主覆盖仍有效）、`CLAUDE.md`（`log_retention_days` 清理时机、`rate_limit` 每进程预算与共用凭据注意）。

### Fixed

- **robit-ai / `RUST_LOG` 设为空字符串会静默清空全 workspace 日志**：空值原先被当作「宿主已配置」，robit 整套白名单不加载，而 EnvFilter 只剩 `ERROR` 地板——低于 ERROR 的日志无声消失，与 L1 同族且同样无提示（compose 里 `RUST_LOG=${RUST_LOG:-}` 很容易踩到）。现在只有非空值才让位。
- **robit-ai / 轮转边界行不能用 `tracing` 事件**：逐层过滤（`Layer::with_filter`）的线程局部 `FILTERING` 状态不可重入，在写路径里发的事件会被静默吞掉（同 target 哨兵实测证实）。改为直接把边界行写入新文件，格式与 fmt 层一致；`log_file_layer` 宿主亦首次能在日志里看到当前文件路径（其 subscriber 建层时尚未安装，原先那条 info 必然被丢弃）。

## [0.10.0] - 2026-12-02

微信 Bot 原生「正在输入」状态落地：回合开始点亮、进行中自动续亮（默认 10s 节律）、回复与取消即时熄灭——**iLink bot 渠道经真机探针确认客户端会渲染该状态**（P1–P4 定案于设计 [`robit-rfc-bot-typing-design.md`](docs/robit-rfc-bot-typing-design.md) §11.1：ticket 有效、5s/10s 两档显示稳定、零 ret=-2、不占消息反刷配额），`typing` 缺省即开、可配关闭。该能力建立在 0.6.0 发布的 chatbot 层抽象（`PlatformAdapter::set_typing` / `PlatformCaps::supports_typing`）之上，QQ / 飞书行为不变。

协议层 weixin-agent 转为 **in-crate vendored（形态 B）**：上游 0.3.0 + client 级 typing 增补内嵌 `robit-wechat/src/weixin_agent/`，robit-wechat 不再有 registry 协议依赖，crates.io 发布链零中断；MIT 合规三件套（LICENSE 副本 / VENDOR.md 溯源与 delta 清单 / `tools/revendor.ps1`）就位，上游 [PR #4](https://github.com/SpenserCai/weixin-agent-sdk-rs/pull/4) 合并发版后可按 runbook 十分钟级回退。附带依赖治理：reqwest 全树统一 rustls 栈（不再引入 native-tls/openssl）。

公开 API 纯新增（`ChatbotFrontend::notify_turn_aborted`、`WechatBotConfig` 的 `typing` / `typing_refresh_secs` 两字段），走 minor。vendored 树随迁的上游单测中 `send_message_surfaces_server_ret_as_api_error` 在原始 0.3.0 上同样失败（上游既有问题，已记录于 PR #4），不阻塞发版；`release.yml` 不含测试步骤，CI 不受影响。

### Added

- **robit-wechat / 原生输入状态（typing，W-D 实现）**：`[channels.wechat_bot]` 增 `typing` 开关（**缺省开**——真机探针已定案客户端渲染该状态，见 `docs/robit-rfc-bot-typing-design.md` §11.1）与 `typing_refresh_secs`（默认 10s——5s/10s 两档实测显示均稳定，10s 调用量减半；0 = 只发一次不刷新）；新 `typing` 模块承载 per-chat 状态格（幂等迁移、定时刷新、连续 3 次失败熔断降级、shutdown token 级联、best-effort 非阻塞），协议委托 vendored SDK 的 client 级 `send_typing/cancel_typing`。typing 走独立 sendtyping 端点，实测不占消息反刷配额（探针未观测到 -2 波及 sendMessage）。日志策略：sendtyping/getconfig 的 HTTP 请求响应降为 TRACE（刷新节奏不再刷 DEBUG 日志），回合开始/结束保持 DEBUG，失败一律 WARN（含 cancel 失败，原 DEBUG 提升）；vendored delta 已记录（VENDOR.md 第 4 条）。
- **robit-wechat / weixin-agent 协议层 vendored（形态 B，设计 `docs/robit-rfc-weixin-agent-vendoring.md`）**：上游 0.3.0（MIT，`b9332db`）+ client 级 typing 增补（= 上游 [PR #4](https://github.com/SpenserCai/weixin-agent-sdk-rs/pull/4)）内嵌 `src/weixin_agent/`，不再依赖 registry `weixin-agent`——typing 摆脱上游发版排期，且 crates.io 发布链零中断（区别于独立 crate 形态）。LICENSE 副本 + VENDOR.md（基线/delta/runbook）+ `tools/revendor.ps1` 同步脚本就位；上游 0.4.0 发布后按设计 §9.2 回退 registry 依赖（十分钟级）。robit-wechat `license` 字段改为 `Apache-2.0 AND MIT`。附带依赖治理：reqwest 统一 workspace rustls 栈（不再引入 default-tls/openssl）。

### Fixed

- **robit-chatbot / 硬 abort 卡死回合后 typing 灯滞留**：`drain_agents` 第 3 级 `task.abort()` 对卡在无超时 I/O 的回合不给任务发 `TurnComplete` 的机会，适配器的刷新循环会永不停止（真机探针实测到 87s 常亮形态）；现由 manager 于 abort 前代调 `ChatbotFrontend::notify_turn_aborted()` 幂等灭灯并复位 busy 标志。

## [0.9.0] - 2026-11-30

`/context` 上下文自省指令（Agent 内核 + TUI / GUI / Bot 四端 + Web wire 帧，设计见 [`robit-rfc-context-command.md`](docs/robit-rfc-context-command.md)）；**回合取消自此真正可用**（TUI `Ctrl+D` / GUI 停止按钮 / Bot `/stop`，此前三个前端的"停止"都是空操作——取消信号排在 `message_rx` 队尾，最长等整个回合跑完）；Bot 终止链路重建（内嵌 / 伪终端下 Ctrl+C 完全无反应 → 新增 `robit-chatbot::shutdown`，console control event + stdin `0x03`/`0x1c` 字节 + SIGTERM 三来源，第二次请求强退）。

**两处行为变更，升级前请留意**：① `[app] max_steps` 自此**真正生效**——该字段自 Phase 2 起被解析、被文档推荐，却在全仓零读取点，改它一直无效；未配置或配 `0` 仍取默认 20，**已在配置里写了 `max_steps` 的部署回合长度会随之改变**。② 回合步数触顶不再报「❌ Error: Agent internal error: Max iterations reached (20)」，改为中文提示 + 正常收尾（触顶是安全闸门到点、最后那批工具结果已入历史，不是故障），并补上 `warn` 日志——此前该分支一行日志都不打，远端部署（NAS / 服务器）事后无从查起。另新增出站媒体下载的连接 / 读取超时（connect 10s、read 90s）与 `legacy_truncate` 轮次口径修复。

四个已发布库 crate（`robit-ai` / `robit-agent` / `robit-chatbot` / `robit-web`）的公开 API **均为纯新增**，无删除、无签名变更（`git diff v0.8.0..HEAD` 全量核对），故走 minor。仓库不再保留 `examples/` 阶段 1/2 验证工程（两者 `publish = false`，CI 与 `release.yml` 从未构建，产物无影响）。

### Added

- **`/context` 上下文自省指令**（设计见 [`robit-rfc-context-command.md`](docs/robit-rfc-context-command.md)）。回答「上下文用了多少、还能撑多久、谁把它撑爆了」：窗口占比、三个分母（`context_window` / `available_tokens` / `truncation_threshold`）、九桶结构分解、Top-N 最大消息归因、摘要段与压缩状态、剩余可撑轮数。
  - **robit-agent**：`context.rs` 目录化为 `context/`（`mod.rs` + 新 `report.rs`，外部路径 `robit_agent::context::*` 零变化）。新增只读数据模型 `ContextReport` 全族（`#[non_exhaustive]` + `Serialize`）与**全仓库唯一产出点** `ContextManager::build_report()`、**唯一渲染实现** `ContextReport::render()/render_compact()/render_bar()`（中文文案，`json` 模式字段名 snake_case）。三条硬约束入单测：主数复用 `estimate_context_tokens()`（与截断判断同源）、九桶之和恒等 `estimate_messages_tokens()`、校准态与启发态显式区分（后者标注 `≈` 与 1.3× 安全系数）。新增 `ContextWatcher`（`Arc<Mutex<Option<Arc<ContextReport>>>>`，沿用 `TaskRegistry` 的共享快照纪律：临界区不 `.await`），Agent 在开局、每步 LLM 调用后（校准更新与图片降级之后）、截断/压缩落定后、`/clear` 后刷新；宿主经新 builder `Agent::context_watcher()` 取句柄。新增事件 `AgentEvent::ContextInfo { report, mode }`（additive，只读、不写回 history、不占 LLM 往返）。`Agent::build_report()` 公开供兜底路径复用。新增 `DEFAULT_MAX_LOOP_ITERATIONS` 常量（原 `run_agent_loop` 内裸字面量 20，报告需引用作分母；同批已由 `[app] max_steps` 接管，见 Fixed）。会话级新增压缩/截断计数。
  - **robit（TUI）**：`App` 持 `ContextWatcher`，`/context [summary|detail|json]` 走**本地读快照**主路径（范式 P1，与 `/skills` 读 `Arc<SkillRegistry>` 同构）——**不经 `message_rx`，故 Agent 正忙时照样 0ms 响应**；`AgentEvent::ContextInfo` 作为兜底臂。StatusBar 新增常驻占用指示器（`ctx 79.7% 52.3k/65.5k ⚠`），按告警分级着色（绿/默认/黄/红）。
  - **robit-gui**：`UiEvent::ContextInfo { session_id, mode, report }`，`report` 透传 `serde_json::Value` 而非重抄 DTO——agent 侧加字段不需要 GUI 跟改。
  - **robit-chatbot**：`ChatbotFrontend` 新增 `ContextInfo` 臂（先 flush 流式缓冲再作为独立消息发出）。
  - **robit-web**：`WebEvent::ContextInfo { mode, report }` wire 帧 + golden 测试（additive，不认识该 `type` 的客户端自动忽略）。
  - 测试：21 条 report 单测（恒等式、口径同源、轮次定义、图片 live/降级区分、Top-N 排序与字符边界、告警边界、三分母、中文渲染、JSON schema、`ContextWatcher` 读写）+ 4 条 agent 层用例（`/context` 不触达 LLM、连发三条后 `rounds`/`messages` 不变即不入 history、`/clear` 后报告仍可用、`parse_context_command` 边界含 `/contextxyz` 不被误吞）。
- **`/context` P1：GUI 与 Bot 也走本地读快照主路径**。P0 只有 Agent 兜底拦截，而兜底路径有两个硬缺陷：`route_user_input` / `send_message` 会把命令写成一条 user 档案行（违反 Q5「命令不落库」），且回合忙时要排队到回合结束。
  - **robit-chatbot**：`AgentHandle` 新增 `context: ContextWatcher` 与 `turn_cancel`（`spawn_session_agent` 返回值随之扩到 5 元组，唯一调用点同步）；Manager 命令拦截链插入 `/context` → 读快照 → `platform_sender` 直接回复。新增 4 条测试：报告渲染到位、**档案行数恒为 0**、无快照回「尚未就绪」、未识别子命令列用法。
  - **robit-gui**：`AgentHandle` 存 `ContextWatcher`；新增 `get_context(session_id) -> Option<Value>` Tauri command（独立命令，绕开 `send_message` 的无条件落库）。React 侧：新组件 `ContextCard`（进度条、三分母卡片、剩余可撑轮数、八桶结构分解带占比条、Top-5 归因带工具名与 🖼 标记、告警色块，`ContextReport` 类型声明在 `types.ts`，Rust 侧 `#[non_exhaustive]` 加字段不影响前端编译）；`MessageData.context` 为**仅本地注入**字段，绝不入库；`StatusBar` 常驻 `ContextMeter`（分段着色 + hover 明细，无快照时整段省略而非显示 0%）；回合进行中每 2s 拉一次快照，让占比是活的。
- **依赖收口**：`wiremock` 从 `robit-ai` 内的硬编码 `"0.6"` 提到 `[workspace.dependencies]`——`robit-agent` 的回合取消测试是第二个消费方，再抄一遍版本号会造成漂移。顺带对齐 `docs/roadmap.md` 的「Workspace 依赖统一管理」方向。

### Fixed

- **Bot 在嵌入式终端里 Ctrl+C 完全无反应（`robit-qq` / `robit-wechat`）**。`cargo run -p robit-qq` 跑在 GUI 内嵌终端（VS Code、DSH 终端面板等 ConPTY / xterm.js 宿主）里时，按 Ctrl+C 后进程存活、持有目录锁、日志里**一条 `Received Ctrl+C` 都没有**——信号压根没进进程。
  - **根因**：`tokio::signal::ctrl_c()` 依赖 Windows 的 **console control event**（`SetConsoleCtrlHandler`），该机制只在真实控制台里存在。伪终端下终端模拟器把 Ctrl+C 编码成**字节 `0x03` (ETX)** 写进 pty 输入流，不产生 control event；而 bot 的 run 路径**从不读 stdin**，那个字节无人消费。对照实证：同一终端里 TUI 版 `robit` 能正常退出，因为它从 stdin 读 crossterm 按键事件（`KeyCode::Char('c') + CONTROL`）——同终端、两种机制、两种结果。
  - **robit-chatbot / 新增 `shutdown` 模块**：`spawn_shutdown_watch(token)` 同时监听三个终止来源——console control event、**stdin 里的 `0x03` / `0x1c` 字节**、Unix `SIGTERM`（systemd / docker stop）。第一次请求 → `token.cancel()` 走优雅收尾；第二次 → `std::process::exit(1)` 真强退。
  - **EOF 绝不当作 Ctrl+C**：很多启动方式把 stdin 重定向到 `NUL` / `/dev/null`（服务化、CI、部分 `cargo run` 包装），此时读 stdin 立刻 EOF；若误判为终止请求，bot 会在启动瞬间自杀。该边界有专门测试。
  - 接线：两个 bot 的 `main.rs` 嵌套 `select!` 全部替换为「起 watch + `manager.run().await`」；`robit-chatbot` 的 tokio 依赖加 `signal` feature。
  - 测试：`shutdown.rs` 7 条（ETX 检出、`0x1c` 与混合输入检出、EOF/普通输入不触发、无信号时不自行取消、watch 初始未取消、中断字节集合精确）。`scan_for_intr` 抽成对任意 `AsyncRead` 生效，使正解路径能脱离真实 stdin 单测。

- **上一条修复自身引入的挂死：stdin 监听用 `tokio::io::stdin()` 导致进程优雅收尾后仍不退出**（同日跟进修复，实测复现并证伪）。现象：独立 PowerShell 里第一次 Ctrl+C **日志完整走完**（`Received shutdown request` → `Agent stopped` → `bot has stopped` → `Deleted lock file`，全程 203ms），但进程不退出；第二次 Ctrl+C 才以 `process::exit(1)` 退出（非零码，即用户看到的"错误退出"）。
  - **机理**：`tokio::io::stdin()` 把读派进 runtime 的 **blocking 线程池**，阻塞在 `ReadFile` 上的线程**无法被 `JoinHandle::abort()` 取消**。async main 正常返回后 `#[tokio::main]` 丢 Runtime，按文档「*blocks until all spawned work has been stopped … this implementation waits forever*」无限等待。第二次 Ctrl+C 之所以能退，是因为 `abort()` 同样停不掉那个任务、`ctrl_c` 监听器仍在，计数走到 2 触发强退分支。
  - **修法**：字节扫描改跑在 `std::thread`（detach）上，经 `CancellationToken` 跨线程置位。它不是 runtime task，`Runtime::drop` 不会等它，进程正常返回时由 OS 终止。代价是无法主动停止（持续持有 stdin 读），故必须在其它 stdin 消费者之后启动（robit-wechat 扫码登录读配对码在前，顺序天然满足）。
  - **可复现证据**：新增 `crates/robit-chatbot/examples/shutdown_probe.rs` + `probe_harness.ps1`（.NET Process 持有 stdin 写端、不写不关）。三模式对照实测：默认（OS 线程）**EXITED 371ms** / `--no-watch` **EXITED 374ms** / `--tokio-stdin`（复现旧写法）**HUNG**。
  - 顺带移除 `cancel_on_shutdown_request`（只覆盖两条通道的半成品 API，易误用）；`scan_for_intr` 改为对 `std::io::Read` 泛型，字节通道测试转为同步、更快也更直接。新增回归守卫 `watch_does_not_leave_runtime_blocking_work`（计时判据，局限已在注释里写明：stdin 恰为 EOF 时抓不到回归，权威判据仍是探针）。

- **字节通道用电平触发的 `CancellationToken` 传信号，导致一次 Ctrl+C 被计成两次、优雅收尾走不到**（同日第二次跟进，由端到端探针抓出）。`CancellationToken` 一旦 cancel 就**永不复位**，监听循环下一轮立刻又命中同一信号 → 判为「第二次请求」直接 `process::exit(1)`。真实控制台不受影响（`ctrl_c()` 每轮重建 future、等新事件），所以**只在伪终端字节通道上发作**——即 DSH / VS Code 内嵌终端那条路径，PS 里测不出来。
  - 改用 `mpsc::unbounded_channel`：每个中断字节事件一条消息，天然一次性语义；扫描线程检出后**继续扫描**（第二次按键仍要能收到），EOF/读错则结束且不发信号。
  - 端到端实测（`examples/intr_harness.ps1`，往 stdin 写 `0x03`）：按一次 → `SOURCE=stdin_byte` / `GRACEFUL_DONE` / **exit 0**；收尾停留期间按第二次 → **exit 1** 强退。修复前同样输入是「一个字节 → second shutdown request → exit 1」。
  - 新增回归测试 `one_intr_byte_yields_exactly_one_request`（直接锁住这个 bug 形状）与 `two_separate_presses_yield_two_events`（逐字节 reader 模拟两次独立按键）。
- **终止请求来源现在记进日志**（`ShutdownSource`：`ctrl_c_event` / `stdin_byte` / `sigterm`），并新增 `ShutdownWatch::last_source()`。此前「按了 Ctrl+C 没反应」无法分清是通道没命中还是别处卡住；现在日志里 `source=` 一眼可判。配套新增诊断探针 `examples/intr_probe.rs`：在目标终端里跑它按一次 Ctrl+C，即打印命中的通道；**若什么都不打印且进程不退，说明该终端根本没把按键转发进来**（例如 GUI 把 Ctrl+C 当「复制」吞掉），那属终端宿主侧行为，不是本仓库能修的。

- **Bot 关闭时「等在途回合」只脱钩不停止，导致进程退不掉**。`drain_agents` 原实现是 `timeout(grace, async { for t in tasks { t.await } })`——超时一到整个 async block 被 drop，**里面的 `JoinHandle` 跟着被 drop，而 drop JoinHandle 只是脱钩、任务照跑**，日志写着 "abandoning in-flight turns" 却什么都没停。之后 `#[tokio::main]` 丢 Runtime，按 tokio 文档「*blocks until all spawned work has been stopped … this implementation waits forever*」，进程永远退不掉。同时 `AgentHandle { message_tx, task, session_id, .. }` 那个 `..` 字面上把 `turn_cancel` 丢了，压根没有取消手段。
  - 改为**三级升级**：① 关输入 + 等 `SHUTDOWN_GRACE`(15s) 让在途回合自然跑完；② 超时 → 对每个会话 `turn_cancel.cancel()`（复用本次新增的回合取消），再等 `CANCEL_GRACE`(5s)；③ 仍活的 → `JoinHandle::abort()` 硬停。全程用 `is_finished()` 轮询而非「在可被丢弃的 future 里 await」，保证 JoinHandle 始终可 abort。
  - `grace` / `cancel_grace` 提为参数，使升级链路可在测试里用毫秒级窗口真实走一遍（两条新测试合计 0.5s，而非睡满 20s）。

- **注释承诺的「第二次 Ctrl+C 立即退出」并不存在**。`robit-qq` 与 `robit-wechat` 的 main.rs 里那个分支只 `tracing::warn!` 一句就继续走同一条收尾路径，**全文件没有任何 `process::exit`**。现在由 `spawn_shutdown_watch` 第二级真正实现。

- **出站 HTTP 全无超时（2026-11-25 事故的同类漏网路径）**。`platform.rs:141` 的 `reqwest::Client::new()`（token 刷新、发消息、媒体上传）与 `media.rs` 两处下载客户端都是裸构造。挂起点尤其致命：`handle_message` 是在主循环 `select!` 的**臂内部**被 await 的，一旦卡住整个循环不再轮询 `shutdown` 分支，优雅关闭无从触发。
  - QQ API（小 body 短请求）：`connect_timeout=10s` + `timeout=30s` + `pool_idle_timeout=15s` + `tcp_keepalive=30s`。
  - 媒体下载（上限 20MB）：`connect_timeout=10s` + **`read_timeout=90s`** 而非总超时——慢速网络下大文件合法地会超过任何固定总时限，总超时会误杀正常下载；卡死的特征是**读空闲**，read_timeout 正打在这一点上。
  - builder 失败退化为默认客户端并 warn，不 panic。
- **回合取消在三个前端全部形同虚设（TUI `Ctrl+D` / GUI 停止 / Bot `/stop`）**。取消此前只有一条路：发 `FrontendMessage::Cancel`。而 `message_rx` 只在 `Agent::run()` 顶层 `select!` 读取、`run_turn().await` 期间完全不读（`agent.rs:456`/`:576`），信号排在队尾，最长等整个回合（`max_steps`，默认 20 步）才被取走；同时 Agent 内唯一的 `CancellationToken` 属于 per-async-task（生图类），流式收集循环（`:743+`）无任何中断检查点——**普通流式回合根本没有可取消的对象**，三处"已停止"回显都是假的。
  - **robit-agent / 新增 `TurnCancel`**（`src/cancel.rs`）：`Arc<Mutex<CancellationToken>>` + `active` 标记。取消走**共享句柄**而非消息通道（与 `ContextWatcher` 同范式：Agent 写、宿主读，不排队不往返）。`cancel()` 先取消旧 token 再装填新的——顺序至关重要，`CancellationToken` 被 drop 不会自我取消，若直接覆盖，持有旧快照的回合永远读不到（这个错误在写测试时被抓到）；也因此可反复使用、空闲时误按不会把会话永久打死。接线：`Agent::turn_cancel()`。
  - **检查点**：① step 边界（不再发起下一次 LLM 调用、不再执行下一批工具）；② 逐 chunk（长生成的主要耗时段，一次原子读）。刻意**不对 `stream.next()` 做 `select!`**——reqwest SSE 非严格 cancel-safe，被 select 掉一次可能丢帧，这里只读标志位后主动 `break`。
  - **取消归档语义**：已流出正文保留入 `history`（否则界面显示的内容与模型下次看到的上下文不一致）；**未执行的 tool_calls 一律丢弃**（assistant 带 tool_calls 而无配对 tool 结果会被服务商判为非法请求，会话从此卡死）；半途流的 `usage` 不可信，校准锚主动作废。
  - **robit（TUI）**：`Ctrl+D` 改为 `TurnCancel::cancel()` + 仍发 `Cancel` 清后台任务（此前只发后者，等于空操作）。
  - **robit-gui**：`AgentHandle.cancel_token` 换成 `TurnCancel`——旧字段每会话只创建一次、`cancelled()` 触发一次后 watcher 任务即退出，即**取消在一个会话里只能用一次**；且 `cancel` 命令**在 React 侧零调用点**（UI 没有停止按钮），整条链路是彻底的死代码。现补输入区停止按钮（busy 时替换发送按钮、destructive 配色），命令返回 `bool` 让 UI 能区分「已停止」与「无进行中回合」。
  - **robit-chatbot**：`/stop` 改走 `TurnCancel`；回显不再无脑承诺"已发送停止信号"，空闲时如实说"当前没有进行中的回合，已请求取消后台任务"。`/help` 条目同步为「中止当前回合（正在执行的那一批工具会跑完）」。
  - **仍未解决（诚实边界）**：不杀正在执行的同步工具进程。`ToolContext::cancel_token` 无任何工具轮询（`tool/*.rs` 里 `is_cancelled` 零命中）、`bash` 无 kill 路径，故取消落在一批工具执行中时该批会跑完才停。进程级工具中断另做。
  - 测试：`cancel.rs` 5 条单测（含「空闲取消不污染下一回合」回归——正是旧 bug 形状的守卫）；`agent.rs` 端到端 `cancel_interrupts_turn_at_step_boundary` 用 wiremock SSE + 慢工具，在工具批次执行期间下刀，断言**服务商只被请求 1 次**（不取消则必然发起第 2 轮回填工具结果）且收到取消提示 + `TurnComplete`。
- **上下文管理 / `legacy_truncate` 轮次口径与渐进压缩路径不一致**：`legacy_truncate` 的 `round_starts` 此前收集**所有** `User` 消息，而摘要段与丢弃提示同样是 `User` 变体（`make_summary_placeholder` / `make_discard_notice` 构造）。后果是 `progressive_compression = false` 时摘要段会被当成「一轮」被 drain 掉（压缩成果被误删，随后又重新生成公告形成反复），且公告里的「保留最近 N 轮」虚高。现对齐 `try_new_segment` 的既有口径，补 `is_summary_segment` / `is_discard_notice` 两个排除条件；`/context` 的 `rounds` 字段自此在两条路径下含义一致。
- **TUI 状态栏 / `/context` 报告的角色计数**：新增计数时遗漏 `system_messages += 1`，会出现「system 0 条」却同时报告 system prompt 占 258 tokens 的自相矛盾；已补并加断言（各角色计数之和 == 消息总数）锁住回归。

- **[app] `max_steps` 从来没有被读取——改配置完全无效**（微信 Bot 侧出现「❌ Error: Agent internal error: Max iterations reached (20)」时暴露；用户按文档配了 `max_steps` 却发现步数纹丝不动）。该字段自 Phase 2（`17cadc9`）就被 `AppConfig` 反序列化、被 `CLAUDE.md` / `README.md` / `README.cn.md` 当作可配项推荐，但全仓**零读取点**：真正的上限是 `run_agent_loop` 里写死的 `let max_iterations = 20;`。于是 `max_steps = 100` 照样 20 步触顶。
  - **robit-agent**：新增 `Agent::with_max_steps(Option<usize>)`（builder 风格，与 `with_retry_settings` 同范式）与 `max_loop_iterations` 字段；`MAX_AGENT_LOOP_ITERATIONS` 更名并降格为 `DEFAULT_MAX_LOOP_ITERATIONS`（该常量是本批未发布改动引入的，无兼容负担）。**`Some(0)` 按未配置处理并 warn**——0 会让循环体一次都不执行（等于禁止调用 LLM），几乎肯定是笔误；刻意**不**解释成「无限」，要事实不封顶请显式配大数。
  - **两处循环同源**：`run_agent_loop_inner` 与 `run_skill_turn`（后者此前是**第二份裸字面量 `let max_iterations = 20;`**，与主循环各走各的）现共用 `self.max_loop_iterations`；`/context` 报告的步数分母（`ConversationStats::max_steps`）也改读实例值，不再硬编码——配置一改，闸门与报告同步。
  - **接线**：`robit`（TUI）、`robit-gui`（`state.rs`）、`robit-chatbot`（`spawn_session_agent`）三处构造 Agent 时传 `config.app.as_ref().and_then(|a| a.max_steps)`；QQ / 微信经 chatbot 自动覆盖。
  - 测试：4 条。`max_steps_falls_back_to_default_when_absent_or_zero`（None / 0 / 正数三态）；`report_max_steps_follows_configured_cap`（分母跟随）；`iteration_cap_ends_turn_with_hint_not_error`（wiremock 每步必返一个 tool_call 使回合永不自行收敛，断言**服务商恰好被请求 3 次**——上限真生效的直接证据，旧代码必然是 20）；`skill_turn_shares_the_configured_step_cap`（技能回合复用同一上限，请求数 2）。

### Changed

- **回合步数触顶不再报「内部错误」**。旧实现发 `AgentEvent::Error(InternalError("Max iterations reached (20)"))`，各前端一律渲染成「❌ Error: Agent internal error: Max iterations reached (20)」（chatbot 侧即 `frontend.rs` 的 `❌ Error:` 前缀），用户以为出了故障；实际上只是安全闸门到点，最后那批工具结果都已写入 history、正文也已 flush——把它叫 internal error 名实不符。现改为与 `max_tool_calls_per_turn` 分支同构的收尾：中文 `TextDelta` 提示（含步数、工具调用数、"回复「继续」"的下一步指引）+ `TurnComplete`；并刷新上下文快照，`steps_this_turn` 自此落定为上限而非停在触顶前的 19。
  - **补可观测性**：该分支此前**一行日志都不打**（只有前端事件），远端部署事后完全无从查起——本地翻日志时「搜不到 Max iterations」正是这个原因。现触顶记 `warn`（步数 / 工具调用数 / session / 上限来源），`Agent::run()` 的 info 行也带上生效上限（`max_steps per turn = N`）。逐步明细仍是 `Iteration N: …` 的 DEBUG 行，排查需 `[app] log_level = "DEBUG"` + `log_file = true`。
  - **范围说明（诚实）**：同一分支的技能回合也一并改法，但 `run_skill_turn` 仍**没有取消检查点**、也不检查 `max_tool_calls_per_turn`——本次未纳入，已记 [`docs/roadmap.md`](docs/roadmap.md) 待办。

- **上下文管理 / 模块结构**：`crates/robit-agent/src/context.rs` 拆为 `context/mod.rs` + `context/report.rs`（前者已 1583 行）。`mod.rs` 末尾统一 re-export，`robit_agent::context::*` 全部既有路径不变（含跨 crate 引用的 `DEFAULT_MAX_MEDIA_BYTES`）。仅两处私有函数因跨子模块使用提为 `pub(crate)`：`estimate_message_content_tokens`、`truncate_str`（后者同时被 report 的消息预览复用，避免第二套 UTF-8 边界安全截断逻辑）。

### Removed

- **仓库结构 / 删除 `examples/` 验证工程**：移除 `examples/robit-chat`（阶段 1 的 LLM API 层 REPL 验证）与 `examples/robit-agent`（阶段 2 的 stdin/stdout Agent 前端，包名 `robit-agent-cli`）。两者本是早期阶段的验收脚手架，能力现已被 `robit`（TUI）、`robit-gui`、Bot 平台前端与 `robit-web` 宿主完整覆盖；且长期只是跟随性维护负担——历史上每次内部 API 演进（`Agent::new` / `with_history` 加参、`AgentEvent` 穷举 match 新增臂、memory 设置参数等）都要连带改这两个 leaf 工程。根 `Cargo.toml` 的 workspace 成员同步移除，`Cargo.lock` 已重新解析（`robit-chat` / `robit-agent-cli` 条目消失）；二者均为 `publish = false`，CI 与 `release.yml` 从未构建，无发布与产物影响。`CLAUDE.md`、`README.md`、`README.cn.md`、`docs/architecture.md` 的相关表述同步更新，`docs/roadmap.md` 阶段 1/2 的验证命令改写为历史说明。

## [0.8.0] - 2026-11-25

计划任务 M2/M3（GUI/Web 接线 + GUI 管理面板）与 LLM 请求挂起修复。**不配置 `[app.schedule]` 时计划任务行为与 0.7.0 一致**；LLM 调用默认获得超时 + 重试保护（见 Fixed），`[app.retry]` 配置节自此真正生效。

### Added

- **计划任务 M2：GUI / Web 接线**（TUI 已取消，见 RFC §11 决策）。核心新增 `FrontendMessage::ScheduledInput`（绕过斜杠/技能解析的调度注入回合）与 `AgentEvent::ScheduledTaskFired`（触发提示，additive）；`Agent::with_schedule` 同时向系统提示词追加计划任务纪律段（幂等）。GUI：`AppState` 改 `Arc` 共享，`[app.schedule] enabled` 时 Tauri setup 启动宿主 Scheduler（`RunEvent::Exit` 取消），投递经 `AppState.agents` 会话注册表路由、关闭会话自动从库复活，注入回合档案 `source="scheduler"`；React 侧触发提示 + 消息刷新 + 计划任务消息徽章（⏰）。Web：`WebBridge::send_scheduled_input` / `schedule_delivery()`（`ScheduleDelivery` 适配器）+ `scheduled_task_fired` wire 帧（protocol.md 已登记，golden 测试）。不配置 `[app.schedule]` 时行为与 0.7.0 一致。
- **计划任务 M3：GUI 管理面板**。StatusBar 新增闹钟按钮，点击打开右侧抽屉面板：任务列表（标题/触发器/状态/下次触发）、展开查看详情（提示词/运行历史/时区/ID）、暂停/恢复/删除操作、刷新按钮。Tauri commands：`list_scheduled_tasks` / `get_scheduled_task` / `pause_scheduled_task` / `resume_scheduled_task` / `delete_scheduled_task`。创建仍走 LLM 对话（`schedule_create` 工具）。不配置 `[app.schedule] enabled = true` 时面板显示"未启用"提示。

### Fixed

- **LLM 请求挂起导致会话永久无响应（2026-11-25 robit-qq 线上事故）**。此前 LLM HTTP/SSE 请求在任何一层都没有超时：服务商静默丢弃 keep-alive 连接或 SSE 中途断流时，`chat_stream` / 流收集循环无限等待，该会话的 Agent 循环被永久卡死，后续消息只入库不处理（机器人在线但完全不回复，只能重启）。三层修复：
  - **robit-ai / 传输层超时**：`LlmClient` 的 reqwest 客户端（async-openai typed 路径经 `with_http_client` 注入 + SSE 旁路共用）加 `connect_timeout=10s`、`read_timeout=90s`（按读空闲计时，不影响长生成的 SSE）、`pool_idle_timeout=15s`、`tcp_keepalive=30s`（防连接池复用被中间设备静默丢弃的死连接）。
  - **robit-agent / 调用层超时**：`run_one_step` 中流创建包 60s 首包超时、每个 SSE chunk 包 90s 空闲超时（`RetrySettings` 可配），超时转为新增的 `LlmError::Timeout` 走既有 `AgentEvent::Error` 路径通知用户并释放循环。
  - **robit-agent / `[app.retry]` 真正生效**：此前该配置节只被解析从未使用。新增 `robit_agent::retry` 模块（`RetrySettings` / `retry_backoff`），瞬时错误（超时/连接失败/5xx/408/429/网关 502-504，见 `LlmError::is_retryable`）按指数退避重试（默认 3 次，1s→30s 封顶）；**已有内容流式输出后不再重试**（避免用户侧重复文本）；重试耗尽后报错结束本轮，排队消息得以继续处理。四个宿主（chatbot/TUI/GUI/example）经新增 builder `Agent::with_retry_settings` 接线配置，未配置时用文档默认值。
  - 错误分类增强：`LlmError::from_reqwest_error`（超时/连接区分）、typed 路径 mid-stream `Transport error:` 字符串还原分类、SSE 旁路 mid-stream 超时归类为可重试。
- **锁与终端初始化失败输出可定位的错误上下文**。`LockError::Io` 携带 action + path + source（原 `CreateDir` 变体并入 `Io`），`try_acquire` 各调用点补齐上下文（打开/截断/seek/flush 锁文件、写锁信息等）；robit-tui/gui/qq/wechat 锁失败提示统一为"无法锁定工作目录 <workdir>：<原因>"；TUI 终端初始化（raw mode/备用屏幕/鼠标捕获/Terminal::new）逐步补上下文，os error 5 附带 Windows 侧排查方向。

## [0.7.0] - 2026-11-24

计划任务（Scheduled Tasks）M1：核心调度 + Bot 接线。设计见 `docs/robit-rfc-scheduled-tasks.md`（含 §14 实施注记与 TUI 取消决策）。**不配置 `[app.schedule]` 时行为与 0.6.0 逐字节一致**；`Agent`/`ChatbotManager` 公共 API 零签名变更（`with_schedule` 为新增 builder 方法）。

### Added

- **robit-agent / `schedule` 模块**：SQLite 持久化（schema v8：`scheduled_tasks` + `task_runs` 审计，含 v7→v8 迁移）；三种触发器 `once` / `interval` / 标准 5 段 `cron`（任务级 IANA 时区，cron 星期映射适配层）；宿主级事件驱动 Scheduler（零任务零空转、停机补触发 `latest`/`skip`、投递失败退避重试 5s/30s/120s、认领事务 + 崩溃对账、shutdown 先停调度再排水）。
- **robit-agent / 系统工具 `schedule_create` / `schedule_edit` / `schedule_list` / `schedule_view`**：受 `[app.schedule] enabled` 门控（默认关闭），不受 `enabled_tools` 白名单影响；create/edit 需用户确认；经 `ToolContext.schedule` + `Agent::with_schedule` 注入（零签名变更）。乐观并发令牌 `expected_updated_at`（毫秒精度 + 逐行单调）。
- **robit-ai / `[app.schedule]` 配置节**：`enabled` / `missed_policy` / `min_interval_secs` / `max_active_tasks` / `delivery_retries`，全部可选；任何前端（含 TUI）加载含该节的配置均正常启动（配置兼容回归测试）。
- **robit-chatbot / Bot 接线**：Scheduler 随 `ChatbotManager::run` 启停；触发经 mpsc 回路复用 `inject_message`（档案 `source="scheduler"`，绕过斜杠解析，正常工具确认流程）；`/schedule [list|pause|resume|delete <id前缀>]` 直管命令 + `/help` 更新。任务归属沿用 `(source, namespace[, chat_id])` 会话隔离键，共库多前端/多实例互不串台、不重复触发。
- **robit-tui / 配置兼容提示**：TUI 不做调度（短命交互会话，价值场景在常驻 Bot，用户拍板）；检测到 `[app.schedule] enabled = true` 时启动显示系统提示，任务不会在 TUI 触发。

### 依赖

- 新增 `cron` 0.15、`chrono` 0.4、`chrono-tz` 0.10（workspace 登记，robit-agent 使用；robit-chatbot 引 chrono）。

### 后续

- GUI/Web 接线（M2）与管理面板、`new_session` 目标（M3）待后续版本；TUI 接线已取消。

## [0.6.0] - 2026-11-23

Bot 忙碌状态信号（typing）统一抽象（chatbot 层）+ `PlatformCaps` 一次性破坏加固。设计见 `docs/robit-rfc-bot-typing-design.md`（W-D 终态、路径 B）。微信 typing 实际实现依赖上游 weixin-agent 0.4.0（[PR #4](https://github.com/SpenserCai/weixin-agent-sdk-rs/pull/4)），在 `feat/wechat-typing` 分支等待上游发版后合并，**不含在本版本**。

> **升级提示（0.5.x → 0.6.0）**：唯一破坏点是 `PlatformCaps` 加 `#[non_exhaustive]`——crate 外**结构体字面量构造（含 `..Default::default()` 更新语法）编译失败**，迁移为 `let mut caps = PlatformCaps::default(); caps.xxx = ...;` 逐字段赋值。读字段、调 `qq()/wechat()/feishu()` 构造器、实现 `PlatformAdapter`/`PlatformSender`（新方法带默认实现）、`ChatbotFrontend::new()` 与 `ChatbotManager` API 均不受影响。**运行时行为零变化**：typing 钩子全为默认 no-op，无平台启用。0.x semver 以 minor 为不兼容边界，`"0.5"` 依赖不会自动升级到本版。

### Added

- **robit-chatbot / 忙碌状态信号（typing）统一抽象**：新增 `PlatformCaps::supports_typing` 能力声明（微信 true，QQ/飞书 false）与 `PlatformAdapter::set_typing(chat_id, active)` / `typing_enabled()` 钩子（默认 no-op / 读能力声明，既有实现者零改动）；`ChatbotFrontend` 持有期望态去重闸与轮次生命周期——注入成功即点亮（`notify_turn_started`，覆盖 LLM 首 token 延迟）、busy 事件 re-assert、TurnComplete/Error 灭灯、手动确认等待期间暂停/决议后复亮（auto_approve 不暂停）；best-effort 契约（钩子失败仅记日志绝不影响答案投递，adapter 实现须立即返回）。设计见 `docs/robit-rfc-bot-typing-design.md`（W-D 终态：协议始终在 SDK；微信实现随上游 weixin-agent 0.4.0 在 feature 分支落地，见 `docs/upstream-pr-weixin-agent-typing.md`）。本条为 chatbot 层抽象，尚无平台启用 typing，行为与 0.5.1 一致。

### Changed

- **robit-chatbot / `PlatformCaps` 破坏性重构**：加 `#[non_exhaustive]` + `Default`（保守基线：纯文本/无编辑/无媒体/提示关/无 typing），三平台构造器改结构更新语法。**下游自定义 adapter 若以结构体字面量构造 `PlatformCaps` 会一次性编译失败**，迁移为 `PlatformCaps::default()` + 字段覆写（字段仍 pub 可读写）；此后增补能力字段永久非破坏。破坏项自 0.6.0 起生效（0.x 阶段 minor 即不兼容位）。

## [0.5.1] - 2026-11-22

维护版本：依赖修复升级与 CI 现代化，无 API 与行为变化。

### Changed

- **依赖 / rusqlite 0.42 → 0.43**：修复上游 3 处 use-after-free（`ChangesetIter::start_strm` / `Connection::column_metadata` / `Filter::in_values`）与 `time::OffsetDateTime` 短 TEXT panic；上游收紧空/纯注释 SQL 拒绝行为（本仓库均为静态 schema SQL 与动态查询，不受影响）。`libsqlite3-sys` 维持 0.40（bundled SQLite 版本不变），全 workspace 测试与 clippy 基线回归通过。下游若直接引用 rusqlite 并与 robit 公共 API 交换 `Connection`/`Error` 类型，需同处 0.43 线（0.x semver 以 minor 为兼容边界）。
- **CI / 发版 workflow actions 升级 Node 24 运行时**：`actions/checkout` v4 → v7、`actions/setup-node` v4 → v7（GUI 构建 `node-version` 维持 22）、`softprops/action-gh-release` v2 → v3（纯运行时迁移，输入不变）；`Swatinem/rust-cache@v2` 浮动标签已指向 2.9.3（node24）无需变更。消除 GitHub Node.js 20 弃用警告。

## [0.5.0] - 2026-11-22

IM 出站 Markdown 表格投影（子木第七轮移交 R17）。需求移交件见 `docs/robit-rfc-im-table-projection.md`，评估与实现设计见 `docs/robit-rfc-im-table-projection-design.md`（决策点 D1–D6 全部按推荐采纳）。

> **升级提示（0.4.x → 0.5.0）**：双平台可见行为变化——微信会话回复与宿主直调推送现在过纯文本投影（原始管道表格/栅栏/加粗标记不再直达用户）；QQ 含标题/引用/删除线/链接/表格的回复按 features 诚实降级（字面 `**`/`> `/`~~` 去除、链接保留 URL、表格线性化）。**纯文本回复（无 Markdown 语法）双平台逐字节不变**。出站文本统一按 Markdown 语义处理：宿主直推含成对 `*`/`_` 等显著字符的纯文本会被按强调消化（trait 契约已明示）。

### Added

- **robit-chatbot / 表格线性化投影（T1）**：`render_table`（空格补位伪表格，比例字体下原理性错位）替换为 `linearize_table`——两列表逐行 `键: 值`；N 列表逐记录 `首列 — 表头: 值 · …`（记录间空行，>5 列宽表记录内拆多行、续行不缩进）；空单元格跳过对应键值对；表头语义并入键值对不再单独输出。输出无管道符/分隔行残留，二次投影幂等（黄金字符串单测逐字节钉死，含 CJK 持仓真实场景）。`features.tables=true` 平台直通原始表格语法（源偏移切片，保留 `\|` 转义与行内语法），激活死标志。
- **robit-chatbot / 纯文本快速通道**：不含 Markdown 触发字符、行首尾无空白的文本逐字节直通投影（不做换行归一化）——系统通知（确认提示/命令回执/进度提示/错误通知）与已投影回复二次过出站守卫时逐位稳定，幂等由构造保证；既有长度守卫精确字节测试全部原样通过。
- **robit-chatbot / adapter 直调路径透明内容投影（T3）**：`prepare_outbound` 扩展为「内容投影 + 长度守卫」统一出站准备（先投影后分段——投影改变长度，顺序不可反）。宿主直调 `send_message` / `send_message_best_effort` 不调清洗器也自动获得平台可读投影，与 0.4.1 长度守卫透明封装完全同构；QQ/微信 adapter 零改动（发送咽喉已就位）。长表格直调 → 线性化 + 分段组合有单测覆盖。

### Changed

- **robit-chatbot / 纯文本平台也过投影（T2）**：`flush_buffer` 删除 `supports_markdown=false` 的整体跳过分支——清洗器定位是「平台可读性投影」而非「Markdown 渲染器」，all-false features = 纯文本投影，本就该跑。微信输出与 caps 宣称一致（caps 说纯文本，输出就是纯文本）；SDK `filter_markdown` 变成无害二次过滤（它「保留」的表格/栅栏/加粗已被投影掉）。微信纯文本回复逐字节不变（快速通道）；含 Markdown 语法的回复按预期改善：加粗/栅栏/标题标记去除、引用去 `> `、表格线性化、图片语法变 `[Image: alt]` 文本（SDK 此前将图片语法整体删除，现在信息反而得以保留）。
- **robit-chatbot / 降级尊重 features（QQ 改善性变化）**：`headings=false` 时标题降级不再恒输出字面 `**`——`bold=false` 输出纯文本 + 空行（`bold=true` 维持 `**` 兜底）；`blockquotes=false` 去除字面 `> `；`links=false` 由「丢弃 URL」改为 `text (url)`（信息保全，文本与 URL 相同或为空时去重）；`strikethrough=false` 剥除字面 `~~`（解析选项恒开、发射按 flag，与 bold/italic 同构）。QQ 纯文本回复逐字节不变，含上述语法的回复按描述变化（caps 诚实优先，既有单测全部回归通过）。列表标记 `- `/`N. ` 恒保留（纯文本自然约定，flag 为描述性）。
- **robit-chatbot / `PlatformAdapter::send_message` trait 契约**：「长度守卫契约」扩展为「出站准备契约（内容投影 + 长度守卫）」，明示出站文本按 Markdown 语义处理、纯文本快速通道与幂等保证，调用方无需自行预投影/预截/预分段。`supports_markdown` 字段语义改为描述性声明（投影恒跑，不再作为门控）。更正 adapter.rs 两处与 SDK 实际行为不符的注释（「SDK strips Markdown」——SDK 实际保留表格/栅栏/加粗）。
- **robit-chatbot / HardBreak 归一化**：行尾双空格硬换行统一输出 `\n`（行尾双空格是 Markdown 语法残留，IM 客户端不可见）。
- **全仓库 / 构建警告清理**：移除与 `repository` 冗余的 `homepage` 元数据（8 个 crate + workspace）；`[workspace.dependencies]` 不再登记无依赖方的 `robit-web` / `robit-wechat`（消除 cargo `unused_workspace_dependencies` 警告，bump 清单同步更新为 3 个，见 CLAUDE.md）；robit-gui 的 brotli 传递依赖 pin 经 `[lints.cargo]` 豁免 `unused_dependencies`（pin 本身保留）。clippy 机器可适用修复批量落地（冗余 `.into()`、`assert_eq!(x, true)`、`push('\n')`、Default derive 等，语义保持，全 workspace 测试回归通过）。涉及公共 API 稳定与有意设计的警告（`too_many_arguments`、lock.rs read-before-truncate、类型擦除 `new()` 等）按决策保留。

### Fixed

- **robit-chatbot / `blockquotes=true` 时引用标记丢失**：`in_blockquote` 置位后无消费点，支持引用的平台（未来飞书）也会丢失 `> ` 标记；现按行发射前缀（嵌套引用 `> > `），含幂等单测。
- **robit-chatbot / 表格单元格捕获泄漏边界**：单元格文本捕获由「从 output 剥回末段文本」hack 重构为事件路由（行内事件直接写单元格缓冲），修复单元格内 HardBreak 等残留泄漏到主输出的问题；单元格内行内代码/加粗/链接按 features 正确投影（含降级链接 `text (url)` 形态）。

## [0.4.1] - 2026-11-22

### Added

- **robit-chatbot / 出站长度守卫公开模块 `outbound`**：新增 `prepare_outbound` 函数及 `OutboundResult`、`MAX_OUTBOUND_SEGMENTS`、`TRUNCATION_MARKER` 等公开类型/常量，将原 `frontend.rs` 私有的分段/截断逻辑提取为框架级共享能力。非编辑平台自动分段（≤3 段、边界感知、代码栅栏保护），编辑平台截断 + 省略号，≤cap 文本幂等直通。
- **robit-wechat / adapter 直调路径透明长度守卫**：`send_text_inner` 在节流前调用 `prepare_outbound`，超长文本自动分段逐段发送，每段独立过 `SendLimiter`；部分失败时放弃余段并返回已发段的最后 msg_id。宿主直调 `send_message` / `send_message_best_effort` 现在与 chatbot 回复路径行为一致。
- **robit-qq / adapter 直调路径透明长度守卫**：`send_message` 在构造请求体前调用 `prepare_outbound`，QQ 作为编辑平台走截断路径，超长文本不再原样透传导致服务端拒绝或静默截断。

### Changed

- **robit-chatbot / `PlatformAdapter::send_message` trait 文档**：明确写入长度守卫契约——实现方必须按 caps 强制长度，调用方无需也不应再自截。
- **robit-chatbot / `frontend.rs` 分段逻辑去重**：`flush_buffer` 改为调用 `outbound::prepare_outbound`，删除原私有 `split_for_platform` / `truncate_to_max` 及辅助函数，规则单源化。既有单元测试迁移至新 API，行为逐位不变。
- **CI / 发版自动化**：`release.yml` 新增 `publish-crates` job，打 tag 后自动按依赖顺序发布 crates.io；删除独立的 `publish.ps1` / `publish.sh` 脚本。

## [0.4.0] - 2026-11-20

### Added

- **robit-chatbot / 通用出站节流模块 `throttle`**：`SendLimiter` 提供账号级发送预算（最小间隔 + 滑动窗口）、平台限流后的冷却（`note_throttled`）与可持久化快照（`snapshot` / `restore`），等待全程可被关停令牌取消；模块内不含任何平台错误码——何时限流、冷却多久、快照存哪、配额按什么粒度划分，全部由 adapter 决定，因此飞书（HTTP 429 + `Retry-After`）、Telegram（`429 retry_after`）等后续渠道可复用同一实现。微信侧 `[channels.wechat_bot.rate_limit]` 缺省即启用：最小间隔 2s、窗口 10 条/180s、反刷冷却 120s、必达消息排队上限 180s，参数全部可调，`enabled = false` 可完全退回旧行为。
- **robit-agent / `AgentError::RateLimited`**：新增瞬态平台限流错误变体（带 `retry_after_secs` 提示）与 `is_rate_limited()` 便捷判断，宿主终于能区分「分钟级自愈的服务端反刷/限流」与永久失败（token 失效、参数错误）。`AgentError` 同时标注 `#[non_exhaustive]`，后续新增变体不再构成破坏性变更。
- **robit-chatbot / `HintPolicy` 进度提示策略与「尽力而为」发送通道**：`PlatformCaps.progress_hints` 声明平台缺省（QQ / 飞书 `always`，微信 `off`）；新增 `PlatformAdapter::send_message_best_effort` 与 `PlatformSender::send_best_effort`（缺省实现等价于普通发送，现有平台零改动），配额紧张时提示类消息直接跳过，不再排队挤占必达消息的位置。

### Changed

- **robit-wechat / 出站反刷防护**：文本与媒体两路发送共用同一账号级预算（含宿主直调 adapter 的路径），`-2`（`errmsg="prepare failed"`）被识别为服务端反刷——返回 `AgentError::RateLimited`、启动全局冷却，并按「每次事故一条」输出包含「分钟级自愈 / 勿密集重试 / 重启无效」语义的 warn（而非每条失败刷一行）。发送预算快照写入 `wechat-state.json` 的 `outbound` 段，重启后冷却与窗口延续，避免「重启后第一波推送再次撞墙」。微信进度提示缺省改为 `off`（无原地编辑，每条提示都是独立消息且占用配额），可用 `[channels.wechat_bot].progress_hint = "best_effort"` 或 `"always"` 恢复。

### Fixed

- **robit-chatbot / 无编辑能力平台的长回复不再静默截断**：`flush_buffer` 此前对所有平台统一调用 `truncate_to_max`，微信这类不支持原地编辑的平台会直接丢掉超过 2000 字的部分（只在结尾补一个 `…`，用户无从知晓）。现在无编辑平台按「段落 → 行 → 句末 → 空白 → 硬切」的优先级把回复切成最多 3 段（每段不超过平台上限，且优先不切断代码块围栏），逐段顺序发送并受出站预算节流；仅当超过 3 段上限时才截断，末尾带显式的「……（内容过长，已截断）」标记。支持原地编辑的平台（QQ / 飞书）仍保持「单条消息编辑合并」的原有行为，并有回归单测钉死。前端模块文档同时补上了完整的出站清单（提示、进度分段、最终答案、确认链路、命令回执、媒体），便于核对哪些路径走「必达」、哪些走「尽力而为」。

## [0.3.1] - 2026-11-20

### Fixed

- **robit-wechat / `login` 子命令支持 Ctrl+C 取消**：此前 `robit-wechat login` 未注册信号处理，扫码等待期间按 Ctrl+C 只能走系统默认的信号终止，既无提示也不会报告取消原因。现在登录流程启动即安装 Ctrl+C 监听（首个 `await` 之前完成注册，启动阶段按下也不会漏），取二维码、轮询、刷新、重定向各步骤均可被打断，等待配对码输入时同样可中断（stdin 读取改为 `tokio::io::stdin` 异步读 + 取消选择，不再阻塞事件循环）；取消后打印「已取消微信登录（收到 Ctrl+C），未保存任何登录状态」并以非零状态退出，保证不会写出半成品状态文件。为此 `robit-wechat` 的 tokio 依赖补充 `io-std` / `io-util` feature。
- **robit-chatbot / robit-wechat / robit-qq / Ctrl+C 优雅退出**：三个问题一并修复。(1) 关闭信号由 `Arc<Notify>` 改为 `tokio_util::sync::CancellationToken`：`notify_waiters()` 是边沿触发、无人等待时信号直接丢失，而取消令牌是电平触发，取消发生在消息处理中也不会丢，微信长轮询 supervisor / QQ WS 任务同样受益。(2) `robit-wechat`、`robit-qq` 的 `main` 不再在 `select!` 命中 Ctrl+C 时丢弃 `manager.run()` 的 future（那样会中断正在处理的事件），改为 pin 住该 future、取消令牌后继续等待它返回；第二次 Ctrl+C 立即强制退出。(3) `ChatbotManager::run` 返回前关闭所有会话输入通道，并最多等待 15 秒让正在生成的回复自然收尾——此前每个会话的 Agent turn 是独立 `tokio::spawn` 任务，进程退出会在流式回复中途将其截断；超时后记录告警并放弃剩余 turn。注意 `ChatbotManager::run` 的 `shutdown` 参数类型随之从 `Arc<Notify>` 变为 `CancellationToken`（对外 API 变更，直接调用者需适配）。

## [0.3.0] - 2026-11-17

微信官方 iLink Bot 渠道接入。渠道选型调研（官方渠道 vs 商业协议代理）、认证模型与架构决策见 `docs/robit-plan-wechat-bot.md`。

### Added

- **robit-wechat / 微信 Bot 前端（新 crate）**：实现 `PlatformAdapter` trait，接入微信官方 iLink Bot 渠道（`ilinkai.weixin.qq.com` 长轮询收消息 + HTTP 发消息 + CDN 媒体 AES-128-ECB 解密），二进制 `robit-wechat`。协议层依赖社区纯协议 SDK `weixin-agent` v0.3（官方 npm 包 `@tencent-weixin/openclaw-weixin` v2.4.6 的等价移植，不耦合 OpenClaw）。认证为一次性扫码换长期 `bot_token`（`robit-wechat login`，支持配对码验证与 IDC 重定向，二维码编码 `qrcode_img_content` 而非轮询 token）；凭证、长轮询游标（`sync_buf`）与会话出站 context token 持久化于 `{working_dir}/.robit/wechat-state.json`，重启续收不丢消息。长轮询为出站连接，**个人电脑/内网可直接部署，无需公网回调**；渠道仅 1:1 私聊（`chat_id = "private:{ilink_user_id}"`）。token 失效（errcode -14）发 `Disconnected` 令进程退出并提示重新登录。
- **robit-chatbot / 附件契约支持 adapter 预填 `local_path`**：`MediaAttachment.local_path` 已由 adapter 填写时，manager 跳过通用 URL 下载、保留本地副本（微信 CDN 媒体为 AES 密文，必须经协议 SDK 解密落盘，通用下载会拿到密文）。QQ 路径行为不变（adapter 恒置 None）。
- **robit-ai / `[channels.wechat_bot]` 配置段**：`bot_token`（可选，支持 `${ENV_VAR}`，缺省读 `wechat-state.json`）、`base_url` / `cdn_base_url`（可选覆盖，一般无需配置）。
- **robit-chatbot / `PlatformCaps::wechat()` 与 `MarkdownFeatures::wechat()`**：纯文本渲染（SDK 出站自动过滤 Markdown）、不支持原地编辑、2000 字上限、媒体 20MB。

### Fixed

- **robit-chatbot / 会话标题 fallback 去平台硬编码**：`generate_title` 空消息兜底由硬编码 `"QQ 会话"` 改为 `"{platform} 会话"`（取自 `PlatformAdapter::platform_name()`），多平台档案标题不再张冠李戴。

### Changed

- **发版与分发接线**：`release.yml` 新增 robit-wechat 三平台产物（`robit-wechat-{linux,windows}-x86_64` / `robit-wechat-macos-aarch64`）；workspace 版本 bump 清单扩为 5 个内部 crate（`robit-wechat` 登记进 `[workspace.dependencies]`）；crates.io 发布脚本（publish.ps1/sh）纳入 robit-wechat。

## [0.2.1] - 2026-11-14

### Fixed

- **robit-agent / robit-chatbot / 附件标注行携带本地保存路径（M1 收尾）**：0.2.0 已把 `local_path` 回填进附件，但 `describe()` 不含路径——非图片附件（csv/xlsx 等数据文件）对模型「能发现、够不着」：只见 `[用户发送了文件: xxx.csv (50.0KB)]`，无从获知落盘位置，宿主领域工具（R2 拍板下替代系统 read 的消费路径）拿不到入口，且 M4/M5 的消毒与冲突后缀使落盘名可能不同于原始文件名、模型无法猜测。新增 `MediaAttachment::describe_with_local(base)`：有本地副本时标注追加 `, 本地路径: <path>`（相对 `working_dir` 显示，不在其下时给绝对路径）；agent 模型侧三处标注分支与 chatbot 档案/标题标注统一改用，标注仍恰一份。图片不受影响（vision 本地优先编码成功时不拼标注）。GUI/TUI 无本地副本，输出与 0.2.0 逐字节一致；`describe()` 无路径形态保留。至此 RFC M1+M2 验收（「发 csv → 模型能复述文件首行」）闭环：robit-qq 默认装配含系统工具 `read`（始终注册、免确认）与 `bash`（需确认），模型可凭标注中的本地路径直接 `read` csv 内容，xlsx 等二进制经 `bash` 解析；子木等受限装配宿主（R2 拍板排除 read/bash）则经领域工具按路径消费（ADR-0005 分工）。部署提示：`read` 免确认且白名单管不住系统工具，robit-qq 工作目录勿放密钥文件（`.env` 建议置于 `~/.robit/`）。

## [0.2.0] - 2026-11-14

来自子木 StockAgent 第四轮消费反馈（R10 附件批 M1–M7 + R8 宿主形态六件套 H1–H6）。评审与实现方案见 `docs/robit-plan-qq-media-and-host-feedback.md`，移交件见 `docs/robit-rfc-qq-media-and-host-feedback.md`。

> **升级提示（0.1.x → 0.2.0）**：含不兼容 Rust API 变更（`Agent::new`/`with_history`、`MediaAttachment`、`ToolContext`、storage 会话/消息函数、`download_and_encode_base64`、`PlatformAdapter` 等，详见下方 Changed 节）——直接调用者按「传 `None`/`""` 即旧行为」适配；经 `ChatbotManager`/`bootstrap` 接线的宿主无需改代码。配置文件与旧数据库完全兼容（schema 自动迁移 v5→v7）。

### Added

- **robit-agent / robit-chatbot / 附件本地路径回填（M1）**：`MediaAttachment`（agent 与 chatbot 两形状 + `From` 转换）新增 `local_path: Option<PathBuf>`。Bot manager 落盘成功后把保存路径回填进附件，Agent 与宿主领域工具从此可消费附件内容（此前 `download_media` 返回值被丢弃，非图片文件对模型只有一行描述）。
- **robit-agent / 本地优先编码（M2）**：多模态消息构建改为三级兜底——`local_path` 本地编码（新增 `encode_file_base64_with_mime`，优先用平台 `content_type` 而非扩展名推 MIME）→ url 下载编码 → 描述行降级。QQ CDN url 过期/断网时只要本地副本在盘仍可识图；同一 url 不再无条件二次下载。
- **robit-agent / 下载守卫（M6）**：`[app.context] max_media_bytes`（缺省 20MB，0 = 不限）统一约束落盘下载与 vision url 兜底两条路径——Content-Length 预检 + 流式累加，超限即拒（新错误 `MediaError::TooLarge`），不落盘、内存峰值不超上限。新增 `download_media_with_opts` / `MediaDownloadOptions`；`download_media` 保留为缺省守卫的便捷封装（`generate_image` 落盘同受保护）。
- **robit-chatbot / 宿主注入 API（H1）**：`ChatbotManager::inject_message(chat_id, text, source)`——按 chat_id 向活跃会话投递回合并留档，不过 Confirmer 关键词路由、不过斜杠命令解析（注入 `"/help"` 即字面文本进模型）；档案行以 `messages.source` 列标记来源（如 `"scheduler"`），与真实用户消息可区分；注入内容正常参与后续会话历史。死句柄自动重建重试一次，失败返回错误由宿主处置。schema v6：`messages` 加可空 `source` 列（旧行 NULL = 真实消息）。
- **robit-chatbot / 人格提示词注入（H6）**：`[app.bot] system_prompt`（字符串）/ `system_prompt_file`（路径，相对 working_dir 或绝对）——优先级 字符串 > 文件 > 既有 `agent.md` 查找。`PromptBuilder::with_custom_prompt` 与 `Agent::new`/`with_history` 新增 `custom_prompt: Option<String>` 参数；不注入时系统提示词与旧版逐字节一致。宿主人格资产不必再挤进 `<working_dir>/.robit/prompts/`。
- **robit-chatbot / media 保留策略（M7）**：`[app.bot.media] retention_days` / `max_files`（缺省均 0 = 关闭，维持现行为），由 cleanup 循环按 mtime 执行超龄删除与数量裁剪，长跑服务 media 目录有界。
- **robit-ai / 会话实例命名空间（H4）**：`[app.bot] instance_id`（缺省 `""`）。schema v7：`sessions` 加 `namespace` 列，唯一索引重建为 `(chat_id, source, namespace)`；`find_session_by_chat_id` / `list_all_sessions_by_chat_id` / `activate_session` / `insert_session` 全部加 source/namespace 维度。同 working_dir 起两个平台或同平台两实例不再互相劫持会话，`/switch`、`/list` 不串台；单实例缺省行为不变。

### Fixed

- **robit-chatbot / 附件标注重复（M3）**：平台侧（robit-qq）不再把 describe 拼进消息文本，标注职责单一化——模型侧由 Agent 统一标注恰一份，档案/标题由 manager 用同一 `describe` 实现补标注（纯附件消息不再空档案、标题不退化）。删除 chatbot 侧重复的 describe 模板，缺省名统一为 `image`/`file`（原 agent 版 `unknown` 不再使用；无名附件的档案文本随之微变）。
- **robit-agent / 落盘文件名消毒（M4+M5）**：`download_media` 落盘名取 `file_name()` 单分量、滤控制字符与 `/` `\` `:`，杜绝路径穿越；同名冲突追加 `-1`/`-2` 后缀不再静默覆盖；无名/无扩展名附件按 `content_type` 补扩展名（uuid 名不再丢失 MIME 推断）。
- **robit-chatbot / cleanup 实装与死句柄自愈（H3）**：`cleanup_loop` 不再是 no-op——每 tick 剔除死句柄（`/exit` 后残留）、回收空闲会话（`session_timeout_minutes`，DB 记录保留可复活）；`AgentHandle` 与前端共享 `busy` 标志，长回合/确认等待中的会话绝不被误杀。用户消息发送失败时自动剔除死句柄并从 DB 重建会话重发一次，再失败给用户明确回执；`save_user_message` 移到发送成功之后，消除「档案里有、模型没看见」。
- **robit-chatbot / 落库 source 参数化（H2）**：`PlatformAdapter` 新增 `platform_name()`，`insert_session` 不再硬编码 `"qq"`，第二平台接入时档案来源真实。
- **robit-agent / memory 工具跟随 global_storage（H5）**：`ToolContext` 新增 `memory_dir`（Agent 构造时从 `MemorySettings.dir` 解析，已尊重 `global_storage`），memorize/recall/forget/list_memories 四处硬编码 `resolve_db_path(&ctx.working_dir, false)` 改为 `ctx.memory_dir.join("robit.db")`——宿主开全局存储时记忆工具与会话库同库；缺省路径逐字节不变。

### Changed

- **签名演进（仓内调用点已同步）**：`Agent::new`/`with_history` 末尾追加 `custom_prompt: Option<String>`；`insert_message` 追加 `source: Option<&str>`；`insert_session` 追加 `namespace: &str`；`find_session_by_chat_id`/`list_all_sessions_by_chat_id`/`activate_session` 追加 `source`/`namespace`；`download_and_encode_base64` 追加 `max_bytes`。经 `ChatbotManager`/`bootstrap` 接线的宿主不受影响；直接调用上述 API 的消费者按新参数适配（传 `None`/`""` 即旧行为）。
- **schema 迁移**：v5 → v6（messages.source）→ v7（sessions.namespace + 索引重建），顺接既有迁移链，旧库自动升级；各配迁移测试。

## [0.1.29] - 2026-11-08

### Fixed

- **robit-chatbot / ThinkingDelta 日志刷屏（子木 StockAgent 消费反馈）**：Bot 前端此前对每个思考增量打一条 trace 日志（`ThinkingDelta received (not rendered): … len=N`），思考型模型的长思考流会灌满日志文件。改为事件臂内仅原子计数（`deltas` / `bytes`），回合收口（`TurnComplete` / `Error`）时汇总输出一条 trace：`thinking deltas received (not rendered): chat_id='…', deltas=N, bytes=M`。级别与其它事件臂保持一致（trace）；无思考增量的回合不输出。

## [0.1.28] - 2026-11-06

来自子木 StockAgent 消费反馈的思考过程输出能力（R7，含 R6 空白帧了断）。设计记录见 `docs/robit-design-thinking-output.md`。

### Added

- **robit-ai / 流式双路径与思考增量捕获**：模型级新配置 `thinking = "auto" | "on" | "off"`（默认 `auto`）。`auto` 走 async-openai 传统 typed 流式路径，请求与解析行为与旧版本字节级一致；`on`/`off` 走自建 SSE 旁路（reqwest + eventsource-stream，标准字段仍委托 async-openai 类型反序列化）：请求体注入 `enable_thinking`（DashScope 兼容面拼写，typed 请求结构装不下该厂商扩展字段），响应侧逐帧捕获 `delta.reasoning_content`（async-openai 的流式 delta 类型无此字段也无未知字段兜底，serde 在其内部反序列化时静默丢弃；上游对该类字段政策性拒收，PR #525 等三次尝试均未合并）。新增公开类型 `StreamChunk`（`response` + `reasoning`，`Deref` 到 async-openai 帧类型保持既有访问路径）与 `RobitChatStream`；`LlmError::from_sse_payload` 复用既有语料分类器（内容审核/网关 HTML/提供商错误），流内 `{"error":…}` 帧与 HTTP 错误的友好提示行为不变。wiremock 集成测试 6 项 + 帧解析单测 9 项。
- **robit-agent / `AgentEvent::ThinkingDelta(String)`**：思考增量事件，在流循环中与 `TextDelta` 同点发射（思考帧先发）。展示性单向输出：不写回 `session.history`、不计入响应文本与 token 估算。无显式结束标记，消费方在 `TurnComplete` 收口。投影逻辑抽为纯函数 `chunk_deltas` 并配交错矩阵单测（子木验收 2 的等价形态）。
- **robit-web / `thinking_delta` wire 帧**：`WebEvent::ThinkingDelta { text }` → `{"type":"thinking_delta","text":"…"}`，additive 变更（穷举 match 的宿主编译期可见；只认已知 type 的 JSON 消费方向后兼容）。golden 测试与 `docs/protocol.md` 同步。
- **robit-gui / 思考过程渲染（唯一渲染启用面）**：`UiEvent::ThinkingDelta` 经事件桥独立 50ms 批处理送达 React；新增 `ThinkingPanel` 组件——思考阶段自动展开流式灰字（替代空转的 thinking indicator），正文/工具事件到达自动折叠，回合结束定稿可点击回看；下一条用户消息发送时清空。思考文本不写 SQLite（无 schema 迁移），与框架「展示性单向」语义一致。

### Changed

- **空白 `text_delta` 帧收口（子木 R6）**：`content` 为空串的增量不再发射 `TextDelta`（此前 provider 思考阶段的 `content:""` 外壳帧会原样上行成空白帧）。收口在 agent 发射端，TUI/GUI/Bot/Web 全前端一次性生效；Web 消费方已有的空白帧守卫变为惰性，可移除亦可保留。
- **robit-ai `chat_stream` 返回类型**（对直接调用 robit-ai 流式 API 的消费者为 breaking surface；经 robit-agent/robit-web 消费的宿主不受影响）：`ChatCompletionResponseStream` → `RobitChatStream`，Item 为 `Result<StreamChunk, LlmError>`（错误已在源头分类，不再需要调用方套 `from_openai_error`）；`StreamChunk` 经 `Deref` 保持 `chunk.choices` / `chunk.usage` 等既有访问形态。
- TUI / robit-chatbot（QQ 等 Bot 平台）对 `ThinkingDelta` 显式忽略（本版不渲染思考过程；Bot 面因平台消息长度限制暂不启用）。

## [0.1.27] - 2026-10-31

来自子木 StockAgent 消费反馈的宿主形态适配（R2–R5，R1 已随 robit-web 0.1.26 闭环）。均为通用形态能力，不涉及领域逻辑；现有 `bootstrap()` / `init_logging()` / `load_skills()` API 保持兼容。

### Added

- **robit-agent / bootstrap 组合形态（R2）**：新增 `bootstrap_with(config, working_dir, base_tool_names, options)` 与 `BootstrapOptions`——追加式装配一步到位，宿主不再需要在「全部标准工具」与「完全手搓 `ToolRegistry`」之间二选一，也不必复刻 bootstrap 编排。`BootstrapOptions` 三项能力：`extra_tools`（领域工具追加注册，注册在标准工具之后、可按名覆盖；工具名自动并入 `SkillRegistry` 校验 `tools_required` 的可用工具清单）、`standard_tools`（工具白名单，覆盖 `app.enabled_tools`——server 宿主可组合出「系统工具（read/load_skill 等，不含 bash）+ 领域工具」的装配）、`extra_skill_dirs`（见 R4）。配套新增 `create_tools_from_config_with`（白名单的程序化入口）与 `ToolRegistry::register_boxed`（注册 `Box<dyn Tool>`）。`BootstrapOptions::new()` 时 `bootstrap_with` 与 `bootstrap` 行为完全一致。白名单语义明确为两类工具：**系统工具**（`read`/`load_skill`/`search_history`/`query_task` 与记忆工具）始终注册、不受白名单控制（记忆工具仍由 `memory_mode = "tools"` 决定），白名单只控制**通用工具**（`bash`/`write`/`edit`/`ls`/`find`/`grep`/`generate_image`/`read_image`）——与 `enabled_tools` 配置的既有行为一致。
- **robit-agent / 额外技能目录（R4）**：新增 `load_all_skills_with(working_dir, extra_skill_dirs)` 与 `load_skills_from_dirs(dirs)`（通用形式，后者覆盖前者同名技能）。技能作为产品资产随仓库版本化（如仓库根 `skills/`）的宿主有了官方入口，不再需要在宿主侧抄一遍 loader 的目录逻辑；`bootstrap_with` 经 `extra_skill_dirs` 直通。坏文件仍为非致命逐条上报。
- **robit-ai / 日志可组合原语（R3）**：新增三个公开 API，宿主可单一初始化路径拿到「自己的 fmt 格式 + robit 文件日志 + 全 workspace crate 可见」，不再需要按「有无 robit 配置」二选一分支、手工拼 `"{crate}={level}"` directive：`build_log_filter(app_config, host_targets, additional_directives)`（`EnvFilter`——`host_targets` 声明宿主 workspace crate 清单，robit 三 crate 始终同级别放行，`RUST_LOG` 仍整体优先）；`log_file_layer(app_config, working_dir, filter)`（robit 文件日志层：本地日期轮转、无 ANSI、保留期清理；未启用或打开失败返回 `None`，`Option<L>` 自身实现 `Layer` 可直接 `.with(...)`）；`install_panic_hook()`（panic 经 tracing 落日志后链回原钩子，须在 `.init()` 后调用）。`init_logging` / `init_logging_silent` 保留为便捷封装，行为不变。
- **robit-agent / anyhow 互操作（R5）**：`AgentError` 新增 `External(#[from] anyhow::Error)` 变体、`ToolResult` 新增 `From<anyhow::Error>`（含 `{:#}` 整条 cause 链）。宿主工具的 `execute` 里可直接 `?` 返回 anyhow 错误——robit 拥有这两个类型故 impl 合法，宿主不再需要自写 `store_try!` 之类转换宏。推荐模式（见 `docs/architecture.md`）：错误信息对模型有转发价值时 `?` 直接传播；细节不该喂给模型时（如 SQL 原文）宿主自行记日志并返回脱敏的 `ToolResult::error(…)`。

## [0.1.26] - 2026-10-27

### Added

- **robit-web**：新增 Web 前端桥 crate（来自子木 StockAgent P2-T3 SSE 桥的通用化沉淀，应两工程共同演进需求 R1）。`WebEvent` 为 `AgentEvent` 提供官方 JSON 序列化 schema（内部 `type` 标签、snake_case 变体，如 `{"type":"text_delta","text":"…"}`），作为 Web 客户端（JS/TS）与 robit 之间的稳定 wire 契约；`WebFrontend` 是通用 `Frontend` 实现——事件经 `tokio::sync::broadcast` 扇出（多客户端可同时观看，慢消费者 `Lagged` 由宿主透出而非断流），工具确认改为推送/回填握手：`request_tool_confirmation` 挂起在单槽位 oneshot 上并推送 `confirm_request` 事件，宿主调用 `WebBridge::resolve_confirm(tool_call_id, approved)` 后 Agent 继续；responder 被 drop（新请求顶替、`reject_pending_confirms`、桥销毁）一律按拒绝处理。`WebBridge` 承载宿主接线：消息注入（`send_user_text` / `send_message`，Agent 循环退出后返回 `FrontendGone`）、`subscribe()` 订阅事件流、`take_message_rx()` 交出接收端给 `Agent::run`。SSE/WS 编码、keep-alive 与传输层关注点刻意留在宿主，crate 零 HTTP 框架依赖；`connected` 等宿主元数据帧由宿主自行序列化后并入流。单会话一桥，多会话宿主按会话各建一桥。单元测试 9 项（事件投影 ×3、确认握手 ×4、注入 ×1、扇出 ×1）。

## [0.1.25] - 2026-10-14

### Added

- **robit-agent / robit-ai**：新增 `read_image` 识图工具。主对话模型不支持图片输入（`supports_images = false`，如 deepseek-v4-pro）时，`read` 读图片只能拿到文件名/大小的占位文本；配置顶层 `default_vision_model = "provider/model"`（指向普通 `providers` 段中 `supports_images = true` 的多模态模型，如 `qwen/qwen-vl-max`）后，`read_image` 工具自动注册——Agent 传入图片路径与可选识别指令 `prompt`（如"提取图中文字"，缺省为详细描述），工具内部将图片（经 `max_image_dimension` 压缩）发送给该多模态模型，把文本描述返回给主模型。主模型支持图片时该工具不注册（`default_vision_model` 被忽略并打 info 日志）。配套变更：`resolve_profile` 的 provider/model 查找逻辑提取为共享的 `resolve_provider_model`；新增 `resolve_vision_model`（支持精确到 "provider/具体model_id"，不受"显式 provider 名只取第一个 model"的限制）与 `LlmClient::from_resolved` 构造入口。

### Fixed

- **构建**：发版 CI 的 GUI 三平台构建失败——`tauri-plugin-shell`（Rust crate 2.4.0）与 CI 全新安装的 npm `@tauri-apps/plugin-shell`（2.5.0）major/minor 不一致被 Tauri CLI 拒绝。修复分三层：`cargo update` 对齐 Rust 侧至 2.5.0（tauri 2.12.3 等依赖同步更新）；`package-lock.json` 重新生成（旧 lock 混有内网 Nexus 源 URL，CI 不可达，这也是此前 workflow 删 lock 全新安装的原因），全部 resolved 指向公共 npm 源，`@tauri-apps/plugin-shell` 在 package.json 中钉为精确版本 `2.5.0`；release.yml 的 GUI 依赖安装改用 `npm ci` 严格按 lock 安装，杜绝"未改代码却因依赖漂移挂发版"的静默失败。

## [0.1.24] - 2026-09-30

### Added

- **robit-agent**：`generate_image` 工具新增 4 个可选参数：`size`（输出分辨率，`宽*高` 格式，如 `1696*960`）、`negative_prompt`（反向提示词）、`prompt_extend`（提示词智能改写开关，遇 `IPInfringementSuspect` / `DataInspectionFailed` 审核报错时可设 `false` 重试）、`seed`（随机种子，范围 [0, 2147483647]，越界直接返回参数错误）。参数经 `extra_params` 管道透传：DashScope 协议合并进 `parameters`，OpenAI 兼容协议合并进请求体顶层；全部省略时请求体与之前完全一致，不影响现有行为。

### Changed

- **robit-agent / robit-ai**：记忆机制重构。新增 `[app] memory_mode` 配置（`tools` / `file` / `off`），**默认 `file`**——未配置的用户升级后 SQLite 记忆工具（`memorize` / `recall` / `forget` / `list_memories`）不再注册，自动切换为文件记忆机制：记忆目录（`.robit/memory/`，启用 `global_storage` 时为 `~/.robit/memory/`）下由 Agent 通过 `write` / `edit` 工具维护主记忆文件 `memory.md` 与每日记忆文件 `memory-YYYY-MM-DD.md`，机制说明与主记忆内容（上限 16KB，超限截断）随系统提示词注入上下文；`memory.md` 内容中的字面占位符文本不受模板替换影响。需要原 SQLite 记忆工具的用户请显式配置 `memory_mode = "tools"`；已有 `memories` 表数据不迁移、不删除。Bot 平台各聊天共享同一份 `memory.md`。
- **robit-agent**：记忆跟进修复。每日记忆文件名与系统提示词 `{date}` 改用**本地时区**日期（复用日志轮转的 `local_utc_offset`，无法确定时回退 UTC），UTC+8 用户在本地 0-8 点不再落到"昨天"的文件；DB 时间戳（created_at/updated_at）保持 UTC 不变。`memory_mode = "file"` 但 `enabled_tools` 未包含 `write` / `edit` 时，启动输出告警提示记忆将无法持久化（补齐工具或改设 `memory_mode = "off"`）。

## [0.1.23] - 2026-09-29

### Added

- **robit-agent**：图片进入上下文前自动压缩。`read` 图片文件与用户图片附件在 base64 编码前，若最长边超过 `[app.context].max_image_dimension`（默认 1024，0 禁用）则等比缩放（Lanczos3）并重编码为 JPEG（质量 85），透明通道合成白底；2K PNG 单图体积可降低一个数量级，配合 0.1.23 的"图片用后即弃"进一步保障长会话请求体不超网关限制。GIF（动图）直通不压缩；重编码后反而变大（已高度优化的图）时保留原字节。工具结果文本会标注压缩信息（如 `2048×2048 → 1024×1024 JPEG`），模型可据此判断可用细节量。解码前施加防护上限（单边最大 16384px、解码总分配 256MB），超高分辨率"解码炸弹"图片直接报错而非耗尽内存。注意：附件为未启用解码器的格式（BMP/TIFF/SVG 等）时降级为文本描述；压缩会忽略 EXIF 方向信息。

### Fixed

- **robit-agent**：修复会话历史中 base64 图片随每次 LLM 调用全量重发，长会话累积后请求体超出服务商网关限制（HTTP 413 Request Entity Too Large，openresty 拒绝）。`read` 图片等返回图片的工具结果、用户图片附件此前以多模态 user 消息注入历史且永不清理，多张 2K PNG 的 base64 累积达几十 MB；而服务商对每张图片仅计约 1k token，token 估算与截断对此完全无感。现在图片在成功发送给模型一次后即降级为文本占位符（`[历史图片已省略：N 张图片已发送给模型...]`），每张图片只随紧随其后的一次调用发送，后续调用不再重复携带图片数据。图片消息本就不持久化到 DB，重启后历史为纯文本，存量会话无需迁移即可正常加载。
- **robit-ai**：服务商反向代理（openresty 等）对超限请求返回 HTML 错误页，async-openai 只能报出裸的 JSON 反序列化失败（`failed to deserialize api response: error:expected value at line 1 column 1 content:<html>...`），真实原因被掩埋。现在检测 HTML 载荷并提取 `<title>`，映射为友好提示：413 会说明常见原因是上下文中图片过多或过大并建议清空上下文/新建会话，其他网关错误（如 502）给出稍后重试的通用建议。

## [0.1.22] - 2026-09-21

### Added

- **robit-ai**：服务商错误友好提示。LLM 请求与流式响应中的提供商错误现在映射为清晰的中文提示：已知内容审核错误码（DashScope `data_inspection_failed`、OpenAI 系 `content_filter`/`content_policy_violation`）区分输入侧/输出侧拦截——输入侧（对话上下文被判定不适宜，该会话后续请求会持续失败）提示清空上下文或新建会话，输出侧提示调整提问或稍后重试；其余错误码显示 `服务商返回错误（code）：message`，载荷无法解析时保持原始错误，服务商原始消息始终保留供排查。此前流中段推送的 `{"error": ...}` 事件（无 `choices` 字段）只报出裸的 JSON 反序列化失败，HTTP 400 拒绝只显示 `400 Bad Request ...`，真实原因埋在载荷里。

### Fixed

- **robit-agent**：修复 QQ Bot 执行 `/new` 后报 `UNIQUE constraint failed: sessions.chat_id`，且该聊天后续所有消息均无法开启会话。`sessions` 表唯一索引 `idx_sessions_chat_id` 此前只排除 `chat_id IS NULL`、未排除 `is_active = 0` 的归档行，等于限制同一 `chat_id` 终身只能有一条记录，与"归档旧会话 + 新建会话"的设计（`/list`、`/switch`）冲突。索引放宽为仅约束活跃会话（`WHERE chat_id IS NOT NULL AND is_active = 1`，每个聊天同时最多一个活跃会话，归档记录不限量）；schema v4 → v5 自动迁移重建索引，存量受影响的库启动时自动修复，历史会话与消息完整保留，无需删库。

## [0.1.21] - 2026-09-20

### Fixed

- **robit-agent**：修复并行图片工具调用触发 400 `insufficient tool messages following tool_calls message`（DeepSeek 等严格校验的提供商）。`read` 图片文件等返回图片的工具结果此前在工具执行循环内逐个注入多模态 user 消息，并行调用批次中该消息被插在 tool 响应中间，违反 "assistant(tool_calls) 后必须紧跟每个 tool_call_id 的 tool 响应" 的协议约束。现在图片 user 消息在整批工具结果之后统一注入，保证序列为 `assistant(tool_calls) → tool×N → user(图片)`。
- **robit-ai**：新增 `repair_interleaved_tool_responses` 历史修复，在 `chat_stream`/`chat` 发送前（`repair_tool_pairing` 之前）执行：把夹在 `tool_calls` 与 tool 响应之间的非 tool 消息移到批次末尾，保持相对顺序。DB 加载的历史、旧版本写出的交错序列在每次 API 调用前自动被修复，无需迁移存量数据。

## [0.1.20] - 2026-08-23

### Changed

- **robit-agent**：系统提示词不再注入工具清单（移除 `system.md` 的 `Available Tools` 段与 `PromptBuilder` 的 `tools` 参数）。工具定义完全通过 OpenAI function calling 的 `tools` 请求参数下发（name/description/参数 JSON Schema），消除与 `tools` 参数重复的文本描述，节省每轮上下文 Token。

### Fixed

- **robit-agent**：`tools` 请求参数现在仅在模型支持 function calling 时下发（`supports_tools` 配置项生效，此前该标志定义了但从未被使用），不支持该参数的 OpenAI 兼容端点不再收到无法处理的请求。注意：`supports_tools` 默认为 `true`（保持既有行为不变），不支持工具调用的模型（如 DeepSeek reasoner）需在配置中显式设置 `supports_tools = false`。

## [0.1.19] - 2026-08-17

### Added

- **robit-agent**：Token 校准计数。每次 API 响应后用 `usage.prompt_tokens` 作为精确基线回填（`last_known_prompt_tokens` + `snapshot_message_count`），之后仅对新增消息做增量估算；历史被截断/压缩时自动失效回退启发式估算。零新依赖，显著降低上下文 Token 估算误差，避免过早触发截断。
- **robit-ai**：流式请求携带 `stream_options.include_usage = true`，使流式响应也能返回 `usage` 统计（OpenAI/DeepSeek 均支持），支撑上述 Token 校准。
- **robit-gui**：`AgentEvent::Error` 现在以系统消息形式展示在会话中（此前仅打印到浏览器 console，前端无任何错误反馈）。

### Changed

- **日志精简**：每步无变化的上下文估算/截断检查（`estimate_context_tokens`、`maybe_truncate`）降为 TRACE；删除逐流式 chunk 日志（此前每次 LLM 调用刷数十至数百行）；同一次工具调用的多条重复日志合并为一条 INFO（`Executing tool`），工具注册表不再每次调用 dump 全量工具列表；`repair_tool_pairing` 的孤儿消息告警改为每次调用聚合一条 WARN（此前每条孤儿消息每次 API 调用都 WARN）；可能超长的工具参数（如 `write` 的文件内容）进日志前截断。生图模块（`image_gen`）的连接详情/任务提交/任务成功降为 DEBUG（Agent 的 `[async]` 日志已覆盖），轮询中的 `still running` 降为 TRACE（此前每 3 秒一条 INFO），INFO 不再出现脱敏 API key。

### Fixed

- **robit-ai**：新增 `repair_tool_pairing` 历史修复，在 `chat_stream`/`chat` 发送前执行：丢弃没有前置 `assistant(tool_calls)` 声明的孤儿 `tool` 消息，为缺失响应的 `tool_calls` 合成占位 `tool` 结果。修复 GUI 恢复历史会话时报 400 `Messages with role 'tool' must be a response to a preceding message with 'tool_calls'`（DeepSeek 等严格校验的提供商）。
- **robit-gui**：GUI 关闭后不再残留 `.robit/LOCK` 锁文件。Tauri 退出时以 `process::exit` 终止进程、不执行 main 的析构函数，`DirectoryLock` 的 RAII 释放从未运行。改为在 `RunEvent::Exit` 事件中显式释放锁（解锁并删除 LOCK 文件）。
- **robit-gui**：会话持久化补齐工具调用结构。此前 `ToolCallRequested` 只存 `tool` 消息、不存携带 `tool_calls` 的 assistant 消息，且 `tool` 消息的 `content` 一直停留在调用参数而非实际输出，导致恢复的历史出现孤儿 tool 消息。现在每次工具调用前插入对应的 `assistant(tool_calls)` 消息，工具完成时回写真实输出；前端跳过空内容 assistant 消息的渲染。
- **robit-agent**：不支持图片的模型（如 DeepSeek）现在会在每次 API 调用前净化历史（`sanitize_history_for_model`），移除 `image_url` 内容块，避免 400 `unknown variant 'image_url'`。

## [0.1.18] - 2026-08-11

### Added

- **robit-ai**：日志改用本地时间。时间戳和每日日志文件名（`robit-YYYY-MM-DD.log`）按系统本地时区输出（如 `2026-08-11T10:19:01.790373+08:00`、本地午夜切文件），取不到本地偏移时回退 UTC。
- **robit-ai**：新增 `app.log_retention_days` 配置（默认 14 天）。启动时扫描日志目录，删除超过保留期的 `robit-*.log`；`0` 禁用清理。此前日志按天生成但永不删除、无限累积。
- **robit-ai**：安装 panic hook，将 panic 信息经 `tracing::error!` 写入日志文件再链到默认 stderr hook。此前 detached 运行的二进制（nohup/systemd 下的 robit-qq 等）panic 只进 stderr，日志文件无痕迹，故障表现为无声停滞。

### Fixed

- **robit-qq**：修复重连 supervisor 的 `JoinHandle polled after completion` panic。`tokio::select!` 消费了先结束任务的 JoinHandle 后又 re-await 同一个句柄触发 panic；panic 只进 stderr，supervisor 静默死亡，导致每次 ~30 分钟网关轮换后不再重连、机器人掉线（"该机器人未连接服务"）。改为只 await 未被消费的另一个句柄。
- **robit-gui**：GUI 产物名长期停在 `Robit_0.1.1_*`。移除 `tauri.conf.json` 中硬编码的 `version` 字段，Tauri 改从 Cargo.toml（经 `CARGO_PKG_VERSION` 跟随 workspace）读版本，产物名与运行时版本显示均正确。

## [0.1.17] - 2026-08-10

### Fixed

- **robit-qq**：WebSocket 重连不再重启进程。QQ 网关约每 ~30 分钟要求重连，此前适配器发出 `Disconnected` 事件导致 `ChatbotManager` 退出、进程被外部 supervisor 重启，所有进行中的异步任务（如生图）被中途丢弃。现在重连逻辑收进适配器内部的后台 supervisor：dispatch / heartbeat 任一退出时取消另一个并按指数退避重建 WebSocket，不再发出 `Disconnected`，manager 与其持有的 Agent 跨重连存活。
- **robit-agent**：`image_gen::truncate_str` 按字节下标切片字符串会 panic（`end byte index 2000 is not a char boundary; it is inside '着'`），日志记录含中文的 DashScope 响应体时触发。改用 `floor_char_boundary` 在最近的字符边界切割。
- **robit-agent**：`AsyncTaskRunner::submit` 无 panic 兜底——work future panic 会跳出 `select!`、跳过 `done_tx.send`，导致 Agent 永远收不到结果、`query_task` 永久 pending。现在用 `AssertUnwindSafe(...).catch_unwind()` 捕获 panic，记录 ERROR 日志并投递 error 结果给 Agent。

> 上述后两条共同导致了「万象生图请求被拦截无响应、智能体得不到超时提醒」的现场现象：截断 panic 发生在异步生图任务里，而该任务无 panic 兜底，于是静默死掉、永不回报。

[Unreleased]: https://github.com/leexgone/robit/compare/v0.17.0...HEAD
[0.17.0]: https://github.com/leexgone/robit/compare/v0.16.0...v0.17.0
[0.16.0]: https://github.com/leexgone/robit/compare/v0.15.0...v0.16.0
[0.15.0]: https://github.com/leexgone/robit/compare/v0.14.0...v0.15.0
[0.14.0]: https://github.com/leexgone/robit/compare/v0.13.0...v0.14.0
[0.13.0]: https://github.com/leexgone/robit/compare/v0.12.0...v0.13.0
[0.12.0]: https://github.com/leexgone/robit/compare/v0.11.0...v0.12.0
[0.11.0]: https://github.com/leexgone/robit/compare/v0.10.0...v0.11.0
[0.10.0]: https://github.com/leexgone/robit/compare/v0.9.0...v0.10.0
[0.9.0]: https://github.com/leexgone/robit/compare/v0.8.0...v0.9.0
[0.8.0]: https://github.com/leexgone/robit/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/leexgone/robit/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/leexgone/robit/compare/v0.5.1...v0.6.0
[0.5.1]: https://github.com/leexgone/robit/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/leexgone/robit/compare/v0.4.1...v0.5.0
[0.4.1]: https://github.com/leexgone/robit/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/leexgone/robit/compare/v0.3.1...v0.4.0
[0.3.1]: https://github.com/leexgone/robit/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/leexgone/robit/compare/v0.2.1...v0.3.0
[0.2.1]: https://github.com/leexgone/robit/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/leexgone/robit/compare/v0.1.29...v0.2.0
[0.1.29]: https://github.com/leexgone/robit/compare/v0.1.28...v0.1.29
[0.1.28]: https://github.com/leexgone/robit/compare/v0.1.27...v0.1.28
[0.1.27]: https://github.com/leexgone/robit/compare/v0.1.26...v0.1.27
[0.1.26]: https://github.com/leexgone/robit/compare/v0.1.25...v0.1.26
[0.1.25]: https://github.com/leexgone/robit/compare/v0.1.24...v0.1.25
[0.1.24]: https://github.com/leexgone/robit/compare/v0.1.23...v0.1.24
[0.1.23]: https://github.com/leexgone/robit/compare/v0.1.22...v0.1.23
[0.1.22]: https://github.com/leexgone/robit/compare/v0.1.21...v0.1.22
[0.1.21]: https://github.com/leexgone/robit/compare/v0.1.20...v0.1.21
[0.1.20]: https://github.com/leexgone/robit/compare/v0.1.19...v0.1.20
[0.1.19]: https://github.com/leexgone/robit/compare/v0.1.18...v0.1.19
[0.1.18]: https://github.com/leexgone/robit/compare/v0.1.17...v0.1.18
[0.1.17]: https://github.com/leexgone/robit/compare/v0.1.16...v0.1.17

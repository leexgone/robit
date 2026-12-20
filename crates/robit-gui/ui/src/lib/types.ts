export interface SessionInfo {
  id: string;
  title: string;
  model: string;
  status: "idle" | "ready" | "running";
  created_at: string;
  updated_at: string;
}

export interface MessageData {
  id: number;
  role: "user" | "assistant" | "tool" | "system";
  content: string;
  tool_name?: string;
  tool_call_id?: string;
  tool_info?: ToolCallInfo;
  created_at: string;
  /** Origin marker for host-injected turns (e.g. "scheduler"); null/absent = real user. */
  source?: string | null;
  /**
   * `/context` 报告（仅本地注入消息流，绝不来自数据库）。存在时 MessageItem
   * 渲染成 ContextCard 而非纯文本——命令本身不是用户发言，不落库（RFC Q5）。
   */
  context?: ContextReport;
}

export interface ConfigInfo {
  model: string;
  image_model?: string;
  version: string;
  tools_enabled: number;
  tools_total: number;
  skills_enabled: number;
  skills_total: number;
  auto_approve: boolean;
  working_dir: string;
  tool_names: string[];
  skill_names: string[];
}

export interface ToolCallInfo {
  tool_call_id: string;
  name: string;
  arguments: string;
  /**
   * `rejected` = 这次调用的确认**没有**走到"用户点按钮"那一步就结束（超时或
   * responder 失效，见 Rust `frontend.rs` 的 `CONFIRM_TIMEOUT`）。它是终态：
   * `ToolCard` 的 Allow/Deny 只在 `awaiting_confirmation` 下渲染
   * （`components/ToolCard.tsx:172`），收口成 rejected 才能消掉点了没用的按钮。
   */
  status: "running" | "success" | "error" | "awaiting_confirmation" | "rejected";
  output?: string;
  requires_confirm: boolean;
  /**
   * 子智能体过程轨迹，key 为 `subagent_id`（父一次 `subagent` 调用可以连派多个子，
   * 所以是 map 而不是单条）。由 `SubagentUpdate` 事件累积，写入点见 `store.ts` 的
   * `appendSubagentUpdate`。
   *
   * **仅实时存在，回档历史里没有**：卡片落库的 JSON 是 Rust 逐字段拼出来的——
   * `src/state.rs` 的 `ToolCallRequested` 臂只写 tool_call_id / name / arguments /
   * status / requires_confirm 五个键，`ToolCallResult` 臂只往既有对象里 merge
   * status 与 output；而 `SubagentUpdate` 命中的是该 match 的 `_` 兜底臂，
   * 只 `emit` 不写库。因此 WebView 重载或切回历史会话后这张卡片拿不到子活动
   * （面板随之整块不渲染）——这是数据面的既成事实，不是渲染 bug，前端不做假装复原。
   */
  subagents?: Record<string, SubagentTrace>;
}

/**
 * 子智能体的一条里程碑，即一次 `SubagentUpdate` 到达时的投影。
 *
 * `summary` 是 Rust 侧生成的原文（`subagent.rs` 的 `emit` 已按 200 字符截断，
 * 并按 `MAX_ACTIVITY_EVENTS` 每子封顶 20 条），前端**不翻译、不改写、不再截断**，
 * 因此这里也不做虚拟滚动——上限是编译期常量，量级已知。
 */
export interface SubagentMilestone {
  /** 该条里程碑的阶段（小写名，见 `SubagentUpdate` 的注释）。 */
  phase: string;
  /** Rust 侧原文，可直接显示。 */
  summary: string;
  /** 事件到达前端的时刻（`Date.now()`），只用于展示，不参与状态判定。 */
  at: number;
}

/** 一个子智能体在某张父卡片下的完整过程。 */
export interface SubagentTrace {
  /** 子任务标签（Rust 侧派发时定，每条里程碑携带同一个值）。 */
  label: string;
  /** 最近一次生效的阶段；终态后被冻结（见 `done`）。 */
  phase: string;
  /**
   * 是否已见到终态阶段。存成粘滞位而不是每次从 `phase` 推：终态之后若还漏进
   * 一条 `activity`（Rust 只按条数封顶，不保证"终态是最后一条"以外的语义），
   * 卡片不该从"已完成"退回"进行中"。
   */
  done: boolean;
  /** 按到达顺序累积的里程碑，永不覆盖。 */
  entries: SubagentMilestone[];
}

/**
 * Rust `SubAgentPhase` 的终态臂集合（上游 `SubAgentStatus::is_terminal` 的
 * 非 Running 分支；GUI 侧经 `frontend.rs` 转成小写变体名）。
 *
 * 刻意**不**把 `phase` 声明成闭合联合：那等于在前端复制一份上游枚举，违反子智能体
 * RFC §5.1「唯一状态源」。这里只列"已知哪些算终态"，上游新增阶段时按未终态处理——
 * 后果仅是折叠面板多转一会儿圈，不会误报成功或失败。
 */
export const SUBAGENT_TERMINAL_PHASES: ReadonlySet<string> = new Set([
  "completed",
  "failed",
  "cancelled",
  "timeout",
]);

/** `SubagentUpdate` 除归属键之外的载荷，即 store 动作的入参形状（单一事实来源）。 */
export type SubagentUpdatePayload = Omit<
  Extract<UiEvent, { type: "SubagentUpdate" }>,
  "type" | "session_id" | "parent_tool_call_id"
>;

export type UiEvent =
  | { type: "TextDelta"; session_id: string; delta: string }  | { type: "ThinkingDelta"; session_id: string; delta: string }
  | {
      type: "ToolCallRequested";
      session_id: string;
      tool_call_id: string;
      name: string;
      arguments: string;
      requires_confirm: boolean;
    }
  | {
      type: "ToolCallResult";
      session_id: string;
      tool_call_id: string;
      content: string;
      is_error: boolean;
      /**
       * 工具只是**已提交**（异步任务：生图、派发子智能体），结果还没出来。为真时卡片保持
       * `running`，终态由随后的 `AsyncToolCompleted` 给出。缺这个字段时前端会把"已提交"
       * 渲染成"已完成"——那不是观感问题，是假信息。Rust 来源：`events.rs` 的
       * `ToolCallResult.is_pending` ← `robit-agent` 的 `ToolResult::is_pending`。
       */
      is_pending: boolean;
    }
  | {
      /**
       * 一次工具确认被后端放弃（等待超时 / responder 失效），`message` 是可直接
       * 显示的中文原因。Rust 侧来源见 `events.rs` 的 `ConfirmationExpired`。
       */
      type: "ConfirmationExpired";
      session_id: string;
      tool_call_id: string;
      message: string;
    }
  | {
      /**
       * 子智能体里程碑（子智能体 RFC §6.5 的转译事件）。
       *
       * `session_id` 是**事件层唯一的会话归属键**——`AgentEvent` 本身不带会话字段
       * （RFC C1），它由 `GuiFrontend::on_event` 补上；`parent_tool_call_id` 指向父
       * 那次 `subagent` 调用，是唯一的父子关联键（M2 靠它把里程碑挂到对应卡片下，
       * 不能靠时间顺序或 label 猜——父可以连派多个子，它们会交错）。
       *
       * `phase` 是 Rust `SubAgentPhase` 的小写变体名（`frontend.rs` 里
       * `format!("{phase:?}").to_lowercase()`），当前取值
       * `started | activity | completed | failed | cancelled | timeout`。这里刻意声明成
       * `string` 而不是闭合联合：Rust 侧加阶段时前端不该假装知道全集（终态判定见
       * `SUBAGENT_TERMINAL_PHASES`）。
       *
       * M2 起由 `App.tsx` 的 `SubagentUpdate` 分支接住，经
       * `store.appendSubagentUpdate` 累积到父卡片的 `subagents`，由
       * `SubagentProcessPanel` 折叠渲染。
       */
      type: "SubagentUpdate";
      session_id: string;
      parent_tool_call_id: string;
      subagent_id: string;
      label: string;
      phase: string;
      summary: string;
    }
  | { type: "TurnComplete"; session_id: string }
  | { type: "Error"; session_id: string; message: string }
  | {
      type: "SkillTriggered";
      session_id: string;
      name: string;
      description: string;
    }
  | { type: "SessionRenamed"; session_id: string; title: string }
  | {
      /**
       * 后台异步任务收口（`generate_image`、`subagent` 这类返回
       * `ToolResult::pending` 的工具）。字段与 Rust `events.rs` 的
       * `AsyncToolCompleted` 一一对应，卡片靠 `tool_call_id` 定位。
       *
       * 但要把它对既有缺口的判断说准：`agent.rs` 在工具返回 pending 时**照样**发了
       * 一条 `ToolCallResult`（内容是占位文案，如"图片生成中…"、"子智能体 … 已在
       * 后台启动"），所以卡片并非一直停在 running——它被乐观地收口成了 success。
       * 本帧的真实作用是**纠正那次 success**：异步工作最终失败时改回 error，并追加
       * 一行终态，免得"已提交"被读成"已完成"。
       *
       * 事件不带结果正文（Rust 侧只转 `is_error`，报告正文走的是回灌给 LLM 的通知），
       * 所以前端能显示的摘要只有 task_id 一行；补正文属于要动 Rust 的范围，本批不做。
       */
      type: "AsyncToolCompleted";
      session_id: string;
      task_id: string;
      tool_call_id: string;
      is_error: boolean;
    }
  | {
      type: "ScheduledTaskFired";
      session_id: string;
      task_id: string;
      title: string;
    }
  | {
      /**
       * `/context` 兜底路径回执（Agent 侧拦截后推回）。主路径是前端直接调
       * `get_context` 读快照——那条路 0ms 且不等回合结束。
       */
      type: "ContextInfo";
      session_id: string;
      mode: string;
      report: ContextReport;
    };

// ============================================================================
// 上下文自省报告（/context）
// ============================================================================

/**
 * `robit_agent::ContextReport` 的投影。
 *
 * Rust 侧是 `#[non_exhaustive]` + `Serialize`，字段只会增加；这里只声明
 * 界面用到的部分，多余字段原样透传不报错。口径说明见
 * `docs/robit-rfc-context-command.md` §3（尤其是「主数」与「分桶」为何允许不等）。
 */
export interface ContextReport {
  session_id: string;
  generated_at: number;
  model: string;
  context_window: number;
  window_source: "configured" | "defaulted";
  usage: {
    /** 主口径：下一次调用的 prompt tokens（与截断逻辑同源） */
    prompt_tokens: number;
    /** 原始启发式估算总量；分桶恒等式的锚 */
    estimated_raw_tokens: number;
    heuristic_upper_bound: number;
    context_window: number;
    window_pct: number;
    available_tokens: number;
    available_pct: number;
    truncation_threshold: number;
    threshold_pct: number;
    headroom_to_threshold: number;
    output_reserve_tokens: number;
    model_max_output_tokens: number | null;
    est_rounds_remaining: number | null;
  };
  conversation: {
    rounds: number;
    messages: number;
    system_messages: number;
    user_messages: number;
    assistant_messages: number;
    tool_messages: number;
    tool_calls: number;
    live_images: number;
    downgraded_images: number;
    summary_segments: number;
    has_discard_notice: boolean;
    steps_this_turn: number;
    max_steps: number;
    tool_calls_this_turn: number;
  };
  breakdown: {
    system_prompt: number;
    user_text: number;
    assistant_text: number;
    tool_arguments: number;
    tool_results: number;
    summary_segments: number;
    discard_notice: number;
    images: number;
    structure_overhead: number;
  };
  top_messages: Array<{
    index: number;
    role: "system" | "user" | "assistant" | "tool" | "summary" | "discard";
    tokens: number;
    share: number;
    preview: string;
    tool_name: string | null;
    has_image: boolean;
  }>;
  compression: {
    enabled: boolean;
    progressive: boolean;
    compression_token_threshold: number;
    rounds_per_summary: number;
    max_summary_segments: number;
    merge_count: number;
    max_merges_per_segment: number;
    min_keep_rounds: number;
    segments: Array<{ index: number; merge_level: number; tokens: number; preview: string }>;
    compressions_this_session: number | null;
    truncations_this_session: number | null;
  };
  limits: {
    reserve_ratio: number;
    truncation_ratio: number;
    token_safety_margin: number;
    max_output_lines: number;
    max_output_bytes: number;
    max_tool_calls_per_turn: number;
    max_image_dimension: number;
  };
  calibration:
    | { kind: "api_anchor"; prompt_tokens: number; snapshot_messages: number; delta_tokens: number }
    | { kind: "heuristic"; margin: number };
  warnings: Array<
    | "truncation_armed"
    | "approaching_truncation"
    | "calibration_stale"
    | "summary_segments_full"
    | "history_discarded"
    | "system_prompt_heavy"
    | "many_live_images"
  >;
}

/** 与 Rust `ContextWarning::message()` 同源的中文文案。 */
export const CONTEXT_WARNING_TEXT: Record<string, string> = {
  truncation_armed: "已达截断阈值：下一步将压缩/丢弃历史",
  approaching_truncation: "接近截断阈值：下一次工具结果可能触发压缩",
  calibration_stale: "无 API 校准：数字为含安全系数的估算上界",
  summary_segments_full: "摘要段已达上限：继续增长将合并或丢弃最旧段",
  history_discarded: "更早的历史已被丢弃（不可恢复）",
  system_prompt_heavy: "系统提示词占比偏高，建议精简技能/记忆注入",
  many_live_images: "多张图片仍在上下文中，将随每次请求重复发送",
};

/** 告警分级（与 Rust `ContextReport::level()` 判据一致，§8）。 */
export function contextLevel(r: ContextReport): "normal" | "notice" | "warning" | "critical" {
  const p = r.usage.threshold_pct;
  if (p >= 1.0) return "critical";
  if (p >= 0.85) return "warning";
  if (p >= 0.6) return "notice";
  return "normal";
}

// ============================================================================
// Schedule management types (M3: GUI panel)
// ============================================================================

export interface ScheduleTaskDto {
  id: string;
  title: string;
  prompt: string;
  schedule: Record<string, unknown>;
  timezone: string;
  status: "active" | "paused" | "completed" | "deleted";
  max_runs: number | null;
  run_count: number;
  next_run_at: string | null;
  last_run_at: string | null;
  created_at: string;
  updated_at: string;
}

export interface ScheduleRunDto {
  id: number;
  scheduled_at: string;
  fired_at: string;
  catch_up: boolean;
  status: string;
  error: string | null;
}

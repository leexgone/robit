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
}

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
    }
  | {
      /**
       * 一次工具确认被后端放弃（等待超时 / responder 失效），`message` 是可直接
       * 显示的中文原因。Rust 侧来源见 `events.rs` 的 `ConfirmationExpired`。
       *
       * 注意：这里**故意不**声明 `AsyncToolCompleted`——Rust 已经在发
       * （`src/frontend.rs` 的 AsyncToolCompleted 臂），但补它属于子智能体 RFC
       * 的 M2 项，与本次确认流程修复无关。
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
       * 那次 `subagent` 调用，M2 据此把子的活动挂到对应卡片下。
       *
       * `phase` 是 Rust `SubAgentPhase` 的小写变体名，当前取值
       * `started | activity | completed | failed | cancelled | timeout`。这里刻意声明成
       * `string` 而不是闭合联合：Rust 侧加阶段时前端不该假装知道全集（M1 根本不读它）。
       *
       * **本批只补类型、不补渲染**：`App.tsx` 的 switch 没有对应分支，帧到即被丢弃
       * （无副作用）。渲染 + ToolCard 折叠过程区属于 RFC §9 的 M2 项。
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

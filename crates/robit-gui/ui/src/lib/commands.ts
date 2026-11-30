import { invoke } from "@tauri-apps/api/core";
import type { SessionInfo, MessageData, ConfigInfo, ToolCallInfo, ScheduleTaskDto, ScheduleRunDto, ContextReport } from "./types";

function convertMessageData(msg: any): MessageData {
  if (msg.tool_info) {
    return {
      ...msg,
      tool_info: msg.tool_info as ToolCallInfo,
    };
  }
  return msg;
}

export async function createSession(model: string): Promise<SessionInfo> {
  return invoke("create_session", { model });
}

export async function listSessions(): Promise<SessionInfo[]> {
  return invoke("list_sessions");
}

export async function switchSession(sessionId: string): Promise<MessageData[]> {
  const msgs = await invoke<any[]>("switch_session", { sessionId });
  return msgs.map(convertMessageData);
}

export async function sendMessage(
  sessionId: string,
  content: string
): Promise<void> {
  return invoke("send_message", { sessionId, content });
}

/**
 * 中止正在进行的回合。返回 `true` = 确有回合被中止；`false` = 当前空闲。
 * 此前返回 void 且底层 token 每会话只能用一次——UI 无从区分「停了」和「没事可停」。
 */
export async function cancel(sessionId: string): Promise<boolean> {
  return invoke("cancel", { sessionId });
}

/**
 * 读取上下文自省报告（`/context`）。
 *
 * 独立命令而非复用 `send_message`：命令不该进对话档案（RFC Q5），且
 * `message_rx` 在回合进行中不读、走那条路必然等整个回合结束。
 * 返回 `null` 表示该会话还没跑过任何一步。
 */
export async function getContext(sessionId: string): Promise<ContextReport | null> {
  return invoke<ContextReport | null>("get_context", { sessionId });
}

export async function deleteSession(sessionId: string): Promise<void> {
  return invoke("delete_session", { sessionId });
}

export async function renameSession(
  sessionId: string,
  title: string
): Promise<void> {
  return invoke("rename_session", { sessionId, title });
}

export async function getMessages(sessionId: string): Promise<MessageData[]> {
  const msgs = await invoke<any[]>("get_messages", { sessionId });
  return msgs.map(convertMessageData);
}

export async function confirmTool(
  sessionId: string,
  toolCallId: string,
  approved: boolean
): Promise<void> {
  return invoke("confirm_tool", { sessionId, toolCallId, approved });
}

export async function getConfig(): Promise<ConfigInfo> {
  return invoke("get_config");
}

// ============================================================================
// Schedule management commands (M3: GUI panel)
// ============================================================================

export async function listScheduledTasks(): Promise<ScheduleTaskDto[]> {
  return invoke("list_scheduled_tasks");
}

export async function getScheduledTask(
  taskId: string
): Promise<[ScheduleTaskDto, ScheduleRunDto[]]> {
  return invoke("get_scheduled_task", { taskId });
}

export async function pauseScheduledTask(taskId: string): Promise<void> {
  return invoke("pause_scheduled_task", { taskId });
}

export async function resumeScheduledTask(taskId: string): Promise<void> {
  return invoke("resume_scheduled_task", { taskId });
}

export async function deleteScheduledTask(taskId: string): Promise<void> {
  return invoke("delete_scheduled_task", { taskId });
}

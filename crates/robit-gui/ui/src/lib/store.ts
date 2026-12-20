import { create } from "zustand";
import type {
  SessionInfo,
  MessageData,
  ConfigInfo,
  ToolCallInfo,
  ContextReport,
  SubagentTrace,
  SubagentUpdatePayload,
} from "./types";
import { SUBAGENT_TERMINAL_PHASES } from "./types";

interface AppStore {
  // Session list
  sessions: SessionInfo[];
  activeSessionId: string | null;

  // Messages grouped by session
  messages: Record<string, MessageData[]>;

  // Streaming text buffer per session
  streamingBuffer: Record<string, string>;

  // Streaming thinking/reasoning buffer per session.
  // Display-only: never persisted to the session database (same lifecycle
  // as the streaming buffer itself — cleared when the next user message is
  // sent).
  thinkingBuffer: Record<string, string>;

  // Agent status per session
  agentStatus: Record<string, "idle" | "ready" | "running">;

  // Tool calls grouped by session, in order
  toolCalls: Record<string, string[]>;

  // Pending tool confirmations
  pendingConfirms: Record<string, ToolCallInfo>;

  // Config
  config: ConfigInfo | null;

  // Sidebar width
  sidebarWidth: number;

  // Schedule management panel visibility
  schedulePanelOpen: boolean;

  /**
   * 每个会话最近一次的上下文快照（`/context` 数据源，状态栏常驻指示器用）。
   * 由后端 `ContextWatcher` 在每个 agent step 结束后写入，故回合进行中也在更新。
   */
  context: Record<string, ContextReport>;

  // Actions
  setSessions: (sessions: SessionInfo[]) => void;
  setActiveSession: (id: string | null) => void;
  setMessages: (sessionId: string, messages: MessageData[]) => void;
  appendStreaming: (sessionId: string, delta: string) => void;
  commitStreaming: (sessionId: string) => void;
  clearStreaming: (sessionId: string) => void;
  appendThinking: (sessionId: string, delta: string) => void;
  clearThinking: (sessionId: string) => void;
  setAgentStatus: (
    sessionId: string,
    status: "idle" | "ready" | "running"
  ) => void;
  addToolCard: (sessionId: string, info: ToolCallInfo) => void;
  updateToolCard: (
    sessionId: string,
    toolCallId: string,
    updates: Partial<ToolCallInfo>
  ) => void;
  removeToolCard: (sessionId: string, toolCallId: string) => void;
  /**
   * 把一条 `SubagentUpdate` 累积到父那次 `subagent` 调用的卡片上。
   *
   * 定位键是 `parentToolCallId`（父子归属键，来自事件本身）；同一个父卡片下可以有
   * 多个子，按 `subagent_id` 分桶。`sessionId` 与 `updateToolCard` 一样只是保持
   * 签名一致——卡片表 `pendingConfirms` 按 tool_call_id 全局索引，不分会话
   * （已知既有形状，本次不动，见 `updateToolCard`）。
   */
  appendSubagentUpdate: (
    sessionId: string,
    parentToolCallId: string,
    update: SubagentUpdatePayload
  ) => void;
  setConfig: (config: ConfigInfo) => void;
  setSidebarWidth: (width: number) => void;
  toggleSchedulePanel: () => void;
  setContext: (sessionId: string, report: ContextReport) => void;
  addSession: (session: SessionInfo) => void;
  removeSession: (sessionId: string) => void;
  updateSessionTitle: (sessionId: string, title: string) => void;
}

// Create store with simplified implementation for zustand v5
export const useStore = create<AppStore>((set, get) => ({
  sessions: [],
  activeSessionId: null,
  messages: {},
  streamingBuffer: {},
  thinkingBuffer: {},
  agentStatus: {},
  toolCalls: {},
  pendingConfirms: {},
  config: null,
  sidebarWidth: Number(localStorage.getItem("sidebarWidth") || 220),
  schedulePanelOpen: false,
  context: {},

  setSessions: (sessions) => set({ sessions }),

  setActiveSession: (id) => set({ activeSessionId: id }),

  setMessages: (sessionId, messages) =>
    set((state) => {
      // Check if messages actually changed to avoid unnecessary updates
      const current = state.messages[sessionId];
      if (current === messages) return {};
      if (current && current.length === messages.length) {
        let changed = false;
        for (let i = 0; i < current.length; i++) {
          if (current[i].id !== messages[i].id || current[i].content !== messages[i].content) {
            changed = true;
            break;
          }
        }
        if (!changed) return {};
      }
      return {
        messages: { ...state.messages, [sessionId]: messages },
      };
    }),

  appendStreaming: (sessionId, delta) =>
    set((state) => {
      const current = state.streamingBuffer[sessionId] || "";
      return {
        streamingBuffer: {
          ...state.streamingBuffer,
          [sessionId]: current + delta,
        },
      };
    }),

  commitStreaming: (sessionId) => {
    const state = get();
    const buffer = state.streamingBuffer[sessionId];
    if (!buffer) return;

    const msg: MessageData = {
      id: Date.now(),
      role: "assistant",
      content: buffer,
      created_at: new Date().toISOString(),
    };

    set((state) => ({
      messages: {
        ...state.messages,
        [sessionId]: [...(state.messages[sessionId] || []), msg],
      },
      streamingBuffer: { ...state.streamingBuffer, [sessionId]: "" },
    }));
  },

  clearStreaming: (sessionId) =>
    set((state) => {
      if (!state.streamingBuffer[sessionId]) return {};
      return {
        streamingBuffer: { ...state.streamingBuffer, [sessionId]: "" },
      };
    }),

  appendThinking: (sessionId, delta) =>
    set((state) => {
      const current = state.thinkingBuffer[sessionId] || "";
      return {
        thinkingBuffer: {
          ...state.thinkingBuffer,
          [sessionId]: current + delta,
        },
      };
    }),

  clearThinking: (sessionId) =>
    set((state) => {
      if (!state.thinkingBuffer[sessionId]) return {};
      return {
        thinkingBuffer: { ...state.thinkingBuffer, [sessionId]: "" },
      };
    }),

  setAgentStatus: (sessionId, status) =>
    set((state) => {
      const currentStatus = state.agentStatus[sessionId];
      if (currentStatus === status) return {};

      return {
        agentStatus: { ...state.agentStatus, [sessionId]: status },
        sessions: state.sessions.map((s) =>
          s.id === sessionId ? { ...s, status } : s
        ),
      };
    }),

  addToolCard: (sessionId, info) => {
    set((state) => {
      const currentToolCalls = state.toolCalls[sessionId] || [];
      const hasToolCall = currentToolCalls.includes(info.tool_call_id);

      if (hasToolCall && state.pendingConfirms[info.tool_call_id]) {
        // Already exists and pending, no change needed
        return {};
      }

      return {
        pendingConfirms: {
          ...state.pendingConfirms,
          [info.tool_call_id]: info,
        },
        toolCalls: {
          ...state.toolCalls,
          [sessionId]: hasToolCall ? currentToolCalls : [...currentToolCalls, info.tool_call_id],
        },
      };
    });
  },

  updateToolCard: (_sessionId, toolCallId, updates) => {
    set((state) => {
      const current = state.pendingConfirms[toolCallId];
      if (!current) return {};

      // Check if any updates actually changed
      let hasChange = false;
      for (const key in updates) {
        if (current[key as keyof ToolCallInfo] !== updates[key as keyof ToolCallInfo]) {
          hasChange = true;
          break;
        }
      }
      if (!hasChange) return {};

      return {
        pendingConfirms: {
          ...state.pendingConfirms,
          [toolCallId]: {
            ...current,
            ...updates,
          },
        },
      };
    });
  },

  removeToolCard: (_sessionId, toolCallId) => {
    set((state) => {
      if (!state.pendingConfirms[toolCallId]) return {};
      const next = { ...state.pendingConfirms };
      delete next[toolCallId];
      return { pendingConfirms: next };
    });
  },

  appendSubagentUpdate: (_sessionId, parentToolCallId, update) => {
    set((state) => {
      // 与 updateToolCard 同一套写法：先按 tool_call_id 找卡片，找不到就整体 no-op。
      // 正常时序下父卡片必然早于里程碑入列（ToolCallRequested 先于工具执行）；
      // WebView 重载后卡片只来自数据库、不在 pendingConfirms 里，此时子活动没有
      // 落点，直接丢弃——`subagents` 不回档，理由见 types.ts 的字段注释。
      const current = state.pendingConfirms[parentToolCallId];
      if (!current) return {};

      const prior = current.subagents?.[update.subagent_id];
      const terminal = SUBAGENT_TERMINAL_PHASES.has(update.phase);
      // 已终态就冻结 phase（粘滞位）：终态后再漏进 activity 不该把它改回"进行中"
      const done = terminal || prior?.done === true;
      const next: SubagentTrace = {
        label: update.label || prior?.label || "",
        phase: done && !terminal && prior ? prior.phase : update.phase,
        done,
        // 逐条累积、永不覆盖：Rust 已按子封顶 20 条 / 每条 200 字符，
        // 这里既不再截断也不做虚拟滚动。
        entries: [
          ...(prior?.entries ?? []),
          { phase: update.phase, summary: update.summary, at: Date.now() },
        ],
      };

      return {
        pendingConfirms: {
          ...state.pendingConfirms,
          [parentToolCallId]: {
            ...current,
            subagents: { ...current.subagents, [update.subagent_id]: next },
          },
        },
      };
    });
  },

  setConfig: (config) => set({ config }),

  setSidebarWidth: (width) => {
    localStorage.setItem("sidebarWidth", String(width));
    set({ sidebarWidth: width });
  },

  toggleSchedulePanel: () =>
    set((state) => ({ schedulePanelOpen: !state.schedulePanelOpen })),

  setContext: (sessionId, report) =>
    set((state) => {
      const current = state.context[sessionId];
      // 同一个数就别触发重渲染（状态栏每条 delta 都在跑）
      if (
        current &&
        current.usage.prompt_tokens === report.usage.prompt_tokens &&
        current.generated_at === report.generated_at
      ) {
        return {};
      }
      return { context: { ...state.context, [sessionId]: report } };
    }),

  addSession: (session) =>
    set((state) => ({
      sessions: [session, ...state.sessions],
      agentStatus: { ...state.agentStatus, [session.id]: "ready" },
    })),

  removeSession: (sessionId) =>
    set((state) => ({
      sessions: state.sessions.filter((s) => s.id !== sessionId),
    })),

  updateSessionTitle: (sessionId, title) =>
    set((state) => ({
      sessions: state.sessions.map((s) =>
        s.id === sessionId ? { ...s, title } : s
      ),
    })),
}));

import { useEffect } from "react";
import { listen } from "@tauri-apps/api/event";
import { StatusBar } from "@/components/StatusBar";
import { SessionSidebar } from "@/components/SessionSidebar";
import { ChatPanel } from "@/components/ChatPanel";
import { SchedulePanel } from "@/components/SchedulePanel";
import { useStore } from "@/lib/store";
import { listSessions, getConfig, getMessages, getContext } from "@/lib/commands";
import type { UiEvent, MessageData, ToolCallInfo } from "@/lib/types";

/**
 * 某次工具调用的卡片是否已收口为 `rejected`（后端放弃了这次确认）。
 *
 * 两个数据源都要查：`pendingConfirms` 是 `MessageItem` 渲染时的首选
 * （`components/MessageList.tsx:97-103`），而 WebView 重载后它是空的、卡片只来自
 * 数据库回填的 `messages`。
 */
function isRejectedCard(sid: string, toolCallId: string): boolean {
  const st = useStore.getState();
  if (st.pendingConfirms[toolCallId]?.status === "rejected") return true;
  return (st.messages[sid] || []).some(
    (m) => m.tool_call_id === toolCallId && m.tool_info?.status === "rejected"
  );
}

/**
 * 把卡片置为终态 `rejected`。双写口径与既有 `ToolCallResult` 分支一致
 * （`pendingConfirms` + `messages` 各写一次），这样按钮条立刻消失，且切走再切回来
 * 也不会从数据库把可点的按钮复活。
 */
function rejectToolCard(sid: string, toolCallId: string, message: string) {
  const status: ToolCallInfo["status"] = "rejected";
  const { updateToolCard, setMessages } = useStore.getState();
  updateToolCard(sid, toolCallId, { status, output: message });
  const msgs = useStore.getState().messages[sid] || [];
  setMessages(
    sid,
    msgs.map((msg) =>
      msg.tool_call_id === toolCallId && msg.tool_info
        ? { ...msg, tool_info: { ...msg.tool_info, status, output: message } }
        : msg
    )
  );
}

function App() {
  const setSessions = useStore((s) => s.setSessions);
  const setConfig = useStore((s) => s.setConfig);
  const appendStreaming = useStore((s) => s.appendStreaming);
  const commitStreaming = useStore((s) => s.commitStreaming);
  const appendThinking = useStore((s) => s.appendThinking);
  const setAgentStatus = useStore((s) => s.setAgentStatus);
  const addToolCard = useStore((s) => s.addToolCard);
  const updateToolCard = useStore((s) => s.updateToolCard);
  const updateSessionTitle = useStore((s) => s.updateSessionTitle);
  const setMessages = useStore((s) => s.setMessages);
  const schedulePanelOpen = useStore((s) => s.schedulePanelOpen);
  const toggleSchedulePanel = useStore((s) => s.toggleSchedulePanel);
  const setContext = useStore((s) => s.setContext);

  // 拉一次上下文快照到 store（状态栏常驻指示器的数据源）。
  // 静默失败：会话可能已被删除，指示器留着上一次的数即可。
  const refreshContext = (sessionId: string) => {
    getContext(sessionId)
      .then((r) => r && setContext(sessionId, r))
      .catch(() => {});
  };

  const agentStatus = useStore((s) => s.agentStatus);
  const activeSessionId = useStore((s) => s.activeSessionId);

  // 回合进行中定期刷新：Agent 每个 step 结束都会更新快照，这样长回合里
  // 状态栏的占比是活的，而不是停在回合开始前的旧值。2s 足够——它只是一次
  // 互斥锁读 + 小对象序列化。
  useEffect(() => {
    if (!activeSessionId || agentStatus[activeSessionId] !== "running") return;
    refreshContext(activeSessionId);
    const t = setInterval(() => refreshContext(activeSessionId), 2000);
    return () => clearInterval(t);
  }, [activeSessionId, agentStatus]);

  // Initialize app data
  useEffect(() => {
    const init = async () => {
      try {
        const [sessions, config] = await Promise.all([
          listSessions(),
          getConfig(),
        ]);
        setSessions(sessions);
        setConfig(config);
      } catch (e) {
        console.error("Failed to initialize app:", e);
      }
    };

    init();
  }, []);

  // Listen for Tauri events from Rust backend
  useEffect(() => {
    const unlisten = listen("agent-event", (event) => {
      const payload = event.payload as UiEvent;
      const sid = payload.session_id;

      switch (payload.type) {
        case "TextDelta":
          appendStreaming(sid, payload.delta);
          break;

        case "ThinkingDelta":
          appendThinking(sid, payload.delta);
          break;

        case "ToolCallRequested":
          // Create tool message and add to history
          const toolInfoRequested: ToolCallInfo = {
            tool_call_id: payload.tool_call_id,
            name: payload.name,
            arguments: payload.arguments,
            status: payload.requires_confirm
              ? "awaiting_confirmation"
              : "running",
            requires_confirm: payload.requires_confirm,
          };
          addToolCard(sid, toolInfoRequested);

          // Also add as a tool message
          const toolMsg: MessageData = {
            id: Date.now(),
            role: "tool",
            content: "",
            tool_call_id: payload.tool_call_id,
            tool_name: payload.name,
            tool_info: toolInfoRequested,
            created_at: new Date().toISOString(),
          };
          const toolMsgs = useStore.getState().messages[sid] || [];
          setMessages(sid, [...toolMsgs, toolMsg]);
          break;

        case "ToolCallResult":
          // 已经因确认超时/失效收口过的卡片**不再改写**：此时这条结果必然是
          // Agent 对"未获批准"的合成回复（`robit-agent/src/agent.rs:1488`
          // `User rejected this tool call`），不是工具真的跑失败；盖成 error 会把
          // "为什么没执行"的原因（见下面的 ConfirmationExpired）抹掉。
          if (isRejectedCard(sid, payload.tool_call_id)) break;

          updateToolCard(sid, payload.tool_call_id, {
            status: payload.is_error ? "error" : "success",
            output: payload.content,
          });

          // Also update the tool message in history
          const msgsToUpdate = useStore.getState().messages[sid] || [];
          const updatedMsgs = msgsToUpdate.map(msg => {
            if (msg.tool_call_id === payload.tool_call_id && msg.tool_info) {
              return {
                ...msg,
                tool_info: {
                  ...msg.tool_info,
                  status: (payload.is_error ? "error" : "success") as ToolCallInfo["status"],
                  output: payload.content,
                },
              };
            }
            return msg;
          });
          setMessages(sid, updatedMsgs);
          break;

        case "ConfirmationExpired":
          // Rust 侧已经放弃等这次确认（超时 / responder 失效），等待方按拒绝返回。
          // 卡片必须同步收口：`confirm_tool` 里的 key 已被摘走（`src/commands.rs`
          // 的 confirm_tool：`map.remove(&key)`），此时再点 Allow/Deny 只是静默 no-op，
          // 留着按钮条等于骗用户还能点。
          rejectToolCard(sid, payload.tool_call_id, payload.message);
          break;

        case "TurnComplete":
          commitStreaming(sid);
          setAgentStatus(sid, "ready");
          // 回合结束拿一份最终快照（比 2s 轮询更准）
          getContext(sid)
            .then((r) => r && setContext(sid, r))
            .catch(() => {});
          break;

        case "Error":
          console.error("Agent error:", payload.message);
          // Display error as a system message in the conversation
          const errorMsg: MessageData = {
            id: Date.now(),
            role: "system",
            content: `❌ Error: ${payload.message}`,
            created_at: new Date().toISOString(),
          };
          const errorMsgs = useStore.getState().messages[sid] || [];
          setMessages(sid, [...errorMsgs, errorMsg]);
          setAgentStatus(sid, "ready");
          break;

        case "SkillTriggered":
          // Could show a toast notification here
          break;

        case "SessionRenamed":
          updateSessionTitle(payload.session_id, payload.title);
          break;

        case "ContextInfo": {
          // Agent 侧兜底拦截的回执（宿主原样转发 /context 时才会走到这里）。
          // 同时刷新 store，让状态栏与卡片数据一致。
          setContext(sid, payload.report);
          const cardMsg: MessageData = {
            id: Date.now(),
            role: "system",
            content: "",
            context: payload.report,
            created_at: new Date().toISOString(),
          };
          const ctxMsgs = useStore.getState().messages[sid] || [];
          setMessages(sid, [...ctxMsgs, cardMsg]);
          break;
        }

        case "ScheduledTaskFired": {
          // Show a notice, then refresh from the DB so the archived
          // scheduler-origin user row (source="scheduler") becomes visible;
          // the turn's reply streams in via the usual deltas afterwards.
          const notice: MessageData = {
            id: Date.now(),
            role: "system",
            content: `⏰ 计划任务「${payload.title}」触发 (id=${payload.task_id})`,
            created_at: new Date().toISOString(),
          };
          const curMsgs = useStore.getState().messages[sid] || [];
          setMessages(sid, [...curMsgs, notice]);
          getMessages(sid)
            .then((msgs) => setMessages(sid, msgs))
            .catch((e) => console.error("Failed to refresh messages after schedule fire:", e));
          break;
        }
      }
    });

    return () => {
      unlisten.then((fn) => fn());
    };
  }, [appendStreaming, appendThinking, commitStreaming, setAgentStatus, addToolCard, updateToolCard, updateSessionTitle, setMessages, setContext]);

  return (
    <div className="h-dvh w-screen min-h-0 min-w-0 overflow-hidden flex flex-col bg-background text-foreground">
      <StatusBar />
      <div className="flex flex-1 min-h-0 min-w-0 overflow-hidden">
        <SessionSidebar />
        <ChatPanel />
        {schedulePanelOpen && (
          <div className="w-80 shrink-0 border-l h-full min-h-0">
            <SchedulePanel onClose={toggleSchedulePanel} />
          </div>
        )}
      </div>
    </div>
  );
}

export { App };

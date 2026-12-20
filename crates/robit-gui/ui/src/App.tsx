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
 * `ToolCallResult` → 卡片状态。`is_pending` **优先于** `is_error`：异步工具（生图、派发
 * 子智能体）这条只代表"已提交"，真终态随后由 `AsyncToolCompleted` 送达。盖成 success 就是
 * 把"已提交"显示成"已完成"——假信息，不是观感问题。
 *
 * 抽成函数而不是内联，是因为同一个事件要喂两处（`pendingConfirms` 与数据库回填的
 * `messages`）；两处各写一遍三元，早晚会一半 running 一半 success。
 */
function resultStatus(isPending: boolean, isError: boolean): ToolCallInfo["status"] {
  if (isPending) return "running";
  return isError ? "error" : "success";
}

/**
 * 卡片取数：`pendingConfirms` 优先（实时流写的），退回数据库回填的 `messages`。
 * 与 `MessageItem` 的取值优先级一致（`components/MessageList.tsx:97-103`）。
 */
function findToolCard(sid: string, toolCallId: string): ToolCallInfo | undefined {
  const st = useStore.getState();
  return (
    st.pendingConfirms[toolCallId] ??
    (st.messages[sid] || []).find((m) => m.tool_call_id === toolCallId)?.tool_info
  );
}

/**
 * 把一次工具调用收口成终态。双写口径沿用既有 `ToolCallResult` 分支
 * （`pendingConfirms` + `messages` 各写一次）：前者让卡片立刻重绘，后者覆盖
 * 同一 WebView 内切走再切回的取值路径。
 *
 * `ConfirmationExpired` 与 `AsyncToolCompleted` 共用这一条写路径——收口动作只该有
 * 一套，别在事件分支里各抄一遍 map/merge。
 */
function settleToolCard(
  sid: string,
  toolCallId: string,
  status: ToolCallInfo["status"],
  output: string
) {
  const { updateToolCard, setMessages } = useStore.getState();
  updateToolCard(sid, toolCallId, { status, output });
  const msgs = useStore.getState().messages[sid] || [];
  setMessages(
    sid,
    msgs.map((msg) =>
      msg.tool_call_id === toolCallId && msg.tool_info
        ? { ...msg, tool_info: { ...msg.tool_info, status, output } }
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
  const appendSubagentUpdate = useStore((s) => s.appendSubagentUpdate);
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
            status: resultStatus(payload.is_pending, payload.is_error),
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
                  status: resultStatus(payload.is_pending, payload.is_error),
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
          // 卡片必须同步收口成 rejected：这样 Allow/Deny 按钮条立刻消失，且切走再切回
          // 也不会从数据库把可点的按钮复活。`confirm_tool` 里的 key 已被摘走
          // （`src/commands.rs` 的 confirm_tool：`map.remove(&key)`），此时再点
          // Allow/Deny 只是静默 no-op，留着按钮条等于骗用户还能点。
          settleToolCard(sid, payload.tool_call_id, "rejected", payload.message);
          break;

        case "SubagentUpdate":
          // 子的里程碑挂到**父那次 subagent 调用**的卡片下：唯一可靠的关联键是
          // parent_tool_call_id（父可以连派多个子，它们的里程碑交错到达，
          // 靠时间顺序或 label 归组一定会串台）。累积与折叠渲染见 store 的
          // appendSubagentUpdate + components/SubagentProcessPanel.tsx。
          appendSubagentUpdate(sid, payload.parent_tool_call_id, payload);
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

        case "AsyncToolCompleted": {
          // 异步工具提交那一刻 Rust 已发过占位的 ToolCallResult，卡片被乐观收口成
          // success；本帧才是终局，所以 is_error 时必须把它纠正回 error。
          // 已因确认放弃而 rejected 的卡片不动（理由同 ToolCallResult 分支）。
          if (isRejectedCard(sid, payload.tool_call_id)) break;
          const marker = `task_id=${payload.task_id}`;
          const prevOutput = findToolCard(sid, payload.tool_call_id)?.output ?? "";
          // 事件不带结果正文（Rust 侧只转 is_error），能显示的只有这一行终态；
          // 按 marker 去重，避免同一任务被重复追加。
          const output = prevOutput.includes(marker)
            ? prevOutput
            : `${prevOutput}${prevOutput ? "\n\n" : ""}${
                payload.is_error ? "⚠️ 后台任务最终失败" : "✅ 后台任务已完成"
              }（${marker}）`;
          settleToolCard(
            sid,
            payload.tool_call_id,
            payload.is_error ? "error" : "success",
            output
          );
          break;
        }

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
  }, [appendStreaming, appendThinking, commitStreaming, setAgentStatus, addToolCard, updateToolCard, appendSubagentUpdate, updateSessionTitle, setMessages, setContext]);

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

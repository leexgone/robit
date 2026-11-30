import { useState, useRef, useEffect } from "react";
import { Send, Square } from "lucide-react";
import { Button } from "@/components/ui/button";
import { useStore } from "@/lib/store";
import { sendMessage, getContext, cancel } from "@/lib/commands";
import type { MessageData } from "@/lib/types";

export function InputArea() {
  const activeSessionId = useStore((s) => s.activeSessionId);
  const agentStatusStore = useStore((s) => s.agentStatus);
  const setAgentStatus = useStore((s) => s.setAgentStatus);
  const setMessages = useStore((s) => s.setMessages);
  const setContext = useStore((s) => s.setContext);
  const messagesStore = useStore((s) => s.messages);
  const clearThinking = useStore((s) => s.clearThinking);

  const [value, setValue] = useState("");
  const textareaRef = useRef<HTMLTextAreaElement>(null);

  const agentStatus = activeSessionId ? agentStatusStore[activeSessionId] || "idle" : "idle";
  const isBusy = agentStatus === "running";

  // Auto-focus when value is cleared and not busy
  useEffect(() => {
    if (value === "" && textareaRef.current && !isBusy) {
      setTimeout(() => {
        textareaRef.current?.focus();
      }, 0);
    }
  }, [value, isBusy]);

  const handleSend = async () => {
    const trimmed = value.trim();
    if (!trimmed || !activeSessionId || isBusy) return;

    // `/context` 走本地路径：读 ContextWatcher 快照渲染卡片，**不发 send_message**。
    // 两条硬性理由（RFC Q5 + §5.4）：
    //   1) send_message 会无条件把文本写成一条 user 档案行——自省命令不是用户发言；
    //   2) message_rx 在回合进行中不读，走那条路要等整个回合结束。
    // 注：本输入框在 busy 时是 disabled 的，所以「忙时查上下文」由状态栏
    //     常驻指示器承担（它每个 step 都在刷新），不依赖这条命令路径。
    if (trimmed === "/context" || trimmed.startsWith("/context ")) {
      setValue("");
      if (textareaRef.current) textareaRef.current.style.height = "auto";
      const arg = trimmed.slice("/context".length).trim();
      const mode = arg === "" || arg === "summary" ? "summary" : arg;
      try {
        const report = await getContext(activeSessionId);
        const currentMessages = messagesStore[activeSessionId] || [];
        if (!report) {
          setMessages(activeSessionId, [
            ...currentMessages,
            {
              id: Date.now(),
              role: "system",
              content: "ℹ️ 上下文信息尚未就绪（先发一条消息开始对话）",
              created_at: new Date().toISOString(),
            },
          ]);
        } else if (mode === "json") {
          setMessages(activeSessionId, [
            ...currentMessages,
            {
              id: Date.now(),
              role: "assistant",
              content: "```json\n" + JSON.stringify(report, null, 2) + "\n```",
              created_at: new Date().toISOString(),
            },
          ]);
        } else {
          setContext(activeSessionId, report);
          setMessages(activeSessionId, [
            ...currentMessages,
            {
              id: Date.now(),
              role: "system",
              content: "",
              context: report,
              created_at: new Date().toISOString(),
            },
          ]);
        }
      } catch (e) {
        console.error("Failed to load context report:", e);
      }
      return;
    }

    // Immediately add user message to local state
    const currentMessages = messagesStore[activeSessionId] || [];
    const userMessage: MessageData = {
      id: Date.now(),
      role: "user",
      content: trimmed,
      created_at: new Date().toISOString(),
    };
    setMessages(activeSessionId, [...currentMessages, userMessage]);

    // New turn: the previous turn's thinking text is display-only and stays
    // reviewable until here — drop it now (never persisted).
    clearThinking(activeSessionId);

    // Clear value, useEffect will handle focus
    setValue("");
    if (textareaRef.current) {
      textareaRef.current.style.height = "auto";
    }

    try {
      setAgentStatus(activeSessionId, "running");
      await sendMessage(activeSessionId, trimmed);
    } catch (e) {
      console.error("Failed to send message:", e);
      setAgentStatus(activeSessionId, "ready");
    }
  };

  const handleKeyDown = (e: React.KeyboardEvent<HTMLTextAreaElement>) => {
    if (e.key === "Enter" && !e.shiftKey) {
      e.preventDefault();
      handleSend();
    }
  };

  /**
   * 中止正在进行的回合。
   *
   * 后端 `cancel` 此前有双重失效：token 每会话只能用一次，且最终落到回合期间
   * 根本不读的 message_rx。现在走 Agent 的 TurnCancel 共享句柄，并如实回传
   * 「是否确有回合被中止」——空闲时不能谎称已停止。
   */
  const handleStop = async () => {
    if (!activeSessionId) return;
    try {
      const hadTurn = await cancel(activeSessionId);
      if (!hadTurn) setAgentStatus(activeSessionId, "ready");
    } catch (e) {
      console.error("Failed to cancel turn:", e);
    }
  };

  const handleInput = () => {
    const el = textareaRef.current;
    if (el) {
      el.style.height = "auto";
      el.style.height = Math.min(el.scrollHeight, 200) + "px";
    }
  };

  return (
    <div className="border-t p-3 shrink-0 min-w-0">
      <div className="flex items-end gap-2 min-w-0">
        <textarea
          ref={textareaRef}
          value={value}
          onChange={(e) => setValue(e.target.value)}
          onKeyDown={handleKeyDown}
          onInput={handleInput}
          placeholder="Type a message... (Enter to send, Shift+Enter for new line)"
          disabled={isBusy || !activeSessionId}
          rows={1}
          className="flex-1 min-w-0 resize-none rounded-md border border-input bg-background px-3 py-2 text-sm placeholder:text-muted-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50 min-h-[36px] max-h-[200px]"
        />
        <Button
          size="icon"
          onClick={isBusy ? handleStop : handleSend}
          disabled={!isBusy && (!value.trim() || !activeSessionId)}
          variant={isBusy ? "destructive" : "default"}
          className="shrink-0"
          title={isBusy ? "停止当前回合" : "发送"}
        >
          {isBusy ? <Square className="h-4 w-4 fill-current" /> : <Send className="h-4 w-4" />}
        </Button>
      </div>
    </div>
  );
}

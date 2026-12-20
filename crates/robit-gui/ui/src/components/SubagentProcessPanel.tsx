import { Bot, Check, ChevronDown, ChevronRight, Loader2, Ban, TimerOff, X } from "lucide-react";
import { memo, useState } from "react";
import type { SubagentTrace } from "@/lib/types";

interface SubagentProcessPanelProps {
  /** 父卡片下的所有子轨迹，key 为 `subagent_id`（由 `store.appendSubagentUpdate` 累积）。 */
  subagents: Record<string, SubagentTrace>;
}

/** 阶段的中文显示名。只是界面 chrome——里程碑正文一律原样显示，见下面的注释。 */
const PHASE_TEXT: Record<string, string> = {
  started: "已启动",
  activity: "执行中",
  completed: "已完成",
  failed: "失败",
  cancelled: "已取消",
  timeout: "超时",
};

function traceIcon(trace: SubagentTrace) {
  if (!trace.done) {
    return <Loader2 className="h-3.5 w-3.5 shrink-0 animate-spin text-blue-500" />;
  }
  switch (trace.phase) {
    case "completed":
      return <Check className="h-3.5 w-3.5 shrink-0 text-green-500" />;
    case "failed":
      return <X className="h-3.5 w-3.5 shrink-0 text-red-500" />;
    case "cancelled":
      return <Ban className="h-3.5 w-3.5 shrink-0 text-orange-500" />;
    case "timeout":
      return <TimerOff className="h-3.5 w-3.5 shrink-0 text-orange-500" />;
    // 上游新增的终态阶段：只说"已结束"，不假装前端认识它（未列出的阶段不会走到这里）
    default:
      return <Check className="h-3.5 w-3.5 shrink-0 text-muted-foreground" />;
  }
}

function clockText(at: number): string {
  return new Date(at).toLocaleTimeString();
}

/**
 * 工具卡片内嵌的"子智能体过程"折叠区（子智能体 RFC §9 M2 的 GUI 项）。
 *
 * 交互照搬 `ThinkingPanel.tsx`：一行 header（图标 + 标题 + 活动指示 + 计数 + Chevron）
 * 加一个可折叠 body。与它的差别只在默认状态——思考过程值得追读所以默认展开，
 * 而一次派发最多带来 20 条里程碑，默认展开会污染对话流，所以**默认折叠**，
 * 只在 header 上用转圈表示"子还在跑"。
 *
 * 里程碑的 `summary` 是 Rust 侧生成的中文文本（构造期已截 200 字符），这里原样渲染：
 * 前端再翻译或改写就成了第二份真相。数量有编译期上限，故不截断、不做虚拟滚动。
 */
function SubagentProcessPanelComponent({ subagents }: SubagentProcessPanelProps) {
  const [expanded, setExpanded] = useState(false);
  const ids = Object.keys(subagents);
  const runningCount = ids.reduce((n, id) => n + (subagents[id].done ? 0 : 1), 0);
  const entryCount = ids.reduce((n, id) => n + subagents[id].entries.length, 0);

  return (
    <div className="mt-2 rounded-lg border border-border/60 bg-muted/30 overflow-hidden">
      {/* Header row */}
      <button
        onClick={() => setExpanded((v) => !v)}
        className="w-full flex items-center gap-2 px-3 py-1.5 text-xs text-muted-foreground hover:text-foreground hover:bg-muted/50 transition-colors"
      >
        <Bot className="h-3.5 w-3.5 shrink-0" />
        <span className="font-medium">子智能体过程</span>
        {runningCount > 0 && (
          <Loader2 className="h-3 w-3 animate-spin shrink-0" />
        )}
        <span className="ml-auto flex items-center gap-1 shrink-0">
          <span className="text-[10px] text-muted-foreground/70">
            {ids.length} 个子 · {entryCount} 条
            {runningCount > 0 && ` · ${runningCount} 个进行中`}
          </span>
          {expanded ? (
            <ChevronDown className="h-3 w-3" />
          ) : (
            <ChevronRight className="h-3 w-3" />
          )}
        </span>
      </button>

      {/* Body：每个子一行组（标签 + 终态标记），下面缩进列里程碑 */}
      {expanded && (
        <div className="px-3 pb-2 max-h-72 overflow-y-auto">
          {ids.map((id) => {
            const trace = subagents[id];
            return (
              <div key={id} className="pt-1.5">
                <div className="flex items-center gap-1.5 text-xs min-w-0">
                  {traceIcon(trace)}
                  <span className="font-medium truncate" title={trace.label}>
                    {trace.label || id}
                  </span>
                  <span className="shrink-0 text-muted-foreground/70">
                    {PHASE_TEXT[trace.phase] ?? trace.phase}
                  </span>
                  <span
                    className="ml-auto shrink-0 font-mono text-[10px] text-muted-foreground/60"
                    title={id}
                  >
                    {id}
                  </span>
                </div>
                <ul className="mt-1 ml-2 border-l border-border/60 pl-2 space-y-0.5">
                  {trace.entries.map((entry, i) => (
                    <li
                      key={i}
                      title={clockText(entry.at)}
                      className="text-[11px] leading-snug break-words text-muted-foreground select-text"
                    >
                      {entry.summary}
                    </li>
                  ))}
                </ul>
              </div>
            );
          })}
        </div>
      )}
    </div>
  );
}

// 默认的浅比较就够：store 每次追加里程碑都会换掉 `subagents` 的引用，
// 引用没变即无新数据（不像 ThinkingPanel 那样需要自定义比较器去忽略外层重渲染）。
export const SubagentProcessPanel = memo(SubagentProcessPanelComponent);

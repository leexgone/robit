import { Bot, Folder, AlarmClock, Gauge } from "lucide-react";
import { useStore } from "@/lib/store";
import { ThemeToggle } from "./ThemeToggle";
import { contextLevel, CONTEXT_WARNING_TEXT, type ConfigInfo, type ContextReport } from "@/lib/types";

/** `/context` 常驻指示器：读 store 里的快照（Agent 每个 step 后写入）。 */
function ContextMeter({ report }: { report: ContextReport }) {
  const level = contextLevel(report);
  const color =
    level === "critical"
      ? "bg-red-500"
      : level === "warning"
      ? "bg-yellow-500"
      : level === "notice"
      ? "bg-primary"
      : "bg-green-500";

  const lines = [
    `模型：${report.model}`,
    report.window_source === "defaulted"
      ? "窗口未配置，按 65,536 估算（分母不可信，占比仅供参考）"
      : `窗口：${report.context_window.toLocaleString("en-US")}`,
    `主数：${report.usage.prompt_tokens.toLocaleString("en-US")} tokens（${report.calibration.kind === "api_anchor" ? "API 校准" : "启发式估算，含安全系数"}）`,
    `输入上限：${report.usage.available_tokens.toLocaleString("en-US")}`,
    `截断阈值：${report.usage.truncation_threshold.toLocaleString("en-US")}（超过即压缩历史）`,
    `对话：${report.conversation.rounds} 轮 / ${report.conversation.messages} 条`,
    `摘要段：${report.conversation.summary_segments}`,
    ...report.warnings.map((w) => `⚠ ${CONTEXT_WARNING_TEXT[w] ?? w}`),
    "",
    "按 /context 查看完整报告",
  ];

  return (
    <span
      className="flex items-center gap-1.5 shrink-0"
      title={lines.join("\n")}
    >
      <Gauge className="h-3.5 w-3.5" />
      <span className="w-12 h-1.5 rounded-full bg-muted overflow-hidden">
        <span
          className={`block h-full ${color}`}
          style={{ width: `${Math.min(report.usage.window_pct * 100, 100)}%` }}
        />
      </span>
      <span className="tabular-nums">{(report.usage.window_pct * 100).toFixed(0)}%</span>
    </span>
  );
}

function formatDisplayPath(path?: string): string {
  if (!path) return "";
  return path.replace(/^\\\\\?\\/, "");
}

function modelName(full: string): string {
  return full.includes("/") ? full.split("/").pop()! : full;
}

function formatModelDisplay(config: ConfigInfo | null | undefined): string {
  if (!config?.model) return "Loading...";
  if (config.image_model) return `${modelName(config.model)} / ${config.image_model}`;
  return modelName(config.model);
}

function formatModelTooltip(config: ConfigInfo | null | undefined): string {
  if (!config?.model) return "";
  if (config.image_model) return `Chat: ${config.model}\nImage: ${config.image_model}`;
  return config.model;
}

function formatListTooltip(label: string, items?: string[]): string {
  if (!items?.length) return `${label}: none`;

  const visibleItems = items.slice(0, 10);
  const hiddenCount = items.length - visibleItems.length;
  const lines = visibleItems.map((item) => `- ${item}`);

  if (hiddenCount > 0) {
    lines.push(`... and ${hiddenCount} more`);
  }

  return `${label} (${items.length}):\n${lines.join("\n")}`;
}

export function StatusBar() {
  const config = useStore((s) => s.config);
  const schedulePanelOpen = useStore((s) => s.schedulePanelOpen);
  const toggleSchedulePanel = useStore((s) => s.toggleSchedulePanel);
  const activeSessionId = useStore((s) => s.activeSessionId);
  const contextStore = useStore((s) => s.context);
  const workingDir = formatDisplayPath(config?.working_dir);
  const toolsTitle = formatListTooltip("Enabled tools", config?.tool_names);
  const skillsTitle = formatListTooltip("Enabled skills", config?.skill_names);
  // 没有快照（会话还没跑过任何一步）时整段省略，而不是显示 0% 误导用户
  const contextReport = activeSessionId ? contextStore[activeSessionId] : undefined;

  return (
    <div className="flex items-center justify-between h-9 px-3 bg-secondary border-b text-xs text-muted-foreground shrink-0 min-w-0">
      <div className="flex items-center gap-3 min-w-0">
        <div className="flex items-center gap-1.5 shrink-0">
          <Bot className="h-3.5 w-3.5" />
          <span className="font-medium text-foreground">
            robit v{config?.version || "0.1.1"}
          </span>
        </div>
        <span className="text-border shrink-0">│</span>
        <span className="truncate max-w-[22vw]" title={formatModelTooltip(config)}>
          {formatModelDisplay(config)}
        </span>
        <span className="text-border shrink-0">│</span>
        <span
          className="shrink-0"
          title={toolsTitle}
        >
          Tools: {config?.tools_enabled || 0}/{config?.tools_total || 0}
        </span>
        <span className="text-border shrink-0 hidden sm:inline">│</span>
        <span
          className="shrink-0 hidden sm:inline"
          title={skillsTitle}
        >
          Skills: {config?.skills_enabled || 0}/{config?.skills_total || 0}
        </span>
        {contextReport && (
          <>
            <span className="text-border shrink-0 hidden sm:inline">│</span>
            <span className="hidden sm:inline">
              <ContextMeter report={contextReport} />
            </span>
          </>
        )}
        <span className="text-border shrink-0">│</span>
        <div className="flex items-center gap-1.5 min-w-0" title={workingDir}>
          <Folder className="h-3.5 w-3.5 shrink-0" />
          <span className="truncate max-w-[40vw]">
            {workingDir || "Loading path..."}
          </span>
        </div>
      </div>
      <div className="flex items-center gap-1.5 shrink-0">
        <button
          className={`p-1 rounded hover:bg-accent transition-colors ${schedulePanelOpen ? "text-primary" : "text-muted-foreground"}`}
          onClick={toggleSchedulePanel}
          title="计划任务管理"
        >
          <AlarmClock className="h-3.5 w-3.5" />
        </button>
        <ThemeToggle />
      </div>
    </div>
  );
}

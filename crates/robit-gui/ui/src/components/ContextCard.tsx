import { contextLevel, CONTEXT_WARNING_TEXT, type ContextReport } from "@/lib/types";

/**
 * `/context` 自省卡片。
 *
 * 数据来自 `get_context` 命令读的 `ContextWatcher` 快照（不是消息流文本），
 * 因此这里的数字与后端 `maybe_truncate()` 眼里的完全同源
 * （见 docs/robit-rfc-context-command.md §3.1）。
 *
 * 只读：展示型组件，无副作用。
 */

const fmt = (n: number) => n.toLocaleString("en-US");
const pc = (v: number) => `${(v * 100).toFixed(1)}%`;

const LEVEL_STYLE: Record<string, { bar: string; text: string; label: string }> = {
  normal: { bar: "bg-green-500", text: "text-green-600 dark:text-green-400", label: "健康" },
  notice: { bar: "bg-primary", text: "text-muted-foreground", label: "正常" },
  warning: { bar: "bg-yellow-500", text: "text-yellow-600 dark:text-yellow-400", label: "接近上限" },
  critical: { bar: "bg-red-500", text: "text-red-600 dark:text-red-400", label: "即将压缩" },
};

function Bucket({ label, tokens, total }: { label: string; tokens: number; total: number }) {
  if (tokens === 0) return null;
  const share = total > 0 ? tokens / total : 0;
  return (
    <div className="flex items-center gap-2 min-w-0">
      <span className="w-16 shrink-0 text-muted-foreground">{label}</span>
      <div className="h-1.5 w-16 shrink-0 rounded-full bg-muted overflow-hidden">
        <div className="h-full bg-primary/70" style={{ width: `${Math.min(share * 100, 100)}%` }} />
      </div>
      <span className="tabular-nums w-14 shrink-0 text-right">{fmt(tokens)}</span>
      <span className="tabular-nums text-muted-foreground w-12 shrink-0 text-right">
        {(share * 100).toFixed(0)}%
      </span>
    </div>
  );
}

export function ContextCard({ report: r }: { report: ContextReport }) {
  const level = contextLevel(r);
  const style = LEVEL_STYLE[level];
  const raw = r.usage.estimated_raw_tokens;

  return (
    <div className="rounded-lg border bg-card text-card-foreground text-xs my-1 w-full min-w-0 overflow-hidden">
      {/* Header */}
      <div className="flex items-center justify-between gap-2 px-3 py-2 border-b bg-muted/40">
        <div className="flex items-center gap-2 min-w-0">
          <span className="font-medium shrink-0">上下文</span>
          <span className="truncate text-muted-foreground">{r.model}</span>
          {r.window_source === "defaulted" && (
            <span
              className="shrink-0 rounded bg-yellow-500/15 text-yellow-700 dark:text-yellow-400 px-1.5 py-0.5"
              title="config.toml 未设置该模型的 context_window，按 65,536 估算——分母不可信时占比也无意义"
            >
              窗口未配置
            </span>
          )}
        </div>
        <span className={`shrink-0 font-medium ${style.text}`}>{style.label}</span>
      </div>

      <div className="p-3 space-y-3">
        {/* 主进度条 */}
        <div>
          <div className="flex items-baseline justify-between mb-1">
            <span className="tabular-nums font-medium text-sm">
              {fmt(r.usage.prompt_tokens)}
              <span className="text-muted-foreground font-normal"> / {fmt(r.context_window)}</span>
            </span>
            <span className={`tabular-nums font-medium ${style.text}`}>{pc(r.usage.window_pct)}</span>
          </div>
          <div className="h-2 w-full rounded-full bg-muted overflow-hidden">
            <div
              className={`h-full transition-all ${style.bar}`}
              style={{ width: `${Math.min(r.usage.window_pct * 100, 100)}%` }}
            />
          </div>
          <div className="mt-1 text-muted-foreground">
            {r.calibration.kind === "api_anchor" ? (
              <span>
                校准值（API 锚 {fmt(r.calibration.prompt_tokens)} @ {r.calibration.snapshot_messages} 条
                {r.calibration.delta_tokens > 0 && ` + 快照后 ${fmt(r.calibration.delta_tokens)}`}）
              </span>
            ) : (
              <span title="启发式估算刻意放大了安全系数，是保守上界而非账单">
                ≈ 估算值（含 {r.calibration.margin.toFixed(1)}× 安全系数）
              </span>
            )}
          </div>
        </div>

        {/* 三个分母：只给一个必然被误读（RFC D4） */}
        <div className="grid grid-cols-3 gap-2 text-center">
          {[
            { k: "窗口", v: r.usage.context_window, p: r.usage.window_pct },
            { k: "输入上限", v: r.usage.available_tokens, p: r.usage.available_pct },
            { k: "截断阈值", v: r.usage.truncation_threshold, p: r.usage.threshold_pct },
          ].map((d) => (
            <div key={d.k} className="rounded border px-2 py-1.5">
              <div className="text-muted-foreground">{d.k}</div>
              <div className="tabular-nums font-medium">{fmt(d.v)}</div>
              <div className="tabular-nums">{pc(d.p)}</div>
            </div>
          ))}
        </div>

        {/* 还能撑多久 */}
        <div className="rounded bg-muted/40 px-2 py-1.5">
          {r.usage.headroom_to_threshold === 0 ? (
            <span className={style.text}>距截断余量 0 —— 已触发，下一步将压缩/丢弃历史</span>
          ) : (
            <span>
              距截断余量 <span className="tabular-nums font-medium">{fmt(r.usage.headroom_to_threshold)}</span> tokens
              {r.usage.est_rounds_remaining !== null && (
                <span className="text-muted-foreground">
                  {" "}≈ {r.usage.est_rounds_remaining} 轮（保守下取整）
                </span>
              )}
            </span>
          )}
        </div>

        {/* 对话统计 */}
        <div className="grid grid-cols-2 gap-x-3 gap-y-1">
          {[
            ["对话轮次", fmt(r.conversation.rounds)],
            ["消息总数", fmt(r.conversation.messages)],
            ["工具调用", `${fmt(r.conversation.tool_calls)}（本回合 ${r.conversation.tool_calls_this_turn}）`],
            ["本回合 step", `${r.conversation.steps_this_turn}/${r.conversation.max_steps}`],
            ["摘要段", `${r.conversation.summary_segments}${r.conversation.has_discard_notice ? " + 丢弃提示" : ""}`],
            [
              "图片",
              `${r.conversation.live_images} 在上下文中${
                r.conversation.downgraded_images > 0
                  ? `（另 ${r.conversation.downgraded_images} 张已降级为文本）`
                  : ""
              }`,
            ],
          ].map(([k, v]) => (
            <div key={k as string} className="flex justify-between gap-2 min-w-0">
              <span className="text-muted-foreground shrink-0">{k}</span>
              <span className="tabular-nums truncate text-right">{v}</span>
            </div>
          ))}
        </div>

        {/* 结构分解（恒等式锚在原始估算上，见模块注释） */}
        <div>
          <div className="text-muted-foreground mb-1">结构分解</div>
          <div className="space-y-1">
            <Bucket label="系统提示" tokens={r.breakdown.system_prompt} total={raw} />
            <Bucket label="用户消息" tokens={r.breakdown.user_text} total={raw} />
            <Bucket label="助手文本" tokens={r.breakdown.assistant_text} total={raw} />
            <Bucket label="工具参数" tokens={r.breakdown.tool_arguments} total={raw} />
            <Bucket label="工具结果" tokens={r.breakdown.tool_results} total={raw} />
            <Bucket label="摘要段" tokens={r.breakdown.summary_segments} total={raw} />
            <Bucket label="图片" tokens={r.breakdown.images} total={raw} />
            <Bucket label="结构开销" tokens={r.breakdown.structure_overhead} total={raw} />
          </div>
          <div className="mt-1 text-muted-foreground" title="分桶按原始估算计占比；主数才是截断逻辑看的数">
            分桶合计 {fmt(raw)}（原始估算）· 主数 {fmt(r.usage.prompt_tokens)}
          </div>
        </div>

        {/* Top-N 归因：这是「谁把上下文撑爆了」的答案 */}
        {r.top_messages.length > 0 && (
          <div>
            <div className="text-muted-foreground mb-1">最大占用</div>
            <div className="space-y-0.5">
              {r.top_messages.slice(0, 5).map((m) => (
                <div key={m.index} className="flex items-baseline gap-2 min-w-0">
                  <span className="tabular-nums text-muted-foreground w-12 shrink-0 truncate" title={`消息 #${m.index}`}>
                    #{m.index}
                  </span>
                  <span className="shrink-0 rounded bg-muted px-1">
                    {m.tool_name ?? m.role}
                    {m.has_image && " 🖼"}
                  </span>
                  <span className="tabular-nums w-14 shrink-0 text-right">{fmt(m.tokens)}</span>
                  <span className="tabular-nums text-muted-foreground w-11 shrink-0 text-right">
                    {(m.share * 100).toFixed(1)}%
                  </span>
                  <span className="truncate text-muted-foreground" title={m.preview}>
                    {m.preview || "(空)"}
                  </span>
                </div>
              ))}
            </div>
          </div>
        )}

        {/* 告警 */}
        {r.warnings.length > 0 ? (
          <div className="space-y-1">
            {r.warnings.map((w) => (
              <div
                key={w}
                className={`rounded px-2 py-1 ${
                  w === "truncation_armed"
                    ? "bg-red-500/10 text-red-600 dark:text-red-400"
                    : "bg-yellow-500/10 text-yellow-700 dark:text-yellow-400"
                }`}
              >
                ⚠ {CONTEXT_WARNING_TEXT[w] ?? w}
              </div>
            ))}
          </div>
        ) : (
          <div className="rounded bg-green-500/10 text-green-700 dark:text-green-400 px-2 py-1">
            ✓ 上下文健康，无告警
          </div>
        )}
      </div>
    </div>
  );
}

//! 上下文自省报告——`/context` 的数据模型、唯一产出点与唯一渲染实现。
//!
//! 设计依据见 `docs/robit-rfc-context-command.md`。三条硬约束：
//!
//! 1. **口径同源**（D3）：`usage.prompt_tokens` 必须等于
//!    [`ContextManager::estimate_context_tokens`] 在同一时刻的返回值。绝不另写
//!    一套估算——否则用户看到 64%、截断逻辑以为 92%，报告反而有害。
//! 2. **分桶恒等式**（§3.4）：`ContextBreakdown` 九个桶之和 === 
//!    `estimate_messages_tokens(messages)`（原始估算，不含安全系数）。差值由
//!    `structure_overhead` 吸收（每条消息 4 tokens 开销 + JSON 骨架），单测强制。
//! 3. **渲染唯一**（D2）：`render()` / `render_compact()` 是 TUI、Bot、web 宿主
//!    共用的唯一实现，前端只读不调度，避免三处渲染分叉。

use async_openai::types::chat::{
    ChatCompletionMessageToolCalls, ChatCompletionRequestMessage,
    ChatCompletionRequestUserMessageContent, ChatCompletionRequestUserMessageContentPart,
};
use serde::Serialize;
use std::sync::{Arc, Mutex};

use super::{
    estimate_message_content_tokens, estimate_messages_tokens, estimate_tokens,
    find_discard_notice_pos, is_discard_notice, is_summary_segment, truncate_str, ContextManager,
};
use crate::event::SessionId;

/// 每张 `image_url` 的扁平 token 估算。与 `estimate_message_content_tokens`
/// 里的既有常量保持同值（context/mod.rs:209 处硬编码 2000）——两处必须一致，
/// 否则 `/context` 的分桶与实际触发截断的估算脱钩。
pub const IMAGE_TOKEN_ESTIMATE: usize = 2000;

/// `downgrade_history_images` 写入的占位标记前缀（整句只能由 [`downgraded_image_note`] 构造）。
/// 报告据此统计「已降级」的历史图片数——这类图片不再计入 live 占用，
/// 用户看到用量突然下降时需要一个解释出口（RFC §9-T2）。
///
/// 这段文本会进模型的请求体，故按 §13-25 口径保持英文；`/context` 里解释它的**界面**文案
/// 仍是中文（那属于 (b) 类，不进模型）。
pub const DOWNGRADED_IMAGE_MARKER: &str = "[History images omitted: ";

/// 组装降级说明整句。**不要**在调用点另写一份：计数是按 [`DOWNGRADED_IMAGE_MARKER`]
/// `find` 之后取紧跟的数字解析的（`count_downgraded_images`），前缀与句子分头演化会让
/// 统计静默归零——数字错了比没数字更坏。
pub fn downgraded_image_note(count: usize) -> String {
    format!(
        "{DOWNGRADED_IMAGE_MARKER}{count} image(s) were sent to the model and are not resent, \
         to keep the request small]"
    )
}

/// `/context` 的展示粒度。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextMode {
    /// 摘要视图（默认，≤10 行）
    Summary,
    /// 完整视图：+ 分桶明细、+ 摘要段列表、+ 生效配置
    Detail,
    /// 原始 JSON（调试 / 宿主取数）
    Json,
}

impl ContextMode {
    /// 解析 `/context <sub>` 的参数部分。`None` = 未识别子命令。
    /// 空串为 Summary（无参等价摘要视图）。
    pub fn parse(arg: &str) -> Option<Self> {
        match arg.trim().to_ascii_lowercase().as_str() {
            "" | "summary" => Some(Self::Summary),
            "detail" | "full" => Some(Self::Detail),
            "json" => Some(Self::Json),
            _ => None,
        }
    }

    /// 供「未识别子命令」提示复用。
    pub const fn usage() -> &'static str {
        "/context [summary|detail|json]"
    }

    /// 稳定的小写标签，供 wire（`UiEvent` / `WebEvent`）以字符串携带。
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Summary => "summary",
            Self::Detail => "detail",
            Self::Json => "json",
        }
    }
}

// ============================================================================
// 报告数据模型
// ============================================================================

/// `context_window` 是配置值还是缺省值。分母不可信时报告整体不可信，
/// 必须显式暴露（RFC §9-T10）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowSource {
    Configured,
    /// 未配置 `context_window`，按 65,536 估算
    Defaulted,
}

/// `/context` 的机器可读快照。只读、可序列化、可跨 wire 演进。
///
/// `#[non_exhaustive]` + `Serialize` 让宿主按字段名消费 JSON 即可，
/// 后续加字段不破坏下游编译（GUI 直接透传 `serde_json::Value`）。
#[derive(Debug, Clone, Serialize)]
#[non_exhaustive]
pub struct ContextReport {
    // ── 元信息 ────────────────────────────────────────────────
    pub session_id: SessionId,
    /// Unix 毫秒（UTC）。宿主据此判断快照新鲜度。
    pub generated_at: i64,
    pub model: String,
    pub context_window: usize,
    pub window_source: WindowSource,

    // ── 用量（headline）──────────────────────────────────────
    pub usage: ContextUsage,
    // ── 对话统计 ─────────────────────────────────────────────
    pub conversation: ConversationStats,
    // ── 结构分解（恒等式见模块头 §2）─────────────────────────
    pub breakdown: ContextBreakdown,
    // ── 归因：占用最大的若干条消息 ────────────────────────────
    pub top_messages: Vec<MessageStat>,
    // ── 压缩/截断状态 ────────────────────────────────────────
    pub compression: CompressionState,
    // ── 生效配置（只列影响上下文体积的项）────────────────────
    pub limits: ContextLimits,
    // ── 估算可信度 ───────────────────────────────────────────
    pub calibration: Calibration,
    // ── 已算好的告警（渲染层不再自己比阈值，见 D9/§8）────────
    pub warnings: Vec<ContextWarning>,
}

/// 展示时按最大宽度取 Top-N；`Detail` 模式取满。
pub const TOP_MESSAGE_LIMIT: usize = 8;

#[derive(Debug, Clone, Serialize)]
#[non_exhaustive]
pub struct ContextUsage {
    /// 主口径（D9）：下一次调用的 prompt tokens，= `estimate_context_tokens()`
    pub prompt_tokens: usize,
    /// 原始启发式估算总量（不含安全系数）。分桶恒等式的锚。
    pub estimated_raw_tokens: usize,
    /// `estimated_raw_tokens × token_safety_margin`：启发式安全上界
    pub heuristic_upper_bound: usize,
    pub context_window: usize,
    /// 三个分母 + 三个百分比（D4：只给一个必然被误读）
    pub window_pct: f32,
    pub available_tokens: usize,
    pub available_pct: f32,
    pub truncation_threshold: usize,
    pub threshold_pct: f32,
    /// 距截断触发还剩多少 tokens（已触发为 0）
    pub headroom_to_threshold: usize,
    /// 为响应预留：`window × reserve_ratio`
    pub output_reserve_tokens: usize,
    pub model_max_output_tokens: Option<usize>,
    /// 按平均轮次体积折算的预计剩余轮数；**保守下取整**，数据不足为 None
    pub est_rounds_remaining: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
#[non_exhaustive]
pub struct ConversationStats {
    /// 轮次口径（D5）：非摘要段、非丢弃提示的 user 消息数，
    /// 与 `try_new_segment` 眼里的「轮」是同一个东西。
    pub rounds: usize,
    pub messages: usize,
    pub system_messages: usize,
    /// 摘要段与丢弃提示也是 `User` 变体，故
    /// `user_messages ≥ rounds + summary_segments + discard_notice`。
    pub user_messages: usize,
    pub assistant_messages: usize,
    pub tool_messages: usize,
    pub tool_calls: usize,
    /// 仍以 `image_url` 形态存在、会被真正发送的图片
    pub live_images: usize,
    /// 已被 `downgrade_history_images` 降级为文本占位的历史图片
    pub downgraded_images: usize,
    pub summary_segments: usize,
    pub has_discard_notice: bool,
    /// 本回合已消耗的 agent step
    pub steps_this_turn: usize,
    /// 单回合步数上限，来自 `[app] max_steps`（未配置时 20）。
    /// 与 `Agent` 的闸门同源，配置改完报告和实际行为不会两边说话。
    pub max_steps: usize,
    pub tool_calls_this_turn: usize,
}

/// 九个互斥桶，相加 === `usage.estimated_raw_tokens`。
#[derive(Debug, Clone, Default, Serialize)]
#[non_exhaustive]
pub struct ContextBreakdown {
    pub system_prompt: usize,
    pub user_text: usize,
    pub assistant_text: usize,
    pub tool_arguments: usize,
    pub tool_results: usize,
    pub summary_segments: usize,
    pub discard_notice: usize,
    pub images: usize,
    /// 吸收「每条 4 tokens + JSON 骨架」残差，保证恒等式成立
    pub structure_overhead: usize,
}

impl ContextBreakdown {
    /// 除 `structure_overhead` 外的分量之和（恒等式校验用）。
    pub fn components_sum(&self) -> usize {
        self.system_prompt
            + self.user_text
            + self.assistant_text
            + self.tool_arguments
            + self.tool_results
            + self.summary_segments
            + self.discard_notice
            + self.images
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRoleKind {
    System,
    User,
    Assistant,
    Tool,
    SummarySegment,
    DiscardNotice,
}

impl MessageRoleKind {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
            Self::SummarySegment => "summary",
            Self::DiscardNotice => "discard",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct MessageStat {
    pub index: usize,
    pub role: MessageRoleKind,
    /// 该条消息在窗口里的实际成本（含每条 4 tokens 开销）
    pub tokens: usize,
    /// 占 `estimated_raw_tokens` 的比例（0..1）
    pub share: f32,
    /// 首个非空行，字符边界安全截断至 80 chars
    pub preview: String,
    pub tool_name: Option<String>,
    pub has_image: bool,
}

#[derive(Debug, Clone, Serialize)]
#[non_exhaustive]
pub struct CompressionState {
    pub enabled: bool,
    pub progressive: bool,
    pub compression_token_threshold: usize,
    pub rounds_per_summary: usize,
    pub max_summary_segments: usize,
    pub merge_count: usize,
    pub max_merges_per_segment: usize,
    pub min_keep_rounds: usize,
    pub segments: Vec<SegmentStat>,
    /// 本会话累计压缩/截断次数；宿主未接线计数时为 None（P1 填充）
    pub compressions_this_session: Option<usize>,
    pub truncations_this_session: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SegmentStat {
    pub index: usize,
    pub merge_level: usize,
    pub tokens: usize,
    pub preview: String,
}

#[derive(Debug, Clone, Serialize)]
#[non_exhaustive]
pub struct ContextLimits {
    pub reserve_ratio: f32,
    pub truncation_ratio: f32,
    pub token_safety_margin: f32,
    pub max_output_lines: usize,
    pub max_output_bytes: usize,
    pub max_tool_calls_per_turn: usize,
    pub max_image_dimension: u32,
}

/// 估算可信度。heuristic 态的数字是**安全上界**（故意放大 `margin` 倍），
/// 不是账单——渲染层必须带 `≈` 与说明，否则用户会误解（§3.1）。
///
/// 用内部标签（`{"kind":"heuristic",…}`）而非默认的外部标签，宿主按字段名
/// 取数时不必先判一层变体名；与 `ContextWarning` 等单元变体（直接序列化成
/// 字符串）的区别在 `render_json_is_valid_object` 里有 golden 断言。
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Calibration {
    /// API `usage.prompt_tokens` 精确锚有效
    ApiAnchor {
        prompt_tokens: u32,
        snapshot_messages: usize,
        /// 快照之后新增消息的估算增量
        delta_tokens: usize,
    },
    /// 全量启发式（首帧前 / 校准已失效）
    Heuristic { margin: f32 },
}

impl Calibration {
    pub const fn is_calibrated(&self) -> bool {
        matches!(self, Self::ApiAnchor { .. })
    }

    /// 「校准 / 估算」标签，供日志与渲染共用。
    pub const fn label(&self) -> &'static str {
        match self {
            Self::ApiAnchor { .. } => "校准",
            Self::Heuristic { .. } => "估算",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextWarning {
    /// 已超过 `truncation_threshold`：下一步就会砍历史
    TruncationArmed,
    /// 达 threshold 的 85%–100%
    ApproachingTruncation,
    /// 校准失效，数字为启发式上界
    CalibrationStale,
    /// 摘要段数已达 `max_summary_segments`
    SummarySegmentsFull,
    /// 更早的历史已被丢弃（discard notice 在场）
    HistoryDiscarded,
    /// system prompt 占比异常重（> 15% 窗口）
    SystemPromptHeavy,
    /// live 图片较多
    ManyLiveImages,
}

impl ContextWarning {
    /// 中文文案（D11：render 输出以中文为主，字段名保持英文 snake_case）。
    pub const fn message(&self) -> &'static str {
        match self {
            Self::TruncationArmed => "已达截断阈值：下一步将压缩/丢弃历史",
            Self::ApproachingTruncation => "接近截断阈值：下一次工具结果可能触发压缩",
            Self::CalibrationStale => "无 API 校准：数字为含安全系数的估算上界",
            Self::SummarySegmentsFull => "摘要段已达上限：继续增长将合并或丢弃最旧段",
            Self::HistoryDiscarded => "更早的历史已被丢弃（不可恢复）",
            Self::SystemPromptHeavy => "系统提示词占比偏高，建议精简技能/记忆注入",
            Self::ManyLiveImages => "多张图片仍在上下文中，将随每次请求重复发送",
        }
    }

    pub const fn is_critical(&self) -> bool {
        matches!(self, Self::TruncationArmed)
    }
}

/// 告警分级（§8）：渲染层只消费等级，不自己比大小。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WarnLevel {
    Normal,
    Notice,
    Warning,
    Critical,
}

impl WarnLevel {
    pub const fn symbol(&self) -> &'static str {
        match self {
            Self::Normal => "",
            Self::Notice => "",
            Self::Warning => "⚠",
            Self::Critical => "⚠",
        }
    }
}

/// `build_report` 的宿主侧输入：只有 Agent 才知道的运行期信息。
///
/// 窗口来源不在这里——它是 `ContextManager` 的固有属性（`max_tokens` 怎么来的），
/// 由 `build_report` 自行读取，避免调用方传错。
#[derive(Debug, Clone)]
pub struct ReportMeta<'a> {
    pub session_id: SessionId,
    pub model: &'a str,
    pub model_max_output_tokens: Option<usize>,
    pub steps_this_turn: usize,
    pub max_steps: usize,
    pub tool_calls_this_turn: usize,
    pub compressions_this_session: Option<usize>,
    pub truncations_this_session: Option<usize>,
    /// 报告生成时刻（Unix 毫秒，UTC）
    pub generated_at: i64,
}

// ============================================================================
// 产出点：全仓库唯一的报告计算
// ============================================================================

/// 分桶累加器（内部）。
struct BucketAcc {
    b: ContextBreakdown,
    live_images: usize,
    downgraded_images: usize,
    rounds: usize,
    system_messages: usize,
    user_messages: usize,
    assistant_messages: usize,
    tool_messages: usize,
    tool_calls: usize,
    stats: Vec<MessageStat>,
}

impl BucketAcc {
    fn new() -> Self {
        Self {
            b: ContextBreakdown::default(),
            live_images: 0,
            downgraded_images: 0,
            rounds: 0,
            system_messages: 0,
            user_messages: 0,
            assistant_messages: 0,
            tool_messages: 0,
            tool_calls: 0,
            stats: Vec::new(),
        }
    }
}

impl ContextManager {
    /// 生成一份上下文自省报告。**全仓库唯一产出点**（D2）。
    ///
    /// 主口径复用 [`Self::estimate_context_tokens`]，因此报告里的占比与
    /// `maybe_truncate` 的触发判断看到的是同一个数字（D3）。
    pub fn build_report(
        &self,
        messages: &[ChatCompletionRequestMessage],
        last_known_prompt_tokens: Option<u32>,
        snapshot_message_count: usize,
        meta: &ReportMeta,
    ) -> ContextReport {
        let prompt_tokens =
            self.estimate_context_tokens(messages, last_known_prompt_tokens, snapshot_message_count);
        let estimated_raw_tokens = estimate_messages_tokens(messages);

        // ── 逐条、逐分量分桶 ──────────────────────────────────
        let mut acc = BucketAcc::new();
        for (i, msg) in messages.iter().enumerate() {
            let kind = classify(msg);
            let msg_tokens = 4 + estimate_message_content_tokens(msg);
            let mut has_image = false;
            let mut tool_name: Option<String> = None;
            let mut preview = String::new();

            match msg {
                ChatCompletionRequestMessage::System(s) => {
                    acc.system_messages += 1;
                    acc.b.system_prompt += estimate_tokens(&content_to_text(&s.content));
                    preview = first_line(&content_to_text(&s.content));
                }
                ChatCompletionRequestMessage::User(u) => {
                    acc.user_messages += 1;
                    // 轮次口径（D5）：摘要段与丢弃提示不算「轮」
                    if !is_summary_segment(msg) && !is_discard_notice(msg) {
                        acc.rounds += 1;
                    }
                    match &u.content {
                        ChatCompletionRequestUserMessageContent::Array(parts) => {
                            let mut text = String::new();
                            for part in parts {
                                match part {
                                    ChatCompletionRequestUserMessageContentPart::Text(t) => {
                                        acc.b.user_text += estimate_tokens(&t.text);
                                        if text.is_empty() {
                                            text = t.text.clone();
                                        }
                                    }
                                    ChatCompletionRequestUserMessageContentPart::ImageUrl(_) => {
                                        acc.b.images += IMAGE_TOKEN_ESTIMATE;
                                        acc.live_images += 1;
                                        has_image = true;
                                    }
                                    _ => {}
                                }
                            }
                            preview = first_line(&text);
                        }
                        ChatCompletionRequestUserMessageContent::Text(t) => {
                            let est = estimate_tokens(t);
                            if is_discard_notice(msg) {
                                acc.b.discard_notice += est;
                            } else if is_summary_segment(msg) {
                                acc.b.summary_segments += est;
                            } else {
                                acc.b.user_text += est;
                            }
                            acc.downgraded_images += count_downgraded_images(t);
                            preview = first_line(t);
                        }
                    }
                }
                ChatCompletionRequestMessage::Assistant(a) => {
                    acc.assistant_messages += 1;
                    if let Some(content) = &a.content {
                        let text = content_to_text(content);
                        acc.b.assistant_text += estimate_tokens(&text);
                        preview = first_line(&text);
                    }
                    if let Some(calls) = &a.tool_calls {
                        for call in calls {
                            if let ChatCompletionMessageToolCalls::Function(f) = call {
                                acc.tool_calls += 1;
                                acc.b.tool_arguments += estimate_tokens(&f.function.arguments);
                                if tool_name.is_none() {
                                    tool_name = Some(f.function.name.clone());
                                }
                                if preview.is_empty() {
                                    preview = first_line(&format!(
                                        "{} {}",
                                        f.function.name,
                                        f.function.arguments
                                    ));
                                }
                            }
                        }
                    }
                }
                ChatCompletionRequestMessage::Tool(t) => {
                    acc.tool_messages += 1;
                    let text = content_to_text(&t.content);
                    acc.b.tool_results += estimate_tokens(&text);
                    preview = first_line(&text);
                }
                _ => {}
            }

            acc.stats.push(MessageStat {
                index: i,
                role: kind,
                tokens: msg_tokens,
                share: 0.0, // 求和完成后回填
                preview: truncate_str(&preview, 80),
                tool_name,
                has_image,
            });
        }

        // 摘要段计数（复用 mod.rs 的识别函数，避免第二套判定）
        let segments: Vec<SegmentStat> = messages
            .iter()
            .enumerate()
            .filter(|(_, m)| is_summary_segment(m))
            .map(|(i, m)| SegmentStat {
                index: i,
                merge_level: super::get_merge_level(m),
                tokens: 4 + estimate_message_content_tokens(m),
                preview: truncate_str(&first_line(&user_text_of(m)), 60),
            })
            .collect();

        // ── 恒等式闭合 ────────────────────────────────────────
        let components = acc.b.components_sum();
        // JSON 骨架 + 每条 4 tokens 的残差。理论上非负（序列化只会比纯文本更长）；
        // 若因估算函数变化出现负值，saturating 后断言会暴露，不会静默漂移。
        debug_assert!(
            components <= estimated_raw_tokens,
            "breakdown components ({}) exceeded estimate_messages_tokens ({})",
            components,
            estimated_raw_tokens
        );
        acc.b.structure_overhead = estimated_raw_tokens.saturating_sub(components);

        let denom = estimated_raw_tokens.max(1);
        for stat in acc.stats.iter_mut() {
            stat.share = stat.tokens as f32 / denom as f32;
        }
        let mut top_messages = std::mem::take(&mut acc.stats);
        top_messages.sort_by_key(|s| std::cmp::Reverse(s.tokens));
        top_messages.truncate(TOP_MESSAGE_LIMIT);

        // ── 三个分母（D4）────────────────────────────────────
        let threshold = self.truncation_threshold();
        let available = self.available_tokens();
        let output_reserve = self.max_tokens.saturating_sub(available);
        let headroom = threshold.saturating_sub(prompt_tokens);
        let has_discard = find_discard_notice_pos(messages).is_some();

        let est_rounds_remaining = estimate_rounds_remaining(
            acc.rounds,
            estimated_raw_tokens.saturating_sub(acc.b.system_prompt),
            headroom,
        );

        let calibration = match last_known_prompt_tokens {
            Some(known) if messages.len() >= snapshot_message_count => Calibration::ApiAnchor {
                prompt_tokens: known,
                snapshot_messages: snapshot_message_count,
                delta_tokens: prompt_tokens.saturating_sub(known as usize),
            },
            _ => Calibration::Heuristic {
                margin: self.token_safety_margin,
            },
        };

        let warnings = build_warnings(
            prompt_tokens,
            threshold,
            &calibration,
            segments.len(),
            self.max_summary_segments,
            has_discard,
            acc.b.system_prompt,
            self.max_tokens,
            acc.live_images,
        );

        ContextReport {
            session_id: meta.session_id.clone(),
            generated_at: meta.generated_at,
            model: meta.model.to_string(),
            context_window: self.max_tokens,
            window_source: self.window_source,
            usage: ContextUsage {
                prompt_tokens,
                estimated_raw_tokens,
                heuristic_upper_bound: (estimated_raw_tokens as f32
                    * self.token_safety_margin)
                    .ceil() as usize,
                context_window: self.max_tokens,
                window_pct: prompt_tokens as f32 / self.max_tokens.max(1) as f32,
                available_tokens: available,
                available_pct: prompt_tokens as f32 / available.max(1) as f32,
                truncation_threshold: threshold,
                threshold_pct: prompt_tokens as f32 / threshold.max(1) as f32,
                headroom_to_threshold: headroom,
                output_reserve_tokens: output_reserve,
                model_max_output_tokens: meta.model_max_output_tokens,
                est_rounds_remaining,
            },
            conversation: ConversationStats {
                rounds: acc.rounds,
                messages: messages.len(),
                system_messages: acc.system_messages,
                user_messages: acc.user_messages,
                assistant_messages: acc.assistant_messages,
                tool_messages: acc.tool_messages,
                tool_calls: acc.tool_calls,
                live_images: acc.live_images,
                downgraded_images: acc.downgraded_images,
                summary_segments: segments.len(),
                has_discard_notice: has_discard,
                steps_this_turn: meta.steps_this_turn,
                max_steps: meta.max_steps,
                tool_calls_this_turn: meta.tool_calls_this_turn,
            },
            breakdown: acc.b,
            top_messages,
            compression: CompressionState {
                enabled: self.compression_enabled,
                progressive: self.progressive_compression,
                compression_token_threshold: self.compression_token_threshold,
                rounds_per_summary: self.rounds_per_summary,
                max_summary_segments: self.max_summary_segments,
                merge_count: self.merge_count,
                max_merges_per_segment: self.max_merges_per_segment,
                min_keep_rounds: self.min_keep_rounds,
                segments,
                compressions_this_session: meta.compressions_this_session,
                truncations_this_session: meta.truncations_this_session,
            },
            limits: ContextLimits {
                reserve_ratio: self.reserve_ratio,
                truncation_ratio: self.truncation_ratio,
                token_safety_margin: self.token_safety_margin,
                max_output_lines: self.max_output_lines,
                max_output_bytes: self.max_output_bytes,
                max_tool_calls_per_turn: self.max_tool_calls_per_turn,
                max_image_dimension: self.max_image_dimension,
            },
            calibration,
            warnings,
        }
    }
}

// ============================================================================
// 辅助函数
// ============================================================================

/// 消息分类。判定顺序与压缩逻辑一致：先丢弃提示，再摘要段（含 legacy 公告）。
fn classify(msg: &ChatCompletionRequestMessage) -> MessageRoleKind {
    use async_openai::types::chat::ChatCompletionRequestMessage as M;
    match msg {
        M::System(_) => MessageRoleKind::System,
        M::User(_) => {
            if is_discard_notice(msg) {
                MessageRoleKind::DiscardNotice
            } else if is_summary_segment(msg) {
                MessageRoleKind::SummarySegment
            } else {
                MessageRoleKind::User
            }
        }
        M::Assistant(_) => MessageRoleKind::Assistant,
        M::Tool(_) => MessageRoleKind::Tool,
        _ => MessageRoleKind::User,
    }
}

/// 把各角色的 content 抽成纯文本。沿用 `format_removed_messages_as_transcript`
/// 的既有习惯（JSON 序列化后剥引号），不引入新的序列化路径。
fn content_to_text<T: Serialize>(content: &T) -> String {
    match serde_json::to_string(content) {
        Ok(json) => json.trim_matches('"').replace("\\n", "\n"),
        Err(_) => String::new(),
    }
}

/// user 消息的文本内容（多模态取文本部分拼接）。
fn user_text_of(msg: &ChatCompletionRequestMessage) -> String {
    let ChatCompletionRequestMessage::User(u) = msg else {
        return String::new();
    };
    match &u.content {
        ChatCompletionRequestUserMessageContent::Text(t) => t.clone(),
        ChatCompletionRequestUserMessageContent::Array(parts) => parts
            .iter()
            .filter_map(|p| match p {
                ChatCompletionRequestUserMessageContentPart::Text(t) => Some(t.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(" "),
    }
}

/// 首个非空行，用于预览。
fn first_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .to_string()
}

/// 统计已降级图片数：解析 `DOWNGRADED_IMAGE_MARKER` 后的数字。
/// 同一条消息可能含多张图片，故累加而非计数出现次数。
fn count_downgraded_images(text: &str) -> usize {
    let mut total = 0usize;
    let mut rest = text;
    while let Some(pos) = rest.find(DOWNGRADED_IMAGE_MARKER) {
        let after = &rest[pos + DOWNGRADED_IMAGE_MARKER.len()..];
        let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
        if let Ok(n) = digits.parse::<usize>() {
            total += n;
        }
        rest = after;
    }
    total
}

/// 平均轮次体积折算剩余轮数。保守下取整；轮次为 0 或余量为 0 时给 None/0。
fn estimate_rounds_remaining(rounds: usize, history_tokens: usize, headroom: usize) -> Option<usize> {
    if rounds == 0 || history_tokens == 0 {
        return None;
    }
    let per_round = (history_tokens / rounds).max(1);
    Some(headroom / per_round)
}

/// 集中计算告警（§8：渲染层不自己比阈值）。
#[allow(clippy::too_many_arguments)]
fn build_warnings(
    prompt_tokens: usize,
    threshold: usize,
    calibration: &Calibration,
    segments: usize,
    max_segments: usize,
    has_discard: bool,
    system_prompt: usize,
    context_window: usize,
    live_images: usize,
) -> Vec<ContextWarning> {
    let mut w = Vec::new();
    if prompt_tokens >= threshold {
        w.push(ContextWarning::TruncationArmed);
    } else if threshold > 0 && prompt_tokens * 100 >= threshold * 85 {
        w.push(ContextWarning::ApproachingTruncation);
    }
    if !calibration.is_calibrated() {
        w.push(ContextWarning::CalibrationStale);
    }
    if max_segments > 0 && segments >= max_segments {
        w.push(ContextWarning::SummarySegmentsFull);
    }
    if has_discard {
        w.push(ContextWarning::HistoryDiscarded);
    }
    if context_window > 0 && system_prompt * 100 >= context_window * 15 {
        w.push(ContextWarning::SystemPromptHeavy);
    }
    if live_images >= 3 {
        w.push(ContextWarning::ManyLiveImages);
    }
    w
}

impl ContextReport {
    /// 告警分级（§8）：以 `threshold_pct` 为主轴。
    pub fn level(&self) -> WarnLevel {
        let pct = self.usage.threshold_pct;
        if pct >= 1.0 {
            WarnLevel::Critical
        } else if pct >= 0.85 {
            WarnLevel::Warning
        } else if pct >= 0.60 {
            WarnLevel::Notice
        } else {
            WarnLevel::Normal
        }
    }

    /// 20 格 Unicode 进度条（按窗口占比）。
    pub fn render_bar(&self, width: usize) -> String {
        let ratio = self.usage.window_pct.clamp(0.0, 1.0) as f64;
        let filled = (ratio * width as f64).round() as usize;
        let mut s = String::with_capacity(width);
        for i in 0..width {
            s.push(if i < filled { '█' } else { '░' });
        }
        s
    }

    /// 数字可信度标注（§3.1）：估算态必须带 `≈` 与安全系数说明，
    /// 不能把保守上界伪装成账单值。
    fn accuracy_tag(&self) -> String {
        match &self.calibration {
            Calibration::ApiAnchor {
                delta_tokens,
                snapshot_messages,
                ..
            } => {
                if *delta_tokens > 0 {
                    format!(
                        "校准值（快照 {} 条 + 新增 ≈{}）",
                        snapshot_messages,
                        format_thousands(*delta_tokens)
                    )
                } else {
                    "校准值（API prompt_tokens）".to_string()
                }
            }
            Calibration::Heuristic { margin } => {
                format!("≈ 估算值（含 {:.1}× 安全系数）", margin)
            }
        }
    }

    /// 单行紧凑摘要：状态栏常驻指示器用。形如 `ctx 64.6% 42.3k/65.5k ⚠`。
    pub fn render_compact(&self) -> String {
        let mark = match self.level() {
            WarnLevel::Normal | WarnLevel::Notice => "",
            WarnLevel::Warning | WarnLevel::Critical => " ⚠",
        };
        format!(
            "ctx {} {}/{}{}",
            pct(self.usage.window_pct),
            fmt_k(self.usage.prompt_tokens),
            fmt_k(self.context_window),
            mark
        )
    }

    /// 多行报告（D11：中文为主）。`Json` 模式请直接用 `to_json_string()`。
    pub fn render(&self, mode: ContextMode) -> String {
        match mode {
            ContextMode::Json => self.to_json_string(),
            ContextMode::Summary => self.render_at(Verbosity::Summary),
            ContextMode::Detail => self.render_at(Verbosity::Detail),
        }
    }

    fn render_at(&self, v: Verbosity) -> String {
        let u = &self.usage;
        let c = &self.conversation;
        let mut out = String::new();

        // ── 标题行 ──────────────────────────────────────────
        let window_note = match self.window_source {
            WindowSource::Configured => "配置值",
            WindowSource::Defaulted => "未配置，按缺省",
        };
        out.push_str(&format!(
            "上下文 · {}   窗口 {}（{}）\n\n",
            self.model,
            format_thousands(u.context_window),
            window_note
        ));

        // ── 进度条与主数 ─────────────────────────────────────
        out.push_str(&format!(
            "  {}  {} / {}   {}   {}\n",
            self.render_bar(22),
            format_thousands(u.prompt_tokens),
            format_thousands(u.context_window),
            pct(u.window_pct),
            self.accuracy_tag()
        ));
        out.push_str(&format!(
            "  输入硬上限 {} ({:.0}%)  → 已用 {}\n",
            format_thousands(u.available_tokens),
            (1.0 - self.limits.reserve_ratio) * 100.0,
            pct(u.available_pct)
        ));
        out.push_str(&format!(
            "  截断阈值   {} ({:.0}%)  → 已达 {}{}\n\n",
            format_thousands(u.truncation_threshold),
            self.limits.truncation_ratio * 100.0,
            pct(u.threshold_pct),
            level_mark(self.level())
        ));

        // ── 还能撑多久 ───────────────────────────────────────
        match u.est_rounds_remaining {
            Some(n) if u.headroom_to_threshold > 0 => out.push_str(&format!(
                "距截断余量  {} tokens  ≈ {} 轮（平均 {}/轮）\n\n",
                format_thousands(u.headroom_to_threshold),
                n,
                format_thousands(round_tokens(c.rounds, u.estimated_raw_tokens, self.breakdown.system_prompt))
            )),
            _ if u.headroom_to_threshold == 0 => {
                out.push_str("距截断余量  0 tokens —— 已触发，下一步将压缩/丢弃历史\n\n")
            }
            _ => {}
        }

        // ── 对话统计 ─────────────────────────────────────────
        out.push_str(&format!(
            "对话  {} 轮 │ {} 条（system {} / user {} / assistant {} / tool {}）│ 工具调用 {}\n",
            c.rounds,
            c.messages,
            c.system_messages,
            c.user_messages,
            c.assistant_messages,
            c.tool_messages,
            c.tool_calls
        ));
        out.push_str(&format!(
            "      本回合 step {}/{} │ 工具调用 {}\n",
            c.steps_this_turn, c.max_steps, c.tool_calls_this_turn
        ));
        out.push_str(&format!(
            "      摘要段 {}（丢弃提示 {}）│ live 图片 {}（另有 {} 张已降级为文本占位）\n\n",
            c.summary_segments,
            if c.has_discard_notice { "有" } else { "无" },
            c.live_images,
            c.downgraded_images
        ));

        if v == Verbosity::Detail {
            // ── 分桶明细 ─────────────────────────────────────
            let b = &self.breakdown;
            let total = u.estimated_raw_tokens.max(1);
            out.push_str("分解  ");
            out.push_str(&bucket_line("system", b.system_prompt, total));
            out.push_str(&bucket_line("user", b.user_text, total));
            out.push_str(&bucket_line("assistant", b.assistant_text, total));
            out.push_str(&bucket_line("工具调用", b.tool_arguments, total));
            out.push_str(&bucket_line("工具结果", b.tool_results, total));
            out.push_str(&bucket_line("摘要段", b.summary_segments, total));
            out.push_str(&bucket_line("图片", b.images, total));
            out.push_str(&bucket_line("结构开销", b.structure_overhead, total));
            let sum = b.components_sum() + b.structure_overhead;
            // 分桶恒等式锚在「原始估算」上，主数锚在「校准值」上（D9），
            // 两者本就允许不等——必须把为什么不等写出来，否则读者以为算错了。
            let anchor_tag = match &self.calibration {
                Calibration::ApiAnchor {
                    prompt_tokens,
                    snapshot_messages,
                    delta_tokens,
                } => format!(
                    "主数 {}（校准锚 {} @ {} 条 + 快照后增量 {}）",
                    format_thousands(u.prompt_tokens),
                    format_thousands(*prompt_tokens as usize),
                    snapshot_messages,
                    format_thousands(*delta_tokens)
                ),
                Calibration::Heuristic { margin } => format!(
                    "主数 {}（原始估算 × {:.1}）",
                    format_thousands(u.prompt_tokens),
                    margin
                ),
            };
            out.push_str(&format!(
                "\n      ── 合计 {} {} │ {}",
                format_thousands(sum),
                if sum == u.estimated_raw_tokens { "✓ 自洽" } else { "✗ 偏差" },
                anchor_tag
            ));
            out.push_str(
                "\n      分桶按原始估算计占比；主数才是截断逻辑看的数（两者口径见模块头）\n\n",
            );

            // ── Top-N 归因 ───────────────────────────────────
            if !self.top_messages.is_empty() {
                out.push_str("Top 占用  ");
                for (i, m) in self.top_messages.iter().take(5).enumerate() {
                    if i > 0 {
                        out.push_str("\n          ");
                    }
                    let who = match &m.tool_name {
                        Some(t) => format!("{} {}", m.role.as_str(), t),
                        None => m.role.as_str().to_string(),
                    };
                    // 带图的消息必须标出来：它的 2,000 tokens 是扁平估算，
                    // 与文本桶不同源，不标注会被当成「这条文字很长」。
                    let who = if m.has_image { format!("{} 🖼", who) } else { who };
                    out.push_str(&format!(
                        "#{} {:<16} {:>7}  {:>5.1}%  {}",
                        m.index,
                        who,
                        format_thousands(m.tokens),
                        m.share * 100.0,
                        if m.preview.is_empty() { "(空)" } else { m.preview.as_str() }
                    ));
                }
                out.push('\n');
            }

            // ── 摘要段列表 ───────────────────────────────────
            if !self.compression.segments.is_empty() {
                out.push_str("摘要段  ");
                for (i, s) in self.compression.segments.iter().enumerate() {
                    if i > 0 {
                        out.push_str("\n          ");
                    }
                    out.push_str(&format!(
                        "#{} m{} {:>7}  {}",
                        s.index,
                        s.merge_level,
                        format_thousands(s.tokens),
                        if s.preview.is_empty() { "(空)" } else { s.preview.as_str() }
                    ));
                }
                out.push('\n');
            }

            // ── 压缩与限制 ───────────────────────────────────
            let cp = &self.compression;
            out.push_str(&format!(
                "\n压缩  {} │ 每段 {} 轮 │ 段上限 {}（当前 {}）│ 合并 {} 次/段上限 {}\n",
                if cp.enabled {
                    if cp.progressive { "渐进式 开" } else { "单层压缩 开" }
                } else {
                    "关闭"
                },
                cp.rounds_per_summary,
                cp.max_summary_segments,
                self.compression.segments.len(),
                cp.merge_count,
                cp.max_merges_per_segment
            ));
            if let (Some(x), Some(y)) = (cp.compressions_this_session, cp.truncations_this_session) {
                out.push_str(&format!(
                    "      本会话已压缩 {} 次 │ 截断 {} 次\n",
                    x, y
                ));
            }
            let l = &self.limits;
            out.push_str(&format!(
                "限制  单次输出 {} 行 / {} 字节 │ 单轮工具调用 ≤{} │ 图片最大边长 {}px │ 安全系数 {:.1}×\n",
                l.max_output_lines,
                format_thousands(l.max_output_bytes),
                l.max_tool_calls_per_turn,
                l.max_image_dimension,
                l.token_safety_margin
            ));
            out.push('\n');
        } else {
            // Summary 模式只给压缩一行概览
            let cp = &self.compression;
            out.push_str(&format!(
                "压缩  {} │ 摘要段 {}/{} │ 每段 {} 轮\n\n",
                if cp.enabled { "开" } else { "关" },
                cp.segments.len(),
                cp.max_summary_segments,
                cp.rounds_per_summary
            ));
        }

        // ── 告警 ─────────────────────────────────────────────
        for w in &self.warnings {
            out.push_str(&format!("⚠ {}\n", w.message()));
        }
        if self.warnings.is_empty() {
            out.push_str("✓ 上下文健康，无告警\n");
        }
        if v == Verbosity::Summary {
            out.push_str("提示：/context detail 看完整分解 · /context json 取原始数据\n");
        }
        out
    }

    /// 原始 JSON（`/context json`）。序列化失败对纯数据模型不应发生，
    /// 兜底成错误对象而不是 panic。
    pub fn to_json_string(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|e| {
            format!(r#"{{"error":"ContextReport serialization failed: {e}"}}"#)
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verbosity {
    Summary,
    Detail,
}

fn level_mark(l: WarnLevel) -> &'static str {
    match l {
        WarnLevel::Normal | WarnLevel::Notice => "",
        WarnLevel::Warning => "   ⚠ 接近触发",
        WarnLevel::Critical => "   ⚠ 下一步即触发压缩",
    }
}

/// 分桶行：`名称 数值 (占比%)  `
fn bucket_line(name: &str, tokens: usize, total: usize) -> String {
    format!(
        "{} {} ({:.0}%)  ",
        name,
        format_thousands(tokens),
        tokens as f64 / total.max(1) as f64 * 100.0
    )
}

/// 平均每轮体积（扣掉 system prompt 后的历史部分 / 轮数）。
fn round_tokens(rounds: usize, raw_total: usize, system_tokens: usize) -> usize {
    if rounds == 0 {
        return 0;
    }
    raw_total.saturating_sub(system_tokens) / rounds
}

// ============================================================================
// 共享快照句柄（范式 P1：Agent 写、前端读）
// ============================================================================

/// Agent 每步刷新的上下文快照，宿主随时可读——不排队、不往返。
///
/// 复用 [`crate::tool::task_registry::TaskRegistry`] 的纪律：`Arc<Mutex<..>>`，
/// 临界区只做一次指针替换、绝不 `.await`，因此 `std::sync::Mutex` 足够且比
/// tokio 锁更便宜。调用方不得跨 `.await` 持有 guard。
#[derive(Debug, Clone, Default)]
pub struct ContextWatcher(Arc<Mutex<Option<Arc<ContextReport>>>>);

impl ContextWatcher {
    pub fn new() -> Self {
        Self::default()
    }

    /// 宿主侧读取。`None` = 该会话尚未产生任何报告。
    pub fn snapshot(&self) -> Option<Arc<ContextReport>> {
        self.0.lock().ok().and_then(|g| g.clone())
    }

    /// 替换快照。**Agent 侧写入 API**（可见性对齐 `TaskRegistry::insert` 的先例：
    /// 写入面 pub，宿主只应读 `snapshot()`）。临界区只做一次 `Arc` 替换。
    pub fn update(&self, report: ContextReport) {
        if let Ok(mut guard) = self.0.lock() {
            *guard = Some(Arc::new(report));
        }
    }

    /// 作废快照（会话拆除 / `/clear` 后重建前使用）。
    pub fn clear(&self) {
        if let Ok(mut guard) = self.0.lock() {
            *guard = None;
        }
    }
}

// ============================================================================
// 数字格式化
// ============================================================================

/// 千分位：`42,318`。
///
/// 用分组拼接而非 `i % 3 == 0` 取模：后者会被 clippy 判成
/// `manual_is_multiple_of`，而其建议的 `usize::is_multiple_of` 是 Rust 1.87+。
/// 本 crate 已发布到 crates.io 且未声明 MSRV，不为消一条 lint 抬高地基。
pub fn format_thousands(n: usize) -> String {
    let digits = n.to_string();
    if digits.len() <= 3 {
        return digits;
    }
    let head = digits.len() % 3;
    let mut groups: Vec<&str> = Vec::with_capacity(digits.len() / 3 + 1);
    let mut rest = digits.as_str();
    if head > 0 {
        groups.push(&rest[..head]);
        rest = &rest[head..];
    }
    while rest.len() >= 3 {
        groups.push(&rest[..3]);
        rest = &rest[3..];
    }
    groups.join(",")
}

/// 紧凑千级：`42.3k`。
pub fn fmt_k(n: usize) -> String {
    if n < 1000 {
        n.to_string()
    } else if n < 1_000_000 {
        format!("{:.1}k", n as f64 / 1000.0)
    } else {
        format!("{:.2}M", n as f64 / 1_000_000.0)
    }
}

/// 百分比一位小数。
fn pct(v: f32) -> String {
    format!("{:.1}%", v * 100.0)
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use async_openai::types::chat::{
        ChatCompletionMessageToolCall, ChatCompletionMessageToolCalls,
        ChatCompletionRequestAssistantMessage, ChatCompletionRequestMessageContentPartImage,
        ChatCompletionRequestMessageContentPartText, ChatCompletionRequestSystemMessage,
        ChatCompletionRequestToolMessage, ChatCompletionRequestUserMessage,
        ChatCompletionRequestUserMessageContentPart, FunctionCall, ImageUrl,
    };
    use robit_ai::config::ContextConfig;

    // ── 构造辅助 ──────────────────────────────────────────────

    fn sys(text: &str) -> ChatCompletionRequestMessage {
        ChatCompletionRequestMessage::System(ChatCompletionRequestSystemMessage {
            content: text.into(),
            name: None,
        })
    }

    fn user(text: &str) -> ChatCompletionRequestMessage {
        ChatCompletionRequestMessage::User(ChatCompletionRequestUserMessage {
            content: text.into(),
            name: None,
        })
    }

    fn named_user(text: &str, name: &str) -> ChatCompletionRequestMessage {
        ChatCompletionRequestMessage::User(ChatCompletionRequestUserMessage {
            content: text.into(),
            name: Some(name.to_string()),
        })
    }

    fn summary(text: &str, merge_level: usize) -> ChatCompletionRequestMessage {
        let name = if merge_level == 0 {
            "summary_segment".to_string()
        } else {
            format!("summary_segment_m{}", merge_level)
        };
        named_user(text, &name)
    }

    fn discard() -> ChatCompletionRequestMessage {
        named_user(
            "[Note: Earlier conversation history beyond the earliest summary has been discarded.]",
            "discard_notice",
        )
    }

    fn assistant(text: &str) -> ChatCompletionRequestMessage {
        ChatCompletionRequestMessage::Assistant(ChatCompletionRequestAssistantMessage {
            content: Some(text.into()),
            name: None,
            tool_calls: None,
            refusal: None,
            audio: None,
            #[allow(deprecated)]
            function_call: None,
        })
    }

    fn assistant_with_tool(name: &str, args: &str) -> ChatCompletionRequestMessage {
        ChatCompletionRequestMessage::Assistant(ChatCompletionRequestAssistantMessage {
            content: None,
            name: None,
            tool_calls: Some(vec![ChatCompletionMessageToolCalls::Function(
                ChatCompletionMessageToolCall {
                    id: "call_1".to_string(),
                    function: FunctionCall {
                        name: name.to_string(),
                        arguments: args.to_string(),
                    },
                },
            )]),
            refusal: None,
            audio: None,
            #[allow(deprecated)]
            function_call: None,
        })
    }

    fn tool(content: &str) -> ChatCompletionRequestMessage {
        ChatCompletionRequestMessage::Tool(ChatCompletionRequestToolMessage {
            content: content.into(),
            tool_call_id: "call_1".to_string(),
        })
    }

    fn user_with_image(text: &str, url: &str) -> ChatCompletionRequestMessage {
        ChatCompletionRequestMessage::User(ChatCompletionRequestUserMessage {
            content: ChatCompletionRequestUserMessageContent::Array(vec![
                ChatCompletionRequestUserMessageContentPart::Text(
                    ChatCompletionRequestMessageContentPartText {
                        text: text.to_string(),
                        prompt_cache_breakpoint: None,
                    },
                ),
                ChatCompletionRequestUserMessageContentPart::ImageUrl(
                    ChatCompletionRequestMessageContentPartImage {
                        image_url: ImageUrl {
                            url: url.to_string(),
                            detail: None,
                        },
                        prompt_cache_breakpoint: None,
                    },
                ),
            ]),
            name: None,
        })
    }

    fn cfg() -> ContextConfig {
        ContextConfig {
            max_output_lines: Some(500),
            max_output_bytes: Some(51200),
            reserve_ratio: Some(0.2),
            truncation_ratio: Some(0.7),
            min_keep_rounds: Some(3),
            token_safety_margin: Some(1.3),
            compression_token_threshold: Some(5000),
            compression_enabled: Some(true),
            max_tool_calls_per_turn: Some(30),
            progressive_compression: Some(true),
            rounds_per_summary: Some(3),
            max_summary_segments: Some(5),
            merge_count: Some(2),
            max_merges_per_segment: Some(2),
            max_image_dimension: Some(1024),
            max_media_bytes: Some(crate::context::DEFAULT_MAX_MEDIA_BYTES),
        }
    }

    fn report_for(
        m: &ContextManager,
        msgs: &[ChatCompletionRequestMessage],
        known: Option<u32>,
        snapshot: usize,
    ) -> ContextReport {
        let meta = ReportMeta {
            session_id: "s-test".to_string(),
            model: "deepseek/deepseek-chat",
            model_max_output_tokens: Some(8192),
            steps_this_turn: 2,
            max_steps: 20,
            tool_calls_this_turn: 3,
            compressions_this_session: Some(1),
            truncations_this_session: Some(0),
            generated_at: 1_700_000_000_000,
        };
        m.build_report(msgs, known, snapshot, &meta)
    }

    /// 一条 12 轮左右的混合历史。
    fn mixed_history() -> Vec<ChatCompletionRequestMessage> {
        let mut v = vec![sys("You are a helpful assistant. Skills: review, translate.")];
        for i in 0..6 {
            v.push(user(&format!("第 {} 轮提问：帮我看下 context.rs 的结构 {}", i, "呀".repeat(20))));
            v.push(assistant(&format!("这是第 {} 轮的回答，包含一些说明文字。", i)));
            v.push(assistant_with_tool("grep", &format!(r#"{{"pattern":"fn maybe_truncate{}"}}"#, i)));
            v.push(tool(&format!("match line {}\n{}", i, "let x = 1;\n".repeat(30))));
        }
        v
    }

    // ── 1. 恒等式（最重要）────────────────────────────────────

    #[test]
    fn breakdown_buckets_sum_equals_raw_estimate() {
        let m = ContextManager::new(Some(65536), Some(&cfg()));
        let msgs = mixed_history();
        let r = report_for(&m, &msgs, None, 0);

        assert_eq!(
            r.breakdown.components_sum() + r.breakdown.structure_overhead,
            r.usage.estimated_raw_tokens,
            "九个分桶必须精确相加等于 estimate_messages_tokens（模块头 §2 恒等式）"
        );
        assert!(r.usage.estimated_raw_tokens > 0);
        // 角色计数必须与分桶同步累加（曾漏掉 system_messages += 1，
        // 导致报告里出现「system 0 条」却仍有 258 tokens 的自相矛盾）
        assert_eq!(r.conversation.system_messages, 1);
        assert!(r.breakdown.system_prompt > 0);
        assert_eq!(
            r.conversation.messages,
            r.conversation.system_messages
                + r.conversation.user_messages
                + r.conversation.assistant_messages
                + r.conversation.tool_messages,
            "按角色的计数之和必须等于消息总数"
        );
        // 每个内容桶都必须非空——漏掉任一桶时它会是 0，残差被 structure_overhead
        // 静默吞掉，恒等式照样成立却已经失真。这才是真正的守卫。
        assert!(r.breakdown.system_prompt > 0);
        assert!(r.breakdown.user_text > 0);
        assert!(r.breakdown.assistant_text > 0);
        assert!(r.breakdown.tool_arguments > 0);
        assert!(r.breakdown.tool_results > 0);
        // 残差有下界可依：每条消息固定 4 tokens 开销一定落在 overhead 里。
        // 上界不设比例——现有估算对非多模态消息走整条 JSON 序列化，
        // `"tool_call_id"` 之类骨架与转义 `\n` 都按 ~1 token/字 计入，
        // 残差偏大是既有口径的性质，不是分桶漏算。
        assert!(
            r.breakdown.structure_overhead >= r.conversation.messages * 4,
            "overhead {} 低于每条 4 tokens 的下界",
            r.breakdown.structure_overhead
        );
    }

    #[test]
    fn multimodal_and_summary_messages_keep_identity() {
        let m = ContextManager::new(Some(65536), Some(&cfg()));
        let mut msgs = mixed_history();
        msgs.insert(1, user_with_image("看下这张图", "data:image/png;base64,AAAA"));
        msgs.insert(2, summary("前 3 轮：讨论了 context.rs 拆分方案。", 0));
        msgs.insert(3, summary("已合并 2 段摘要。", 1));
        msgs.push(discard());
        let r = report_for(&m, &msgs, None, 0);

        assert_eq!(
            r.breakdown.components_sum() + r.breakdown.structure_overhead,
            r.usage.estimated_raw_tokens
        );
        assert_eq!(r.breakdown.summary_segments, {
            // 两条摘要段的文本估算之和（不含每条 4 tokens 开销，那归 structure）
            estimate_tokens(&user_text_of(&msgs[2])) + estimate_tokens(&user_text_of(&msgs[3]))
        });
        assert!(r.breakdown.discard_notice > 0);
    }

    // ── 2. 口径一致（D3）─────────────────────────────────────

    #[test]
    fn prompt_tokens_matches_estimator_both_states() {
        let m = ContextManager::new(Some(65536), Some(&cfg()));
        let msgs = mixed_history();

        // 启发式态
        let r = report_for(&m, &msgs, None, 0);
        assert_eq!(
            r.usage.prompt_tokens,
            m.estimate_context_tokens(&msgs, None, 0),
            "报告主数必须等于 estimate_context_tokens，否则与截断判断脱钩（D3）"
        );
        assert_eq!(
            r.usage.prompt_tokens,
            (r.usage.estimated_raw_tokens as f32 * 1.3).ceil() as usize
        );
        assert!(!r.calibration.is_calibrated());
        assert!(r
            .warnings
            .contains(&ContextWarning::CalibrationStale));

        // 校准态：锚 + 快照后增量
        let r2 = report_for(&m, &msgs, Some(30_000), 3);
        assert_eq!(
            r2.usage.prompt_tokens,
            m.estimate_context_tokens(&msgs, Some(30_000), 3)
        );
        assert!(r2.usage.prompt_tokens > 30_000);
        assert!(r2.calibration.is_calibrated());
        // 恒等式与校准态无关，仍须成立
        assert_eq!(
            r2.breakdown.components_sum() + r2.breakdown.structure_overhead,
            r2.usage.estimated_raw_tokens
        );
    }

    // ── 3. 轮次口径（D5）─────────────────────────────────────

    #[test]
    fn rounds_exclude_summary_and_discard() {
        let m = ContextManager::new(Some(65536), Some(&cfg()));
        let mut msgs = vec![sys("base")];
        for i in 0..12 {
            msgs.push(user(&format!("real round {}", i)));
        }
        msgs.insert(1, summary("s0", 0));
        msgs.insert(2, summary("s1", 1));
        msgs.insert(3, summary("s2", 0));
        msgs.push(discard());

        let r = report_for(&m, &msgs, None, 0);
        assert_eq!(r.conversation.rounds, 12, "摘要段与丢弃提示不得计入轮次");
        assert_eq!(r.conversation.user_messages, 16); // 12 真实 + 3 摘要 + 1 丢弃
        assert_eq!(r.conversation.summary_segments, 3);
        assert!(r.conversation.has_discard_notice);
        assert!(r.warnings.contains(&ContextWarning::HistoryDiscarded));
    }

    // ── 4. 图片分类（T2）─────────────────────────────────────

    #[test]
    fn live_and_downgraded_images_are_distinguished() {
        let m = ContextManager::new(Some(65536), Some(&cfg()));
        let msgs = vec![
            sys("base"),
            user_with_image("图一", "data:image/png;base64,BBB"),
            user_with_image("图二", "data:image/png;base64,CCC"),
            // 由构造器生成，而不是重写一遍字面量：这样这条用例同时证明「写」与「读」同源
            user(&downgraded_image_note(3)),
        ];
        let r = report_for(&m, &msgs, None, 0);

        assert_eq!(r.conversation.live_images, 2);
        assert_eq!(r.breakdown.images, 2 * IMAGE_TOKEN_ESTIMATE);
        assert_eq!(
            r.conversation.downgraded_images, 3,
            "已降级图片数从占位文案解析，供「用量为何下降」解释（T2）"
        );
    }

    #[test]
    fn downgraded_image_parse_is_safe() {
        assert_eq!(count_downgraded_images("无标记"), 0);
        assert_eq!(
            count_downgraded_images(&format!("{DOWNGRADED_IMAGE_MARKER}7 image(s)")),
            7
        );
        assert_eq!(
            count_downgraded_images(&format!(
                "{DOWNGRADED_IMAGE_MARKER}2 image(s)]\n再来一段\n{DOWNGRADED_IMAGE_MARKER}5 image(s)]"
            )),
            7
        );
        // 标记后紧跟非数字不应 panic，也不误计
        assert_eq!(count_downgraded_images(&format!("{DOWNGRADED_IMAGE_MARKER}x image")), 0);
    }

    // ── 5. Top-N ─────────────────────────────────────────────

    #[test]
    fn top_messages_sorted_capped_and_boundary_safe() {
        let m = ContextManager::new(Some(65536), Some(&cfg()));
        let mut msgs = vec![sys("base")];
        for i in 0..20 {
            // 让体积单调递增，便于验证降序
            msgs.push(user(&format!("msg {} {}", i, "啊".repeat(i * 10))));
        }
        msgs.push(user("中文预览边界测试：这个句子足够长以便触发截断处理，检查不会切到半个汉字导致 IPC 失败的问题存在吗"));
        let r = report_for(&m, &msgs, None, 0);

        assert!(r.top_messages.len() <= TOP_MESSAGE_LIMIT);
        for w in r.top_messages.windows(2) {
            assert!(w[0].tokens >= w[1].tokens, "Top-N 必须按 tokens 降序");
        }
        for s in &r.top_messages {
            assert!(
                s.preview.is_char_boundary(s.preview.len()),
                "预览截断必须落在字符边界上：{}",
                s.preview
            );
            assert!(s.share > 0.0 || s.tokens == 0);
        }
    }

    #[test]
    fn tool_name_attribution_present() {
        let m = ContextManager::new(Some(65536), Some(&cfg()));
        let msgs = vec![
            sys("base"),
            assistant_with_tool("bash", r#"{"command":"cargo test --workspace --verbose --locked --features everything"}"#),
            tool(&"output line\n".repeat(400)),
        ];
        let r = report_for(&m, &msgs, None, 0);
        let tool_stat = r
            .top_messages
            .iter()
            .find(|s| s.role == MessageRoleKind::Tool)
            .expect("最大占用里应有 tool 条目");
        assert!(tool_stat.tokens > 1000);
        assert!(r.breakdown.tool_results > 0);
        assert!(r.breakdown.tool_arguments > 0);
        let asst = r
            .top_messages
            .iter()
            .find(|s| s.role == MessageRoleKind::Assistant)
            .unwrap();
        assert_eq!(asst.tool_name.as_deref(), Some("bash"));
    }

    // ── 6. 告警分级（§8）─────────────────────────────────────

    #[test]
    fn warn_level_boundaries() {
        let m = ContextManager::new(Some(65536), Some(&cfg()));
        let threshold = m.truncation_threshold(); // 45875

        let level_at = |tokens: usize| {
            let pad = "x".repeat((tokens * 4).max(8));
            let msgs = vec![sys("base"), user(&pad)];
            let r = report_for(&m, &msgs, Some(tokens as u32), 2);
            (r.level(), r.usage.threshold_pct, r.warnings.clone())
        };

        // 边界用整数算准：代码判据是 `prompt_tokens * 100 >= threshold * 85`，
        // 用 f64 乘 0.85 再 as usize 会截断到阈值差 1，测不到边界本身。
        let at_85 = (threshold * 85).div_ceil(100); // 恰好落在触发点

        // 0.59 → Normal，无截断类告警
        let (l0, pct0, w0) = level_at(threshold * 59 / 100);
        assert_eq!(l0, WarnLevel::Normal, "pct={}", pct0);
        assert!(!w0.contains(&ContextWarning::ApproachingTruncation));

        // 触发点上 → Warning
        let (l1, pct1, w1) = level_at(at_85);
        assert_eq!(l1, WarnLevel::Warning, "pct={}", pct1);
        assert!(w1.contains(&ContextWarning::ApproachingTruncation));

        // 少 1 token → 退回 Notice（边界含等号，必须测这一侧）
        let (l1b, _, w1b) = level_at(at_85 - 1);
        assert_eq!(l1b, WarnLevel::Notice);
        assert!(!w1b.contains(&ContextWarning::ApproachingTruncation));

        // 1.00 → Critical + Arming，且不再重复给 Approaching
        let (l2, pct2, w2) = level_at(threshold);
        assert_eq!(l2, WarnLevel::Critical, "pct={}", pct2);
        assert!(w2.contains(&ContextWarning::TruncationArmed));
        assert!(!w2.contains(&ContextWarning::ApproachingTruncation));
    }

    // ── 7. 三个分母（D4）─────────────────────────────────────

    #[test]
    fn three_denominators_exposed() {
        let m = ContextManager::new(Some(65536), Some(&cfg()));
        let r = report_for(&m, &mixed_history(), None, 0);
        assert_eq!(r.usage.context_window, 65536);
        assert_eq!(r.usage.available_tokens, 52428, "65536 × 0.8");
        assert_eq!(r.usage.truncation_threshold, 45875, "65536 × 0.7");
        assert_eq!(r.usage.output_reserve_tokens, 65536 - 52428);
        assert_eq!(r.window_source, WindowSource::Configured);
        assert_eq!(r.model, "deepseek/deepseek-chat");
    }

    #[test]
    fn defaulted_window_is_flagged() {
        let m = ContextManager::new(None, Some(&cfg()));
        assert_eq!(m.window_source, WindowSource::Defaulted);
        let r = report_for(&m, &mixed_history(), None, 0);
        assert_eq!(r.window_source, WindowSource::Defaulted);
        assert!(r.render(ContextMode::Summary).contains("未配置"));
    }

    // ── 8. 渲染（D11：中文）──────────────────────────────────

    #[test]
    fn render_summary_is_compact_and_chinese() {
        let m = ContextManager::new(Some(65536), Some(&cfg()));
        let r = report_for(&m, &mixed_history(), None, 0);
        let text = r.render(ContextMode::Summary);

        assert!(text.contains("上下文 ·"), "缺少标题行：{}", text);
        assert!(text.contains("65,536"), "千分位缺失");
        assert!(text.contains("估算值") && text.contains("安全系数"), "启发式态必须标注（§3.1）");
        assert!(text.contains('█') && text.contains('░'));
        assert!(text.contains("轮 │"));
        assert!(text.contains("提示：/context detail"));
        // 摘要模式不该塞进分桶明细与 Top-N
        assert!(!text.contains("── 合计"));
        assert!(!text.contains("Top 占用"));
        // Bot/IM 长度守卫前置（§7.3）
        assert!(
            text.chars().count() < 1600,
            "summary 渲染过长：{}",
            text.chars().count()
        );
    }

    #[test]
    fn render_detail_adds_buckets_and_top() {
        let m = ContextManager::new(Some(65536), Some(&cfg()));
        let mut msgs = mixed_history();
        msgs.push(summary("摘要内容一二三", 1));
        let r = report_for(&m, &msgs, None, 0);
        let text = r.render(ContextMode::Detail);

        assert!(text.contains("分解  "));
        assert!(text.contains("── 合计"), "自洽标记行缺失");
        assert!(text.contains("✓ 自洽"));
        assert!(text.contains("Top 占用"));
        assert!(text.contains("限制  单次输出"));
        assert!(text.contains("本会话已压缩 1 次"));
    }

    #[test]
    fn render_json_is_valid_object() {
        let m = ContextManager::new(Some(65536), Some(&cfg()));
        let r = report_for(&m, &mixed_history(), None, 0);
        let json = r.render(ContextMode::Json);
        let v: serde_json::Value = serde_json::from_str(&json).expect("json 模式必须是合法 JSON");
        assert_eq!(v["model"], "deepseek/deepseek-chat");
        assert_eq!(v["usage"]["context_window"], 65536);
        assert_eq!(v["window_source"], "configured");
        assert_eq!(v["calibration"]["kind"], "heuristic");
        assert!(v["top_messages"].is_array());
        // 字段名全英文 snake_case（D11）
        assert!(v.get("上下文").is_none());
    }

    #[test]
    fn render_compact_single_line() {
        let m = ContextManager::new(Some(65536), Some(&cfg()));
        let r = report_for(&m, &mixed_history(), None, 0);
        let c = r.render_compact();
        assert!(!c.contains('\n'), "compact 必须单行：{}", c);
        assert!(c.starts_with("ctx "));
        assert!(c.contains('%'));
    }

    // ── 9. 模式解析 ──────────────────────────────────────────

    #[test]
    fn mode_parses_known_and_unknown_subcommands() {
        assert_eq!(ContextMode::parse(""), Some(ContextMode::Summary));
        assert_eq!(ContextMode::parse("summary"), Some(ContextMode::Summary));
        assert_eq!(ContextMode::parse("DETAIL"), Some(ContextMode::Detail));
        assert_eq!(ContextMode::parse("  json "), Some(ContextMode::Json));
        assert_eq!(ContextMode::parse("compact"), None, "未实现子命令必须返回 None");
        assert_eq!(ContextMode::parse("haha"), None);
    }

    // ── 10. 空历史 ───────────────────────────────────────────

    #[test]
    fn empty_history_still_reports() {
        let m = ContextManager::new(Some(65536), Some(&cfg()));
        let msgs = vec![sys("only the system prompt")];
        let r = report_for(&m, &msgs, None, 0);
        assert_eq!(r.conversation.rounds, 0);
        assert_eq!(r.conversation.messages, 1);
        assert!(r.breakdown.system_prompt > 0);
        assert!(r.usage.est_rounds_remaining.is_none(), "无轮次时不该编造剩余轮数");
        assert!(r.top_messages.len() <= TOP_MESSAGE_LIMIT);
        // 渲染不得 panic，且应给出可操作提示
        assert!(r.render(ContextMode::Detail).contains("上下文 ·"));
    }

    #[test]
    fn est_rounds_remaining_rounds_down_conservatively() {
        // 余量不足一轮 → 0（渲染层显示 ≈0 轮，绝不四舍五入成「还有 1 轮」）
        assert_eq!(estimate_rounds_remaining(4, 4000, 100), Some(0));
        // 平均 1000/轮，余量 3000 → 3 轮（下取整，不虚报）
        assert_eq!(estimate_rounds_remaining(4, 4000, 3000), Some(3));
        assert_eq!(estimate_rounds_remaining(4, 4000, 3999), Some(3));
        assert_eq!(estimate_rounds_remaining(0, 0, 1000), None);
    }

    #[test]
    fn formatter_thousands() {
        assert_eq!(format_thousands(0), "0");
        assert_eq!(format_thousands(999), "999");
        assert_eq!(format_thousands(1000), "1,000");
        assert_eq!(format_thousands(65536), "65,536");
        assert_eq!(format_thousands(1_234_567), "1,234,567");
        assert_eq!(fmt_k(65536), "65.5k");
        assert_eq!(fmt_k(999), "999");
    }

    // ── 11. ContextWatcher ───────────────────────────────────

    #[test]
    fn watcher_roundtrip() {
        let m = ContextManager::new(Some(65536), Some(&cfg()));
        let w = ContextWatcher::new();
        assert!(w.snapshot().is_none());
        w.update(report_for(&m, &mixed_history(), None, 0));
        let got = w.snapshot().expect("update 后应可读");
        assert_eq!(got.session_id, "s-test");
        // clone 共享同一底层快照
        let w2 = w.clone();
        w2.update(report_for(&m, &[sys("x")], None, 0));
        assert_eq!(w.snapshot().unwrap().conversation.messages, 1);
        w.clear();
        assert!(w.snapshot().is_none());
    }

    // ── 12. classify ─────────────────────────────────────────
    #[test]
    fn classify_distinguishes_notice_kinds() {
        assert_eq!(classify(&sys("a")), MessageRoleKind::System);
        assert_eq!(classify(&user("a")), MessageRoleKind::User);
        assert_eq!(classify(&summary("a", 0)), MessageRoleKind::SummarySegment);
        assert_eq!(classify(&summary("a", 2)), MessageRoleKind::SummarySegment);
        assert_eq!(classify(&discard()), MessageRoleKind::DiscardNotice);
        assert_eq!(classify(&tool("a")), MessageRoleKind::Tool);
        // legacy system_notice 公告按摘要段归类（is_summary_segment 的既有语义）
        assert_eq!(
            classify(&named_user("[Context compressed...]", "system_notice")),
            MessageRoleKind::SummarySegment
        );
    }

    /// 人工检视版式用：构造一份接近真实的混合历史，打印三种渲染。
    /// `cargo test -p robit-agent render_review -- --ignored --nocapture`
    #[test]
    #[ignore = "仅供人工检视输出版式，不参与断言"]
    fn render_review() {
        let mut config = cfg();
        config.truncation_ratio = Some(0.7);
        let m = ContextManager::new(Some(65536), Some(&config));

        let mut msgs = vec![sys(&format!(
            "You are a coding agent.\n## Skills\n{}\n## Memory\n{}",
            "review — 代码评审模板\n".repeat(20),
            "用户偏好中文回复，项目为 robit。".repeat(10)
        ))];
        for i in 0..16 {
            msgs.push(user(&format!(
                "第 {} 轮：帮我把 context.rs 拆成模块，注意保持外部路径不变",
                i
            )));
            msgs.push(assistant(&format!("好的，先看第 {} 轮的现状。", i)));
            msgs.push(assistant_with_tool(
                if i % 3 == 0 { "grep" } else { "bash" },
                r#"{"pattern":"maybe_truncate|round_starts"}"#,
            ));
            msgs.push(tool(&format!(
                "crates/robit-agent/src/context.rs:{}: pub fn maybe_truncate(...)\n{}",
                400 + i,
                "found match in file with a fairly long path and content line\n".repeat(20)
            )));
        }
        msgs.insert(1, summary("前 3 轮：讨论了 context.rs 的模块划分与 pub(crate) 提级。", 0));
        msgs.insert(2, summary("中段：确认 truncate_str 与 estimate_message_content_tokens 需提级。", 1));
        // 一张仍在上下文里的图片
        msgs.push(user_with_image("看下这张架构图", "data:image/png;base64,AAAA"));

        // 用校准锚把用量推到 threshold 的 90% 左右，触发 Warning 配色
        let r = report_for(
            &m,
            &msgs,
            Some((m.truncation_threshold() as u64 * 9 / 10) as u32),
            2,
        );

        println!("\n════════ summary ════════\n{}", r.render(ContextMode::Summary));
        println!("════════ detail ════════\n{}", r.render(ContextMode::Detail));
        println!("════════ compact ════════\n{}\n", r.render_compact());
        println!(
            "════════ identity ════════\ncomponents={} overhead={} raw={}",
            r.breakdown.components_sum(),
            r.breakdown.structure_overhead,
            r.usage.estimated_raw_tokens
        );
    }
}

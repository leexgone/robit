//! 长度双闸门：字符闸门（基座口径）+ 卡片字节复核（平台侧例外）。
//!
//! 设计 `docs/robit-rfc-feishu-bot-design.md` §6.3、§3 C6/C10。
//!
//! 飞书的硬限是**字节**（C6：卡片/富文本请求体 ≤30KB，超限 `400 / 230025`），而基座
//! [`prepare_outbound`] 的闸门是**字符**（`caps.max_message_length`）。两个口径永远对不
//! 齐（一个 CJK 标量 3 字节、一个 emoji 4 字节、`"`/`\`/`\n` 过 JSON 还要膨胀），所以本
//! 平台在 `prepare_outbound` 之外**再加一道字节复核**——这是"长度闸门只在
//! `prepare_outbound` 收口"叙事的一处明示例外（设计 §6.3）。
//!
//! 本模块的三道口径，**闸门编号全模块统一**：
//!
//! ```text
//! 调用方正文 ──▶ shrink_to_card_budget
//!                  ├─ 第一道：prepare_outbound（**字符**口径，caps.max_message_length）
//!                  └─ 第二道：build_card_content(&候选).len()（**L1 字节**口径）
//!                                     │
//!                    Task 10: build_card_content → 飞书 `content` 字段的值 = L1
//!                                     │
//!                    Task 10: card_request_body_for(...) → {"receive_id","msg_type","content","uuid"} = L2
//!                                     │
//!                    body_over_limit（**L2 字节**口径，发前最终闸门）
//! ```
//!
//! 第二道**贴着 L1 预算收尾**，而外层还要再吃"固定 147B + 每处引号/反斜杠 2B + 每个换行
//! 1B"（见 [`REQUEST_ENVELOPE_ALLOWANCE`] 的实测式子）。"第二道过 ⇒ 终闸过"是否成立**取决于
//! `caps.max_message_length`**：§6.5 的 7400 已由 Task 11 落地，`L2 ≤ 248 + 4×7400 = 29848 <
//! 30000` ⇒ 引号/换行类的长回复在字符闸门就闭合了，只剩**控制字符**这一条路要撞终闸回退。
//! 回退重切的动作归 Task 10。
//!
//! 本模块只返回**未过 envelope 的正文**（envelope 归 Task 10 调
//! [`build_card_content`]，在这里 envelope 就是双重编码），也不做任何错误映射
//! （`classify_reject` 在 `protocol.rs`）。
//!
//! 编号对齐：设计 §6.3 只提"第二道闸门"（那句写在 `protocol.rs` 里、量的是**序列化后的
//! 请求体**，且"超限按字节回退重切一次"），对应的谓词是本模块的**终闸**
//! [`body_over_limit`]，而"回退重切"这个动作归 Task 10。控制器裁定把这道拆成"先按 L1
//! 预收紧（第二道）+ 发前按 L2 复核（终闸）"两步，故本模块的编号比设计多一级。

use robit_chatbot::adapter::PlatformCaps;
use robit_chatbot::markdown::prepare_markdown_for_platform;
use robit_chatbot::outbound::{prepare_outbound, MAX_OUTBOUND_SEGMENTS, TRUNCATION_MARKER};
use tracing::debug;

use crate::protocol::{build_card_content, fits_card_budget, CARD_BODY_BYTE_LIMIT};

/// 第二道闸门从 30000 字节里预留出来的**外层请求体头寸**。
///
/// 理由：第二道只能看到 L1（卡片 JSON 串），而线上真正被飞书计量的是 L2 —— 外面还要再
/// 包一层 JSON（[`card_request_body_for`] 的 `receive_id` / `msg_type` / `content` / `uuid`），
/// 并且 L1 里的每个 `"` 和 `\` 在外层再翻一倍（Task 5 实测膨胀系数 ≈1.997×，见
/// `protocol.rs` 的 `wrapping_the_card_into_a_request_body_inflates_it_past_the_limit`）。
///
/// **L2 与 L1 的差是可以用式子写出来的**（`outer` 与两处增量都由测试实测，见
/// `request_envelope_allowance_covers_the_measured_outer_layer` 的两个断言，以及
/// `escape_dense_reply_passes_l1_but_fails_l2` 在典型正文上的同式校验）：
///
/// ```text
/// L2 − L1 = outer + 2×(正文里 `"` 与 `\` 的个数) + 1×(正文里换行与控制字符的个数)
/// ```
///
/// `outer` = 空正文时外层净增（键名 + receive_id + send_uuid 产物 + 卡片自身结构字符被
/// 再转义），本模块 fixture（`oc_`+32hex 的 receive_id、seq=3 的 send_uuid）实测 **147B**，
/// 真线上随 id/uuid 实际长度小幅浮动。
///
/// 于是头寸的真实**适用面**只有 `512 − 147 = 365` 个转义增量（第二道是**贴着 29488 收尾**的，
/// 预算自身不留余量；`truncation_marker_is_counted_in_budget` 的贴近断言钉的就是这点）。
///
/// **这 365B 只覆盖"正文自己的转义增量"，不含两样东西**（Task 10 加进来的，别把它们算进头寸）：
/// 1. **出站 at 前缀**（群聊 `"<at id=ou_x></at>\n"`：真 open_id 下**原始 33B，L1 里 34B**）——
///    **它占的是 L1 预算本身，不是从这 365B 里白拿**（Task 10 评审 C-1）：
///    [`bounded_card_body`] 先按 `L1_BYTE_BUDGET - at_prefix_l1_cost(前缀)` 收紧正文，所以
///    **"正文 + 前缀 ≤ 29488"成立**。扣的必须是 **escaped 成本**而不是 `.len()`：前缀末尾的
///    `\n` 在 L1 里占 2B，按原始长度扣就少扣 1B，这句话会差一字节为假（评审第 1 条）。
///    代价是群聊比单聊少留约 34B 正文，由 `group_at_prefix_is_counted_in_the_l1_budget` 与
///    `at_prefix_cost_is_counted_in_escaped_bytes` 钉住；
/// 2. **PATCH 编辑信封**与 POST 信封不同（少 `receive_id`/`msg_type`/`uuid`），那条路径
///    的 L2 比 POST 的小，不构成额外头寸需求。
///
/// **能不能靠 365 兜住，取决于 `caps.max_message_length` 是多少**：
///
/// - **过渡期（`max_message_length = 30000` 的预留值，Task 11 之前）**：正文长度不受字符
///   闸门约束，第二道把 L1 贴到 29488，于是几百行带引号/换行的典型长回复**常态化**撞 L2 ——
///   `escape_dense_reply_passes_l1_but_fails_l2` 钉的就是那个**过渡期**现象（自建 caps，
///   取值不受基座影响；实测过第二道却 `body_over_limit == true`）。
/// - **§6.5 的设计值 7400 已由 Task 11 落地**（设计 §6.3 r5 的复算）：每个标量在 L2 至多
///   **4 字节**（CJK 3、emoji 4、`"`/`\` 4、`\n` 3），于是
///   `L2 = 101 + 147 + Σ ≤ 248 + 4×7400 = 29848 < 30000` —— 第二道过就等于终闸过，
///   **Task 10 不必按"永远要走二次回退"来设计**（这条不等式也是 512 不必调大的依据；
///   生产接缝上的引号路径见 `outbound::tests::escape_dense_answer_is_recut_below_the_wire_limit`）。
/// - **剩下的唯一出路是控制字符**：一个 U+0001 在 L1 是 `\u0001`（6B）、在 L2 是 `\\u0001`
///   （7B），4 字节上限不成立；即便第二道把它收到约 4891 字（推算），L2 仍约 34.5KB
///   （实测：`control_chars_cost_six_bytes_and_must_not_empty_the_body` 的终闸断言，
///   生产接缝那条是
///   `outbound::tests::control_char_answer_still_needs_the_l2_recut_at_production_caps`）
///   ⇒ **终闸与控制字符回退必须保留**，不能因为 7400 落地就删。
///
/// **真机若出现 `230025`，先查这个头寸**（设计 §8-3：分母是 `content` 还是整个请求体、
/// 30KB 是 1000 还是 1024 进制，都还没在真机上钉死）。
pub(crate) const REQUEST_ENVELOPE_ALLOWANCE: usize = 512;

/// 第二道闸门的可用字节预算：硬限减去 [`REQUEST_ENVELOPE_ALLOWANCE`]（= 29488）。
const L1_BYTE_BUDGET: usize = CARD_BODY_BYTE_LIMIT - REQUEST_ENVELOPE_ALLOWANCE;

/// 第二道回退循环的次数上限（防死循环）。触顶那一轮改用"砍 `over` 个字符"的保守砍法
/// ——每个标量在 L1 里至少占 1 字节，所以砍 `over` 个字符必然省 ≥ `over` 字节，下一轮
/// 必返回；返回前有 `debug_assert!(iterations <= MAX_SHRINK_ITERATIONS)` 把"上限被突破"
/// 变成可见失败（正常输入用不到它：`over / 4` + 每轮最多砍一半，几何收敛）。
const MAX_SHRINK_ITERATIONS: usize = 64;

/// 第二道闸门：在 [`prepare_outbound`] 的字符闸门之上，把正文收紧到**卡片 JSON（L1）
/// 字节数**落进预算为止，返回**未过 envelope 的正文**。
///
/// `at_prefix_len` 是要拼在正文**之前**的出站 at 前缀字节数（单聊与编辑传 `0`）。预算是
/// `L1_BYTE_BUDGET - at_prefix_len`：前缀计入预算而非白拿（Task 10 评审 C-1），因为本函数
/// **贴着预算收尾**，前缀不计入就会把 L1 顶出上界（release 由 L2 兜住，debug 直接 panic）。
/// 传 `0` 时行为与旧版逐字节一致。
///
/// 保证（每条都有同名测试钉住，见模块 `tests`）：
///
/// - `build_card_content(&out).len() <= CARD_BODY_BYTE_LIMIT - REQUEST_ENVELOPE_ALLOWANCE`
///   —— 边界取"包含"，与 `protocol::fits_card_budget` 的 `<=` 以及设计 §6.3"超过 30000
///   才回退"同一严格性（裁定语的 `<` 与 brief 的 `<=` 冲突，按 `<=` 落地，差一字节）；
/// - 截断点落在 char 边界上，绝不劈开标量（[`head_chars`] 只按 `char_indices` 偏移切）；
/// - **`caps.max_message_length != 0` 时** `out.chars().count() <= caps.max_message_length`：
///   `TRUNCATION_MARKER` 自身占的 13 个字符、以及它在 L1 里占的字节，都算进预算（先拼标记
///   再量，见实现）。`max_message_length == 0` 在基座语义里是"不限"（`outbound.rs:94-95`），
///   此时不加这条上限；
/// - 幂等：`shrink(shrink(x)) == shrink(x)`，与 `prepare_outbound` 的幂等前提一致
///   （`outbound.rs:21-23`）；
/// - 不需要收紧时**原样返回**，不追加截断标记（空正文也就保持为空）。
///
/// **第二道过 ≠ 终闸（L2）过 —— 取决于 caps 取值**：预算把正文贴到 29488，而外层还要再吃
/// 147B + 每处引号/反斜杠 2B（见 [`REQUEST_ENVELOPE_ALLOWANCE`] 的公式与 caps 条件式说明）。
/// §6.5 的 7400 落地后（Task 11），引号/换行类正文在字符闸门就闭合了
/// （`248 + 4×7400 = 29848 < 30000`），只剩控制字符这一条路会撞终闸。
/// 调用方（Task 10）仍必须在 [`card_request_body_for`] 之后用 [`body_over_limit`] 复核并保留回退。
///
/// `shortcut:` 两处已知的保守近似，升级时机都在设计 §6.3 / roadmap：
/// 1. 每轮砍字按 **4 字节/scalar** 估，而 L1 的实际上限是 **6 字节**（控制字符编成
///    `\u00XX`），估高了会一轮砍空，故每轮最多砍 `chars / 2` 兜住（
///    `control_chars_cost_six_bytes_and_must_not_empty_the_body`）；真正的根治是
///    `prepare_outbound` 字节化，本期不改公共函数语义，才在平台侧补这道闸门；
/// 2. `caps.max_message_length` 小于标记本身（<13 字符）时，输出会带标记并超出该上限；
///    这种 caps 不是飞书会用的量级（设计 §6.3 取 7400）。
pub(crate) fn shrink_to_card_budget(
    text: &str,
    caps: &PlatformCaps,
    at_prefix_len: usize,
) -> String {
    let budget = L1_BYTE_BUDGET.saturating_sub(at_prefix_len);
    // 第一道：字符闸门（基座口径，含 Markdown 投影）。这里要的是**单条卡片**的正文，所以
    // 取第一段——飞书是可编辑平台（`PlatformCaps::feishu().supports_edit == true`），
    // `prepare_outbound` 在编辑平台上只截断不分段，恒为一段。传入非编辑 caps 时后续段会被
    // 丢弃，那是调用方的 caps 用错了（Task 10 传 feishu caps）；下面的 debug_assert 把这种
    // 静默丢段变成开发期可见的失败。
    let prepared = prepare_outbound(text, caps);
    debug_assert_eq!(
        prepared.segments.len(),
        1,
        "卡片是一条消息，但 prepare_outbound 分了 {} 段：caps.supports_edit 用错了，第 2 段起会被静默丢弃",
        prepared.segments.len()
    );
    debug_assert!(
        !prepared.segments.is_empty(),
        "prepare_outbound 从不返回零段"
    );
    let mut body = prepared.segments.into_iter().next().unwrap_or_default();

    // **终止性闸门（评审第 6 条）**。预算若小于"空正文 + 一条截断标记"在 L1 里的长度，
    // `over` 永远回不到 0：那一刻起 `chars` 恒为 0、砍无可砍，而 `MAX_SHRINK_ITERATIONS`
    // 只改**砍幅**不做 bail ⇒ 循环不终止。夹住下限，`over` 就必然可达 0。
    // 今天入口 `bounded_card_body` 的前缀 ≤ ~130B，够不到这里；加这一手是为了**不再让
    // 防挂死保证依赖 `is_safe_at_id` 那个未经批准的 64 上限**。
    let budget = budget.max(build_card_content(TRUNCATION_MARKER).len());

    // 常见路径：第一道的产物已经落进第二道的字节预算，原样返回，不加截断标记。
    if build_card_content(&body).len() <= budget {
        return body;
    }

    let marker_chars = TRUNCATION_MARKER.chars().count();
    let mut chars = body.chars().count();
    let mut iterations = 0usize;
    loop {
        // 标记先拼上再量，它占的字节和字符就都算进预算（不会砍完再随手贴上撑爆）。
        let candidate = format!("{}{}", body, TRUNCATION_MARKER);
        let over = build_card_content(&candidate).len().saturating_sub(budget);
        if over == 0 {
            debug_assert!(
                iterations <= MAX_SHRINK_ITERATIONS,
                "回退轮数 {iterations} 超过上限 {MAX_SHRINK_ITERATIONS}：触顶轮的保守砍法没生效，预算/膨胀常数可能被改坏"
            );
            return candidate;
        }
        iterations += 1;
        // 每标量在 L1 至少占 1 字节，所以砍 `over` 个字符必然省 ≥ `over` 字节，下一轮必返回。
        let drop = if iterations >= MAX_SHRINK_ITERATIONS {
            debug!(
                iterations,
                over, "字节闸门触顶，改用砍 over 个字符的保守回退（正常输入不该到这里）"
            );
            over.max(1)
        } else {
            // `over / 4` 是设计 §6.3 的 4 字节/scalar 上限启发（CJK/emoji 一轮就收敛）。
            // 但**上限其实是 6**（控制字符在 L1 编成 `\u00XX`），高估会让一轮砍掉比正文还多
            // 的字符、把正文砍空，所以每轮最多砍一半（也保证 `drop ≥ 1` 的单调递减）。
            (over / 4).max(1).min((chars / 2).max(1))
        };
        let mut keep = chars.saturating_sub(drop);
        if caps.max_message_length != 0 {
            // 标记的字符数同样要留在 `max_message_length` 里面（幂等的前提）；
            // `max_message_length == 0` 是基座的"不限"语义，此时不强加。
            keep = keep.min(caps.max_message_length.saturating_sub(marker_chars));
        }
        // `keep <= chars - 1`（`drop ≥ 1`，clamp 只会砍更多），所以循环必然推进。
        body = head_chars(&body, keep).to_string();
        chars = keep;
    }
}

/// 拼出 `POST /im/v1/messages` 的**卡片请求体 JSON**（L2），供 [`body_over_limit`] 计量。
///
/// Task 10 发送与本地计量都必须走这里：外层键集合与 id/uuid 的真实长度决定了 L2 相对 L1
/// 的净增（本模块测试实测 147B），拼装的形状一改，那个数和终闸判定就一起跟着变——把拼装
/// 收在一个函数里，才不会出现"测试用手工串、线上用另一个串"的假精度。
///
/// **名字里的"card"是承重的**（Task 10 Step 3.5 把它从通用名 `request_body_for` 改过来）：
/// `msg_type` 在本函数里**硬编码 `"interactive"`**，而 `outer = 147` 与净头寸 `365` 两个
/// 实测值正是**在 `msg_type = "interactive"` 这个形状上**量出来的。通用名会让下一个调用方
/// 以为它是个中立拼装器，顺手塞进别的 msg_type，那 147/365 立刻变成"描述一条没人发送的
/// 请求体"。媒体出站（`msg_type = image` / `file`）走 [`media_request_body_for`]。
///
/// - `receive_id` 必须是**已剥掉我们 `chat:`/`user:` 前缀**的平台 id（`receive_id_type_for`
///   只负责 query 参数，前缀剥离归 `platform.rs`，本函数不猜规则）；
/// - `uuid` 用 [`crate::protocol::send_uuid`] 的产物即可（≤50 字符上限，设计 §6.4）；
/// - `content` 是 [`crate::protocol::build_card_content`] 的返回值（L1，JSON 字符串）。
pub(crate) fn card_request_body_for(receive_id: &str, content_json: &str, uuid: &str) -> String {
    request_body_for(receive_id, "interactive", content_json, uuid)
}

/// 媒体出站（`msg_type = image` / `file`）的请求体。**不参与字节预算**：正文只是一个
/// 资源 key（`{"image_key":"img_v2_…"}`，几十字节量级），撞不到 30000，所以
/// `outer = 147` / 净头寸 `365` 那套算式与它无关——别拿它去复核卡片预算。
pub(crate) fn media_request_body_for(
    receive_id: &str,
    msg_type: &str,
    content_json: &str,
    uuid: &str,
) -> String {
    request_body_for(receive_id, msg_type, content_json, uuid)
}

fn request_body_for(receive_id: &str, msg_type: &str, content_json: &str, uuid: &str) -> String {
    serde_json::json!({
        "receive_id": receive_id,
        "msg_type": msg_type,
        "content": content_json,
        "uuid": uuid,
    })
    .to_string()
}

/// 溢出续卡每张的首行标记（评审 C-1 / DoD G2"终态等于完整回复"）。
///
/// 续卡不是新答案，是上一条被闸门砍掉的尾巴，所以第一行必须自己说清这一点。
pub(crate) const CONTINUATION_PREFIX: &str = "（接上条）\n";

/// 一个回合最多能变成几张卡（首卡 + 续卡）。
///
/// 取基座的 `MAX_OUTBOUND_SEGMENTS` 同一个数：**非编辑平台本来就规定一条长答案最多
/// 3 条消息**，所以"编辑平台因溢出而多出的卡"用同一个上限，既对齐 §2 反目标
/// （不做消息风暴），也不引入第二个需要解释的常数。触顶仍剩尾巴 ⇒ `warn!` 点名丢了多少。
pub(crate) const MAX_TURN_CARDS: usize = MAX_OUTBOUND_SEGMENTS;

/// 送完这张卡之后，`pending` 里**还没上线**的那一段（`None` = 已经送干净了）。
///
/// 这是 C-1 溢出续卡的唯一推进依据，而且它是**读回线上真正交付了什么**算出来的，
/// 不是重算闸门砍点：
///
/// - `card_text` 是 [`bounded_card_body`] 的第二个返回值 = `at_prefix` + 两道闸门的产物；
/// - 两道闸门都只做"取标量前缀 + 贴尾部标记"（`shrink_to_card_budget` 与 L2 回退重切
///   都走 `head_chars`），所以**剥掉 at 前缀与尾部的 `TRUNCATION_MARKER` / `…` 之后，
///   它就是 `project_once(pending)` 的一个标量前缀**；
/// - 尾巴 = 投影正文里那个前缀长度之后的部分。
///
/// 为什么不按第一道闸门自己算砍点（`max - 1` 个标量）：第二道（L1 字节）与终闸（L2）
/// 会砍得**更狠**，按第一道算就会把那一段漏掉——正是 C-1 要修的缺陷形状。这样写还
/// 顺带覆盖了 emoji / 控制字符正文。
///
/// `shortcut:` 若正文本来就以 `…` 结尾，这里会多剥一个标量 ⇒ 下一张卡**重复**一个字符
/// 而不是少一个。重复比丢字好（G2 要的是完整回复），且真机概率极低。
pub(crate) fn undelivered(
    at_prefix: &str,
    card_text: &str,
    pending: &str,
    caps: &PlatformCaps,
) -> Option<String> {
    // 标记的叠放顺序决定了剥离顺序：第一道贴 `…`，第二道/终闸在其后追加
    // `TRUNCATION_MARKER`（`shrink_to_card_budget` 的 candidate、L2 回退的 `:354`），
    // 所以反序剥。每一步都基于上一步的结果，**不能**都从 `card_text` 起算。
    let without_head_prefix = card_text.strip_prefix(at_prefix).unwrap_or(card_text);
    let without_byte_marker = without_head_prefix
        .strip_suffix(TRUNCATION_MARKER)
        .unwrap_or(without_head_prefix);
    let delivered = without_byte_marker
        .strip_suffix('…')
        .unwrap_or(without_byte_marker)
        .chars()
        .count();
    let projected = project_once(pending, caps);
    let total = projected.chars().count();
    if delivered >= total {
        return None;
    }
    let tail: String = projected.chars().skip(delivered).collect();
    (!tail.trim().is_empty()).then_some(tail)
}

/// 只做投影、不做长度闸门的那一步（与 [`prepare_outbound`] 的 `:99-103` 同一判据），
/// 保证 `undelivered` 量的标量偏移与闸门看到的完全是同一串字符。
fn project_once(text: &str, caps: &PlatformCaps) -> String {
    if text.trim().is_empty() {
        text.to_string()
    } else {
        prepare_markdown_for_platform(text, &caps.markdown_features)
    }
}

/// 卡片**编辑**（`PATCH /im/v1/messages/{id}`）的请求体：只有 `content` 一个键。
///
/// C7 的编辑接口不重发 `receive_id` / `msg_type` / `uuid`，所以这层信封比 POST 的小；
/// 但体积上限与发送**一致**（C7 末句），因此它同样必须过 [`bounded_card_body`] 的终闸
/// ——不能因为"这是编辑"就跳过字节复核。
pub(crate) fn card_edit_request_body(content_json: &str) -> String {
    serde_json::json!({ "content": content_json }).to_string()
}

/// 出站 at 前缀在 **L1 里**占的真实字节数（评审第 1 条）。
///
/// **不能用 `at_prefix.len()`**：前缀跟正文一起被 `build_card_content` 做 JSON 字符串转义，
/// 末尾那个 `\n` 在 L1 里是 `\n` **两个字节**。实测 `"<at id=ou_0123456789abcdef></at>\n"`
/// 原始 33B → L1 里 **34B**。按原始长度扣就少扣 1B，于是"正文 + 前缀 ≤ 29488"这句话
/// 差一字节为假。
///
/// 用两次作差算、不手写 `+1`：将来若前缀里多出别的可转义字符（引号/反斜杠），这里自动跟上。
pub(crate) fn at_prefix_l1_cost(at_prefix: &str) -> usize {
    build_card_content(at_prefix).len() - build_card_content("").len()
}

/// 卡片出站请求体的**唯一生产者**：L1 收紧 → 拼上出站 at 前缀 → 包成 L2 → 撞终闸就回退重切。
///
/// 返回 `(要逐字节上线的请求体, 最终卡片正文)`。调用方必须把第一个值**原样**当 HTTP body 发。
///
/// **订正（评审 I-3 期间实测）**：此处原先写"不能用 `.json(&Value)`，后者会重排键、
/// `outer = 147` 作废"——**那句是错的**。本仓库 `serde_json` 未开 `preserve_order`
/// （`cargo tree -e features` 确认，`Value::Object` 是 `BTreeMap`），键序**恒为字典序**，
/// `json!` 直出与 `Value` 往返产出同一串字节（实测两者都是
/// `{"content":…,"msg_type":…,"receive_id":…,"uuid":…}`）。选 `.body(String)` 的真实
/// 理由是**发送侧不再解析/重建一遍 JSON**：少一次往返就少一处能改坏行为的地方。
///
/// 第二个返回值是**最终卡片正文**：`platform.rs` 两个生产调用方都丢弃它（`let (body, _)`），
/// 只有本模块 `bounded_card_body_runs_the_character_gate_not_just_the_byte_gate` 用它量收紧
/// 结果。登记表存的是 `at_prefix` 本身（`OutboundMsg::at_prefix`），编辑时复用前缀串、
/// 不回收正文（每轮 edit 重新收紧）。保留而不是删掉：没有别的办法从外部观察收紧结果。
///
/// `wrap` 是信封拼装器：POST 用 [`card_request_body_for`]、PATCH 用 [`card_edit_request_body`]。
/// 两条路共用同一套字节纪律，这正是 Step 3.5 要防的——出站体一旦由调用方手搓 `json!`，
/// `101 / 147 / 365` 三处测量立刻退化成"描述一条没人发送的请求体"。
///
/// 出站 at 前缀（群聊 @ 回发送者）**在这里拼、拼在 L1 收紧之后**：`prepare_outbound` 的
/// Markdown 投影没有 `Event::Html` / `Event::InlineHtml` 臂（兜底 `_ => {}` 丢弃），前缀若在
/// 投影之前拼进正文会被**静默吃掉**——表现是"机器人回了话但没 @ 人"，而日志一切正常。
/// 前缀的成本记在 **L1 预算里**（见下面 `at_prefix_l1_cost` 那一手）：本函数按
/// `L1_BYTE_BUDGET - escaped(前缀)` 收紧正文，**不是**从
/// [`REQUEST_ENVELOPE_ALLOWANCE`] 那 365B 转义头寸里白拿（该常量适用面第 1 条）。
pub(crate) fn bounded_card_body<W: Fn(&str) -> String>(
    caps: &PlatformCaps,
    at_prefix: &str,
    text: &str,
    wrap: W,
) -> (String, String) {
    // **前缀计入 L1 预算**（Task 10 评审 C-1）。`shrink_to_card_budget` 是**贴着**预算
    // 收尾的，前缀若在收缩之后白加这 34B，L1 就会落在 (29488-34, 29488] 这段格子里越过
    // 上界：release 有 L2 回退兜住（线上不炸），但层间不变量被违反，且 debug 构建直接
    // panic —— `group_at_prefix_is_counted_in_the_l1_budget` 钉的就是这个。
    // 前缀为空（单聊、编辑旧卡）时这里就是 `L1_BYTE_BUDGET`，与旧行为逐字节一致、零成本。
    let mut card_text = format!(
        "{at_prefix}{}",
        shrink_to_card_budget(text, caps, at_prefix_l1_cost(at_prefix))
    );
    // 层间不变量：第二道（L1）的产物必须真的落进 L1 预算。今天由 `shrink_to_card_budget`
    // 保证，但两个函数分处两地，改任何一侧都可能悄悄破掉——断言把它变成可见失败，
    // release 构建里零成本。
    debug_assert!(
        fits_card_budget(&build_card_content(&card_text))
            && build_card_content(&card_text).len() <= L1_BYTE_BUDGET,
        "第二道闸门没有把 L1 收进预算"
    );
    let mut body = wrap(&build_card_content(&card_text));

    // 终闸（L2）回退重切。**这是控制字符兜底路径，不是常态**：caps 落到设计值 7400（Task 11
    // 已按 §6.5 落地）之后
    // `L2 ≤ 101 + 147 + 4×7400 = 29848 < 30000`（见 `REQUEST_ENVELOPE_ALLOWANCE` 与设计
    // §6.3 r5），只有"每标量在 L2 占 7 字节的控制字符"还能越过（生产接缝那条：
    // `outbound::tests::control_char_answer_still_needs_the_l2_recut_at_production_caps`）。
    // 预留值 30000 时代的高频触发已经不存在，所以按"偶尔走一遍"实现，不把它当主路径优化。
    let mut rounds = 0usize;
    while body_over_limit(&body) && rounds < MAX_L2_ROUNDS {
        rounds += 1;
        let over = body.len() - CARD_BODY_BYTE_LIMIT;
        // 先**剥掉**上一轮的标记再砍：不剥的话每轮都往后贴一条，轮数一多正文反而变长，
        // 循环永不收敛。剥完砍尾，再贴恰好一条。
        let base = card_text
            .strip_suffix(TRUNCATION_MARKER)
            .unwrap_or(&card_text);
        let chars = base.chars().count();
        // 每个标量在 L2 至多 7 字节（控制字符 `\u00XX` 外层还要再转义一次），所以砍
        // `over/7 + 1` 个大约一轮就够；那个 `+ 1` 保证严格递减 ⇒ 循环必然推进。
        let keep = chars.saturating_sub(over / 7 + 1);
        card_text = format!("{}{}", head_chars(base, keep), TRUNCATION_MARKER);
        body = wrap(&build_card_content(&card_text));
    }
    if body_over_limit(&body) {
        // 到这一步只剩"光标记就超限"的畸形输入；宁可发出去让平台按 230025 判，
        // 也不在这里静默丢消息（正文带着截断标记，用户看得见）。
        debug!(len = body.len(), "卡片请求体回退触顶仍未进预算，按原样发送");
    }
    (body, card_text)
}

/// [`bounded_card_body`] 的 L2 回退轮数上限（防死循环；正常一轮就够）。
const MAX_L2_ROUNDS: usize = 16;

/// 终闸（**L2**）：整个序列化后的请求体是否已超飞书硬限。
///
/// Task 10 在 [`card_request_body_for`] 拼出请求体之后、发 HTTP 之前调用——它量的是包含
/// `receive_id` / `msg_type` / `uuid` 的整个 POST body，是第二道（L1）覆盖不到的那层
/// 转义膨胀的最终兜底。边界与 `protocol::fits_card_budget` 一致：**`<=` 通过**。
///
/// 注意分母：这里复用的 `protocol::CARD_BODY_BYTE_LIMIT` 在 C6 里说的是"卡片**请求体**
/// ≤30KB"，本函数把它当 **L2 分母**用（这才是飞书原话的口径）；而第二道用的是
/// `L2 分母 − 头寸` 去量 L1。同一个常量在两处扮演两个层的分母，别看成同一层。
pub(crate) fn body_over_limit(request_body_json: &str) -> bool {
    request_body_json.len() > CARD_BODY_BYTE_LIMIT
}

/// 取 `text` 的前 `keep` 个标量。`char_indices` 给出的偏移天然是 char 边界，所以不可能
/// 劈开 emoji / 4 字节标量。
pub(crate) fn head_chars(text: &str, keep: usize) -> &str {
    text.char_indices()
        .nth(keep)
        .map_or(text, |(byte, _)| &text[..byte])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{fits_card_budget, send_uuid};
    use robit_chatbot::adapter::MarkdownFeatures;

    /// 自建 caps：刻意**不读** `PlatformCaps::feishu()` 的 `max_message_length`——本模块要
    /// 同时钉住 7400（§6.5 的设计值，Task 11 已落地）与 30000（预留值，`escape_dense_*` /
    /// `control_chars_*` 靠它复现"第二道贴预算收尾仍破终闸"那个格子）两种口径，基座取值
    /// 怎么变都不影响这里的算术。
    /// 形状照 `robit-chatbot/src/outbound.rs` 测试区的 `edit_caps(max_len)`；字段逐条
    /// 显式赋值（`PlatformCaps` 是 `#[non_exhaustive]`，跨 crate 不能写字面量），这样
    /// `supports_edit` 也不藏在某个 preset 里。
    fn card_caps(max_len: usize) -> PlatformCaps {
        let mut caps = PlatformCaps::default();
        caps.supports_edit = true;
        caps.returns_msg_id = true;
        caps.supports_markdown = true;
        caps.markdown_features = MarkdownFeatures::feishu();
        caps.max_message_length = max_len;
        caps
    }

    /// 正文过 envelope 之后的 **L1 字节数**（测试断言的比较对象，别和"预算"混称）。
    fn l1_len(body: &str) -> usize {
        build_card_content(body).len()
    }

    /// L2 请求体的拼装**必须走生产函数** [`card_request_body_for`]（Task 10 也用它），否则
    /// "外层净增 147B"只是测试里手搓的假精度。id 取真实长度（`oc_` + 32 hex），uuid 取
    /// [`send_uuid`] 的产物（设计 §6.4 的 ≤50 字符形态）。
    const FIXTURE_RECEIVE_ID: &str = "oc_a0deea595d5f4f15c0e3a4d33ac59d2b";

    fn request_body(card: &str) -> String {
        card_request_body_for(FIXTURE_RECEIVE_ID, card, &send_uuid("task-6-fixture", 3))
    }

    /// 空正文时 L2 相对 L1 的净增（外层键名 + receive_id + uuid + L1 结构字符被再转义）。
    /// 这是 `REQUEST_ENVELOPE_ALLOWANCE` 要覆盖的固定开销，两条 L2 测试都用它。
    fn outer_overhead() -> usize {
        let l1 = build_card_content("");
        request_body(&l1).len() - l1.len()
    }

    /// 非恒真的 char 边界检查：`head` 必须是 `hay` 的**整标量前缀**——即 `head` 的字节长度
    /// 在 `hay` 里落在一个标量的起始处。`str::is_char_boundary(self.len())` 对
    /// `index == len` 恒真（std 语义），所以拿它量返回值本身是**空断言**，必须拿原文量。
    fn head_is_scalar_aligned(hay: &str, head: &str) -> bool {
        match hay.as_bytes().get(head.len()) {
            Some(&b) => !(128..=191).contains(&b),
            None => hay.len() == head.len(),
        }
    }

    // ------------------------------------------------------- 第一道 / 第二道分工

    #[test]
    fn pure_cjk_7400_chars_fits_budget() {
        // 设计 §6.3 的算术前提：7400 个 CJK（3B/字）过第一道就够，第二道不该动它。
        let caps = card_caps(7400);
        let text = "中".repeat(7400);
        assert_eq!(
            l1_len(&text),
            22_301,
            "空信封 101B + 7400×3B：fixture 的字节口径必须钉住"
        );
        let out = shrink_to_card_budget(&text, &caps, 0);
        assert_eq!(out, text, "预算内必须逐字不改（不加标记）");
    }

    #[test]
    fn emoji_heavy_text_is_shrunk_by_bytes_not_chars() {
        // 同一个 caps、同一条代码路径，唯一差别是字节数：7000 个 🚀（L1 28_101B）在预算
        // 内原样通过，9000 个 🚀（L1 36_101B）必须被**字节**闸门收紧。
        let caps = card_caps(9000);
        let under = "🚀".repeat(7000);
        assert_eq!(
            l1_len(&under),
            28_101,
            "7000×4B + 101B：这个 fixture 的 L1 在预算内（28_101 <= 29_488）"
        );
        assert_eq!(
            shrink_to_card_budget(&under, &caps, 0),
            under,
            "字符闸门与字节闸门都没理由动它"
        );

        let over = "🚀".repeat(9000);
        assert!(l1_len(&over) > CARD_BODY_BYTE_LIMIT - REQUEST_ENVELOPE_ALLOWANCE);
        let out = shrink_to_card_budget(&over, &caps, 0);
        assert!(
            out.chars().count() < over.chars().count(),
            "字节闸门必须收紧：{} chars 原样返回说明它没生效",
            over.chars().count()
        );
        assert!(l1_len(&out) <= CARD_BODY_BYTE_LIMIT - REQUEST_ENVELOPE_ALLOWANCE);
        assert!(out.ends_with(TRUNCATION_MARKER), "收紧必须留下可见标记");
    }

    #[test]
    fn quotes_and_newlines_count_double() {
        // `"` / `\` / `\n` 各 5000 个：UTF-8 各 1 字节，但过 JSON 各变 2 字节，所以
        // "字符数没超"完全不代表"字节数没超"。
        let caps = card_caps(30_000);
        let text = "x\"y\\z\n".repeat(5000);
        let candidate = prepare_outbound(&text, &caps)
            .segments
            .into_iter()
            .next()
            .unwrap();
        assert!(
            candidate.chars().count() <= caps.max_message_length,
            "fixture 必须先过第一道（字符口径），否则这条测不到字节口径"
        );
        assert!(
            l1_len(&candidate) > CARD_BODY_BYTE_LIMIT - REQUEST_ENVELOPE_ALLOWANCE,
            "fixture 必须真的超字节预算，否则这条是空过：l1={}",
            l1_len(&candidate)
        );

        let out = shrink_to_card_budget(&text, &caps, 0);
        assert!(l1_len(&out) < CARD_BODY_BYTE_LIMIT, "l1={}", l1_len(&out));
        assert!(l1_len(&out) <= CARD_BODY_BYTE_LIMIT - REQUEST_ENVELOPE_ALLOWANCE);
        assert!(out.chars().count() < candidate.chars().count());
    }

    #[test]
    fn allowance_is_reserved_before_the_hard_limit() {
        // 头寸必须真的咬下去：L1 落在 [29_488, 30_000] 区间的正文，`fits_card_budget`
        // 说"能发"，而第二道（L1 字节）仍然要收紧。
        let caps = card_caps(30_000);
        let text = "x".repeat(29_600);
        let l1 = build_card_content(&text);
        assert!(
            fits_card_budget(&l1),
            "fixture 必须按 protocol 自己的口径合法：l1={}",
            l1.len()
        );
        assert!(l1.len() > CARD_BODY_BYTE_LIMIT - REQUEST_ENVELOPE_ALLOWANCE);

        let out = shrink_to_card_budget(&text, &caps, 0);
        assert!(
            l1_len(&out) <= CARD_BODY_BYTE_LIMIT - REQUEST_ENVELOPE_ALLOWANCE,
            "没有头寸时这条会原样返回 29_701B 的正文：l1={}",
            l1_len(&out)
        );
        assert!(out.chars().count() < text.chars().count());
    }

    #[test]
    fn empty_text_stays_empty() {
        // 空正文不能因为"要加标记"就变成一条只有标记的卡片。
        let caps = card_caps(7400);
        assert_eq!(shrink_to_card_budget("", &caps, 0), "");
    }

    // ----------------------------------------------------------- 截断点安全性

    #[test]
    fn alignment_check_is_not_a_tautology() {
        // 这条是 Important-2 的证据本体：旧写法 `out.is_char_boundary(out.len())` 对**任何**
        // 合法 &str 都恒真（std 规定 index == len 即为边界），所以它钉不住"砍点劈开标量"；
        // 新写法拿**原正文**量砍点的字节偏移，才能把劈开的标量判出来。
        let s = "🚀中";
        assert!(head_is_scalar_aligned(s, "🚀"), "对齐的前缀必须判真");
        // 劈开 🚀（4 字节）后 lossy 补出来的产物：旧断言恒真，新断言必须判假。
        let split = String::from_utf8_lossy(&s.as_bytes()[..3]).to_string();
        assert!(
            split.is_char_boundary(split.len()),
            "旧断言对劈开的产物也说真 —— 这正是它没牙齿的原因"
        );
        assert!(
            !head_is_scalar_aligned(s, &split),
            "新断言必须把劈开标量的产物判假：{split:?}"
        );
        // 完整前缀仍然判真（不误报）。
        assert!(head_is_scalar_aligned(s, ""));
        assert!(head_is_scalar_aligned(s, s));
    }

    #[test]
    fn never_splits_a_scalar() {
        // 4 字节标量为主的混合正文（平均 3.75B/字），字符上限放到 9000，于是
        // len ≳ 7827（阈值推算见下）的长度**必然**走收紧路径——收紧才是真的在切字符串。
        // 断言的比较对象是"砍点的字节偏移在原正文里是否落在标量起始处"，不是返回值自身的
        // `is_char_boundary(len)`：std 规定 index == len 恒为边界，那条对任何 &str 都真。
        let caps = card_caps(9000);
        let unit: Vec<char> = vec!['🚀', '🚀', '🚀', '中'];
        let (mut coarse_cuts, mut dense_cuts) = (0usize, 0usize);
        // 成本分配（实测，不是猜）：非收紧区每条 1.7ms，收紧区每条 9~21ms（每轮都要
        // `format!` + `build_card_content` 量一遍 30KB），所以贵的恰恰是**收紧区**。
        // 200 条逐条扫 = 22.2s；下面这套采样把同一条测试压到 ~1.2s，覆盖不减：
        // - 阈值附近 7801..=7812 逐条（边界行为最密）；
        // - 7801..=9000 按步长 37 采样：37 mod 4 == 1（字符周期 4）、37 mod 15 == 7
        //   （字节周期 15），所以每一轮都落到不同的对齐相位上，4 个字符相位与 15 个字节
        //   相位都被反复覆盖。
        for len in (1..=7800usize).step_by(97) {
            coarse_cuts += scan(len, &unit, &caps) as usize;
        }
        for len in 7801..=7812usize {
            dense_cuts += scan(len, &unit, &caps) as usize;
        }
        for len in (7813..=9000usize).step_by(37) {
            dense_cuts += scan(len, &unit, &caps) as usize;
        }
        // 阈值反推：一个周期 4 字 = 15B（3×4B emoji + 1×3B CJK ⇒ 3.75B/字），正文要
        // > 29488 − 101(信封) − 38(标记 L1 成本，推算) = 29349B 才触发 ⇒ len ≥ 约 7827 字。
        // 两侧都钉住，免得将来改夹具/预算后"逐条扫的其实是空跑"。
        assert_eq!(coarse_cuts, 0, "大步长区出现了收紧 ⇒ 阈值算低了");
        assert!(
            dense_cuts > 20,
            "收紧区只有 {dense_cuts} 条被砍 ⇒ 阈值算高了，采样在扫空跑"
        );

        /// 跑一条长度：钉住"砍点对齐 / 是原文前缀 / 没有 U+FFFD / 非空"，返回是否真被收紧。
        /// 阈值推算：一个周期 4 字 = 15B（3×4B emoji + 1×3B CJK ⇒ 3.75B/字），
        /// `(29488 预算 − 101 信封 − 38 标记) / 3.75 ≈ 7827` 字以下根本不触发第二道。
        fn scan(len: usize, unit: &[char], caps: &PlatformCaps) -> bool {
            let text: String = (0..len).map(|i| unit[i % unit.len()]).collect();
            let candidate = prepare_outbound(&text, caps)
                .segments
                .into_iter()
                .next()
                .unwrap();
            let out = shrink_to_card_budget(&text, caps, 0);
            assert!(!out.is_empty(), "len {len} 输出为空");
            let head = out.strip_suffix(TRUNCATION_MARKER).unwrap_or(&out);
            assert!(
                candidate.starts_with(head),
                "len {len} 保留段不是原文的连续前缀（head={}B cand={}B）",
                head.len(),
                candidate.len()
            );
            assert!(
                head_is_scalar_aligned(&candidate, head),
                "len {len} 砍点落在标量内部（byte {}）",
                head.len()
            );
            assert!(
                !out.contains('\u{FFFD}'),
                "len {len} 产物里有替换符 ⇒ 有标量被劈开后又被凑数"
            );
            head.len() < candidate.len()
        }
    }

    #[test]
    fn idempotent() {
        // 与 robit-chatbot/src/outbound.rs 的同名前提对齐：第二遍调用必须是 no-op。
        let caps = card_caps(7400);
        let fixtures = [
            String::new(),
            "短句".to_string(),
            "中".repeat(7400),
            "🚀".repeat(7400),
            "\"".repeat(20_000),
            "x\"y\\z\n".repeat(5000),
        ];
        let mut byte_gated = 0usize;
        for text in &fixtures {
            let once = shrink_to_card_budget(text, &caps, 0);
            let twice = shrink_to_card_budget(&once, &caps, 0);
            assert_eq!(
                once,
                twice,
                "第二次调用改动了输出（len {} -> {}）",
                once.chars().count(),
                twice.chars().count()
            );
            assert!(
                once.chars().count() <= caps.max_message_length,
                "输出超出字符上限：{} > {}",
                once.chars().count(),
                caps.max_message_length
            );
            if once.ends_with(TRUNCATION_MARKER) {
                byte_gated += 1;
            }
        }
        // 至少一条 fixture 真的走过字节闸门（标记只有第二道会贴），否则这条只是在测
        // pass-through，测不到"截断之后再截断"的幂等。
        // 绊线：数的是"返回值以 TRUNCATION_MARKER 结尾"，而标记只有第二道会贴。
        // 上面 6 条 fixture 里**只有 `"🚀".repeat(7400)` 走第二道**（实测 L1=29701 > 29488，
        // 见 `truncation_marker_is_counted_in_budget`）；`"中".repeat(7400)`（实测 22301B，
        // 本模块 `pure_cjk_7400_chars_fits_budget` 钉住）与 `"\"".repeat(20_000)`、
        // `"x\"y\\z\n".repeat(5000)` 都只被第一道截断（后两条 L1 远在预算内，推算）。
        // 换掉或调小 emoji 那条 fixture 会让本断言静默失效 ⇒ 改夹具必须回来看这行。
        assert!(byte_gated >= 1, "没有 fixture 走到字节闸门，幂等断言是空跑");
    }

    #[test]
    fn truncation_marker_is_counted_in_budget() {
        // 标记本身占字符也占字节：收紧后的输出必须**连同标记**一起满足两个预算。
        let caps = card_caps(7400);
        let out = shrink_to_card_budget(&"🚀".repeat(7400), &caps, 0);
        assert!(
            out.ends_with(TRUNCATION_MARKER),
            "收紧却没带标记（只报长度）：chars={} l1={}",
            out.chars().count(),
            l1_len(&out)
        );
        let marker_chars = TRUNCATION_MARKER.chars().count();
        assert_eq!(marker_chars, 13, "标记字符数变了，预算口径要重算");
        assert!(
            out.chars().count() <= caps.max_message_length,
            "标记的字符没算进预算：{}",
            out.chars().count()
        );
        let without_marker = out.replace(TRUNCATION_MARKER, "");
        assert!(
            l1_len(&out) <= CARD_BODY_BYTE_LIMIT - REQUEST_ENVELOPE_ALLOWANCE,
            "标记的字节没算进预算：带标记 {}B / 不带 {}B",
            l1_len(&out),
            l1_len(&without_marker)
        );
        // 标记确实计入了两次：去掉标记的正文比带标记的短（比较对象是同一个 out 的两种测法）
        assert!(
            l1_len(&without_marker) < l1_len(&out),
            "输出里根本没带标记，上面的预算断言也就测不到标记：l1={}",
            l1_len(&out)
        );
        // 而且不是"顺手砍掉大半"才满足预算：收紧必须贴着预算收（不多砍字符）。
        assert!(
            l1_len(&out) > CARD_BODY_BYTE_LIMIT - REQUEST_ENVELOPE_ALLOWANCE - 8,
            "收紧远离预算，说明砍得过狠：l1={}",
            l1_len(&out)
        );
    }

    // -------------------------------------------------------------- L2 最终闸门

    #[test]
    fn body_over_limit_boundary_is_inclusive() {
        // `<=` 通过、`>` 拦下：与 fits_card_budget 同一严格性（设计 §6.3"超过才回退"）。
        assert!(!body_over_limit(&"x".repeat(30_000)));
        assert!(body_over_limit(&"x".repeat(30_001)));
    }

    #[test]
    fn request_envelope_allowance_covers_the_measured_outer_layer() {
        // `REQUEST_ENVELOPE_ALLOWANCE = 512` 的依据必须是量出来的，不是散文：空正文时
        // L2 相对 L1 的净增 = 外层键名 + 真实长度 receive_id + send_uuid 产物 + L1 自身
        // 结构字符被再转义。头寸要为它留出足够余量。
        let l1 = build_card_content("");
        let outer = outer_overhead();
        assert_eq!(
            l1.len(),
            101,
            "空信封 101B 是 §6.3 算术的前提（Task 5 实测）"
        );
        assert_eq!(
            outer,
            147,
            "外层请求体净增变了（receive_id {}B + send_uuid 产物）",
            FIXTURE_RECEIVE_ID.len()
        );
        assert!(
            outer * 2 < REQUEST_ENVELOPE_ALLOWANCE,
            "外层净额 {outer}B 相对头寸 {}B 太紧",
            REQUEST_ENVELOPE_ALLOWANCE
        );

        // 头寸的真实适用面：`L2 − L1 = outer + 2×(正文里 `"`/`\` 数) + 1×(换行数)`。
        // 用一个独立实测点校验这个式子（1000 个引号），式子错了 doc 就得改。
        let dense = build_card_content(&"\"".repeat(1000));
        let dense_body = request_body(&dense);
        assert_eq!(
            dense_body.len() - dense.len(),
            outer + 2 * 1000,
            "L2−L1 的转义增量式子与实测不符：l1={}, l2={}",
            dense.len(),
            dense_body.len()
        );
        // 于是留给正文转义的净头寸只有这么多（写进 doc，别当"反正有 512"）：
        assert_eq!(
            REQUEST_ENVELOPE_ALLOWANCE - outer,
            365,
            "第二道贴着预算收尾，超出这个转义增量就必须靠 Task 10 的 L2 回退"
        );
    }

    #[test]
    fn l1_legal_body_can_be_l2_illegal() {
        // 两层 JSON（C10 / §6.3 r9）：极端转义密集的正文过得了 L1 闸门却远过不了 L2，
        // 这就是 body_over_limit 不能被第二道（L1）替代的原因。
        let caps = card_caps(30_000);
        let text = "\"".repeat(14_000);
        let out = shrink_to_card_budget(&text, &caps, 0);
        let l1 = build_card_content(&out);
        assert!(
            fits_card_budget(&l1),
            "fixture 应当过第二道（L1 口径）：l1={}",
            l1.len()
        );
        let body = request_body(&l1);
        assert!(
            body_over_limit(&body),
            "转义膨胀后的请求体必须被 L2 闸门拦下：l1={}, l2={}",
            l1.len(),
            body.len()
        );
    }

    #[test]
    fn escape_dense_reply_passes_l1_but_fails_l2() {
        // 真·典型的长回复：几百行代码式文本，每行带引号与换行。**不需要**任何对抗性输入，
        // 第二道按 L1 贴着 29488 收尾，外层再转义一次就把 L2 顶过 30000。
        // 这条是给 Task 10 的输入：第二道过 ≠ 终闸过，撞到这里必须回退重切，不能只 warn。
        let caps = card_caps(30_000);
        let text = (0..1100)
            .map(|i| format!("let msg{i} = \"第{i}行说明\"; // 注释\n"))
            .collect::<String>();
        let out = shrink_to_card_budget(&text, &caps, 0);
        let l1 = build_card_content(&out);
        let body = request_body(&l1);

        let quotes = out.matches('"').count();
        let newlines = out.matches('\n').count();
        assert!(quotes > 300, "fixture 得有数百处引号才是常态密度：{quotes}");
        assert!(
            newlines > 300,
            "fixture 得有数百处换行才是常态密度：{newlines}"
        );
        assert!(
            l1.len() <= CARD_BODY_BYTE_LIMIT - REQUEST_ENVELOPE_ALLOWANCE,
            "这条的前提是第二道放行：l1={}",
            l1.len()
        );
        assert_eq!(
            body.len() - l1.len(),
            outer_overhead() + 2 * quotes + newlines,
            "L2−L1 增量式子在典型正文上不成立：l1={}, l2={}, quotes={quotes}, nl={newlines}",
            l1.len(),
            body.len()
        );
        assert!(
            body_over_limit(&body),
            "典型 29KB 级密集回复本应撞终闸（Task 10 得回退）：l1={}, l2={}",
            l1.len(),
            body.len()
        );

        // 对照：短到 L2 也用不完头寸时，两道一起过——头寸不是摆设。
        let short = (0..200)
            .map(|i| format!("let msg{i} = \"第{i}行说明\"; // 注释\n"))
            .collect::<String>();
        let short_out = shrink_to_card_budget(&short, &caps, 0);
        assert_eq!(short_out, short, "短文两道都不该动手");
        assert!(!body_over_limit(&request_body(&build_card_content(
            &short_out
        ))));
    }

    #[test]
    fn control_chars_cost_six_bytes_and_must_not_empty_the_body() {
        // `over / 4` 的 4 字节/scalar 假设在 **L1 口径**下不成立：serde_json 把 0x00-0x1F
        // 里除 `\n`/`\r`/`\t` 外的控制字符编成 `\u00XX` = **6 字节**。此时 `over / 4`
        // 会高估每字符成本 → 一轮砍掉比正文还多的"字符" → 正文被砍空、只剩标记。
        let one = build_card_content("\u{1}");
        assert_eq!(
            one.len(),
            107,
            "单个控制字符在 L1 占 6 字节（101 信封 + 6）"
        );

        let caps = card_caps(30_000);
        let text = "\u{1}".repeat(20_000);
        let candidate = prepare_outbound(&text, &caps)
            .segments
            .into_iter()
            .next()
            .unwrap();
        assert!(
            l1_len(&candidate) > CARD_BODY_BYTE_LIMIT - REQUEST_ENVELOPE_ALLOWANCE,
            "fixture 必须超预算，否则测不到回退：l1={}",
            l1_len(&candidate)
        );
        assert_eq!(
            candidate.chars().count(),
            20_000,
            "投影必须原样保住这 20000 个控制字符（口径前提）"
        );

        let marker_chars = TRUNCATION_MARKER.chars().count();
        let out = shrink_to_card_budget(&text, &caps, 0);
        assert!(
            out.chars().count() > marker_chars,
            "正文被砍到只剩标记：chars={}",
            out.chars().count()
        );
        // 理论可保留上限（推算）：(29_488 - 101 - 38 标记) / 6 ≈ 4891 个字符。
        // 保守砍法只要留住这个量级的正文就算达标，不能被 4 字节假设误伤成空。
        assert!(
            out.chars().count() >= 4_500,
            "砍得过狠（远少于可保留量）：chars={}",
            out.chars().count()
        );
        assert!(l1_len(&out) <= CARD_BODY_BYTE_LIMIT - REQUEST_ENVELOPE_ALLOWANCE);
        assert!(out.ends_with(TRUNCATION_MARKER));
        // 控制字符就是"caps 落地到 7400 之后仍能破 L2"的那条路：每字 L1 6B / L2 7B，
        // 贴着 L1 预算收尾的产物包成请求体后照样超 30000（实测，支撑头寸 doc 的结论）。
        let body = request_body(&build_card_content(&out));
        assert!(
            body_over_limit(&body),
            "控制字符正文应破终闸，否则头寸 doc 的『只剩控制字符』要说错：l1={}, l2={}",
            l1_len(&out),
            body.len()
        );
    }

    /// **C9 的出站钉子**：`bounded_card_body` 必须真的先跑 `prepare_outbound`
    /// （字符闸门 + Markdown 投影），而不只是把字节压进预算。
    ///
    /// 这条是被 Task 10 变异测试逼出来的：把 `shrink_to_card_budget` 换成裸正文，
    /// 出站侧"请求体 < 30000B"的用例**照样全绿**——因为 L2 回退重切独立地把字节数兜住了。
    /// 也就是说"字节有界"这个断言证不了"字符闸门与投影跑过"，删掉 C9 契约没人会红。
    ///
    /// 所以这里用一个**字节上完全安全、但超字符上限**的正文：`caps.max_message_length = 200`
    /// 配 400 个 ASCII（L1 只有 ~501B，离 29488 远得很），L2 那道闸门一轮都不会进。
    /// 于是"输出被砍到 ≤200 字符"**只能**来自 `prepare_outbound`，没有第二个来源。
    /// 断言的比较对象是 `bounded_card_body` 返回的卡片正文里的字符数。
    #[test]
    fn bounded_card_body_runs_the_character_gate_not_just_the_byte_gate() {
        let caps = card_caps(200);
        let text = "a".repeat(400);
        let (body, card_text) = bounded_card_body(&caps, "", &text, |content| {
            card_request_body_for("oc_a0deea595d5f4f15c0e3a4d33ac59d2b", content, "u")
        });

        assert!(
            !body_over_limit(&body),
            "fixture 本就该在预算内，否则这条测不到字符闸门: {}B",
            body.len()
        );
        let kept = card_text.chars().count();
        assert!(
            kept <= 200,
            "字符闸门（prepare_outbound）没跑：正文留了 {kept} 个字符，上限 200"
        );
        assert!(kept < 400, "正文必须被收紧过，got {kept}");
    }

    /// **评审第 1 条的精确钉子：前缀按 escaped 字节扣，不是按 `.len()` 扣。**
    ///
    /// 三段，比较对象都是**函数返回值**，不是"没崩"：
    ///
    /// 1. `at_prefix_l1_cost("\n") == 2` —— `.len()` 会漏掉的那一个字节，直接量出来。
    /// 2. **口径对照**：同一输入分别按 escaped(34) 与原始(33) 扣，拼上前缀后的 L1
    ///    一个 ≤ 29488、一个 > 29488。这一组就是"差一字节"的可比较数字。
    /// 3. **扫描不变量**：一串长度上"正文 + 前缀"的 L1 恒 ≤ 29488。
    #[test]
    fn at_prefix_cost_is_counted_in_escaped_bytes() {
        let caps = card_caps(30000);
        assert_eq!(
            at_prefix_l1_cost("\n"),
            2,
            "换行在 L1 里必须是 2 字节；等于 1 说明成本口径又退回 .len()"
        );

        let prefix = "<at id=ou_0123456789abcdef></at>\n";
        let cost = at_prefix_l1_cost(prefix);
        assert_eq!(
            (cost, prefix.len()),
            (34, 33),
            "escaped 成本必须比原始长度大 1（那 1 字节就是本条钉子要抓的东西）"
        );

        // 段 2：贴崖输入。早退路径下正文原样返回，所以能精确造出
        // "L1(正文) 恰好落在两种口径的预算之间"的形状（101 + 29354 = 29455）。
        let text = "a".repeat(29_354);
        let good = build_card_content(&format!(
            "{prefix}{}",
            shrink_to_card_budget(&text, &caps, cost)
        ))
        .len();
        let naive = build_card_content(&format!(
            "{prefix}{}",
            shrink_to_card_budget(&text, &caps, prefix.len())
        ))
        .len();
        assert!(
            good <= L1_BYTE_BUDGET,
            "按 escaped 成本扣：正文+前缀的 L1 = {good}，必须 ≤ {L1_BYTE_BUDGET}"
        );
        assert!(
            naive > L1_BYTE_BUDGET,
            "口径对照探针：按 .len() 扣同一输入应当越界（实测 {naive}）。\
             若它也不越界，说明这条输入没能区分两种口径，得换长度而不是删断言"
        );

        // 段 3：不变量扫描（含早退与收紧两条路径）。
        for n in [10_000usize, 29_340, 29_354, 29_360, 29_400, 40_000] {
            let t = "a".repeat(n);
            let l1 = build_card_content(&format!(
                "{prefix}{}",
                shrink_to_card_budget(&t, &caps, cost)
            ))
            .len();
            assert!(
                l1 <= L1_BYTE_BUDGET,
                "n={n} 时正文+前缀的 L1 = {l1} > 29488"
            );
        }
    }

    /// **评审第 6 条**：预算被夹到"至少放得下一条标记"，所以再离谱的前缀成本也只会得到
    /// "只剩标记"的正文而**不会把循环挂住**。今天入口 `bounded_card_body` 的前缀 ≤ ~130B
    /// 够不到这里；这条钉的是"防挂死不再依赖 `is_safe_at_id` 那个未批准的 64 上限"。
    ///
    /// 用线程 + `recv_timeout` 而不是 `catch_unwind`：真挂住的话 panic 抓不到，必须从外部判超时。
    #[test]
    fn absurd_prefix_cost_still_terminates() {
        let caps = card_caps(30000);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let a = shrink_to_card_budget(&"中".repeat(5_000), &caps, usize::MAX / 2);
            let b = shrink_to_card_budget(&"x".repeat(50_000), &caps, usize::MAX);
            let _ = tx.send((build_card_content(&a).len(), build_card_content(&b).len()));
        });
        let got = rx
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("极端预算应当返回，不是挂住（预算下限夹失效？）");
        // 夹住之后 L1 只可能到"标记本身"那个量级，远小于硬限——顺带确认没砍出个巨型正文。
        for (i, l1) in [got.0, got.1].into_iter().enumerate() {
            assert!(
                l1 <= L1_BYTE_BUDGET,
                "第 {i} 个极端输入的 L1 = {l1} 仍应 ≤ {L1_BYTE_BUDGET}"
            );
        }
    }

    /// **评审第 1 条的接缝钉子**：直接打生产函数 [`bounded_card_body`]，钉"前缀按 escaped
    /// 成本扣"这件事**真的接在了调用点上**。
    ///
    /// 上一版我只测了 `shrink_to_card_budget` 本身，结果 `bounded_card_body` 里换成
    /// `at_prefix.len()` 也照样全绿——**测了机制没测接线**。
    ///
    /// 夹具是算出来的，不是试出来的：ASCII 每字符在 L1 里正好 1 字节，所以
    /// `l1(body) = 101 + n`。取 `n = 29354` ⇒ `l1(body) = 29455`，于是：
    /// - 按 escaped 成本(34) 扣：预算 29454，29455 > 29454 ⇒ **收紧**，最终
    ///   `l1(body) + 34 ≤ 29488` ⇒ 层间不变量成立，不 panic；
    /// - 按原始长度(33) 扣：预算 29455，29455 ≤ 29455 ⇒ **早退原样返回**，最终
    ///   `l1 = 29455 + 34 = 29489 > 29488` ⇒ 函数内 `debug_assert!` 直接 panic。
    ///
    /// 差的就是那一字节，所以这条断言比较的是"有没有 panic + L1 实际值"，不是"没报错"。
    #[test]
    fn at_prefix_escaped_cost_is_wired_into_the_seam() {
        let caps = card_caps(30000);
        let prefix = "<at id=ou_0123456789abcdef></at>\n";
        let text = "a".repeat(29_354);

        let (body, card_text) = bounded_card_body(&caps, prefix, &text, |content| {
            card_request_body_for("oc_a0deea595d5f4f15c0e3a4d33ac59d2b", content, "u")
        });

        let l1 = build_card_content(&card_text).len();
        assert!(
            l1 <= L1_BYTE_BUDGET,
            "接缝处的层间不变量：l1(前缀+正文) = {l1} 必须 ≤ {L1_BYTE_BUDGET}"
        );
        assert!(
            !body_over_limit(&body),
            "L2 也必须过闸，实测 {}B",
            body.len()
        );
        // 前缀确实还在（不是靠丢掉前缀来守不变量的）
        assert!(card_text.starts_with(prefix), "卡片正文必须以 at 前缀开头");
    }

    #[test]
    fn pathological_input_terminates_and_fits() {
        // 防死循环：emoji + 转义密集 + 换行混编，字符上限放到极大，也要在预算内收尾。
        let caps = card_caps(30_000);
        let nasty = format!("{}{}", "🚀".repeat(2000), "x\"y\\z\n".repeat(4000));
        let candidate = prepare_outbound(&nasty, &caps)
            .segments
            .into_iter()
            .next()
            .unwrap();
        assert!(
            l1_len(&candidate) > CARD_BODY_BYTE_LIMIT - REQUEST_ENVELOPE_ALLOWANCE,
            "fixture 必须真的超预算，否则这条是空过：l1={}",
            l1_len(&candidate)
        );

        let out = shrink_to_card_budget(&nasty, &caps, 0);
        assert!(out.is_char_boundary(out.len()));
        assert!(l1_len(&out) <= CARD_BODY_BYTE_LIMIT - REQUEST_ENVELOPE_ALLOWANCE);
        assert!(out.chars().count() <= caps.max_message_length);
        assert!(out.ends_with(TRUNCATION_MARKER));
    }
}

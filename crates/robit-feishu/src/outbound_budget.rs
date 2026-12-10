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
//!                    Task 10: {"receive_id","msg_type","content","uuid"} = L2
//!                                     │
//!                    body_over_limit（**L2 字节**口径，发前最终闸门）
//! ```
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
use robit_chatbot::outbound::{prepare_outbound, TRUNCATION_MARKER};

use crate::protocol::{build_card_content, CARD_BODY_BYTE_LIMIT};

/// 第二道闸门从 30000 字节里预留出来的**外层请求体头寸**。
///
/// 理由：第二道只能看到 L1（卡片 JSON 串），而线上真正被飞书计量的是 L2 —— 外面还要再
/// 包一层 JSON（`receive_id` / `msg_type` / `uuid` 的键名与真实 id 值），并且内层每个
/// `"` 和 `\` 在外层再翻一倍（Task 5 实测膨胀系数 ≈1.997×，见 `protocol.rs` 的
/// `wrapping_the_card_into_a_request_body_inflates_it_past_the_limit`）。512B 覆盖典型
/// 请求体的外层开销（键名 + 一个 32 位 `oc_`/`ou_` id + uuid 实测 143B，再加卡片 JSON 自己
/// 那十几个结构字符被转义），让"第二道过 ⇒ 终闸几乎必然过"成立，终闸因此只做兜底而非常
/// 态回退。
///
/// 头寸**不**覆盖转义密集正文的二倍膨胀（正文里上万处 `"`/`\` 时 L2 仍可能 > 30000），
/// 那正是 [`body_over_limit`] 存在的理由（见 `l1_legal_body_can_be_l2_illegal`）。
///
/// **真机若出现 `230025`，先查这个头寸**（设计 §8-3：分母是 `content` 还是整个请求体、
/// 30KB 是 1000 还是 1024 进制，都还没在真机上钉死）。
pub(crate) const REQUEST_ENVELOPE_ALLOWANCE: usize = 512;

/// 第二道闸门的可用字节预算：硬限减去 [`REQUEST_ENVELOPE_ALLOWANCE`]（= 29488）。
const L1_BYTE_BUDGET: usize = CARD_BODY_BYTE_LIMIT - REQUEST_ENVELOPE_ALLOWANCE;

/// 第二道回退循环的次数上限（防死循环）。触顶那一轮改用"砍 `over` 个字符"的保守砍法
/// ——每个标量在 L1 里至少占 1 字节，所以砍 `over` 个字符必然省 ≥ `over` 字节，下一轮
/// 必收敛。正常输入用不到它：`over / 4` 一轮就砍掉超出量的 1/4，几何收敛。
const MAX_SHRINK_ITERATIONS: usize = 64;

/// 第二道闸门：在 [`prepare_outbound`] 的字符闸门之上，把正文收紧到**卡片 JSON（L1）
/// 字节数**落进预算为止，返回**未过 envelope 的正文**。
///
/// 保证（每条都有同名测试钉住，见模块 `tests`）：
///
/// - `build_card_content(&out).len() <= CARD_BODY_BYTE_LIMIT - REQUEST_ENVELOPE_ALLOWANCE`
///   —— 边界取"包含"，与 `protocol::fits_card_budget` 的 `<=` 以及设计 §6.3"超过 30000
///   才回退"同一严格性（控制器的 `<` 写法按此口径落地，差一字节无实质影响）；
/// - 截断点落在 char 边界上，绝不劈开 emoji / 4 字节标量（[`head_chars`]）；
/// - `out.chars().count() <= caps.max_message_length`：`TRUNCATION_MARKER` 自身占的
///   13 个字符、以及它在 L1 里占的字节，都算进预算（先拼标记再量，见实现）；
/// - 幂等：`shrink(shrink(x)) == shrink(x)`，与 `prepare_outbound` 的幂等前提一致；
/// - 不需要收紧时**原样返回**，不追加截断标记（空正文也就保持为空）。
///
/// `shortcut:` 两处已知的保守近似，升级时机都在设计 §6.3 / roadmap：
/// 1. 每字符成本按 UTF-8 scalar 上限 **4 字节**估（不是精确计费）——根治需
///    `prepare_outbound` 字节化，本期不改公共函数语义，故在平台侧补这道闸门；
/// 2. `caps.max_message_length` 小于标记本身（<13 字符）时，输出会带标记并超出该上限;
///    这种 caps 不是飞书会用的量级（设计 §6.3 取 7400）。
pub(crate) fn shrink_to_card_budget(text: &str, caps: &PlatformCaps) -> String {
    // 第一道：字符闸门（基座口径，含 Markdown 投影）。这里要的是**单条卡片**的正文，所以
    // 取第一段——飞书是可编辑平台（`PlatformCaps::feishu().supports_edit == true`），
    // `prepare_outbound` 在编辑平台上只截断不分段，恒为一段。传入非编辑 caps 时后续段会被
    // 丢弃，那是调用方的 caps 用错了（Task 10 传 feishu caps）。
    let mut body = prepare_outbound(text, caps)
        .segments
        .into_iter()
        .next()
        .unwrap_or_default();

    // 常见路径：第一道的产物已经落进第二道的字节预算，原样返回，不加截断标记。
    if build_card_content(&body).len() <= L1_BYTE_BUDGET {
        return body;
    }

    let marker_chars = TRUNCATION_MARKER.chars().count();
    let mut chars = body.chars().count();
    let mut iterations = 0usize;
    loop {
        // 标记先拼上再量，它占的字节和字符就都自动算进预算（不会砍完再随手贴上撑爆）。
        let candidate = format!("{}{}", body, TRUNCATION_MARKER);
        let over = build_card_content(&candidate)
            .len()
            .saturating_sub(L1_BYTE_BUDGET);
        if over == 0 {
            return candidate;
        }
        iterations += 1;
        // 批量回退：`over / 4` 用设计 §6.3 的 4 字节/scalar 上限估每字符成本，CJK 与
        // emoji 基本一轮收敛。触顶那轮改用 `over`——每个标量在 L1 里至少占 1 字节，砍
        // `over` 个字符必然省 ≥ `over` 字节，下一轮必返回，所以这里不会死循环。
        let drop = if iterations >= MAX_SHRINK_ITERATIONS {
            over.max(1)
        } else {
            (over / 4).max(1)
        };
        let mut keep = chars.saturating_sub(drop);
        if caps.max_message_length != 0 {
            // 标记的字符数同样要留在 `max_message_length` 里面（幂等的前提）。
            keep = keep.min(caps.max_message_length.saturating_sub(marker_chars));
        }
        // `keep <= chars - drop`：clamp 只会砍得更多，所以本轮单调递减 + 触顶轮必收敛。
        body = head_chars(&body, keep).to_string();
        chars = keep;
    }
}

/// 终闸（**L2**）：整个序列化后的请求体是否已超飞书硬限。
///
/// Task 10 在真正 `serde_json` 出请求体之后、发 HTTP 之前调用——它量的是包含
/// `receive_id` / `msg_type` / `uuid` 的整个 POST body，是第二道（L1）覆盖不到的那层
/// 转义膨胀的最终兜底。边界与 `protocol::fits_card_budget` 一致：**`<=` 通过**。
pub(crate) fn body_over_limit(request_body_json: &str) -> bool {
    request_body_json.len() > CARD_BODY_BYTE_LIMIT
}

/// 取 `text` 的前 `keep` 个标量。`char_indices` 给出的偏移天然是 char 边界，所以不可能
/// 劈开 emoji / 4 字节标量。
fn head_chars(text: &str, keep: usize) -> &str {
    text.char_indices()
        .nth(keep)
        .map_or(text, |(byte, _)| &text[..byte])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::fits_card_budget;
    use robit_chatbot::adapter::MarkdownFeatures;

    /// 自建 caps：刻意不读 `PlatformCaps::feishu()` 的 `max_message_length`（当前是
    /// 30000，Task 11 才按设计 §6.3 改成 7400），本模块的测试必须自己钉住口径。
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

    /// 一个形状贴近真实的 L2 请求体（Task 10 的拼装形态，键名与 id 长度都对齐）。
    fn request_body(card: &str) -> String {
        serde_json::json!({
            "receive_id": "chat:ocabcdefghijklmnopqrstuvwx",
            "msg_type": "interactive",
            "content": card,
            "uuid": "robit-fs-0123456789abcdef-3",
        })
        .to_string()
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
        let out = shrink_to_card_budget(&text, &caps);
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
            shrink_to_card_budget(&under, &caps),
            under,
            "字符闸门与字节闸门都没理由动它"
        );

        let over = "🚀".repeat(9000);
        assert!(l1_len(&over) > CARD_BODY_BYTE_LIMIT - REQUEST_ENVELOPE_ALLOWANCE);
        let out = shrink_to_card_budget(&over, &caps);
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

        let out = shrink_to_card_budget(&text, &caps);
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

        let out = shrink_to_card_budget(&text, &caps);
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
        assert_eq!(shrink_to_card_budget("", &caps), "");
    }

    // ----------------------------------------------------------- 截断点安全性

    #[test]
    fn never_splits_a_scalar() {
        let caps = card_caps(7400);
        // 混合 4B/3B/1B 标量，走"不需要收紧"的路径。
        let unit: Vec<char> = vec!['🚀', '中', 'a'];
        for len in 1..=7400usize {
            let text: String = (0..len).map(|i| unit[i % unit.len()]).collect();
            let out = shrink_to_card_budget(&text, &caps);
            assert!(out.is_char_boundary(out.len()), "len {len} 截在非边界");
            assert!(!out.is_empty(), "len {len} 输出为空");
        }
        // 纯 emoji 且字节超限，走"收紧"的路径（收紧时才是真的在切字符串）。
        let mut cut_runs = 0usize;
        for len in 7000..=7400usize {
            let text = "🚀".repeat(len);
            let out = shrink_to_card_budget(&text, &caps);
            assert!(out.is_char_boundary(out.len()), "len {len} 截在非边界");
            assert!(!out.is_empty(), "len {len} 输出为空");
            assert!(
                out.chars()
                    .all(|c| c == '🚀' || TRUNCATION_MARKER.contains(c)),
                "len {len} 收紧后混进了残缺标量"
            );
            if out.chars().count() < len {
                cut_runs += 1;
            }
        }
        // 一段都没砍就说明字节闸门没在这批长度上生效，上面的边界断言就是空跑。
        assert!(cut_runs > 0, "7000..=7400 没有一条被收紧，边界断言是空跑");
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
            let once = shrink_to_card_budget(text, &caps);
            let twice = shrink_to_card_budget(&once, &caps);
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
        assert!(byte_gated >= 1, "没有 fixture 走到字节闸门，幂等断言是空跑");
    }

    #[test]
    fn truncation_marker_is_counted_in_budget() {
        // 标记本身占字符也占字节：收紧后的输出必须**连同标记**一起满足两个预算。
        let caps = card_caps(7400);
        let out = shrink_to_card_budget(&"🚀".repeat(7400), &caps);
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
        // `REQUEST_ENVELOPE_ALLOWANCE = 512` 的依据必须是量出来的，不是散文：
        // 空正文时 L2 相对 L1 的净增 = 外层键名 + 真实 id + uuid + L1 自身结构字符被
        // 再转义一次。这个净额必须远小于头寸，否则"第二道过 ⇒ 终闸几乎必然过"不成立。
        let l1 = build_card_content("");
        let body = request_body(&l1);
        let outer = body.len() - l1.len();
        assert_eq!(
            l1.len(),
            101,
            "空信封 101B 是 §6.3 算术的前提（Task 5 实测）"
        );
        assert_eq!(
            outer, 143,
            "外层请求体净增变了（本 fixture 的 id/uuid 长度）"
        );
        assert!(
            outer * 2 < REQUEST_ENVELOPE_ALLOWANCE,
            "外层净额 {outer}B 相对头寸 {}B 太紧",
            REQUEST_ENVELOPE_ALLOWANCE
        );
    }

    #[test]
    fn l1_legal_body_can_be_l2_illegal() {
        // 两层 JSON（C10 / §6.3 r9）：转义密集的正文过得了 L1 闸门仍可能过不了 L2，
        // 这就是 body_over_limit 不能被第二道（L1）替代的原因。
        let caps = card_caps(30_000);
        let text = "\"".repeat(14_000);
        let out = shrink_to_card_budget(&text, &caps);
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
        // 对照：典型正文（CJK + emoji，少量结构字符）过第二道后 L2 也自然过——
        // 头寸 512B 的作用就在这里。
        let typical = format!("{}{}", "中文说明".repeat(1800), "🚀".repeat(200));
        let typical_out = shrink_to_card_budget(&typical, &caps);
        let typical_body = request_body(&build_card_content(&typical_out));
        assert!(
            !body_over_limit(&typical_body),
            "典型正文不该走到 L2 回退：l2={}",
            typical_body.len()
        );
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

        let out = shrink_to_card_budget(&nasty, &caps);
        assert!(out.is_char_boundary(out.len()));
        assert!(l1_len(&out) <= CARD_BODY_BYTE_LIMIT - REQUEST_ENVELOPE_ALLOWANCE);
        assert!(out.chars().count() <= caps.max_message_length);
        assert!(out.ends_with(TRUNCATION_MARKER));
    }
}

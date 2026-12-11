//! 事件幂等窗口（设计 §6.2 / §3 C2）：飞书是"至少一次"投递，同一个
//! `header.event_id` 会在 15s / 5min / 1h / 6h 四档内重投（最多 4 次），**成功也可能重发**。
//! 所以适配器层必须自己按官方幂等键判重，否则一条消息会变成两个回合。
//!
//! 键取值口径（裁定 4）：`payload.header.event_id` 优先，缺失回落
//! `payload.header.uuid`（1.0 事件），两者都缺 → **不去重直接放行**（宁重不丢）。
//!
//! 时间基准是 unix-ms（`now_ms`），不是 `Instant`：这张表只用来回答"这条事件是不是
//! 7 小时内见过的"，与 tokio 的 paused-time 测试无关，用挂钟反而让用例可以显式传时刻。

use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;

/// 去重窗口：**7 小时**，覆盖 C2 的 15s / 5min / 1h / 6h 四档重投（每条都从首发时刻起算）。
///
/// `shortcut:` 常数按设计 §6.2 定；真机若观察到 >6h 的重投，或高并发群里 4096 条窗口
/// 被刷屏挤掉（表现为同一条消息出现两个回合），升级办法是换时间轮 / 分层过期，
/// 而不是无限放大窗口与容量。
pub(crate) const DEDUP_WINDOW: Duration = Duration::from_secs(7 * 3600);

/// 表内最多记多少个 `event_id`；满了淘汰最旧的（不是最新的）。
pub(crate) const DEDUP_CAP: usize = 4096;

/// unix-ms 当前时刻。`HashMap<String, u64>` 的时间基准。
pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 官方幂等键：`/header/event_id` → `/header/uuid` → `None`。
///
/// 非字符串与空串都算"没有键"（远端字段不可信，宁可放行也不能因为脏字段丢消息）。
pub(crate) fn event_key(payload: &Value) -> Option<String> {
    ["event_id", "uuid"]
        .iter()
        .filter_map(|field| payload.pointer(&format!("/header/{field}")))
        .filter_map(Value::as_str)
        .find(|key| !key.is_empty())
        .map(str::to_string)
}

/// 近期事件 id 集合（`HashMap<event_id, 首次出现的 unix-ms>`）。
pub(crate) struct SeenEvents {
    window_ms: u64,
    cap: usize,
    keys: HashMap<String, u64>,
}

impl SeenEvents {
    pub(crate) fn new(window: Duration, cap: usize) -> Self {
        Self {
            window_ms: window.as_millis() as u64,
            cap,
            keys: HashMap::new(),
        }
    }

    /// 这条 `key` 之前见过吗？`true` = 重复（调用方应丢弃），`false` = 首次（顺带登记）。
    ///
    /// 超窗的条目在这里被顺带清掉（插入路径上做一次 `retain`），容量满则逐个淘汰最旧；
    /// 命中不刷新时间戳——窗口锚定在**首次出现**，否则每轮重投都会把条目续命下去。
    pub(crate) fn seen(&mut self, key: &str, now_ms: u64) -> bool {
        if self
            .keys
            .get(key)
            .is_some_and(|first| now_ms.saturating_sub(*first) < self.window_ms)
        {
            return true;
        }
        self.keys
            .retain(|_, first| now_ms.saturating_sub(*first) < self.window_ms);
        while !self.keys.is_empty() && self.keys.len() + 1 > self.cap {
            match self
                .keys
                .iter()
                .min_by_key(|(_, first)| **first)
                .map(|(oldest, _)| oldest.clone())
            {
                Some(oldest) => {
                    self.keys.remove(&oldest);
                }
                None => break,
            }
        }
        self.keys.insert(key.to_string(), now_ms);
        false
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.keys.len()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;

    use super::*;

    /// 测试基线时刻（unix-ms）；`now_ms` 由用例显式传入，断言因此与真实时钟无关。
    const T0: u64 = 1_700_000_000_000;
    const HOUR: u64 = 3_600_000;

    /// 用**生产常数**建窗口，让窗口长度与容量本身也被这些用例钉住。
    fn production() -> SeenEvents {
        SeenEvents::new(DEDUP_WINDOW, DEDUP_CAP)
    }

    fn window_ms() -> u64 {
        DEDUP_WINDOW.as_millis() as u64
    }

    /// C2 第 1 档（15s）与 1h 档的重投都只算一次回合。
    /// 反证：若 `seen` 只做 `contains` 而不插入，第二次调用会返回 false。
    #[test]
    fn same_event_id_within_window_is_seen_once() {
        let mut seen = production();
        assert!(!seen.seen("evt-1", T0), "首次出现不应判为重复");
        assert!(seen.seen("evt-1", T0 + 15_000), "15 秒档的重投必须判为重复");
        assert!(seen.seen("evt-1", T0 + HOUR), "1 小时档的重投必须判为重复");
        assert_eq!(seen.len(), 1, "重复键不得再插一条");
    }

    /// 钉住四档重投里最长的那一档：6h + 1 分钟仍在窗口内。
    /// 比较对象：同一 `event_id` 第二次调用是否判重。
    #[test]
    fn redelivery_after_6h_is_still_covered() {
        let mut seen = production();
        assert!(!seen.seen("evt-1", T0));
        assert!(
            seen.seen("evt-1", T0 + 6 * HOUR + 60_000),
            "第 4 档（6h）重投必须仍被去重，否则同一消息会产生第二个回合"
        );
        assert!(
            DEDUP_WINDOW >= Duration::from_secs(7 * 3600),
            "窗口必须 ≥7 小时（设计 §6.2），实测 {DEDUP_WINDOW:?}"
        );
    }

    /// 超窗的键必须**真的从表里删掉**（回收内存），而不只是"判定为非重复"。
    /// 比较对象：插入新键之后表内条目数，而不是 `seen` 的返回值。
    #[test]
    fn keys_older_than_window_are_evicted() {
        let mut seen = production();
        assert!(!seen.seen("evt-a", T0));
        assert!(!seen.seen("evt-b", T0 + 1_000));
        assert_eq!(seen.len(), 2, "窗口内两条都应收录");

        // 窗口锚定在**每条键自己的首次时刻**，所以要越过最晚那条（evt-b）的窗口边界，
        // 两条才都会被淘汰。
        let past = T0 + 1_000 + window_ms() + 1;
        assert!(!seen.seen("evt-c", past), "新键照常收录");
        assert_eq!(
            seen.len(),
            1,
            "evt-a / evt-b 已超窗，必须被回收，只剩 evt-c"
        );
        assert!(seen.seen("evt-c", past + 1), "窗口内的 evt-c 仍算重复");
        assert!(
            !seen.seen("evt-a", past + 2),
            "超窗后同名键重新收录：7 小时后的同一个 id 视为新事件"
        );
    }

    /// 容量满则淘汰**最旧**，不是最新。用生产容量 4096 灌 4097 个键。
    #[test]
    fn cap_evicts_oldest_not_newest() {
        assert_eq!(DEDUP_CAP, 4096, "容量常数按设计 §6.2 钉住");
        let mut seen = production();
        for i in 0..(DEDUP_CAP as u64 + 1) {
            assert!(
                !seen.seen(&format!("evt-{i}"), T0 + i),
                "evt-{i} 首次出现不该判重"
            );
        }
        assert_eq!(seen.len(), DEDUP_CAP, "灌入后仍受容量约束");
        assert!(
            seen.seen(&format!("evt-{DEDUP_CAP}"), T0 + DEDUP_CAP as u64),
            "最后灌入的键必须仍在（淘汰只能从最旧开始）"
        );
        assert!(
            !seen.seen("evt-0", T0 + DEDUP_CAP as u64 + 1),
            "evt-0 是最旧的键，必须已被淘汰"
        );
    }

    /// 键取值口径（官方幂等键）：`/header/event_id` 优先，缺失回落 `/header/uuid`
    /// （1.0 事件），都缺（含空串 / 非字符串）→ `None` = 不去重直接放行。
    #[test]
    fn event_key_prefers_event_id_then_uuid_then_none() {
        assert_eq!(
            event_key(&json!({"header": {"event_id": "e1", "uuid": "u1"}})).as_deref(),
            Some("e1"),
            "两个都在时必须取 event_id"
        );
        assert_eq!(
            event_key(&json!({"header": {"uuid": "u1"}})).as_deref(),
            Some("u1"),
            "缺 event_id 时回落 1.0 事件的 uuid"
        );
        assert_eq!(event_key(&json!({"header": {}})), None, "两个都缺 → 无键");
        assert_eq!(
            event_key(&json!({"header": {"event_id": ""}})),
            None,
            "空串不算键"
        );
        assert_eq!(
            event_key(&json!({"header": {"event_id": 42}})),
            None,
            "非字符串不算键（远端字段不可信）"
        );
        assert_eq!(event_key(&json!({})), None, "连 header 都没有 → 无键");
    }
}

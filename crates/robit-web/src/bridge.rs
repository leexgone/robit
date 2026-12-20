//! [`WebBridge`] / [`WebFrontend`] — channel plumbing between an Agent task
//! and one or more web clients.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use robit_agent::error::Result;
use robit_agent::event::{AgentEvent, FrontendMessage};
use robit_agent::frontend::Frontend;
use robit_agent::tool::ToolCallInfo;
use tokio::sync::{broadcast, mpsc, oneshot, Mutex};

use crate::event::WebEvent;

/// A tool call awaiting user confirmation.
///
/// `tool_call_id` duplicates the map key the entry lives under: it is the id
/// pushed in [`WebEvent::ConfirmRequest`], and `resolve_confirm` matched on it
/// before the map existed. Keeping it makes a drained entry self-describing
/// (host shutdown logs, "which request is still parked?" debugging) at the
/// cost of one `String` per outstanding request — there are only a handful.
/// `responder` completes the suspended `request_tool_confirmation` call.
pub struct PendingConfirm {
    pub tool_call_id: String,
    responder: oneshot::Sender<bool>,
}

/// Confirmation state shared between the frontend and the host, keyed by
/// `tool_call_id`.
///
/// The alias keeps its "slot" name so `docs/robit-rfc-subagent.md` §7.1 / §9
/// M0 (which track this change as "C7-Web") and the `confirm_slot` field stay
/// greppable, but the state is a **map** now: one session can hold several
/// outstanding requests at once, because a subagent's confirmation bubbles up
/// into its parent's frontend while the parent's own tool batch is still
/// waiting (that RFC's §2 C7). Under the old single slot the child's request
/// evicted the parent's responder and silently denied the parent's whole batch.
///
/// Each entry is still one request's oneshot, so the per-entry rule is
/// unchanged: a dropped responder resolves *that* waiter as denied.
type ConfirmSlot = Arc<Mutex<HashMap<String, PendingConfirm>>>;

/// The error returned when the agent loop's message channel is gone (the
/// `Agent::run` receiver was dropped, i.e. the agent task exited).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrontendGone;

impl std::fmt::Display for FrontendGone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "agent message channel closed (agent loop exited)")
    }
}

impl std::error::Error for FrontendGone {}

/// A [`Frontend`] implementation that fans events out to web clients.
///
/// * `on_event` projects `AgentEvent` into [`WebEvent`] and broadcasts it.
///   A send failure (no current subscribers) is normal and ignored — nobody
///   is watching; the agent should keep running.
/// * `request_tool_confirmation` pushes a [`WebEvent::ConfirmRequest`],
///   suspends on a oneshot, and resolves with the host's answer
///   (see [`WebBridge::resolve_confirm`]). A dropped responder (a duplicate
///   request for the same `tool_call_id`, [`WebBridge::reject_pending_confirms`],
///   bridge teardown) counts as **deny**. Several requests may be outstanding
///   at the same time — they are keyed by id, not stacked in one slot.
pub struct WebFrontend {
    events: broadcast::Sender<WebEvent>,
    confirm_slot: ConfirmSlot,
}

impl WebFrontend {
    fn new(events: broadcast::Sender<WebEvent>, confirm_slot: ConfirmSlot) -> Arc<Self> {
        Arc::new(Self {
            events,
            confirm_slot,
        })
    }

    /// Subscribe to the projected event stream (one receiver per client/conn).
    pub fn subscribe(&self) -> broadcast::Receiver<WebEvent> {
        self.events.subscribe()
    }
}

#[async_trait]
impl Frontend for WebFrontend {
    async fn on_event(&self, event: AgentEvent) -> Result<()> {
        let _ = self.events.send(WebEvent::from_agent(&event));
        Ok(())
    }

    async fn request_tool_confirmation(&self, info: &ToolCallInfo) -> Result<bool> {
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.confirm_slot.lock().await;
            // Insert before broadcasting: a client that answers instantly must
            // find the entry, or its own request would be unresolvable.
            //
            // A duplicate id should be impossible — `ToolCallInfo::id` is the
            // provider's tool-call id, unique per call (the
            // `ToolCallInfo { id: tc.id.clone(), .. }` construction in
            // `robit-agent/src/agent.rs`), and a bubbling subagent's ids come
            // from its own loop. But the map must never strand a waiter, so if
            // it does happen the replaced entry's responder is dropped right
            // here: that waiter resolves as denied (same answer the old
            // single slot gave) instead of parking until the agent is cancelled.
            if pending
                .insert(
                    info.id.clone(),
                    PendingConfirm {
                        tool_call_id: info.id.clone(),
                        responder: tx,
                    },
                )
                .is_some()
            {
                tracing::warn!(
                    tool_call_id = %info.id,
                    "duplicate confirmation request for the same tool_call_id: the previous waiter resolves as denied"
                );
            }
        }
        let _ = self.events.send(WebEvent::ConfirmRequest {
            tool_call_id: info.id.clone(),
            name: info.name.clone(),
            arguments: info.arguments.clone(),
            origin: info.origin.clone(),
        });
        // Suspend until the host resolves over HTTP — or this one request is
        // superseded by a duplicate id, rejected by
        // WebBridge::reject_pending_confirms, or the bridge is dropped.
        // Anything but an explicit approval is a deny. Requests pending under
        // other ids are untouched by any of that.
        match rx.await {
            Ok(approved) => Ok(approved),
            Err(_) => Ok(false),
        }
    }
}

/// Host-facing wiring for one agent session.
///
/// Build it before constructing the [`robit_agent::Agent`], hand
/// [`WebBridge::frontend`] to `Agent::new` and
/// [`WebBridge::take_message_rx`] to `Agent::run`; serve
/// [`WebBridge::subscribe`] as your event stream (SSE/WS) and route user
/// input / confirmations back through `send_*` / `resolve_confirm`.
///
/// One bridge per session. For multiple sessions, create one bridge (and
/// one Agent task) per session and key them in the host.
pub struct WebBridge {
    frontend: Arc<WebFrontend>,
    message_tx: mpsc::Sender<FrontendMessage>,
    message_rx: Option<mpsc::Receiver<FrontendMessage>>,
    confirm_slot: ConfirmSlot,
}

impl WebBridge {
    /// Create a bridge with explicit channel capacities.
    ///
    /// `event_capacity` bounds how far a slow SSE consumer may lag behind
    /// the agent before frames are dropped (each client that falls behind
    /// gets a `Lagged` error from its receiver — surface it to the client
    /// rather than killing the stream). `message_capacity` bounds buffered
    /// inbound user messages.
    pub fn new(event_capacity: usize, message_capacity: usize) -> Self {
        let (events, _) = broadcast::channel(event_capacity.max(1));
        let (message_tx, message_rx) = mpsc::channel(message_capacity.max(1));
        let confirm_slot: ConfirmSlot = Arc::new(Mutex::new(HashMap::new()));
        let frontend = WebFrontend::new(events, confirm_slot.clone());
        Self {
            frontend,
            message_tx,
            message_rx: Some(message_rx),
            confirm_slot,
        }
    }

    /// The `Frontend` implementation to give to `Agent::new`.
    pub fn frontend(&self) -> Arc<WebFrontend> {
        self.frontend.clone()
    }

    /// The `FrontendMessage` receiver to give to `Agent::run`. Takes it once;
    /// calling again panics (the agent loop needs sole ownership).
    pub fn take_message_rx(&mut self) -> mpsc::Receiver<FrontendMessage> {
        self.message_rx
            .take()
            .expect("WebBridge::take_message_rx called more than once")
    }

    /// Subscribe to the projected event stream.
    pub fn subscribe(&self) -> broadcast::Receiver<WebEvent> {
        self.frontend.subscribe()
    }

    /// Inject a user message (the "message injection" half of the contract).
    pub async fn send_user_text(
        &self,
        text: impl Into<String>,
    ) -> std::result::Result<(), FrontendGone> {
        self.send_message(FrontendMessage::UserInput {
            text: text.into(),
            attachments: vec![],
        })
        .await
    }

    /// Inject any frontend message (`UserInput`, `Cancel`, `CancelTask`, …).
    pub async fn send_message(
        &self,
        msg: FrontendMessage,
    ) -> std::result::Result<(), FrontendGone> {
        self.message_tx.send(msg).await.map_err(|_| FrontendGone)
    }

    /// Inject a scheduled-task turn: `text` should be the wrapped prompt
    /// (see [`robit_agent::schedule::wrap_prompt`]); the agent delivers it
    /// verbatim, bypassing slash/skill parsing.
    pub async fn send_scheduled_input(
        &self,
        task_id: impl Into<String>,
        title: impl Into<String>,
        text: impl Into<String>,
    ) -> std::result::Result<(), FrontendGone> {
        self.send_message(FrontendMessage::ScheduledInput {
            task_id: task_id.into(),
            title: title.into(),
            text: text.into(),
        })
        .await
    }

    /// A [`ScheduleDelivery`](robit_agent::schedule::ScheduleDelivery) terminal
    /// for this bridge. The host owns the scheduler loop
    /// (`robit_agent::schedule::Scheduler::spawn`) and hands it this delivery;
    /// each fire wraps the task prompt and injects a `ScheduledInput` turn.
    pub fn schedule_delivery(&self) -> WebScheduleDelivery {
        WebScheduleDelivery {
            message_tx: self.message_tx.clone(),
        }
    }

    /// Answer the pending confirmation for `tool_call_id`. Returns `false`
    /// when no request is pending under that id (stale id, already answered,
    /// or never requested).
    ///
    /// Removing the entry before sending is the point: an id is only ever
    /// answered once, so a second `resolve_confirm` for the same id returns
    /// `false` rather than resolving a *different* waiter that happened to
    /// reuse the id.
    pub async fn resolve_confirm(&self, tool_call_id: &str, approved: bool) -> bool {
        let entry = self.confirm_slot.lock().await.remove(tool_call_id);
        match entry {
            Some(pending) => {
                // Send error = that agent task already gave up on the await;
                // nothing left to notify.
                let _ = pending.responder.send(approved);
                true
            }
            None => false,
        }
    }

    /// Reject everything currently pending (host shutdown, session teardown, a
    /// "deny all" control). Returns whether there was at least one pending
    /// request; with subagents bubbling confirmations there may be several and
    /// all of them must be released — a leftover entry parks its agent task
    /// forever.
    pub async fn reject_pending_confirms(&self) -> bool {
        let mut pending = self.confirm_slot.lock().await;
        let had = !pending.is_empty();
        // Send an explicit `false` rather than letting the drop imply it: the
        // waiter's answer is the same (deny), but the intent outlives a future
        // refactor of the `rx.await` error arm.
        for (_, entry) in pending.drain() {
            let _ = entry.responder.send(false);
        }
        had
    }
}

/// [`ScheduleDelivery`](robit_agent::schedule::ScheduleDelivery) adapter for
/// one bridge (single session). Created via [`WebBridge::schedule_delivery`].
pub struct WebScheduleDelivery {
    message_tx: mpsc::Sender<FrontendMessage>,
}

#[async_trait]
impl robit_agent::schedule::ScheduleDelivery for WebScheduleDelivery {
    async fn deliver(
        &self,
        task: &robit_agent::schedule::ScheduledTask,
        fire: &robit_agent::schedule::FireInfo,
    ) -> Result<()> {
        let text = robit_agent::schedule::wrap_prompt(task, fire);
        self.message_tx
            .send(FrontendMessage::ScheduledInput {
                task_id: task.id.clone(),
                title: task.title.clone(),
                text,
            })
            .await
            .map_err(|e| {
                robit_agent::AgentError::InternalError(format!(
                    "web schedule injection channel closed: {}",
                    e
                ))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(id: &str) -> ToolCallInfo {
        ToolCallInfo {
            id: id.to_string(),
            name: "bash".to_string(),
            arguments: "{}".to_string(),
            origin: None,
        }
    }

    #[tokio::test]
    async fn on_event_broadcasts_projected_wire_event() {
        let bridge = WebBridge::new(16, 16);
        let mut rx = bridge.subscribe();
        let fe = bridge.frontend();
        fe.on_event(AgentEvent::TextDelta("你好".into())).await.unwrap();
        assert_eq!(
            rx.recv().await.unwrap(),
            WebEvent::TextDelta { text: "你好".into() }
        );
    }

    #[tokio::test]
    async fn confirm_roundtrip_approve() {
        let bridge = WebBridge::new(16, 16);
        let mut rx = bridge.subscribe();
        let fe = bridge.frontend();
        let handle =
            tokio::spawn(async move { fe.request_tool_confirmation(&info("tc1")).await });
        let first = rx.recv().await.unwrap();
        assert_eq!(
            first,
            WebEvent::ConfirmRequest {
                tool_call_id: "tc1".into(),
                name: "bash".into(),
                arguments: "{}".into(),
                origin: None,
            }
        );
        assert!(bridge.resolve_confirm("tc1", true).await);
        assert!(handle.await.unwrap().unwrap());
    }

    #[tokio::test]
    async fn confirm_wrong_id_does_not_resolve() {
        let bridge = WebBridge::new(16, 16);
        let mut rx = bridge.subscribe();
        let fe = bridge.frontend();
        let handle =
            tokio::spawn(async move { fe.request_tool_confirmation(&info("tc1")).await });
        rx.recv().await.unwrap();
        assert!(!bridge.resolve_confirm("nope", true).await);
        // still pending — correct id resolves it
        assert!(bridge.resolve_confirm("tc1", false).await);
        assert!(!handle.await.unwrap().unwrap());
    }

    #[tokio::test]
    async fn concurrent_confirms_do_not_interfere() {
        // RFC §2 C7 / §7.1: the parent's request must survive the child's.
        // This replaces `replaced_request_denies_the_old_waiter`, which pinned
        // the single-slot behaviour the map exists to remove (evicting the
        // parent here would silently deny its whole tool batch).
        let bridge = WebBridge::new(16, 16);
        let mut rx = bridge.subscribe();
        let fe_parent = bridge.frontend();
        let parent =
            tokio::spawn(async move { fe_parent.request_tool_confirmation(&info("tc1")).await });
        rx.recv().await.unwrap();
        let fe_child = bridge.frontend();
        let child =
            tokio::spawn(async move { fe_child.request_tool_confirmation(&info("tc2")).await });
        let second = rx.recv().await.unwrap();
        assert!(matches!(
            second,
            WebEvent::ConfirmRequest { ref tool_call_id, .. } if tool_call_id == "tc2"
        ));
        // Only the child gets an answer; the parent is still parked and stays
        // answerable afterwards.
        assert!(bridge.resolve_confirm("tc2", true).await);
        assert!(child.await.unwrap().unwrap());
        tokio::task::yield_now().await;
        assert!(!parent.is_finished(), "the child's request must not evict the parent");
        assert!(
            bridge.resolve_confirm("tc1", false).await,
            "the parent's entry must still be in the map"
        );
        assert!(!parent.await.unwrap().unwrap());
    }

    #[tokio::test]
    async fn duplicate_id_denies_the_previous_waiter() {
        // The invariant the map introduces: a repeat request under an id that
        // is already pending must not leave the older waiter parked forever.
        // The new entry owns the id afterwards.
        let bridge = WebBridge::new(16, 16);
        let mut rx = bridge.subscribe();
        let fe1 = bridge.frontend();
        let old = tokio::spawn(async move { fe1.request_tool_confirmation(&info("tc1")).await });
        rx.recv().await.unwrap();
        let fe2 = bridge.frontend();
        let fresh = tokio::spawn(async move { fe2.request_tool_confirmation(&info("tc1")).await });
        rx.recv().await.unwrap();
        assert!(!old.await.unwrap().unwrap());
        assert!(bridge.resolve_confirm("tc1", true).await);
        assert!(fresh.await.unwrap().unwrap());
    }

    #[tokio::test]
    async fn confirm_request_frame_carries_origin() {
        // Subagent RFC §7: `origin` tells the client who is asking. It is a
        // plain passthrough of `ToolCallInfo::origin`, never derived from
        // `name` (see the C8 warning on `ToolCallInfo::origin` in robit-agent).
        let bridge = WebBridge::new(16, 16);
        let mut rx = bridge.subscribe();
        let fe = bridge.frontend();
        let mut bubbling = info("tc9");
        bubbling.origin = Some("subagent a1b2".into());
        let handle = tokio::spawn(async move { fe.request_tool_confirmation(&bubbling).await });
        assert_eq!(
            rx.recv().await.unwrap(),
            WebEvent::ConfirmRequest {
                tool_call_id: "tc9".into(),
                name: "bash".into(),
                arguments: "{}".into(),
                origin: Some("subagent a1b2".into()),
            }
        );
        assert!(bridge.resolve_confirm("tc9", true).await);
        assert!(handle.await.unwrap().unwrap());
    }

    #[tokio::test]
    async fn reject_pending_denies_and_reports() {
        let bridge = WebBridge::new(16, 16);
        let mut rx = bridge.subscribe();
        let fe = bridge.frontend();
        let handle =
            tokio::spawn(async move { fe.request_tool_confirmation(&info("tc1")).await });
        rx.recv().await.unwrap();
        assert!(bridge.reject_pending_confirms().await);
        assert!(!bridge.reject_pending_confirms().await);
        assert!(!handle.await.unwrap().unwrap());
    }

    #[tokio::test]
    async fn reject_pending_confirms_drains_the_whole_map() {
        // One teardown signal has to release every outstanding request, not
        // just the last one registered.
        let bridge = WebBridge::new(16, 16);
        let mut rx = bridge.subscribe();
        let fe1 = bridge.frontend();
        let first =
            tokio::spawn(async move { fe1.request_tool_confirmation(&info("tc1")).await });
        let fe2 = bridge.frontend();
        let second =
            tokio::spawn(async move { fe2.request_tool_confirmation(&info("tc2")).await });
        let fe3 = bridge.frontend();
        let third =
            tokio::spawn(async move { fe3.request_tool_confirmation(&info("tc3")).await });
        for _ in 0..3 {
            rx.recv().await.unwrap();
        }
        // All three are genuinely outstanding at this point. Without this
        // check the test would still pass under the old single slot, where the
        // first two waiters had already been evicted (and thus denied) long
        // before the drain.
        tokio::task::yield_now().await;
        assert!(
            !first.is_finished() && !second.is_finished() && !third.is_finished(),
            "three requests must be pending simultaneously"
        );
        assert!(bridge.reject_pending_confirms().await);
        assert!(!bridge.reject_pending_confirms().await, "second call is a no-op");
        for w in [first, second, third] {
            assert!(!w.await.unwrap().unwrap());
        }
        // Nothing left to answer.
        assert!(!bridge.resolve_confirm("tc2", true).await);
    }

    #[tokio::test]
    async fn send_user_text_fails_after_receiver_dropped() {
        let mut bridge = WebBridge::new(16, 16);
        assert!(bridge.send_user_text("hi").await.is_ok());
        let rx = bridge.take_message_rx();
        drop(rx); // agent loop exited
        assert_eq!(bridge.send_user_text("hi").await, Err(FrontendGone));
    }

    #[tokio::test]
    async fn schedule_delivery_injects_wrapped_scheduled_input() {
        use robit_agent::schedule::{ScheduleDelivery, ScheduledTask, TargetSpec, TaskStatus};
        let mut bridge = WebBridge::new(16, 16);
        let mut rx = bridge.take_message_rx();
        let delivery = bridge.schedule_delivery();
        let now = chrono::Utc::now();
        let task = ScheduledTask {
            id: "st1".into(),
            title: "每日日报".into(),
            prompt: "生成日报".into(),
            schedule: robit_agent::schedule::ScheduleSpec::Once {
                at: robit_agent::schedule::fmt_ts(now),
            },
            timezone: String::new(),
            target: TargetSpec::ThisSession { session_id: "s1".into(), chat_id: None },
            source: "web".into(),
            namespace: String::new(),
            status: TaskStatus::Active,
            max_runs: None,
            run_count: 0,
            next_run_at: Some(now),
            last_run_at: None,
            created_at: now,
            updated_at: now,
        };
        let fire = robit_agent::schedule::FireInfo {
            scheduled_at: now,
            fired_at: now,
            catch_up: false,
        };
        delivery.deliver(&task, &fire).await.unwrap();
        match rx.recv().await.unwrap() {
            FrontendMessage::ScheduledInput { task_id, title, text } => {
                assert_eq!(task_id, "st1");
                assert_eq!(title, "每日日报");
                assert!(text.contains("[Scheduled task \"每日日报\" (id=st1)"));
                assert!(text.contains("生成日报"));
            }
            other => panic!("expected ScheduledInput, got {:?}", other),
        }
        // Agent loop gone → delivery errors (scheduler records failed).
        drop(rx);
        assert!(delivery.deliver(&task, &fire).await.is_err());
    }
}

//! robit-chatbot: Multi-session Bot infrastructure for the Robit framework.
//!
//! Provides the platform-agnostic `PlatformAdapter` trait, `ChatbotManager`
//! (multi-session orchestration), `ChatbotFrontend` (per-session Frontend
//! implementation with streaming), `Confirmer` (inline tool confirmation),
//! and a Markdown sanitizer. Platform crates (e.g. `robit-qq`) implement
//! `PlatformAdapter` and reuse everything else.

pub mod adapter;
pub mod confirmer;
pub mod extensions;
pub mod frontend;
pub mod manager;
pub mod markdown;
pub mod outbound;
pub mod shutdown;
pub mod throttle;
pub mod tool;

pub use adapter::{
    ChatMessage, ChatType, HintPolicy, MarkdownFeatures, MediaAttachment, PlatformAdapter,
    PlatformCaps, PlatformEvent, SendResult, SenderInfo, UploadResult,
};
pub use confirmer::{ConfirmKeywords, Confirmer};
pub use extensions::PlatformExtWrapper;
pub use frontend::{ChatbotFrontend, PlatformExt, PlatformSender};
pub use manager::{AgentHandle, ChatbotManager, ManagerError};
pub use outbound::{prepare_outbound, OutboundResult, MAX_OUTBOUND_SEGMENTS, TRUNCATION_MARKER};
pub use shutdown::{cancel_on_shutdown_request, spawn_shutdown_watch, ShutdownWatch};
pub use throttle::{SendLimiter, ThrottleConfig, ThrottleError, ThrottleState, WaitMode};

//! robit-agent: Agent runtime for the Robit framework.
//!
//! Provides the event-driven Agent loop, tool system, context management,
//! and the Frontend trait for pluggable UI frontends.

pub mod agent;
pub mod bootstrap;
pub mod cancel;
pub mod context;
pub mod datetime;
pub mod error;
pub mod event;
pub mod frontend;
pub mod image_gen;
pub mod lock;
pub mod media;
pub mod memory;
pub mod prompt;
pub mod retry;
pub mod schedule;
pub mod skill;
pub mod storage;
pub mod tool;

pub use agent::Agent;
pub use bootstrap::{
    bootstrap, bootstrap_with, create_tools_from_config, create_tools_from_config_with,
    filter_skills_by_config, load_all_skills, load_all_skills_with, log_skill_errors,
    BootstrapOptions, BootstrapResult,
};
pub use cancel::TurnCancel;
pub use context::{
    ContextMode, ContextReport, ContextWatcher, ReportMeta, WarnLevel, WindowSource,
};
pub use error::AgentError;
pub use event::{AgentEvent, FrontendMessage, MediaAttachment, SessionId};
pub use image_gen::{GeneratedImage, ImageGenClient, ImageGenError, ImageGenErrorInfo, ImageGenRequest};
pub use lock::{DirectoryLock, LockError, LockInfo};
pub use media::{
    download_and_encode_base64, download_media, download_media_with_opts, encode_file_base64,
    encode_file_base64_with_mime, MediaDownloadOptions, MediaError,
};
pub use memory::{build_memory_section, resolve_memory_settings, MemorySettings, MAX_MEMORY_INJECT_BYTES};
pub use retry::{retry_backoff, RetrySettings};
pub use schedule::{
    wrap_prompt, FireInfo, MissedPolicy, ScheduleBinding, ScheduleContext, ScheduleDelivery,
    ScheduleSettings, ScheduleSpec, ScheduleStore, ScheduledTask, Scheduler, TargetSpec, TaskStatus,
};
pub use frontend::{create_channels, AgentChannels, Frontend, FrontendChannels};
pub use skill::{load_skills_from_dirs, Skill, SkillFrontmatter, SkillLoadError, SkillRegistry};
pub use storage::{
    activate_session, delete_session, delete_memory_permanently, deactivate_memory,
    find_memories_by_title, find_session_by_chat_id, get_memory, get_session,
    insert_memory, insert_message, insert_session, list_all_sessions_by_chat_id, list_sessions,
    list_memories, load_chat_messages, message_to_chat_message, recall_memories,
    search_messages, touch_session, update_memory, update_session_title, Memory, MemoryFilter,
    MemoryType, MessageSearchFilter, MessageSearchResult,
};
pub use tool::load_skill::LoadSkillTool;
pub use tool::async_runner::{AsyncTaskDone, AsyncTaskRunner, AsyncTaskWork};
pub use tool::query_task::QueryTaskTool;
pub use tool::task_registry::{AsyncTaskRecord, AsyncTaskStatus, TaskRegistry};
pub use tool::subagent::{
    SubAgentContext, SubAgentGroup, SubAgentKillTool, SubAgentPhase, SubAgentState,
    SubAgentStatus, SubAgentStatusTool, SubAgentTool, SubAgentWaitTool,
    MAX_PARALLEL_CEILING, MAX_PARALLEL_SUBAGENTS, SUBAGENT_EXCLUDED_TOOLS,
};
pub use tool::{Tool, ToolCallInfo, ToolContext, ToolImage, ToolRegistry, ToolResult};

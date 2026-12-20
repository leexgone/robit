//! Tool system: trait, registry, result types, and context.

pub mod bash;
pub mod read;
pub mod read_image;
pub mod write;
pub mod edit;
pub mod generate_image;
pub mod load_skill;
pub mod ls;
pub mod find;
pub mod grep;
pub mod memory;
pub mod schedule;
pub mod search_history;
pub mod subagent;
pub mod async_runner;
pub mod task_registry;
pub mod query_task;

use async_trait::async_trait;
use robit_ai::ChatCompletionTools;
use serde_json::Value;
use std::collections::HashMap;
use std::any::Any;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

use crate::error::Result;
use crate::event::SessionId;
use crate::frontend::Frontend;
use async_runner::AsyncTaskRunner;
use task_registry::TaskRegistry;

// ============================================================================
// Tool trait
// ============================================================================

/// A tool that can be called by the LLM and executed by the Agent.
#[async_trait]
pub trait Tool: Send + Sync {
    /// Tool name — LLM calls the tool by this name.
    fn name(&self) -> &str;

    /// Tool description — injected into system prompt for LLM understanding.
    fn description(&self) -> &str;

    /// JSON Schema for tool parameters — LLM generates arguments based on this.
    fn parameters_schema(&self) -> Value;

    /// Whether this tool requires user confirmation before execution.
    fn requires_confirmation(&self) -> bool;

    /// Execute the tool with parsed arguments. Returns ToolResult for LLM consumption.
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolResult>;

    /// Whether this tool is capable of running asynchronously (returning a
    /// pending placeholder and finishing its work in the background).
    ///
    /// This is **advisory only** - used by frontends/Agent for UI hints (e.g.
    /// showing a "task in progress" affordance). Whether a *given invocation*
    /// actually runs async is decided at runtime inside `execute` (e.g. based
    /// on the provider protocol or input size), by calling
    /// `ctx.async_runner.submit(..)` and returning `ToolResult::pending(..)`.
    /// Tools that never run async should leave the default `false`.
    fn supports_async(&self) -> bool {
        false
    }
}

// ============================================================================
// ToolResult
// ============================================================================

/// A single image attached to a tool result.
///
/// When a tool (e.g. `read` on an image file) produces images and the model
/// supports image inputs, the agent injects them as a multimodal user message
/// after all tool messages of the batch (OpenAI protocol restricts tool
/// message content to text, so images cannot travel in the tool result
/// itself, and nothing may interleave with the tool responses).
#[derive(Debug, Clone)]
pub struct ToolImage {
    /// Base64 data URL, e.g. "data:image/png;base64,...".
    pub data_url: String,
    /// Human-readable label for log / fallback text.
    pub label: String,
}

/// Result returned to the LLM after tool execution.
#[derive(Debug, Clone)]
pub struct ToolResult {
    /// Text content - LLM will read this.
    pub content: String,
    /// Whether this is an error (LLM can see errors and adjust strategy).
    pub is_error: bool,
    /// Images attached to this result (e.g. from `read` tool reading an image
    /// file). Most tools leave this empty.
    pub images: Vec<ToolImage>,
    /// `true` when this is a *placeholder* for an async task: `content` tells
    /// the LLM the work is in progress, and the real result is reinjected
    /// later (by the Agent) when the background task finishes. The Agent uses
    /// this flag to emit `AsyncToolStarted` instead of treating the call as
    /// finished. The placeholder content is still added to history as the tool
    /// message so the LLM can continue other work while waiting.
    pub is_pending: bool,
    /// Task id of the background task, set iff `is_pending`. Used by the Agent
    /// to track/cancel the task and by the frontend to correlate progress.
    pub pending_task_id: Option<String>,
}

impl ToolResult {
    pub fn success(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
            images: Vec::new(),
            is_pending: false,
            pending_task_id: None,
        }
    }

    pub fn error(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: true,
            images: Vec::new(),
            is_pending: false,
            pending_task_id: None,
        }
    }

    /// Build a pending placeholder for an async task. `content` should tell the
    /// LLM what is happening and the `task_id` it can reference later.
    pub fn pending(content: impl Into<String>, task_id: String) -> Self {
        Self {
            content: content.into(),
            is_error: false,
            images: Vec::new(),
            is_pending: true,
            pending_task_id: Some(task_id),
        }
    }
}

impl From<anyhow::Error> for ToolResult {
    /// Convert a host-side error into an error result the LLM can read.
    ///
    /// robit owns `ToolResult`, so this impl is legal here while a host crate
    /// could not write it (orphan rule). Hosts that want the error text (with
    /// its whole `anyhow` cause chain, `{:#}` format) to reach the model can
    /// use this conversion directly; hosts that prefer to sanitize what the
    /// model sees should keep building `ToolResult::error(...)` manually.
    ///
    /// Note: this does **not** enable `?` inside `Tool::execute` (whose error
    /// type is `AgentError`) — for that, robit also provides
    /// `From<anyhow::Error> for AgentError`.
    fn from(err: anyhow::Error) -> Self {
        Self::error(format!("{err:#}"))
    }
}

// ============================================================================
// Shared helpers
// ============================================================================

/// Resolve a file path relative to the working directory.
pub fn resolve_path(file_path: &str, working_dir: &Path) -> PathBuf {
    let p = PathBuf::from(file_path);
    if p.is_absolute() {
        p
    } else {
        working_dir.join(p)
    }
}

// ============================================================================
// ToolContext
// ============================================================================

/// Runtime context passed to tools during execution.
pub struct ToolContext {
    /// Current working directory.
    pub working_dir: PathBuf,
    /// Memory directory resolved from the host's storage scope
    /// (`global_storage`): `<working_dir>/.robit/memory` or `~/.robit/memory`.
    /// Memory tools derive their DB path from it so they always share the
    /// session database the frontend opened.
    pub memory_dir: PathBuf,
    /// Current session ID.
    pub session_id: SessionId,
    /// The tool call id this execution was triggered by. Needed by async tools
    /// to correlate their background task with the originating call.
    pub tool_call_id: String,
    /// Frontend for user interaction (e.g., asking for input during tool execution).
    pub frontend: Arc<dyn Frontend>,
    /// Platform-specific extensions, keyed by extension ID.
    /// Chatbot platforms populate this; GUI/TUI leave it empty.
    /// Keys like "chatbot.platform_ext" map to Arc<dyn PlatformExt>.
    pub extensions: HashMap<String, Arc<dyn Any + Send + Sync>>,
    /// Whether the configured LLM supports image inputs.
    /// Tools (e.g. `read`) use this to decide whether to encode images.
    pub supports_images: bool,
    /// Handle for submitting async background work. A tool that decides (at
    /// runtime) a call should run async calls `async_runner.submit(..)` and
    /// returns `ToolResult::pending(..)`. Cheap to clone.
    pub async_runner: AsyncTaskRunner,
    /// Cancellation token for this tool call. Async tools pass a clone into
    /// `async_runner.submit` so the Agent can cancel the background work.
    /// Sync tools ignore it.
    ///
    /// Scope is **this one call**, and it is only ever fired for calls that the
    /// Agent tracks as in-flight async work (the `pending_tasks` table) — a
    /// synchronous tool waiting on this token would wait forever. A long
    /// *synchronous* tool that must respond to `/stop` needs
    /// [`ToolContext::turn_token`] instead.
    pub cancel_token: CancellationToken,
    /// Cancellation token for the **whole current turn** — the snapshot
    /// `TurnCancel::begin()` handed out when the turn started, i.e. exactly what
    /// the loop's own cancel checkpoints read.
    ///
    /// Why this exists: `/stop` (TUI `Ctrl+D`, GUI stop, Bot `/stop`) fires
    /// [`crate::cancel::TurnCancel::cancel`], which is a *shared handle* and
    /// therefore reachable from a tool. `message_rx` is not: it is only polled
    /// by the top-level `run()` select, which is parked while a tool executes.
    /// A tool that runs for a long time (the subagent runner, for instance)
    /// would otherwise be unstoppable until it finished on its own.
    pub turn_token: CancellationToken,
    /// Shared registry tracking all async tasks for the current Agent. The
    /// `query_task` tool reads this; async tools register themselves here via
    /// the Agent when they submit. Cheap to clone (shared `Arc`).
    pub task_registry: TaskRegistry,
    /// Scheduled-task handle, present only when `[app.schedule] enabled = true`
    /// and the host attached it via `Agent::with_schedule`. The four
    /// `schedule_*` tools read it; same shared-handle pattern as
    /// `task_registry` (binding travels with the context, tools stay
    /// stateless singletons). Cheap to clone.
    pub schedule: Option<crate::schedule::ScheduleContext>,
    /// Subagent handle, present only when `[app.subagent] enabled` is true (it
    /// defaults to **on**) and the host attached it via `Agent::with_subagent`.
    /// The four `subagent*` tools read it — same shared-handle pattern as
    /// `schedule` (binding travels with the context, tools stay stateless
    /// singletons, see RFC C11). `None` means the tools error out if somehow
    /// registered; `bootstrap` does not register them in that case.
    pub subagent: Option<crate::tool::subagent::SubAgentContext>,
}

// ============================================================================
// ToolCallInfo (for confirmation requests)
// ============================================================================

/// Information about a tool call, used for confirmation requests.
#[derive(Debug, Clone)]
pub struct ToolCallInfo {
    pub id: String,
    pub name: String,
    pub arguments: String,
    /// 这次调用**是谁**要做的（子智能体 RFC §7）。`None` = Agent 自己的调用；
    /// 子智能体冒泡确认时由 `SubAgentFrontend` 填成来源标签（如 `"subagent a1b2"`），
    /// 让前端能把"父在问"和"子在问"区分开。
    ///
    /// 注意：**`name` 不得被用来携带来源**。GUI 等处按 `name` 查工具语义（图标、
    /// 确认渲染），改 `name` 会连带破坏它们（见 RFC C8）。
    pub origin: Option<String>,
}

// ============================================================================
// ToolRegistry
// ============================================================================

/// Registry that manages all available tools.
pub struct ToolRegistry {
    /// `Arc`（而非 `Box`）是为了让 [`ToolRegistry::mirror_excluding`] 能在**不克隆
    /// 工具实例**的前提下派生出一个子集注册表——子智能体要继承父的工具面（分身语义），
    /// 而 `Box<dyn Tool>` 不可复制、工具也没有克隆协议。共享同一批实例是**正确**的：
    /// `Tool: Send + Sync` 且工具必须无状态（per-run 状态一律走 [`ToolContext`]）。
    ///
    /// 对外 API 未变：`register` / `register_boxed` 仍收 `Box`（内部 `Arc::from`）。
    tools: HashMap<String, Arc<dyn Tool>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self {
            tools: HashMap::new(),
        }
    }

    /// Register a tool. Overwrites any existing tool with the same name.
    pub fn register(&mut self, tool: impl Tool + 'static) {
        self.register_boxed(Box::new(tool));
    }

    /// Register an already-boxed tool. Overwrites any existing tool with the
    /// same name. Host assemblies that collect `Box<dyn Tool>` (e.g.
    /// [`crate::bootstrap::BootstrapOptions::extra_tools`]) use this; for a
    /// concrete tool type, [`ToolRegistry::register`] is more convenient.
    pub fn register_boxed(&mut self, tool: Box<dyn Tool>) {
        self.tools.insert(tool.name().to_string(), Arc::from(tool));
    }

    /// 派生一个新注册表：镜像 `self` 的**全部**工具，跳过 `excluding` 里列出的名字。
    ///
    /// 这是子智能体工具面的唯一闸门（子智能体 RFC §5.3）。**必须是注册表层**的
    /// 剔除，不能靠"少注入一个运行期句柄"代替：后者只让调用失败，工具照样出现在
    /// 发给模型的 schema 里（模型于是"看得见、必失败"，白占 token 还会重试）。
    ///
    /// 与 `create_tools_from_config_with` 的 `standard_tools` 白名单**不同层**：
    /// 那条只挡通用工具，系统工具照样注册，而且重建注册表会**丢掉宿主经
    /// `BootstrapOptions.extra_tools` 追加的领域工具**——那份清单在宿主手里，
    /// 重建方无从得知。镜像则天然保留完整能力面。
    pub fn mirror_excluding(&self, excluding: &[&str]) -> ToolRegistry {
        let mut mirrored = ToolRegistry::new();
        for (name, tool) in &self.tools {
            if excluding.iter().any(|skip| *skip == name.as_str()) {
                continue;
            }
            mirrored.tools.insert(name.clone(), Arc::clone(tool));
        }
        mirrored
    }

    /// Shared handle to a tool instance (used by the subagent runner to
    /// re-register the same instance into a mirrored registry). `None` when the
    /// tool is absent.
    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).map(Arc::clone)
    }

    /// Get a list of all registered tool names.
    pub fn tool_names(&self) -> Vec<&str> {
        self.tools.keys().map(|s| s.as_str()).collect()
    }

    /// Check if a tool exists.
    pub fn contains(&self, name: &str) -> bool {
        self.tools.contains_key(name)
    }

    /// Generate OpenAI function calling schemas for all registered tools.
    pub fn tool_schemas(&self) -> Vec<ChatCompletionTools> {
        self.tools
            .values()
            .map(|tool| {
                let function = serde_json::json!({
                    "name": tool.name(),
                    "description": tool.description(),
                    "parameters": tool.parameters_schema(),
                });

                // Construct ChatCompletionTool via JSON deserialization
                let tool_json = serde_json::json!({
                    "type": "function",
                    "function": function,
                });

                serde_json::from_value(tool_json)
                    .expect("tool schema should be valid ChatCompletionTools")
            })
            .collect()
    }

    /// Execute a tool by name. Returns an error ToolResult if the tool doesn't exist.
    pub async fn execute(
        &self,
        name: &str,
        args: Value,
        ctx: &ToolContext,
    ) -> ToolResult {
        // Truncate args for logging: tool arguments (e.g. `write` file
        // content) can be huge and would flood the log.
        let args_str = args.to_string();
        let args_preview: String = {
            let chars: String = args_str.chars().take(120).collect();
            if args_str.chars().count() > 120 {
                format!("{}...", chars)
            } else {
                chars
            }
        };
        tracing::debug!("ToolRegistry.execute: name='{}', args={}", name, args_preview);

        match self.tools.get(name) {
            Some(tool) => {
                let started = std::time::Instant::now();
                let outcome = tool.execute(args, ctx).await;
                let elapsed = started.elapsed();
                match &outcome {
                    Ok(result) => tracing::trace!(
                        "[tool:{}] execution finished in {:?}: is_error={}, content_len={}",
                        name,
                        elapsed,
                        result.is_error,
                        result.content.len()
                    ),
                    Err(e) => tracing::warn!(
                        "[tool:{}] execution returned error after {:?}: {}",
                        name,
                        elapsed,
                        e
                    ),
                }
                match outcome {
                    Ok(result) => result,
                    Err(e) => ToolResult::error(format!("Tool execution error: {}", e)),
                }
            },
            None => {
                let available: Vec<&str> = self.tools.keys().map(|s| s.as_str()).collect();
                tracing::error!("Tool '{}' not found! Available tools: {:?}", name, available);
                ToolResult::error(format!(
                    "Tool '{}' not found. Available tools: {:?}",
                    name, available
                ))
            }
        }
    }

    /// Check if a tool requires confirmation.
    pub fn requires_confirmation(&self, name: &str) -> bool {
        self.tools
            .get(name)
            .map(|t| t.requires_confirmation())
            .unwrap_or(false)
    }

    /// Get references to all tools (for prompt building).
    pub fn tools(&self) -> Vec<&dyn Tool> {
        self.tools.values().map(|t| t.as_ref()).collect()
    }

    /// Names of tools that declare async capability (`supports_async() == true`).
    /// Advisory: frontends use this for UI hints (e.g. a progress affordance).
    /// Whether an invocation actually runs async is still decided at runtime
    /// inside `execute`.
    pub fn async_capable_tools(&self) -> Vec<&str> {
        self.tools
            .values()
            .filter(|t| t.supports_async())
            .map(|t| t.name())
            .collect()
    }
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `From<anyhow::Error> for ToolResult` — robit owns ToolResult, so hosts
    /// get this conversion without touching the orphan rule. `{:#}` flattens
    /// the whole cause chain into the model-visible text.
    #[test]
    fn tool_result_from_anyhow_error_includes_cause_chain() {
        let err = anyhow::anyhow!("root cause").context("outer operation failed");
        let result = ToolResult::from(err);
        assert!(result.is_error);
        assert!(result.content.contains("root cause"));
        assert!(result.content.contains("outer operation failed"));
    }

    /// Minimal tool to exercise registry mirroring. `confirm` exists so a test can
    /// prove the mirrored entry is the **same instance**, not a copy.
    struct StubTool {
        name: &'static str,
        confirm: bool,
    }

    #[async_trait]
    impl Tool for StubTool {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            "stub"
        }
        fn parameters_schema(&self) -> Value {
            serde_json::json!({"type": "object", "properties": {}})
        }
        fn requires_confirmation(&self) -> bool {
            self.confirm
        }
        async fn execute(&self, _args: Value, _ctx: &ToolContext) -> Result<ToolResult> {
            Ok(ToolResult::success("stub"))
        }
    }

    /// Build a registry through the **boxed** entry point on purpose: hosts hand
    /// domain tools over as `Box<dyn Tool>` (`BootstrapOptions::extra_tools`), so
    /// that path must keep working after the Box → Arc change.
    fn registry_with(entries: &[(&'static str, bool)]) -> ToolRegistry {
        let mut reg = ToolRegistry::new();
        for (name, confirm) in entries {
            reg.register_boxed(Box::new(StubTool {
                name: *name,
                confirm: *confirm,
            }));
        }
        reg
    }

    fn sorted_names(list: &[&str]) -> Vec<String> {
        let mut v: Vec<String> = list.iter().map(|s| s.to_string()).collect();
        v.sort();
        v
    }

    #[test]
    fn mirror_excluding_drops_named_tools_and_keeps_the_rest() {
        let reg = registry_with(&[
            ("read", false),
            ("bash", true),
            ("subagent", false),
            ("subagent_kill", false),
            ("schedule_create", true),
        ]);

        let mirrored = reg.mirror_excluding(&["subagent", "subagent_kill", "schedule_create"]);

        assert_eq!(
            sorted_names(&mirrored.tool_names()),
            vec!["bash".to_string(), "read".to_string()]
        );
        // Mirroring is not destructive: the source registry is untouched.
        assert_eq!(reg.tool_names().len(), 5);
        // The advertised schema follows the same set (that is what the model sees).
        assert_eq!(mirrored.tool_schemas().len(), 2);
    }

    #[test]
    fn mirror_shares_the_same_tool_instance() {
        // The reason for Arc over Box: a subagent inherits the parent's tool
        // instances with no clone protocol, and `Tool` is required to be
        // stateless (per-run state travels in ToolContext), so sharing is correct.
        let reg = registry_with(&[("bash", true)]);
        let mirrored = reg.mirror_excluding(&[]);

        assert!(
            mirrored.requires_confirmation("bash"),
            "same instance ⇒ same confirm flag"
        );
        assert!(
            !mirrored.requires_confirmation("absent"),
            "unknown name must be false, not a panic"
        );

        let shared = reg.get("bash").expect("present in source");
        let mirrored_shared = mirrored.get("bash").expect("present in mirror");
        assert!(
            Arc::ptr_eq(&shared, &mirrored_shared),
            "mirroring must share the instance, not copy it"
        );
    }

    #[test]
    fn registry_exclusion_is_the_only_gate_that_hides_a_tool_from_the_schema() {
        // Subagent RFC §5.3: withholding a runtime handle (e.g. never attaching
        // ScheduleContext) makes a tool *fail* but leaves it **visible** to the
        // model. Only registry-level exclusion removes it from the schema, so the
        // asymmetry is pinned here instead of living only in a comment.
        let reg = registry_with(&[("schedule_create", true), ("schedule_list", false)]);
        assert!(reg.contains("schedule_create"));

        let child_surface = reg.mirror_excluding(&["schedule_create", "schedule_list"]);
        assert!(!child_surface.contains("schedule_create"));
        assert!(!child_surface.contains("schedule_list"));
        assert!(
            child_surface.tool_schemas().is_empty(),
            "an excluded tool must not reach the model at all"
        );

        // Contrast: keeping it in the surface still advertises it.
        let kept = reg.mirror_excluding(&["schedule_list"]);
        assert!(kept.contains("schedule_create"));
        assert_eq!(kept.tool_schemas().len(), 1);
    }
}

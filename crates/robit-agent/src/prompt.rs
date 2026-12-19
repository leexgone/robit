//! System prompt builder — assembles the system prompt from multiple modules.

use std::path::Path;

use crate::datetime::current_date;

/// Default agent prompt template (user-editable part).
/// Does NOT include Skills/Environment sections - those are appended automatically.
const DEFAULT_AGENT_PROMPT: &str = include_str!("../prompts/default.md");

/// Built-in system prompt - automatically appended to all prompts.
/// Contains Skills and Environment sections (never overridden by users).
///
/// Note: tools are NOT listed here. They are exposed to the LLM exclusively
/// through the OpenAI function-calling `tools` request parameter (see
/// `ToolRegistry::tool_schemas`), which also carries each tool's parameter
/// JSON Schema.
const SYSTEM_PROMPT: &str = include_str!("../prompts/system.md");

/// Current name of the user-editable agent prompt file, looked up under
/// `<scope>/.robit/prompts/`.
pub const AGENT_PROMPT_FILE: &str = "AGENTS.md";

/// Legacy name of the same file, kept working for backward compatibility.
/// A directory that only has `agent.md` behaves exactly as before the rename.
pub const LEGACY_AGENT_PROMPT_FILE: &str = "agent.md";

/// Lookup order inside one scope: the current name first, then the legacy one.
/// The two names are tried **per scope**, so a project-local legacy `agent.md`
/// still overrides a global `AGENTS.md` — the rename never silently changes
/// which directory wins.
const AGENT_PROMPT_FILES: &[&str] = &[AGENT_PROMPT_FILE, LEGACY_AGENT_PROMPT_FILE];

pub struct PromptBuilder {
    custom_prompt: Option<String>,
}

impl PromptBuilder {
    pub fn new() -> Self {
        Self::with_working_dir(None)
    }

    /// Create PromptBuilder with an explicit host-provided agent prompt,
    /// bypassing the `AGENTS.md` file lookup entirely. Used by hosts that keep
    /// persona assets outside `<working_dir>/.robit/prompts/` (H6). The
    /// built-in system part (Skills/Environment/Memory) is still appended.
    pub fn with_custom_prompt(prompt: String) -> Self {
        Self {
            custom_prompt: Some(prompt),
        }
    }

    /// Create PromptBuilder with a specific working directory to check for
    /// project-local custom prompt.
    ///
    /// Priority (highest first):
    /// 1. `{cwd}/.robit/prompts/AGENTS.md`
    /// 2. `{cwd}/.robit/prompts/agent.md` — legacy name, still supported
    /// 3. `~/.robit/prompts/AGENTS.md`
    /// 4. `~/.robit/prompts/agent.md` — legacy name, still supported
    pub fn with_working_dir(working_dir: Option<&Path>) -> Self {
        // Check the project-local scope first (higher priority).
        let local_prompt = working_dir.and_then(Self::read_agent_prompt);

        if local_prompt.is_some() {
            return Self {
                custom_prompt: local_prompt,
            };
        }

        // Fallback to global prompt
        let global_prompt = dirs::home_dir().and_then(|home| Self::read_agent_prompt(&home));

        Self {
            custom_prompt: global_prompt,
        }
    }

    /// Read the user-editable agent prompt from `<base>/.robit/prompts/`,
    /// trying [`AGENT_PROMPT_FILE`] before [`LEGACY_AGENT_PROMPT_FILE`].
    ///
    /// Returns `None` when neither file exists (or neither can be read). On
    /// case-insensitive filesystems both names resolve to the same file, so
    /// the first candidate wins and the legacy one never gets a chance to log.
    fn read_agent_prompt(base: &Path) -> Option<String> {
        let dir = base.join(".robit/prompts");
        for name in AGENT_PROMPT_FILES {
            let path = dir.join(name);
            let Ok(content) = std::fs::read_to_string(&path) else {
                continue;
            };
            if *name == LEGACY_AGENT_PROMPT_FILE {
                tracing::info!(
                    "Loaded agent prompt from legacy {}; rename it to {} \
                     (both names are supported, {} takes priority)",
                    path.display(),
                    AGENT_PROMPT_FILE,
                    AGENT_PROMPT_FILE,
                );
            }
            return Some(content);
        }
        None
    }

    /// Build the complete system prompt.
    ///
    /// The prompt is composed of:
    /// 1. Agent prompt (user-provided from AGENTS.md, or default from default.md)
    /// 2. System prompt (Skills, Environment, Memory) - automatically appended,
    ///    defined in system.md (built-in, never overridden by users)
    ///
    /// `skills` is a list of (name, description) pairs for enabled skills.
    ///
    /// Tools are intentionally NOT part of the system prompt: they are exposed
    /// to the LLM via the OpenAI function-calling `tools` request parameter
    /// (`ToolRegistry::tool_schemas`), which also carries parameter schemas.
    pub fn build_system_prompt(
        &self,
        skills: &[(&str, &str)],
        working_dir: &std::path::Path,
        memory_settings: &crate::memory::MemorySettings,
    ) -> String {
        let skills_section = Self::build_skills_section(skills);
        let os = std::env::consts::OS;
        let cwd = working_dir.display().to_string();
        let date = current_date();

        // Select base prompt: custom agent prompt or default agent prompt
        let agent_prompt = self.custom_prompt.as_deref().unwrap_or(DEFAULT_AGENT_PROMPT);

        let memory_section = crate::memory::build_memory_section(memory_settings, &date);

        // Replace variables in the system prompt (Skills, Environment, Memory).
        // NOTE: `{memory_section}` must be replaced LAST — the injected memory
        // content may legitimately contain literal `{os}` / `{memory_dir}` /
        // ... text that must survive verbatim.
        let system_part = SYSTEM_PROMPT
            .replace("{os}", os)
            .replace("{cwd}", &cwd)
            .replace("{date}", &date)
            .replace("{skills_section}", &skills_section)
            .replace("{memory_section}", &memory_section)
            .trim_end()
            .to_string();

        // Combine: agent prompt + system prompt
        format!("{}\n\n{}", agent_prompt.trim(), system_part)
    }

    /// Build the skills description section.
    fn build_skills_section(skills: &[(&str, &str)]) -> String {
        if skills.is_empty() {
            return "(no available skills)".to_string();
        }

        let mut section = String::new();
        for (name, description) in skills {
            section.push_str(&format!("- **{}**: {}\n", name, description));
        }
        section
    }

}

impl Default for PromptBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::resolve_memory_settings;
    use robit_ai::config::{AppConfig, MemoryMode, RobitConfig};
    use std::collections::HashMap;

    fn config_with_memory_mode(mode: MemoryMode) -> RobitConfig {
        RobitConfig {
            default_model: None,
            providers: HashMap::new(),
            app: Some(AppConfig {
                memory_mode: Some(mode),
                ..Default::default()
            }),
            channels: None,
            default_image_model: None,
            image_providers: HashMap::new(),
            default_vision_model: None,
        }
    }

    #[test]
    fn system_prompt_contains_memory_section_in_file_mode() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join(".robit/memory");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("memory.md"), "- 用户偏好：深色主题\n").unwrap();
        let settings =
            resolve_memory_settings(&config_with_memory_mode(MemoryMode::File), tmp.path())
                .unwrap();
        let prompt = PromptBuilder::new().build_system_prompt(&[], tmp.path(), &settings);
        assert!(prompt.contains("file-based memory mechanism"));
        assert!(prompt.contains("用户偏好：深色主题"));
        assert!(prompt.contains("## Environment"));
    }

    #[test]
    fn system_prompt_has_no_memory_section_in_tools_mode() {
        let tmp = tempfile::TempDir::new().unwrap();
        let settings =
            resolve_memory_settings(&config_with_memory_mode(MemoryMode::Tools), tmp.path())
                .unwrap();
        let prompt = PromptBuilder::new().build_system_prompt(&[], tmp.path(), &settings);
        assert!(!prompt.contains("file-based memory mechanism"));
        assert!(prompt.contains("## Environment"));
    }

    #[test]
    fn custom_prompt_overrides_file_lookup_and_keeps_system_part() {
        let tmp = tempfile::TempDir::new().unwrap();
        let prompts_dir = tmp.path().join(".robit/prompts");
        std::fs::create_dir_all(&prompts_dir).unwrap();
        std::fs::write(prompts_dir.join(AGENT_PROMPT_FILE), "PROJECT PERSONA").unwrap();
        let settings =
            resolve_memory_settings(&config_with_memory_mode(MemoryMode::Off), tmp.path())
                .unwrap();

        // Host-provided prompt wins over the project-local AGENTS.md.
        let overridden = PromptBuilder::with_custom_prompt("HOST PERSONA".to_string())
            .build_system_prompt(&[], tmp.path(), &settings);
        assert!(overridden.starts_with("HOST PERSONA"));
        assert!(!overridden.contains("PROJECT PERSONA"));
        // The built-in system part is still appended.
        assert!(overridden.contains("## Environment"));

        // Without an override the file lookup is unchanged (H6 default path).
        let default = PromptBuilder::with_working_dir(Some(tmp.path()))
            .build_system_prompt(&[], tmp.path(), &settings);
        assert!(default.starts_with("PROJECT PERSONA"));
        assert!(default.contains("## Environment"));
    }

    /// Backward compatibility: an install that still has only the pre-rename
    /// `agent.md` keeps working unchanged.
    ///
    /// On case-insensitive filesystems the first candidate (`AGENTS.md`) opens
    /// the same file, so this pins the content rather than which name matched.
    #[test]
    fn legacy_agent_md_is_still_loaded() {
        let tmp = tempfile::TempDir::new().unwrap();
        let prompts_dir = tmp.path().join(".robit/prompts");
        std::fs::create_dir_all(&prompts_dir).unwrap();
        std::fs::write(prompts_dir.join(LEGACY_AGENT_PROMPT_FILE), "LEGACY PERSONA").unwrap();
        let settings =
            resolve_memory_settings(&config_with_memory_mode(MemoryMode::Off), tmp.path())
                .unwrap();

        let prompt = PromptBuilder::with_working_dir(Some(tmp.path()))
            .build_system_prompt(&[], tmp.path(), &settings);
        assert!(prompt.starts_with("LEGACY PERSONA"));
        assert!(prompt.contains("## Environment"));
    }

    /// Inside one scope the new name wins over the legacy one.
    ///
    /// Only meaningful on a case-sensitive filesystem — elsewhere the two names
    /// are one file and there is nothing to prioritize.
    #[cfg(target_os = "linux")]
    #[test]
    fn agents_md_wins_over_legacy_agent_md_in_the_same_scope() {
        let tmp = tempfile::TempDir::new().unwrap();
        let prompts_dir = tmp.path().join(".robit/prompts");
        std::fs::create_dir_all(&prompts_dir).unwrap();
        std::fs::write(prompts_dir.join(AGENT_PROMPT_FILE), "NEW PERSONA").unwrap();
        std::fs::write(prompts_dir.join(LEGACY_AGENT_PROMPT_FILE), "LEGACY PERSONA").unwrap();
        let settings =
            resolve_memory_settings(&config_with_memory_mode(MemoryMode::Off), tmp.path())
                .unwrap();

        let prompt = PromptBuilder::with_working_dir(Some(tmp.path()))
            .build_system_prompt(&[], tmp.path(), &settings);
        assert!(prompt.starts_with("NEW PERSONA"));
        assert!(!prompt.contains("LEGACY PERSONA"));
    }

    /// Both names are file names, not paths: the lookup stays scoped to
    /// `<base>/.robit/prompts/`.
    #[test]
    fn prompt_files_are_read_from_the_prompts_dir_only() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join(".robit")).unwrap();
        std::fs::write(tmp.path().join("AGENTS.md"), "ROOT PERSONA").unwrap();
        std::fs::write(tmp.path().join(".robit/agent.md"), "WRONG DIR").unwrap();
        let settings =
            resolve_memory_settings(&config_with_memory_mode(MemoryMode::Off), tmp.path())
                .unwrap();

        // Nothing under .robit/prompts/, so the project scope misses and the
        // builder falls through to the global scope / built-in default.
        let prompt = PromptBuilder::with_working_dir(Some(tmp.path()))
            .build_system_prompt(&[], tmp.path(), &settings);
        assert!(!prompt.starts_with("ROOT PERSONA"));
        assert!(!prompt.contains("WRONG DIR"));
    }
}

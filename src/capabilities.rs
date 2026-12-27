//! Declarative capability registry and model discovery for supported agent CLIs.
//!
//! This module is the single source of truth for per-agent launch flags, live
//! tmux slash commands (model switching, effort/thinking level, compaction),
//! and non-interactive model catalog parsing.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::launcher::{LauncherKind, preferred_rpi_executable, resolve_executable};

const MODEL_LIST_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_MODEL_LIST_BYTES: u64 = 8 * 1024 * 1024;
const MAX_LOCAL_CATALOG_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_LOCAL_MODELS: usize = 350;
const OMP_PRIORITY_PROVIDERS: &[&str] = &[
    "anthropic",
    "openai",
    "openai-codex",
    "google",
    "deepseek",
    "xai",
    "opencode-go",
    "opencode-zen",
    "cursor",
    "github-copilot",
    "amazon-bedrock",
    "zai",
    "groq",
    "mistral",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelListSource {
    Cli,
    Aliases,
    Unsupported,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ModelSwitchMode {
    SlashArg { command: String },
    SlashPicker { command: String },
    Unsupported,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchCapability {
    pub supports_continue: bool,
    pub supports_worktree: bool,
    pub supports_model_flag: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_flag: Option<String>,
    pub supports_effort_flag: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort_flag: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveCommandCapability {
    pub model_switch: ModelSwitchMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort_command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compact_command: Option<String>,
    pub list_models: ModelListSource,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCapability {
    pub tool: String,
    pub agent: String,
    pub display_name: String,
    pub binary: String,
    pub interactive_tui: bool,
    pub installed: bool,
    pub launch: LaunchCapability,
    pub live_commands: LiveCommandCapability,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityCatalog {
    pub version: String,
    pub tools: Vec<ToolCapability>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelEntry {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_default: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCatalog {
    pub tool: String,
    pub agent: String,
    pub source: ModelListSource,
    pub models: Vec<ModelEntry>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct StaticToolDescriptor {
    pub agent: &'static str,
    pub display_name: &'static str,
    pub binary: &'static str,
    pub interactive_tui: bool,
    pub supports_continue: bool,
    pub supports_worktree: bool,
    pub model_flag: Option<&'static str>,
    pub effort_flag: Option<&'static str>,
    pub model_switch: StaticModelSwitch,
    pub effort_command: Option<&'static str>,
    pub compact_command: Option<&'static str>,
    pub list_models: ModelListSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StaticModelSwitch {
    SlashArg(&'static str),
    SlashPicker(&'static str),
    Unsupported,
}

impl StaticModelSwitch {
    fn to_mode(self) -> ModelSwitchMode {
        match self {
            Self::SlashArg(command) => ModelSwitchMode::SlashArg {
                command: command.to_owned(),
            },
            Self::SlashPicker(command) => ModelSwitchMode::SlashPicker {
                command: command.to_owned(),
            },
            Self::Unsupported => ModelSwitchMode::Unsupported,
        }
    }
}

pub(crate) const fn descriptor(kind: LauncherKind) -> StaticToolDescriptor {
    match kind {
        LauncherKind::Omp => StaticToolDescriptor {
            agent: "omp",
            display_name: "Oh My Pi",
            binary: "omp",
            interactive_tui: true,
            supports_continue: true,
            supports_worktree: true,
            model_flag: Some("--model"),
            effort_flag: Some("--thinking"),
            model_switch: StaticModelSwitch::SlashArg("/model"),
            effort_command: Some("shift+tab"),
            compact_command: Some("/compact"),
            list_models: ModelListSource::Cli,
        },
        LauncherKind::Pi => StaticToolDescriptor {
            agent: "pi",
            display_name: "Pi",
            binary: "pi",
            interactive_tui: true,
            supports_continue: true,
            supports_worktree: true,
            model_flag: Some("--model"),
            effort_flag: Some("--thinking"),
            model_switch: StaticModelSwitch::SlashArg("/model"),
            effort_command: Some("/thinking"),
            compact_command: Some("/compact"),
            list_models: ModelListSource::Cli,
        },
        LauncherKind::Rpi => StaticToolDescriptor {
            agent: "rpi",
            display_name: "rpi",
            binary: "rpi",
            interactive_tui: true,
            supports_continue: true,
            supports_worktree: true,
            model_flag: Some("--model"),
            effort_flag: Some("--thinking"),
            model_switch: StaticModelSwitch::SlashArg("/model"),
            effort_command: Some("/thinking"),
            compact_command: Some("/compact"),
            list_models: ModelListSource::Cli,
        },
        LauncherKind::Antigravity => StaticToolDescriptor {
            agent: "antigravity",
            display_name: "Antigravity",
            binary: "agy",
            interactive_tui: true,
            supports_continue: true,
            supports_worktree: true,
            model_flag: Some("--model"),
            effort_flag: Some("--effort"),
            model_switch: StaticModelSwitch::SlashArg("/model"),
            effort_command: Some("/effort"),
            compact_command: Some("/compact"),
            list_models: ModelListSource::Cli,
        },
        LauncherKind::Grok => StaticToolDescriptor {
            agent: "grok",
            display_name: "Grok",
            binary: "grok",
            interactive_tui: true,
            supports_continue: true,
            supports_worktree: true,
            model_flag: Some("--model"),
            effort_flag: Some("--reasoning-effort"),
            model_switch: StaticModelSwitch::SlashArg("/model"),
            effort_command: Some("/effort"),
            compact_command: Some("/compact"),
            list_models: ModelListSource::Cli,
        },
        LauncherKind::Claude => StaticToolDescriptor {
            agent: "claude",
            display_name: "Claude Code",
            binary: "claude",
            interactive_tui: true,
            supports_continue: true,
            supports_worktree: true,
            model_flag: Some("--model"),
            effort_flag: Some("--effort"),
            model_switch: StaticModelSwitch::SlashArg("/model"),
            effort_command: Some("/effort"),
            compact_command: Some("/compact"),
            list_models: ModelListSource::Aliases,
        },
        LauncherKind::Codex => StaticToolDescriptor {
            agent: "codex",
            display_name: "Codex",
            binary: "codex",
            interactive_tui: true,
            supports_continue: true,
            supports_worktree: true,
            model_flag: Some("--model"),
            effort_flag: None,
            model_switch: StaticModelSwitch::SlashArg("/model"),
            effort_command: Some("/model --reasoning="),
            compact_command: Some("/compact"),
            list_models: ModelListSource::Cli,
        },
        LauncherKind::Droid => StaticToolDescriptor {
            agent: "droid",
            display_name: "Droid",
            binary: "droid",
            interactive_tui: true,
            supports_continue: true,
            supports_worktree: true,
            model_flag: None,
            effort_flag: None,
            model_switch: StaticModelSwitch::SlashPicker("/model"),
            effort_command: None,
            compact_command: Some("/compact"),
            list_models: ModelListSource::Cli,
        },
        LauncherKind::Agent => StaticToolDescriptor {
            agent: "agent",
            display_name: "Cursor",
            binary: "agent",
            interactive_tui: true,
            supports_continue: true,
            supports_worktree: true,
            model_flag: Some("--model"),
            effort_flag: None,
            model_switch: StaticModelSwitch::SlashArg("/model"),
            effort_command: None,
            compact_command: Some("/compact"),
            list_models: ModelListSource::Cli,
        },
        LauncherKind::OpenCode => StaticToolDescriptor {
            agent: "opencode",
            display_name: "OpenCode",
            binary: "opencode",
            interactive_tui: true,
            supports_continue: true,
            supports_worktree: true,
            model_flag: Some("--model"),
            effort_flag: None,
            model_switch: StaticModelSwitch::SlashPicker("/models"),
            effort_command: Some("/models"),
            compact_command: Some("/compact"),
            list_models: ModelListSource::Cli,
        },
        LauncherKind::OpenCodeWeb => StaticToolDescriptor {
            agent: "opencode",
            display_name: "OpenCode Web",
            binary: "opencode",
            interactive_tui: false,
            supports_continue: false,
            supports_worktree: true,
            model_flag: None,
            effort_flag: None,
            model_switch: StaticModelSwitch::Unsupported,
            effort_command: None,
            compact_command: None,
            list_models: ModelListSource::Cli,
        },
        LauncherKind::Dsh => StaticToolDescriptor {
            agent: "dsh",
            display_name: "DeepSeek Harness",
            binary: "dsh",
            interactive_tui: false,
            supports_continue: false,
            supports_worktree: true,
            model_flag: None,
            effort_flag: None,
            model_switch: StaticModelSwitch::Unsupported,
            effort_command: None,
            compact_command: None,
            list_models: ModelListSource::Unsupported,
        },
        LauncherKind::DshTui => StaticToolDescriptor {
            agent: "dsh",
            display_name: "DSH TUI",
            binary: "dsh",
            interactive_tui: true,
            supports_continue: true,
            supports_worktree: true,
            model_flag: None,
            effort_flag: None,
            model_switch: StaticModelSwitch::Unsupported,
            effort_command: None,
            compact_command: None,
            list_models: ModelListSource::Unsupported,
        },
        LauncherKind::DshWeb => StaticToolDescriptor {
            agent: "dsh",
            display_name: "DSH Web",
            binary: "dsh",
            interactive_tui: false,
            supports_continue: false,
            supports_worktree: true,
            model_flag: None,
            effort_flag: None,
            model_switch: StaticModelSwitch::Unsupported,
            effort_command: None,
            compact_command: None,
            list_models: ModelListSource::Unsupported,
        },
    }
}

pub(crate) fn descriptor_for_agent(agent: &str) -> Option<StaticToolDescriptor> {
    let kind = match agent {
        "omp" => LauncherKind::Omp,
        "pi" => LauncherKind::Pi,
        "rpi" => LauncherKind::Rpi,
        "antigravity" | "agy" => LauncherKind::Antigravity,
        "grok" => LauncherKind::Grok,
        "claude" => LauncherKind::Claude,
        "codex" => LauncherKind::Codex,
        "droid" => LauncherKind::Droid,
        "agent" => LauncherKind::Agent,
        "opencode" => LauncherKind::OpenCode,
        "dsh" => LauncherKind::DshTui,
        _ => return None,
    };
    Some(descriptor(kind))
}

pub fn capability_for(kind: LauncherKind, home: &Path) -> ToolCapability {
    let desc = descriptor(kind);
    let installed = is_tool_installed(kind, desc.binary, home);
    ToolCapability {
        tool: kind.as_str().to_owned(),
        agent: desc.agent.to_owned(),
        display_name: desc.display_name.to_owned(),
        binary: desc.binary.to_owned(),
        interactive_tui: desc.interactive_tui,
        installed,
        launch: LaunchCapability {
            supports_continue: desc.supports_continue,
            supports_worktree: desc.supports_worktree,
            supports_model_flag: desc.model_flag.is_some(),
            model_flag: desc.model_flag.map(str::to_owned),
            supports_effort_flag: desc.effort_flag.is_some(),
            effort_flag: desc.effort_flag.map(str::to_owned),
        },
        live_commands: LiveCommandCapability {
            model_switch: desc.model_switch.to_mode(),
            effort_command: desc.effort_command.map(str::to_owned),
            compact_command: desc.compact_command.map(str::to_owned),
            list_models: desc.list_models,
        },
    }
}

pub fn build_catalog(
    tool_filter: Option<LauncherKind>,
    tui_only: bool,
    home: &Path,
) -> CapabilityCatalog {
    let kinds: Vec<LauncherKind> = match tool_filter {
        Some(kind) => vec![kind],
        None => LauncherKind::ALL.to_vec(),
    };
    let tools = kinds
        .into_iter()
        .map(|kind| capability_for(kind, home))
        .filter(|cap| !tui_only || cap.interactive_tui)
        .collect();
    CapabilityCatalog {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        tools,
    }
}

pub fn format_catalog_table(catalog: &CapabilityCatalog) -> String {
    let mut out = String::from(
        "TOOL      AGENT        INSTALLED  CONTINUE  MODEL_FLAG  LIVE_MODEL\n",
    );
    for cap in &catalog.tools {
        let installed = if cap.installed { "yes" } else { "no" };
        let cont = if cap.launch.supports_continue {
            "yes"
        } else {
            "no"
        };
        let model_flag = cap.launch.model_flag.as_deref().unwrap_or("-");
        let live_model = match &cap.live_commands.model_switch {
            ModelSwitchMode::SlashArg { command } => format!("{command} <id>"),
            ModelSwitchMode::SlashPicker { command } => format!("{command} (picker)"),
            ModelSwitchMode::Unsupported => "-".to_owned(),
        };
        out.push_str(&format!(
            "{:<9} {:<12} {:<10} {:<9} {:<11} {}\n",
            cap.tool, cap.agent, installed, cont, model_flag, live_model
        ));
    }
    out
}

pub fn list_models(kind: LauncherKind, home: &Path) -> Result<ModelCatalog> {
    let desc = descriptor(kind);
    let models = match desc.list_models {
        ModelListSource::Unsupported => Vec::new(),
        ModelListSource::Aliases => claude_alias_models(),
        ModelListSource::Cli => match kind {
            LauncherKind::Omp => list_omp_models(home),
            LauncherKind::Codex => list_codex_models(home),
            LauncherKind::Droid => list_droid_models(home),
            _ => {
                let (program, args): (std::ffi::OsString, &[&str]) = match kind {
                    LauncherKind::Pi => (std::ffi::OsString::from("pi"), &["--list-models"]),
                    LauncherKind::Rpi => (preferred_rpi_executable(home), &["models"]),
                    LauncherKind::Antigravity => (std::ffi::OsString::from("agy"), &["models"]),
                    LauncherKind::Grok => (std::ffi::OsString::from("grok"), &["models"]),
                    LauncherKind::Agent => (std::ffi::OsString::from("agent"), &["models"]),
                    LauncherKind::OpenCode | LauncherKind::OpenCodeWeb => {
                        (std::ffi::OsString::from("opencode"), &["models", "--verbose"])
                    }
                    _ => {
                        return Ok(ModelCatalog {
                            tool: kind.as_str().to_owned(),
                            agent: desc.agent.to_owned(),
                            source: ModelListSource::Unsupported,
                            models: Vec::new(),
                        });
                    }
                };
                let resolved = resolve_executable(&program).ok_or_else(|| {
                    anyhow::anyhow!(
                        "{}: executable {} not found on PATH",
                        kind.as_str(),
                        program.to_string_lossy()
                    )
                })?;
                let stdout = run_with_timeout(&resolved, args, MODEL_LIST_TIMEOUT)?;
                parse_cli_models(kind, &stdout)
            }
        },
    };
    Ok(ModelCatalog {
        tool: kind.as_str().to_owned(),
        agent: desc.agent.to_owned(),
        source: desc.list_models,
        models,
    })
}

pub fn format_models_text(catalog: &ModelCatalog) -> String {
    if catalog.models.is_empty() {
        return format!("no models reported for {}\n", catalog.tool);
    }
    let mut out = String::new();
    for entry in &catalog.models {
        let suffix = match (&entry.label, entry.is_default) {
            (Some(label), true) => format!("\t{label} (default)"),
            (Some(label), false) => format!("\t{label}"),
            (None, true) => "\t(default)".to_owned(),
            (None, false) => String::new(),
        };
        out.push_str(&format!("{}{}\n", entry.id, suffix));
    }
    out
}

fn is_tool_installed(kind: LauncherKind, binary: &str, home: &Path) -> bool {
    if kind == LauncherKind::Rpi {
        let program = preferred_rpi_executable(home);
        return resolve_executable(&program).is_some();
    }
    resolve_executable(OsStr::new(binary)).is_some()
}

fn read_bounded_utf8(path: &Path, max_bytes: u64) -> Option<String> {
    if !std::fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let file = File::open(path).ok()?;
    let mut buf = Vec::new();
    file.take(max_bytes + 1).read_to_end(&mut buf).ok()?;
    if buf.len() as u64 > max_bytes {
        return None;
    }
    String::from_utf8(buf).ok()
}

fn unquote_scalar(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        return &trimmed[1..trimmed.len() - 1];
    }
    trimmed
}

fn strip_inline_comment(raw: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut prev_space = true;
    for (idx, ch) in raw.char_indices() {
        if escaped {
            escaped = false;
            prev_space = false;
            continue;
        }
        match ch {
            '\\' if in_double => escaped = true,
            '\'' if !in_double && (in_single || prev_space) => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '#' if !in_single && !in_double && prev_space => return raw[..idx].trim_end(),
            _ => {}
        }
        prev_space = ch.is_whitespace();
    }
    raw.trim_end()
}

fn strip_omp_thinking_suffix(spec: &str) -> &str {
    let Some((base, suffix)) = spec.rsplit_once(':') else {
        return spec;
    };
    if matches!(
        suffix,
        "off" | "none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
    ) {
        base
    } else {
        spec
    }
}

fn finalize_local_models(entries: &mut Vec<ModelEntry>) {
    if let Some(pos) = entries.iter().position(|entry| entry.is_default) {
        if pos > 0 {
            let default_entry = entries.remove(pos);
            entries.insert(0, default_entry);
        }
    }
    entries.truncate(MAX_LOCAL_MODELS);
}

fn parse_omp_config_refs(text: &str) -> (Option<String>, Vec<String>) {
    let mut default_model: Option<String> = None;
    let mut referenced = Vec::new();
    let mut in_model_roles = false;
    let mut in_agent_overrides = false;
    let mut roles_indent = 0usize;
    let mut overrides_indent = 0usize;

    for raw_line in text.lines() {
        let stripped = strip_inline_comment(raw_line);
        let trimmed = stripped.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = raw_line.bytes().take_while(|b| *b == b' ').count();

        if in_model_roles && indent <= roles_indent {
            in_model_roles = false;
        }
        if in_agent_overrides && indent <= overrides_indent {
            in_agent_overrides = false;
        }

        if indent == 0 && trimmed == "modelRoles:" {
            in_model_roles = true;
            in_agent_overrides = false;
            roles_indent = indent;
            continue;
        }
        if trimmed == "agentModelOverrides:" {
            in_agent_overrides = true;
            in_model_roles = false;
            overrides_indent = indent;
            continue;
        }

        if !in_model_roles && !in_agent_overrides {
            continue;
        }
        let Some((key, raw_val)) = trimmed.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let val = strip_omp_thinking_suffix(unquote_scalar(raw_val)).trim();
        if val.is_empty()
            || !val.contains('/')
            || val.starts_with('/')
            || val.contains("://")
            || val.chars().any(char::is_whitespace)
        {
            continue;
        }
        if in_model_roles && indent == roles_indent + 2 && key == "default" && default_model.is_none()
        {
            default_model = Some(val.to_owned());
        }
        referenced.push(val.to_owned());
    }
    (default_model, referenced)
}

#[derive(Default)]
struct PendingOmpYamlItem {
    provider: String,
    id: Option<String>,
    label: Option<String>,
}

impl PendingOmpYamlItem {
    fn into_entry(self) -> Option<ModelEntry> {
        let raw_id = self.id?;
        let full_id = if raw_id.contains('/') {
            raw_id.clone()
        } else {
            format!("{}/{}", self.provider, raw_id)
        };
        let label = self
            .label
            .filter(|lbl| lbl != &raw_id && lbl != &full_id);
        Some(ModelEntry {
            id: full_id,
            label,
            provider: Some(self.provider),
            is_default: false,
        })
    }
}

fn parse_omp_models_yml(text: &str) -> Vec<ModelEntry> {
    let mut entries = Vec::new();
    let mut in_providers = false;
    let mut current_provider: Option<String> = None;
    let mut provider_indent = 0usize;
    let mut models_indent: Option<usize> = None;
    let mut item_dash_indent: Option<usize> = None;
    let mut item_field_indent: Option<usize> = None;
    let mut current_item: Option<PendingOmpYamlItem> = None;

    let flush_current = |current: &mut Option<PendingOmpYamlItem>, out: &mut Vec<ModelEntry>| {
        if let Some(entry) = current.take().and_then(PendingOmpYamlItem::into_entry) {
            out.push(entry);
        }
    };

    for raw_line in text.lines() {
        let stripped = strip_inline_comment(raw_line);
        let trimmed = stripped.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = raw_line.bytes().take_while(|b| *b == b' ').count();

        if indent == 0 {
            flush_current(&mut current_item, &mut entries);
            current_provider = None;
            models_indent = None;
            item_dash_indent = None;
            item_field_indent = None;
            in_providers = trimmed == "providers:";
            continue;
        }
        if !in_providers {
            continue;
        }

        if current_provider.is_none() || indent <= provider_indent {
            flush_current(&mut current_item, &mut entries);
            models_indent = None;
            item_dash_indent = None;
            item_field_indent = None;
            if let Some(name) = trimmed.strip_suffix(':') {
                let name = unquote_scalar(name).trim();
                if !name.is_empty() && !name.chars().any(char::is_whitespace) {
                    current_provider = Some(name.to_owned());
                    provider_indent = indent;
                } else {
                    current_provider = None;
                }
            } else {
                current_provider = None;
            }
            continue;
        }

        let is_seq_item = trimmed == "-" || trimmed.starts_with("- ");
        if let Some(m_indent) = models_indent {
            if indent < m_indent || (indent == m_indent && !is_seq_item) {
                flush_current(&mut current_item, &mut entries);
                models_indent = None;
                item_dash_indent = None;
                item_field_indent = None;
            }
        }

        if models_indent.is_none() {
            if trimmed == "models:" {
                models_indent = Some(indent);
            }
            continue;
        }

        let Some(provider) = current_provider.as_deref() else {
            continue;
        };

        let body = if is_seq_item {
            let expected_dash = item_dash_indent.get_or_insert(indent);
            if indent != *expected_dash {
                continue;
            }
            flush_current(&mut current_item, &mut entries);
            current_item = Some(PendingOmpYamlItem {
                provider: provider.to_owned(),
                id: None,
                label: None,
            });
            item_field_indent = None;
            if let Some(rest) = trimmed.strip_prefix("- ") {
                let rest_trimmed = rest.trim();
                let dash_byte_offset = raw_line.len() - raw_line.trim_start().len();
                let Some(after_dash_raw) = raw_line[dash_byte_offset..].strip_prefix('-') else {
                    continue;
                };
                let leading_after_dash = after_dash_raw
                    .bytes()
                    .take_while(|b| *b == b' ')
                    .count();
                item_field_indent = Some(dash_byte_offset + 1 + leading_after_dash);
                rest_trimmed
            } else {
                continue;
            }
        } else {
            let expected_field = item_field_indent.get_or_insert(indent);
            if indent != *expected_field {
                continue;
            }
            trimmed
        };

        let Some((key, raw_val)) = body.split_once(':') else {
            continue;
        };
        let Some(item) = current_item.as_mut() else {
            continue;
        };
        match key.trim() {
            "id" => {
                let id = unquote_scalar(raw_val).trim();
                if !id.is_empty() && !id.chars().any(char::is_whitespace) {
                    item.id = Some(id.to_owned());
                }
            }
            "name" => {
                let label = unquote_scalar(raw_val).trim();
                if !label.is_empty() {
                    item.label = Some(label.to_owned());
                }
            }
            _ => {}
        }
    }
    flush_current(&mut current_item, &mut entries);
    entries
}

#[cfg(feature = "catalog")]
fn append_omp_models_db(
    db_path: &Path,
    default_model: Option<&str>,
    seen: &mut HashSet<String>,
    entries: &mut Vec<ModelEntry>,
) {
    if !db_path.is_file() || entries.len() >= MAX_LOCAL_MODELS {
        return;
    }
    let flags =
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let Ok(conn) = rusqlite::Connection::open_with_flags(db_path, flags) else {
        return;
    };
    let Ok(mut stmt) = conn.prepare(
        "SELECT provider_id, models FROM model_cache \
         WHERE authoritative = 1 AND length(models) <= ?1 \
         ORDER BY updated_at DESC",
    ) else {
        return;
    };
    let Ok(rows) = stmt.query_map([MAX_LOCAL_CATALOG_FILE_BYTES as i64], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    }) else {
        return;
    };

    #[derive(Deserialize)]
    struct CachedOmpModel {
        id: Option<String>,
        name: Option<String>,
        provider: Option<String>,
    }

    let mut latest_by_base: HashMap<String, Vec<CachedOmpModel>> = HashMap::new();
    for row in rows.flatten() {
        let (raw_pid, raw_json) = row;
        let base = raw_pid.split(':').next().unwrap_or("").trim().to_owned();
        if base.is_empty() || latest_by_base.contains_key(&base) {
            continue;
        }
        let parsed = serde_json::from_str::<Vec<CachedOmpModel>>(&raw_json).unwrap_or_default();
        latest_by_base.insert(base, parsed);
    }

    let mut ordered_bases: Vec<String> = Vec::new();
    for &priority in OMP_PRIORITY_PROVIDERS {
        if latest_by_base.contains_key(priority) {
            ordered_bases.push(priority.to_owned());
        }
    }
    let mut rest: Vec<String> = latest_by_base
        .keys()
        .filter(|base| !OMP_PRIORITY_PROVIDERS.contains(&base.as_str()))
        .cloned()
        .collect();
    rest.sort();
    ordered_bases.extend(rest);

    for base in ordered_bases {
        if entries.len() >= MAX_LOCAL_MODELS {
            break;
        }
        let Some(items) = latest_by_base.remove(&base) else {
            continue;
        };
        for item in items {
            if entries.len() >= MAX_LOCAL_MODELS {
                break;
            }
            let Some(model_id) = item.id.as_deref().map(str::trim) else {
                continue;
            };
            if model_id.is_empty() || model_id.chars().any(char::is_whitespace) {
                continue;
            }
            let provider = item
                .provider
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&base);
            if provider.is_empty() {
                continue;
            }
            let full_id = if model_id.contains('/') {
                model_id.to_owned()
            } else {
                format!("{provider}/{model_id}")
            };
            if !seen.insert(full_id.clone()) {
                continue;
            }
            let label = item
                .name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != model_id && *s != full_id)
                .map(str::to_owned);
            let is_default = default_model.is_some_and(|def| def == full_id);
            entries.push(ModelEntry {
                id: full_id,
                label,
                provider: Some(provider.to_owned()),
                is_default,
            });
        }
    }
}

#[cfg(not(feature = "catalog"))]
fn append_omp_models_db(
    _db_path: &Path,
    _default_model: Option<&str>,
    _seen: &mut HashSet<String>,
    _entries: &mut Vec<ModelEntry>,
) {
}

fn list_omp_models(home: &Path) -> Vec<ModelEntry> {
    let agent_dir = home.join(".omp").join("agent");
    let (default_model, referenced) = read_bounded_utf8(
        &agent_dir.join("config.yml"),
        MAX_LOCAL_CATALOG_FILE_BYTES,
    )
    .map(|text| parse_omp_config_refs(&text))
    .unwrap_or_default();

    let mut entries = Vec::new();
    let mut seen = HashSet::new();

    if let Some(yml) = read_bounded_utf8(&agent_dir.join("models.yml"), MAX_LOCAL_CATALOG_FILE_BYTES)
    {
        for mut entry in parse_omp_models_yml(&yml) {
            if !seen.insert(entry.id.clone()) {
                continue;
            }
            if default_model.as_deref() == Some(entry.id.as_str()) {
                entry.is_default = true;
            }
            entries.push(entry);
        }
    }

    for spec in referenced {
        if !seen.insert(spec.clone()) {
            continue;
        }
        let provider = spec.split_once('/').map(|(p, _)| p.to_owned());
        let is_default = default_model.as_deref() == Some(spec.as_str());
        entries.push(ModelEntry {
            id: spec,
            label: None,
            provider,
            is_default,
        });
    }

    append_omp_models_db(
        &agent_dir.join("models.db"),
        default_model.as_deref(),
        &mut seen,
        &mut entries,
    );
    finalize_local_models(&mut entries);
    entries
}

struct CodexConfigSummary {
    model: Option<String>,
    provider: Option<String>,
    catalog_json: Option<PathBuf>,
}

fn resolve_codex_catalog_path(raw: &str, home: &Path, codex_dir: &Path) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        return home.join(rest);
    }
    let path = PathBuf::from(raw);
    if path.is_absolute() {
        path
    } else {
        codex_dir.join(path)
    }
}

fn parse_codex_config_toml(text: &str, home: &Path, codex_dir: &Path) -> CodexConfigSummary {
    let mut summary = CodexConfigSummary {
        model: None,
        provider: None,
        catalog_json: None,
    };
    for raw_line in text.lines() {
        let stripped = strip_inline_comment(raw_line);
        let trimmed = stripped.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') {
            break;
        }
        let Some((key, raw_val)) = trimmed.split_once('=') else {
            continue;
        };
        let val = unquote_scalar(raw_val).trim();
        if val.is_empty() {
            continue;
        }
        match key.trim() {
            "model" => summary.model = Some(val.to_owned()),
            "model_provider" => summary.provider = Some(val.to_owned()),
            "model_catalog_json" => {
                summary.catalog_json = Some(resolve_codex_catalog_path(val, home, codex_dir));
            }
            _ => {}
        }
    }
    summary
}

#[derive(Deserialize)]
struct CodexModelCatalogFile {
    #[serde(default)]
    models: Vec<CodexModelCatalogItem>,
}

#[derive(Deserialize)]
struct CodexModelCatalogItem {
    slug: Option<String>,
    id: Option<String>,
    display_name: Option<String>,
    name: Option<String>,
    visibility: Option<String>,
    supported_in_api: Option<bool>,
}

fn non_empty_trimmed(opt: Option<&str>) -> Option<&str> {
    opt.map(str::trim).filter(|s| !s.is_empty())
}

fn is_non_text_codex_model(slug: &str) -> bool {
    let lower = slug.to_ascii_lowercase();
    lower.contains("dall-e")
        || lower.contains("sora")
        || lower.contains("gpt-image")
        || lower.contains("-image")
        || lower.starts_with("image-")
        || lower.contains("-video")
        || lower.starts_with("video-")
}

fn append_codex_catalog_json(
    raw: &str,
    default_model: Option<&str>,
    default_provider: Option<&str>,
    allow_hidden_default: bool,
    seen: &mut HashSet<String>,
    entries: &mut Vec<ModelEntry>,
) {
    let Ok(parsed) = serde_json::from_str::<CodexModelCatalogFile>(raw) else {
        return;
    };
    for item in parsed.models {
        if item.supported_in_api == Some(false) {
            continue;
        }
        let Some(id) = non_empty_trimmed(item.slug.as_deref())
            .or_else(|| non_empty_trimmed(item.id.as_deref()))
            .filter(|s| !s.chars().any(char::is_whitespace) && !is_non_text_codex_model(s))
        else {
            continue;
        };
        let is_default = default_model == Some(id);
        if item.visibility.as_deref() == Some("hide") && !(allow_hidden_default && is_default) {
            continue;
        }
        if !seen.insert(id.to_owned()) {
            continue;
        }
        let label = non_empty_trimmed(item.display_name.as_deref())
            .or_else(|| non_empty_trimmed(item.name.as_deref()))
            .filter(|s| *s != id)
            .map(str::to_owned);
        entries.push(ModelEntry {
            id: id.to_owned(),
            label,
            provider: is_default
                .then(|| default_provider.map(str::to_owned))
                .flatten(),
            is_default,
        });
    }
}

fn append_codex_catalog_file(
    path: &Path,
    default_model: Option<&str>,
    default_provider: Option<&str>,
    seen: &mut HashSet<String>,
    entries: &mut Vec<ModelEntry>,
) {
    let Some(raw) = read_bounded_utf8(path, MAX_LOCAL_CATALOG_FILE_BYTES) else {
        return;
    };
    append_codex_catalog_json(&raw, default_model, default_provider, true, seen, entries);
}

fn list_codex_models_with(home: &Path, cli_json: Option<&str>) -> Vec<ModelEntry> {
    let codex_dir = home.join(".codex");
    let config = read_bounded_utf8(&codex_dir.join("config.toml"), MAX_LOCAL_CATALOG_FILE_BYTES)
        .map(|text| parse_codex_config_toml(&text, home, &codex_dir))
        .unwrap_or(CodexConfigSummary {
            model: None,
            provider: None,
            catalog_json: None,
        });

    let mut entries = Vec::new();
    let mut seen = HashSet::new();

    if let Some(raw) = cli_json {
        append_codex_catalog_json(
            raw,
            config.model.as_deref(),
            config.provider.as_deref(),
            false,
            &mut seen,
            &mut entries,
        );
        if !entries.is_empty() {
            finalize_local_models(&mut entries);
            return entries;
        }
    }

    if let Some(catalog_path) = config.catalog_json.as_deref() {
        append_codex_catalog_file(
            catalog_path,
            config.model.as_deref(),
            config.provider.as_deref(),
            &mut seen,
            &mut entries,
        );
    }
    append_codex_catalog_file(
        &codex_dir.join("models_cache.json"),
        config.model.as_deref(),
        config.provider.as_deref(),
        &mut seen,
        &mut entries,
    );

    if let Some(model) = config
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.chars().any(char::is_whitespace))
    {
        if seen.insert(model.to_owned()) {
            entries.insert(
                0,
                ModelEntry {
                    id: model.to_owned(),
                    label: None,
                    provider: config.provider.clone(),
                    is_default: true,
                },
            );
        }
    }

    finalize_local_models(&mut entries);
    entries
}

fn list_codex_models(home: &Path) -> Vec<ModelEntry> {
    let cli_json = resolve_executable(OsStr::new("codex"))
        .and_then(|bin| run_with_timeout(&bin, &["debug", "models"], MODEL_LIST_TIMEOUT).ok());
    list_codex_models_with(home, cli_json.as_deref())
}

#[derive(Deserialize)]
struct FactorySettingsFile {
    #[serde(rename = "sessionDefaultSettings")]
    session_default_settings: Option<FactorySessionDefaults>,
    #[serde(rename = "customModels", default)]
    custom_models: Vec<FactoryCustomModel>,
}

#[derive(Deserialize)]
struct FactorySessionDefaults {
    model: Option<String>,
}

#[derive(Deserialize)]
struct FactoryCustomModel {
    id: Option<String>,
    model: Option<String>,
    #[serde(rename = "displayName")]
    display_name: Option<String>,
    provider: Option<String>,
}

fn list_droid_models(home: &Path) -> Vec<ModelEntry> {
    let settings_path = home.join(".factory").join("settings.json");
    let Some(raw) = read_bounded_utf8(&settings_path, MAX_LOCAL_CATALOG_FILE_BYTES) else {
        return Vec::new();
    };
    let Ok(parsed) = serde_json::from_str::<FactorySettingsFile>(&raw) else {
        return Vec::new();
    };
    let default_ref = parsed
        .session_default_settings
        .and_then(|s| s.model)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());

    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    let mut default_assigned = false;
    for item in parsed.custom_models {
        // Droid's `/model` interactive filter matches the `model` token (e.g. `opus-5`, `astra`),
        // not the internal `custom:...` wrapper ID.
        let Some(token) = item
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.chars().any(char::is_whitespace))
        else {
            continue;
        };
        let matches_default = !default_assigned
            && default_ref.as_deref().is_some_and(|def| {
                item.id.as_deref().map(str::trim) == Some(def) || def == token
            });
        if !seen.insert(token.to_owned()) {
            if matches_default {
                if let Some(existing) = entries.iter_mut().find(|e: &&mut ModelEntry| e.id == token)
                {
                    existing.is_default = true;
                    default_assigned = true;
                }
            }
            continue;
        }
        if matches_default {
            default_assigned = true;
        }
        let label = item
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != token)
            .map(str::to_owned);
        let provider = item
            .provider
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        entries.push(ModelEntry {
            id: token.to_owned(),
            label,
            provider,
            is_default: matches_default,
        });
    }
    finalize_local_models(&mut entries);
    entries
}

fn claude_alias_models() -> Vec<ModelEntry> {
    [
        ("default", "Default", true),
        ("opus", "Claude Opus", false),
        ("sonnet", "Claude Sonnet", false),
        ("haiku", "Claude Haiku", false),
    ]
    .into_iter()
    .map(|(id, label, is_default)| ModelEntry {
        id: id.to_owned(),
        label: Some(label.to_owned()),
        provider: Some("anthropic".to_owned()),
        is_default,
    })
    .collect()
}

fn run_with_timeout(program: &Path, args: &[&str], timeout: Duration) -> Result<String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("spawning {}", program.display()))?;

    let stdout_pipe = child
        .stdout
        .take()
        .context("capturing model list stdout")?;
    let stderr_pipe = child
        .stderr
        .take()
        .context("capturing model list stderr")?;

    let stdout_handle = std::thread::spawn(move || -> std::io::Result<(Vec<u8>, bool)> {
        use std::io::Read;
        let mut buf = Vec::new();
        stdout_pipe
            .take(MAX_MODEL_LIST_BYTES + 1)
            .read_to_end(&mut buf)?;
        let truncated = buf.len() as u64 > MAX_MODEL_LIST_BYTES;
        Ok((buf, truncated))
    });
    let stderr_handle = std::thread::spawn(move || -> std::io::Result<Vec<u8>> {
        use std::io::Read;
        let mut buf = Vec::new();
        stderr_pipe.take(64 * 1024).read_to_end(&mut buf)?;
        Ok(buf)
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait().context("waiting on model list process")? {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                bail!(
                    "{} {} timed out after {}s",
                    program.display(),
                    args.join(" "),
                    timeout.as_secs()
                );
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    };

    let (stdout, truncated) = stdout_handle
        .join()
        .map_err(|_| anyhow::anyhow!("stdout reader thread panicked"))??;
    let stderr = stderr_handle
        .join()
        .map_err(|_| anyhow::anyhow!("stderr reader thread panicked"))??;

    if truncated {
        bail!(
            "{} {} output exceeded {} byte limit",
            program.display(),
            args.join(" "),
            MAX_MODEL_LIST_BYTES
        );
    }

    if !status.success() {
        let detail = String::from_utf8_lossy(&stderr);
        let detail = detail.trim();
        if detail.is_empty() {
            bail!(
                "{} {} exited with {}",
                program.display(),
                args.join(" "),
                status
            );
        }
        bail!(
            "{} {} failed: {}",
            program.display(),
            args.join(" "),
            detail
        );
    }
    Ok(String::from_utf8_lossy(&stdout).into_owned())
}

pub(crate) fn parse_cli_models(kind: LauncherKind, stdout: &str) -> Vec<ModelEntry> {
    let cleaned = strip_ansi(stdout);
    match kind {
        LauncherKind::Pi => parse_pi_models(&cleaned),
        LauncherKind::Rpi => parse_rpi_models(&cleaned),
        LauncherKind::Antigravity => parse_agy_models(&cleaned),
        LauncherKind::Grok => parse_grok_models(&cleaned),
        LauncherKind::Agent => parse_agent_models(&cleaned),
        LauncherKind::OpenCode | LauncherKind::OpenCodeWeb => parse_opencode_models(&cleaned),
        _ => Vec::new(),
    }
}

fn parse_pi_models(text: &str) -> Vec<ModelEntry> {
    let mut entries = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.len() < 4 || (parts[0] == "provider" && parts[1] == "model") {
            continue;
        }
        let provider = parts[0];
        let model = parts[1];
        entries.push(ModelEntry {
            id: format!("{provider}/{model}"),
            label: None,
            provider: Some(provider.to_owned()),
            is_default: false,
        });
    }
    entries
}

fn parse_rpi_models(text: &str) -> Vec<ModelEntry> {
    let mut entries = Vec::new();
    let mut current_provider: Option<String> = None;
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            let model = line.trim();
            if model.is_empty() {
                continue;
            }
            let (id, provider) = match &current_provider {
                Some(provider) => (format!("{provider}/{model}"), Some(provider.clone())),
                None => (model.to_owned(), None),
            };
            entries.push(ModelEntry {
                id,
                label: None,
                provider,
                is_default: false,
            });
        } else {
            current_provider = Some(line.trim().to_owned());
        }
    }
    entries
}

fn parse_agy_models(text: &str) -> Vec<ModelEntry> {
    let mut entries = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("Fetching ") {
            continue;
        }
        if let Some((id, label)) = trimmed.split_once('\t') {
            let id = id.trim();
            let label = label.trim();
            if !id.is_empty() {
                entries.push(ModelEntry {
                    id: id.to_owned(),
                    label: (!label.is_empty()).then(|| label.to_owned()),
                    provider: None,
                    is_default: false,
                });
            }
        }
    }
    entries
}

fn parse_grok_models(text: &str) -> Vec<ModelEntry> {
    let mut entries = Vec::new();
    let mut in_list = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.eq_ignore_ascii_case("Available models:") {
            in_list = true;
            continue;
        }
        if !in_list || trimmed.is_empty() {
            continue;
        }
        let (rest, is_default) = if let Some(rest) = trimmed.strip_prefix("* ") {
            (rest, true)
        } else if let Some(rest) = trimmed.strip_prefix("- ") {
            (rest, false)
        } else {
            continue;
        };
        let id = rest
            .strip_suffix("(default)")
            .unwrap_or(rest)
            .trim();
        if !id.is_empty() {
            entries.push(ModelEntry {
                id: id.to_owned(),
                label: None,
                provider: None,
                is_default,
            });
        }
    }
    entries
}

fn parse_agent_models(text: &str) -> Vec<ModelEntry> {
    let mut entries = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("Available models") {
            continue;
        }
        let Some((id, raw_label)) = trimmed.split_once(" - ") else {
            continue;
        };
        let id = id.trim();
        if id.is_empty() || id.chars().any(char::is_whitespace) {
            continue;
        }
        let is_default = raw_label.contains("(default)");
        let label = raw_label.replace("(default)", "").trim().to_owned();
        entries.push(ModelEntry {
            id: id.to_owned(),
            label: (!label.is_empty()).then_some(label),
            provider: None,
            is_default,
        });
    }
    entries
}

#[derive(Deserialize)]
struct OpenCodeVerboseModel {
    name: Option<String>,
    #[serde(rename = "providerID")]
    provider_id: Option<String>,
}

fn update_json_brace_depth(line: &str, depth: &mut i32, in_string: &mut bool, escaped: &mut bool) {
    for ch in line.chars() {
        if *in_string {
            if *escaped {
                *escaped = false;
            } else if ch == '\\' {
                *escaped = true;
            } else if ch == '"' {
                *in_string = false;
            }
            continue;
        }
        match ch {
            '"' => *in_string = true,
            '{' => *depth += 1,
            '}' => *depth -= 1,
            _ => {}
        }
    }
}

fn parse_opencode_models(text: &str) -> Vec<ModelEntry> {
    let mut entries: Vec<ModelEntry> = Vec::new();
    let mut json_buf = String::new();
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escaped = false;
    let mut collecting_for: Option<usize> = None;

    for line in text.lines() {
        if depth > 0 {
            json_buf.push_str(line);
            json_buf.push('\n');
            update_json_brace_depth(line, &mut depth, &mut in_string, &mut escaped);
            if depth <= 0 {
                if let Some(idx) = collecting_for.take() {
                    if let Ok(meta) = serde_json::from_str::<OpenCodeVerboseModel>(&json_buf) {
                        let entry = &mut entries[idx];
                        if let Some(name) = non_empty_trimmed(meta.name.as_deref()) {
                            if name != entry.id {
                                entry.label = Some(name.to_owned());
                            }
                        }
                        if let Some(provider) = non_empty_trimmed(meta.provider_id.as_deref()) {
                            entry.provider = Some(provider.to_owned());
                        }
                    }
                }
                json_buf.clear();
                depth = 0;
                in_string = false;
                escaped = false;
            }
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('{') {
            json_buf.clear();
            json_buf.push_str(line);
            json_buf.push('\n');
            depth = 0;
            in_string = false;
            escaped = false;
            update_json_brace_depth(line, &mut depth, &mut in_string, &mut escaped);
            if depth <= 0 {
                if let Some(idx) = entries.len().checked_sub(1) {
                    if let Ok(meta) = serde_json::from_str::<OpenCodeVerboseModel>(&json_buf) {
                        let entry = &mut entries[idx];
                        if let Some(name) = non_empty_trimmed(meta.name.as_deref()) {
                            if name != entry.id {
                                entry.label = Some(name.to_owned());
                            }
                        }
                        if let Some(provider) = non_empty_trimmed(meta.provider_id.as_deref()) {
                            entry.provider = Some(provider.to_owned());
                        }
                    }
                }
                json_buf.clear();
                depth = 0;
            } else {
                collecting_for = entries.len().checked_sub(1);
            }
            continue;
        }
        if trimmed.chars().any(char::is_whitespace) || !trimmed.contains('/') {
            continue;
        }
        let provider = trimmed
            .split_once('/')
            .map(|(provider, _)| provider.to_owned());
        entries.push(ModelEntry {
            id: trimmed.to_owned(),
            label: None,
            provider,
            is_default: false,
        });
    }
    entries
}

fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                    continue;
                }
                Some(']') => {
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\x07' {
                            break;
                        }
                        if next == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                    continue;
                }
                _ => continue,
            }
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_launcher_has_unique_tool_and_consistent_flags() {
        let mut seen = std::collections::HashSet::new();
        for kind in LauncherKind::ALL {
            assert!(seen.insert(kind.as_str()));
            let desc = descriptor(kind);
            assert!(!desc.display_name.is_empty());
            assert!(!desc.binary.is_empty());
            assert!(!desc.agent.is_empty());
        }
        assert_eq!(seen.len(), LauncherKind::ALL.len());
    }

    #[test]
    fn agent_lookup_covers_all_interactive_agents() {
        for agent in [
            "omp",
            "pi",
            "rpi",
            "antigravity",
            "agy",
            "grok",
            "claude",
            "codex",
            "droid",
            "agent",
            "opencode",
            "dsh",
        ] {
            assert!(
                descriptor_for_agent(agent).is_some(),
                "missing descriptor for {agent}"
            );
        }
        assert!(descriptor_for_agent("unknown-tool").is_none());
    }

    #[test]
    fn parses_all_six_native_model_list_formats() {
        let pi = parse_cli_models(
            LauncherKind::Pi,
            "provider     model          context  max-out  thinking  images\n\
             cliproxy     grok-4         500K     131.1K   yes       yes\n\
             deepseek     deepseek-v4    1M       384K     yes       no\n",
        );
        assert_eq!(pi.len(), 2);
        assert_eq!(pi[0].id, "cliproxy/grok-4");
        assert_eq!(pi[0].provider.as_deref(), Some("cliproxy"));

        let rpi = parse_cli_models(
            LauncherKind::Rpi,
            "amazon-bedrock\n  anthropic.claude-opus-4-8\ncliproxy\n  grok-4\n",
        );
        assert_eq!(rpi.len(), 2);
        assert_eq!(rpi[0].id, "amazon-bedrock/anthropic.claude-opus-4-8");
        assert_eq!(rpi[1].id, "cliproxy/grok-4");

        let agy = parse_cli_models(
            LauncherKind::Antigravity,
            "Fetching available models...\ngemini-4-neon-high\tGemini Neon (High)\n",
        );
        assert_eq!(agy.len(), 1);
        assert_eq!(agy[0].id, "gemini-4-neon-high");
        assert_eq!(agy[0].label.as_deref(), Some("Gemini Neon (High)"));

        let grok = parse_cli_models(
            LauncherKind::Grok,
            "Default model: cliproxy-astra\n\nAvailable models:\n  - grok-4.6\n  * cliproxy-astra (default)\n",
        );
        assert_eq!(grok.len(), 2);
        assert_eq!(grok[0].id, "grok-4.6");
        assert!(!grok[0].is_default);
        assert_eq!(grok[1].id, "cliproxy-astra");
        assert!(grok[1].is_default);

        let agent = parse_cli_models(
            LauncherKind::Agent,
            "Available models\n\nauto - Auto (default)\ngpt-5.3-codex - Codex 5.3\n",
        );
        assert_eq!(agent.len(), 2);
        assert_eq!(agent[0].id, "auto");
        assert!(agent[0].is_default);
        assert_eq!(agent[0].label.as_deref(), Some("Auto"));
        assert_eq!(agent[1].id, "gpt-5.3-codex");

        let opencode = parse_cli_models(
            LauncherKind::OpenCode,
            "opencode/claude-opus-5\nopencode/big-pickle\n",
        );
        assert_eq!(opencode.len(), 2);
        assert_eq!(opencode[0].id, "opencode/claude-opus-5");
        assert_eq!(opencode[0].provider.as_deref(), Some("opencode"));
    }

    #[test]
    fn catalog_tui_only_filters_web_only_launchers() {
        let catalog = build_catalog(None, true, Path::new("fixture-home"));
        assert!(catalog.tools.iter().all(|cap| cap.interactive_tui));
        assert!(catalog.tools.iter().any(|cap| cap.tool == "omlo"));
        assert!(catalog.tools.iter().any(|cap| cap.tool == "oclo"));
        assert!(!catalog.tools.iter().any(|cap| cap.tool == "ocwo"));
        assert!(!catalog.tools.iter().any(|cap| cap.tool == "dshwo"));
    }

    #[test]
    fn lists_local_models_for_omp_codex_and_droid() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path();

        let omp_dir = home.join(".omp").join("agent");
        std::fs::create_dir_all(&omp_dir).expect("create omp dir");
        std::fs::write(
            omp_dir.join("config.yml"),
            "modelRoles:\n  default: cliproxy/grok-4:medium\n  slow: cliproxy/astra:low\nagentModelOverrides:\n  neon: cliproxy/gemini-4-neon:high\n",
        )
        .expect("write omp config");
        std::fs::write(
            omp_dir.join("models.yml"),
            "providers:\n  cliproxy:\n    api: openai-completions\n    models:\n    - name: Opus 5 # inline comment\n      id: opus-5\n      variants:\n        - id: ignored-nested\n    - id: grok-4\n      name: Grok 4\n",
        )
        .expect("write omp models");

        #[cfg(feature = "catalog")]
        {
            let conn = rusqlite::Connection::open(omp_dir.join("models.db")).expect("open db");
            conn.execute(
                "CREATE TABLE model_cache (provider_id TEXT NOT NULL, updated_at INTEGER NOT NULL, authoritative INTEGER NOT NULL, models TEXT NOT NULL)",
                [],
            )
            .expect("create table");
            conn.execute(
                "INSERT INTO model_cache VALUES ('openai:v1', 100, 1, ?1)",
                [r#"[{"id":"gpt-5","name":"GPT 5","provider":"openai"}]"#],
            )
            .expect("insert openai");
            conn.execute(
                "INSERT INTO model_cache VALUES ('openai:v0', 50, 1, ?1)",
                [r#"[{"id":"stale-old","provider":"openai"}]"#],
            )
            .expect("insert stale");
            conn.execute(
                "INSERT INTO model_cache VALUES ('unauth', 200, 0, ?1)",
                [r#"[{"id":"ignored-unauth","provider":"unauth"}]"#],
            )
            .expect("insert unauth");
        }

        let omp_catalog = list_models(LauncherKind::Omp, home).expect("omp models");
        assert_eq!(omp_catalog.source, ModelListSource::Cli);
        assert_eq!(omp_catalog.models[0].id, "cliproxy/grok-4");
        assert!(omp_catalog.models[0].is_default);
        assert_eq!(omp_catalog.models[0].label.as_deref(), Some("Grok 4"));
        assert!(omp_catalog.models.iter().any(|m| {
            m.id == "cliproxy/opus-5" && m.label.as_deref() == Some("Opus 5")
        }));
        assert!(
            !omp_catalog
                .models
                .iter()
                .any(|m| m.id.contains("ignored-nested"))
        );
        assert!(omp_catalog.models.iter().any(|m| m.id == "cliproxy/astra"));
        assert!(
            omp_catalog
                .models
                .iter()
                .any(|m| m.id == "cliproxy/gemini-4-neon")
        );
        #[cfg(feature = "catalog")]
        {
            assert!(omp_catalog.models.iter().any(|m| m.id == "openai/gpt-5"));
            assert!(!omp_catalog.models.iter().any(|m| m.id == "openai/stale-old"));
            assert!(!omp_catalog.models.iter().any(|m| m.id == "unauth/ignored-unauth"));
        }

        let codex_dir = home.join(".codex");
        std::fs::create_dir_all(&codex_dir).expect("create codex dir");
        std::fs::write(
            codex_dir.join("config.toml"),
            "model = \"astra\"\nmodel_provider = \"cliproxy\"\nmodel_catalog_json = \"custom-catalog.json\"\n[model_providers.cliproxy]\nname = \"cliproxy\"\n",
        )
        .expect("write codex config");
        std::fs::write(
            codex_dir.join("custom-catalog.json"),
            r#"{"models":[{"slug":"","id":"astra","display_name":"","name":"Astra Custom","visibility":"hide"}]}"#,
        )
        .expect("write custom codex catalog");
        std::fs::write(
            codex_dir.join("models_cache.json"),
            r#"{"models":[{"slug":"gpt-5.6-luna","display_name":"GPT 5.6 Luna","visibility":"list"},{"slug":"hidden-model","display_name":"Hidden","visibility":"hide"}]}"#,
        )
        .expect("write codex cache");

        let codex_catalog = list_codex_models_with(home, None);
        assert_eq!(codex_catalog.len(), 2);
        assert_eq!(codex_catalog[0].id, "astra");
        assert!(codex_catalog[0].is_default);
        assert_eq!(codex_catalog[0].label.as_deref(), Some("Astra Custom"));
        assert_eq!(codex_catalog[0].provider.as_deref(), Some("cliproxy"));
        assert_eq!(codex_catalog[1].id, "gpt-5.6-luna");
        assert_eq!(codex_catalog[1].label.as_deref(), Some("GPT 5.6 Luna"));

        let factory_dir = home.join(".factory");
        std::fs::create_dir_all(&factory_dir).expect("create factory dir");
        std::fs::write(
            factory_dir.join("settings.json"),
            r#"{"sessionDefaultSettings":{"model":"custom:cliproxy-astra"},"customModels":[{"id":"custom:cliproxy-opus-5","model":"opus-5","displayName":"Opus-5 (cliproxy)","provider":"openai"},{"id":"custom:cliproxy-astra-first","model":"astra","displayName":"GPT-6 (cliproxy)","provider":"openai"},{"id":"custom:cliproxy-astra","model":"astra","displayName":"Duplicate","provider":"openai"}]}"#,
        )
        .expect("write factory settings");

        let droid_catalog = list_models(LauncherKind::Droid, home).expect("droid models");
        assert_eq!(droid_catalog.source, ModelListSource::Cli);
        assert_eq!(droid_catalog.models.len(), 2);
        assert_eq!(droid_catalog.models[0].id, "astra");
        assert!(droid_catalog.models[0].is_default);
        assert_eq!(
            droid_catalog.models.iter().filter(|m| m.is_default).count(),
            1
        );
        assert_eq!(
            droid_catalog.models[0].label.as_deref(),
            Some("GPT-6 (cliproxy)")
        );
        assert_eq!(droid_catalog.models[1].id, "opus-5");
        assert!(!droid_catalog.models[1].is_default);
    }

    #[test]
    fn agent_advertises_compact_and_omp_yaml_handles_unicode_and_tab_indent() {
        assert_eq!(descriptor(LauncherKind::Agent).compact_command, Some("/compact"));

        let nbsp_yaml = "providers:\n  demo:\n    models:\n    \u{00A0}- id: nbsp-model\n        name: NBSP Model\n";
        let nbsp_entries = parse_omp_models_yml(nbsp_yaml);
        assert_eq!(nbsp_entries.len(), 1);
        assert_eq!(nbsp_entries[0].id, "demo/nbsp-model");
        assert_eq!(nbsp_entries[0].label.as_deref(), Some("NBSP Model"));

        let tab_yaml = "providers:\n  demo:\n    models:\n    \t- id: tab-model\n       name: Tab Model\n";
        let tab_entries = parse_omp_models_yml(tab_yaml);
        assert_eq!(tab_entries.len(), 1);
        assert_eq!(tab_entries[0].id, "demo/tab-model");
        assert_eq!(tab_entries[0].label.as_deref(), Some("Tab Model"));
    }

    #[test]
    fn codex_debug_models_and_opencode_verbose_parse_authoritatively() {
        let dir = tempfile::tempdir().expect("tempdir");
        let codex_dir = dir.path().join(".codex");
        std::fs::create_dir_all(&codex_dir).expect("create codex dir");
        std::fs::write(
            codex_dir.join("config.toml"),
            "model = \"gpt-6.2-sol\"\nmodel_provider = \"openai\"\n",
        )
        .expect("write config");
        std::fs::write(
            codex_dir.join("models_cache.json"),
            r#"{"models":[{"slug":"gpt-5.4-mini","display_name":"Stale","visibility":"list"}]}"#,
        )
        .expect("write stale cache");
        let live_json = r#"{"models":[
            {"slug":"gpt-6.3-astra","display_name":"GPT-6.3-Astra","visibility":"list","supported_in_api":true},
            {"slug":"gpt-6.2-sol","display_name":"GPT-6.2-Sol","visibility":"list","supported_in_api":true},
            {"slug":"codex-hidden","display_name":"Hidden","visibility":"hide","supported_in_api":true},
            {"slug":"gpt-old","display_name":"Old","visibility":"list","supported_in_api":false},
            {"slug":"gpt-image-2","display_name":"Image","visibility":"list","supported_in_api":true}
        ]}"#;
        let models = list_codex_models_with(dir.path(), Some(live_json));
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["gpt-6.2-sol", "gpt-6.3-astra"]);
        assert!(models[0].is_default);
        assert!(!models[1].is_default);
        assert_eq!(models[0].label.as_deref(), Some("GPT-6.2-Sol"));

        let missing_default_cfg = "model = \"stale-config-model\"\n";
        std::fs::write(codex_dir.join("config.toml"), missing_default_cfg).expect("write config");
        let models = list_codex_models_with(dir.path(), Some(live_json));
        assert!(!models.iter().any(|m| m.id == "stale-config-model"));

        let verbose = r#"
cliproxy/grok-4
{
  "id": "grok-4",
  "api": { "id": "grok-4", "note": "has { brace }" },
  "name": "Grok 4 (cliproxy)",
  "providerID": "cliproxy"
}
opencode/amazon-ergo-1.0
plain/no-json-model
"#;
        let parsed = parse_opencode_models(verbose);
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].id, "cliproxy/grok-4");
        assert_eq!(parsed[0].label.as_deref(), Some("Grok 4 (cliproxy)"));
        assert_eq!(parsed[0].provider.as_deref(), Some("cliproxy"));
        assert_eq!(parsed[1].id, "opencode/amazon-ergo-1.0");
        assert_eq!(parsed[1].label, None);
        assert_eq!(parsed[1].provider.as_deref(), Some("opencode"));
        assert_eq!(parsed[2].id, "plain/no-json-model");
        assert_eq!(parsed[2].provider.as_deref(), Some("plain"));
    }

    #[test]
    fn resolve_codex_catalog_path_expands_unix_and_windows_tilde_prefixes() {
        let home = Path::new("fixture-home");
        let codex_dir = Path::new("fixture-home/.codex");
        assert_eq!(
            resolve_codex_catalog_path("~/custom.json", home, codex_dir),
            home.join("custom.json")
        );
        assert_eq!(
            resolve_codex_catalog_path(r"~\custom.json", home, codex_dir),
            home.join("custom.json")
        );
        assert_eq!(
            resolve_codex_catalog_path(r"~\models\custom.json", home, codex_dir),
            home.join(r"models\custom.json")
        );
        assert_eq!(
            resolve_codex_catalog_path("relative.json", home, codex_dir),
            codex_dir.join("relative.json")
        );
    }
}

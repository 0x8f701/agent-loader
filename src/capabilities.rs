//! Declarative capability registry and model discovery for supported agent CLIs.
//!
//! This module is the single source of truth for per-agent launch flags, live
//! tmux slash commands (model switching, effort/thinking level, compaction),
//! and non-interactive model catalog parsing.

use std::ffi::OsStr;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::launcher::{LauncherKind, preferred_rpi_executable, resolve_executable};

const MODEL_LIST_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_MODEL_LIST_BYTES: u64 = 512 * 1024;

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
            list_models: ModelListSource::Unsupported,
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
            list_models: ModelListSource::Unsupported,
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
            list_models: ModelListSource::Unsupported,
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
            compact_command: None,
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
        ModelListSource::Cli => {
            let (program, args): (std::ffi::OsString, &[&str]) = match kind {
                LauncherKind::Pi => (std::ffi::OsString::from("pi"), &["--list-models"]),
                LauncherKind::Rpi => (preferred_rpi_executable(home), &["models"]),
                LauncherKind::Antigravity => (std::ffi::OsString::from("agy"), &["models"]),
                LauncherKind::Grok => (std::ffi::OsString::from("grok"), &["models"]),
                LauncherKind::Agent => (std::ffi::OsString::from("agent"), &["models"]),
                LauncherKind::OpenCode | LauncherKind::OpenCodeWeb => {
                    (std::ffi::OsString::from("opencode"), &["models"])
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

fn parse_opencode_models(text: &str) -> Vec<ModelEntry> {
    let mut entries = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) || !trimmed.contains('/') {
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
}

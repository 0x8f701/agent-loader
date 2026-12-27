//! Live tmux coding-agent discovery, status, and pane delivery.
//!
//! `al list` prints a one-shot snapshot. `al attach` picks a pane with fzf
//! (or a direct `--target`) and attaches. `al watch` refreshes the table in
//! place across local and remote hosts. `al supervise TARGET` pins one pane
//! and nudges it when idle; other agents (even with `/goal` started) are
//! never sent to. Bare `al supervise` keeps every live pane. `send`/`diff` stay
//! one-shot. Identification prefers the pane process tree, then `al`
//! session/window names. State comes from the captured screen.

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

const SNIPPET_CHARS: usize = 56;
const SNIPPET_SCAN: usize = 20;
const STRUCT_LINES: usize = 12;
const WORD_LINES: usize = 2;
const CWD_CHARS: usize = 24;
const SESSION_CHARS: usize = 16;
const DEFAULT_INTERVAL: u64 = 3;
const DUMP_VERSION: &str = "AL_LIVE_1";
static PANE_MEMORY_LOCK: Mutex<()> = Mutex::new(());
#[cfg(all(test, unix))]
pub(crate) static TMUX_TEST_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
const KEEP_SUBMIT_RETRIES: u32 = 3;
const KEEP_SUBMIT_WAIT_MS: u64 = 400;
const KEEP_FOOTER_LINES: usize = 6;

const AGENT_ALIASES: &[(&str, &str)] = &[
    ("agent", "agent"),
    ("agentlo", "agent"),
    ("cursor", "agent"),
    ("cursor-agent", "agent"),
    ("agy", "antigravity"),
    ("agyo", "antigravity"),
    ("cclo", "claude"),
    ("claude", "claude"),
    ("claude-code", "claude"),
    ("codex", "codex"),
    ("colo", "codex"),
    ("dolo", "droid"),
    ("droid", "droid"),
    ("dsh", "dsh"),
    ("dsh-tui", "dsh"),
    ("dshlo", "dsh"),
    ("dshto", "dsh"),
    ("dshwo", "dsh"),
    ("grok", "grok"),
    ("grok-build", "grok"),
    ("grolo", "grok"),
    ("omp", "omp"),
    ("omlo", "omp"),
    ("oclo", "opencode"),
    ("octo", "opencode"),
    ("ocwo", "opencode"),
    ("open-code", "opencode"),
    ("opencode", "opencode"),
    ("opencode2", "opencode"),
    ("pi", "pi"),
    ("pilo", "pi"),
    ("rpi", "rpi"),
    ("rpilo", "rpi"),
];

const NAME_PREFIXES: &[(&str, &str)] = &[
    ("agentlo-", "agent"),
    ("agyo-", "antigravity"),
    ("cclo-", "claude"),
    ("colo-", "codex"),
    ("dolo-", "droid"),
    ("dshlo-", "dsh"),
    ("dshto-", "dsh"),
    ("dshwo-", "dsh"),
    ("grolo-", "grok"),
    ("omlo-", "omp"),
    ("oclo-", "opencode"),
    ("octo-", "opencode"),
    ("ocwo-", "opencode"),
    ("pilo-", "pi"),
    ("rpilo-", "rpi"),
];

const RUNTIMES: &[&str] = &[
    "node", "bun", "python", "python3", "sh", "bash", "zsh", "fish",
];
const SPINNERS: &str = "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏⣾⣽⣻⢿⡿⣟⣯⣷";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentState {
    Blocked,
    Asking,
    Working,
    Idle,
    Unknown,
}

impl AgentState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Blocked => "blocked",
            Self::Asking => "asking",
            Self::Working => "working",
            Self::Idle => "idle",
            Self::Unknown => "unknown",
        }
    }

    fn color(self) -> &'static str {
        match self {
            Self::Blocked => "\x1b[91m",
            Self::Asking => "\x1b[93m",
            Self::Working => "\x1b[96m",
            Self::Idle => "\x1b[92m",
            Self::Unknown => "\x1b[90m",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveAgent {
    pub host: String,
    pub session: String,
    pub window: String,
    pub pane: String,
    pub target: String,
    pub cwd: String,
    pub agent: String,
    pub branch: String,
    pub diff_summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
    pub state: AgentState,
    pub idle_secs: u64,
    pub snippet: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Process {
    pub pid: i32,
    pub ppid: i32,
    pub pgid: i32,
    pub tpgid: i32,
    pub command: String,
    pub argv: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Pane {
    pane_id: String,
    session: String,
    window: String,
    window_index: String,
    pane_index: String,
    pid: i32,
    cwd: String,
    activity: u64,
    title: String,
}

#[derive(Debug, Clone, Default)]
struct Snapshot {
    panes: Vec<Pane>,
    processes: Vec<Process>,
    captures: HashMap<String, String>,
    proc_cwds: HashMap<i32, String>,
    gits: HashMap<String, GitInfo>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct GitInfo {
    branch: String,
    files: u32,
    insertions: u32,
    deletions: u32,
    untracked: u32,
    inside: bool,
    diff: Option<String>,
}

impl GitInfo {
    fn summary(&self) -> String {
        if !self.inside {
            return "-".to_owned();
        }
        let mut parts = Vec::new();
        if self.insertions > 0 || self.deletions > 0 {
            parts.push(format!("+{}/-{}", self.insertions, self.deletions));
        } else if self.files > 0 {
            parts.push(format!("{} files", self.files));
        }
        if self.untracked > 0 {
            parts.push(format!("?{}", self.untracked));
        }
        if parts.is_empty() {
            String::new()
        } else {
            parts.join(" ")
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GitMode {
    Off,
    Status,
    Diff,
}

impl GitMode {
    fn want_status(self) -> bool {
        matches!(self, Self::Status | Self::Diff)
    }

    fn want_diff(self) -> bool {
        matches!(self, Self::Diff)
    }

    fn remote_arg(self) -> &'static str {
        match self {
            Self::Off => "none",
            Self::Status => "status",
            Self::Diff => "diff",
        }
    }
}

#[derive(Debug, Clone, Default)]
struct PaneMemory {
    hash: u64,
    changed_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListOptions {
    pub hosts: Vec<String>,
    pub json: bool,
    pub diff: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachOptions {
    pub hosts: Vec<String>,
    pub query: String,
    pub target: Option<String>,
    pub all: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchOptions {
    pub hosts: Vec<String>,
    pub interval: u64,
    pub no_git: bool,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendOptions {
    pub host: Option<String>,
    pub target: Option<String>,
    pub session: Option<String>,
    pub message: String,
    pub submit: bool,
}

pub const DEFAULT_KEEP_MESSAGE: &str = "Continue from GOAL.md. Do not idle-wait.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeepOptions {
    pub hosts: Vec<String>,
    pub target: Option<String>,
    pub session: Option<String>,
    pub message: String,
    pub interval: u64,
    pub max_ticks: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeepAction {
    Nudge,
    SkipWorking,
    SkipAsking,
    SkipPicker,
}

impl KeepAction {
    fn as_str(self) -> &'static str {
        match self {
            Self::Nudge => "nudged",
            Self::SkipWorking => "skip working",
            Self::SkipAsking => "skip asking",
            Self::SkipPicker => "skip picker",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffOptions {
    pub host: Option<String>,
    pub target: Option<String>,
    pub session: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchModelOptions {
    pub host: Option<String>,
    pub target: Option<String>,
    pub session: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwitchModelResult {
    pub ok: bool,
    pub host: String,
    pub session: String,
    pub window: String,
    pub pane: String,
    pub target: String,
    pub agent: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    pub method: String,
    pub commands_sent: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SwitchModelPlan {
    pub method: &'static str,
    pub steps: Vec<SwitchModelStep>,
    pub expected_model: Option<String>,
    pub expected_effort: Option<String>,
    pub resolved_label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SwitchModelStepKind {
    Command(String),
    ConfirmIfPicker { required: bool },
    FilterPicker {
        requested: String,
        filter: String,
        provider: Option<String>,
    },
    OpenCodeEffortPicker(Option<String>),
    CycleOmpThinking(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SwitchModelStep {
    pub kind: SwitchModelStepKind,
    pub delay_before_ms: u64,
}

const PICKER_POLL_INTERVAL_MS: u64 = 100;
const PICKER_WAIT_ATTEMPTS: usize = 15;
const OPTIONAL_PICKER_WAIT_ATTEMPTS: usize = 8;
const DROID_FOCUS_DELAY_MS: u64 = 150;
const MAX_ESCAPE_DISMISS_ATTEMPTS: usize = 2;
const FOLLOWUP_COMMAND_DELAY_MS: u64 = 300;
const COMMAND_SUBMIT_DELAY_MS: u64 = 200;
const COMMAND_SETTLE_DELAY_MS: u64 = 250;
const COMMAND_CONFIRM_POLL_ATTEMPTS: usize = 4;
const PICKER_CONFIRM_POLL_ATTEMPTS: usize = 3;
const CODEX_STARTUP_POLL_ATTEMPTS: usize = 12;
const OMP_CYCLE_DELAY_MS: u64 = 300;
const OMP_MAX_CYCLE_PRESSES: usize = 8;
const OMP_STATUS_SCAN_LINES: usize = 4;
const PROMPT_SCAN_LINES: usize = 10;
const SWITCH_LOCK_WAIT_MS: u64 = 5000;
const SWITCH_LOCK_POLL_MS: u64 = 50;
const OMP_EFFORT_GLYPHS: &[char] = &['⦸', '⟳', '○', '◔', '◒', '◑', '◕', '●'];
const MODEL_PICKER_MARKERS: &[&str] = &[
    "select model",
    "switch model",
    "enter to select",
    "enter select",
    "esc to cancel",
    "esc to close",
    "esc cancel",
    "esc back",
    "search models",
    "type search",
    "type to filter",
    "models matching",
    "connect provider",
    "favorite ctrl+f",
];

fn omp_thinking_glyph(level: &str) -> Result<char> {
    match level.to_ascii_lowercase().as_str() {
        "off" | "none" => Ok('⦸'),
        "auto" => Ok('⟳'),
        "minimal" | "min" => Ok('○'),
        "low" => Ok('◔'),
        "medium" | "med" => Ok('◒'),
        "high" => Ok('◑'),
        "xhigh" | "extra-high" => Ok('◕'),
        "max" => Ok('●'),
        _ => bail!(
            "unsupported omp thinking level {level:?}; expected off, auto, minimal, low, medium, high, xhigh, or max"
        ),
    }
}

pub(crate) fn plan_switch_model(
    agent: &str,
    model: Option<&str>,
    effort: Option<&str>,
) -> Result<SwitchModelPlan> {
    if let Some(model) = model {
        validate_live_token("model", model)?;
    }
    if let Some(effort) = effort {
        validate_live_token("effort", effort)?;
    }
    let desc = crate::capabilities::descriptor_for_agent(agent)
        .ok_or_else(|| anyhow::anyhow!("unsupported live agent {agent:?}"))?;

    if let Some(effort_value) = effort {
        if desc.effort_command.is_none() {
            bail!("agent {agent} does not support live effort/thinking switching");
        }
        if agent == "omp" {
            omp_thinking_glyph(effort_value)?;
        }
    }

    let mut steps = Vec::new();

    // Codex accepts inline `--reasoning=<effort>` on `/model`.
    if agent == "codex" {
        if let Some(effort_value) = effort {
            let cmd = match model {
                Some(model_value) => format!("/model {model_value} --reasoning={effort_value}"),
                None => format!("/model --reasoning={effort_value}"),
            };
            steps.push(SwitchModelStep {
                kind: SwitchModelStepKind::Command(cmd),
                delay_before_ms: 0,
            });
            return Ok(SwitchModelPlan {
                method: "slash_arg",
                steps,
                expected_model: model.map(str::to_owned),
                expected_effort: Some(effort_value.to_owned()),
                resolved_label: None,
            });
        }
    }

    // Effort-only requests for agents with a direct effort command or key cycle.
    if model.is_none() {
        if let Some(effort_value) = effort {
            if agent == "omp" {
                steps.push(SwitchModelStep {
                    kind: SwitchModelStepKind::CycleOmpThinking(effort_value.to_owned()),
                    delay_before_ms: 0,
                });
                return Ok(SwitchModelPlan {
                    method: "key_cycle",
                    steps,
                    expected_model: None,
                    expected_effort: Some(effort_value.to_owned()),
                    resolved_label: None,
                });
            }
            if agent == "opencode" {
                bail!("opencode effort is chosen inside /models; specify a model alongside --effort");
            }
            let cmd = desc.effort_command.expect("checked");
            steps.push(SwitchModelStep {
                kind: SwitchModelStepKind::Command(format!("{cmd} {effort_value}")),
                delay_before_ms: 0,
            });
            return Ok(SwitchModelPlan {
                method: "effort_command",
                steps,
                expected_model: None,
                expected_effort: Some(effort_value.to_owned()),
                resolved_label: None,
            });
        }
    }

    let method: &'static str;
    match desc.model_switch {
        crate::capabilities::StaticModelSwitch::Unsupported => {
            bail!("agent {agent} does not support live model switching");
        }
        crate::capabilities::StaticModelSwitch::SlashArg(command) => {
            match model {
                Some(model_value) => {
                    method = "slash_arg";
                    steps.push(SwitchModelStep {
                        kind: SwitchModelStepKind::Command(format!("{command} {model_value}")),
                        delay_before_ms: 0,
                    });
                    if agent == "agent" || agent == "pi" {
                        steps.push(SwitchModelStep {
                            kind: SwitchModelStepKind::ConfirmIfPicker { required: false },
                            delay_before_ms: PICKER_POLL_INTERVAL_MS,
                        });
                    }
                }
                None => {
                    method = "slash_picker";
                    steps.push(SwitchModelStep {
                        kind: SwitchModelStepKind::Command(command.to_owned()),
                        delay_before_ms: 0,
                    });
                }
            }
        }
        crate::capabilities::StaticModelSwitch::SlashPicker(command) => {
            match model {
                Some(model_value) => {
                    method = "slash_picker_filter";
                    steps.push(SwitchModelStep {
                        kind: SwitchModelStepKind::Command(command.to_owned()),
                        delay_before_ms: 0,
                    });
                    steps.push(SwitchModelStep {
                        kind: SwitchModelStepKind::FilterPicker {
                            requested: model_value.to_owned(),
                            filter: model_value.to_owned(),
                            provider: model_value.split_once('/').map(|(p, _)| p.to_owned()),
                        },
                        delay_before_ms: PICKER_POLL_INTERVAL_MS,
                    });
                    if agent == "opencode" {
                        steps.push(SwitchModelStep {
                            kind: SwitchModelStepKind::OpenCodeEffortPicker(
                                effort.map(str::to_owned),
                            ),
                            delay_before_ms: PICKER_POLL_INTERVAL_MS,
                        });
                    }
                }
                None => {
                    method = "slash_picker";
                    steps.push(SwitchModelStep {
                        kind: SwitchModelStepKind::Command(command.to_owned()),
                        delay_before_ms: 0,
                    });
                }
            }
        }
    }

    if let Some(effort_value) = effort {
        if agent == "omp" {
            steps.push(SwitchModelStep {
                kind: SwitchModelStepKind::CycleOmpThinking(effort_value.to_owned()),
                delay_before_ms: FOLLOWUP_COMMAND_DELAY_MS,
            });
        } else if agent != "opencode" {
            let cmd = desc.effort_command.ok_or_else(|| {
                anyhow::anyhow!("agent {agent} does not support live effort switching")
            })?;
            steps.push(SwitchModelStep {
                kind: SwitchModelStepKind::Command(format!("{cmd} {effort_value}")),
                delay_before_ms: FOLLOWUP_COMMAND_DELAY_MS,
            });
        }
    }

    Ok(SwitchModelPlan {
        method,
        steps,
        expected_model: model.map(str::to_owned),
        expected_effort: effort.map(str::to_owned),
        resolved_label: None,
    })
}

fn validate_live_token(label: &str, value: &str) -> Result<()> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed != value {
        bail!("{label} must not be empty or have surrounding whitespace");
    }
    if value.starts_with('-') {
        bail!("{label} must not start with '-'");
    }
    if value.chars().any(|ch| {
        ch.is_control()
            || ch.is_whitespace()
            || matches!(ch, '\\' | '\u{2028}' | '\u{2029}')
    }) {
        bail!("{label} must not contain whitespace, backslashes, or control characters");
    }
    Ok(())
}

fn is_web_only_live_agent(agent: &LiveAgent) -> bool {
    let matches_web_prefix = |name: &str| {
        name == "ocwo"
            || name.starts_with("ocwo-")
            || name == "dshwo"
            || name.starts_with("dshwo-")
            || name == "dshlo"
            || name.starts_with("dshlo-")
    };
    matches_web_prefix(&agent.session) || matches_web_prefix(&agent.window)
}

fn capture_on_checked(host: &str, pane: &str) -> Result<String> {
    let output = tmux_on(
        host,
        &[
            "capture-pane",
            "-e",
            "-p",
            "-J",
            "-S",
            "-30",
            "-E",
            "-",
            "-t",
            pane,
        ],
    )?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "tmux capture-pane for {pane} failed: {}",
            stderr.trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn validate_resolved_label(label: &str) -> bool {
    let trimmed = label.trim();
    !trimmed.is_empty()
        && !trimmed.starts_with('-')
        && !trimmed
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '\\' | '\u{2028}' | '\u{2029}'))
}

fn cursor_picker_query(label: &str) -> String {
    let cleaned = label.replace('\u{200b}', "");
    let mut current = cleaned.trim().to_owned();
    const SUFFIXES: &[&str] = &[
        "extra high",
        "xhigh",
        "high",
        "medium",
        "low",
        "fast",
        "thinking",
        "1m",
    ];
    loop {
        let lower = current.to_ascii_lowercase();
        let mut trimmed_any = false;
        for suffix in SUFFIXES {
            if let Some(prefix) = lower.strip_suffix(suffix) {
                if prefix.ends_with(char::is_whitespace) {
                    let cut = prefix.trim_end().len();
                    if cut > 0 {
                        current.truncate(cut);
                        trimmed_any = true;
                        break;
                    }
                }
            }
        }
        if !trimmed_any {
            break;
        }
    }
    current
}

fn current_home_dir() -> Option<PathBuf> {
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

fn lookup_catalog_entry(
    kind: crate::launcher::LauncherKind,
    requested: &str,
    home: &Path,
) -> Option<crate::capabilities::ModelEntry> {
    let catalog = crate::capabilities::list_models(kind, home).ok()?;
    catalog
        .models
        .iter()
        .find(|entry| entry.id == requested)
        .or_else(|| {
            catalog
                .models
                .iter()
                .find(|entry| entry.id.eq_ignore_ascii_case(requested))
        })
        .cloned()
}

fn resolve_switch_plan_with_entry(
    agent: &str,
    model: Option<&str>,
    effort: Option<&str>,
    catalog_entry: Option<&crate::capabilities::ModelEntry>,
) -> Result<SwitchModelPlan> {
    let mut plan = plan_switch_model(agent, model, effort)?;
    let (Some(_model_value), Some(entry)) = (model, catalog_entry) else {
        return Ok(plan);
    };
    let Some(raw_label) = entry.label.as_deref() else {
        if agent == "opencode" {
            for step in &mut plan.steps {
                if let SwitchModelStepKind::FilterPicker { provider, .. } = &mut step.kind {
                    if provider.is_none() {
                        *provider = entry.provider.clone();
                    }
                }
            }
        }
        return Ok(plan);
    };
    let label = raw_label.replace('\u{200b}', "");
    let label = label.trim();
    if !validate_resolved_label(label) {
        return Ok(plan);
    }
    plan.resolved_label = Some(label.to_owned());
    match agent {
        "opencode" | "droid" => {
            for step in &mut plan.steps {
                if let SwitchModelStepKind::FilterPicker {
                    filter, provider, ..
                } = &mut step.kind
                {
                    *filter = label.to_owned();
                    if entry.provider.is_some() {
                        *provider = entry.provider.clone();
                    }
                }
            }
        }
        "agent" => {
            let query = cursor_picker_query(label);
            if validate_resolved_label(&query) {
                for step in &mut plan.steps {
                    if let SwitchModelStepKind::Command(cmd) = &mut step.kind {
                        if cmd.starts_with("/model ") {
                            *cmd = format!("/model {query}");
                        }
                    }
                }
            }
        }
        _ => {}
    }
    Ok(plan)
}

fn resolve_switch_plan_with_home(
    agent: &str,
    model: Option<&str>,
    effort: Option<&str>,
    home: Option<&Path>,
) -> Result<SwitchModelPlan> {
    let kind = match agent {
        "opencode" => Some(crate::launcher::LauncherKind::OpenCode),
        "droid" => Some(crate::launcher::LauncherKind::Droid),
        "agent" => Some(crate::launcher::LauncherKind::Agent),
        "antigravity" => Some(crate::launcher::LauncherKind::Antigravity),
        _ => None,
    };
    let entry = match (kind, model, home) {
        (Some(kind), Some(requested), Some(home)) => lookup_catalog_entry(kind, requested, home),
        _ => None,
    };
    resolve_switch_plan_with_entry(agent, model, effort, entry.as_ref())
}

fn is_muted_256(code: u16) -> bool {
    matches!(code, 8 | 59 | 102 | 238..=250)
}

fn is_muted_rgb(r: u16, g: u16, b: u16) -> bool {
    if r > 255 || g > 255 || b > 255 {
        return false;
    }
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    max <= 160 && max - min <= 24
}

fn apply_color_subparams(sub: &[u16], muted_fg: &mut bool) {
    match sub.first().copied() {
        Some(5) => {
            if let Some(color) = sub.get(1).copied() {
                *muted_fg = is_muted_256(color);
            }
        }
        Some(2) => {
            let rgb = match sub.len() {
                4 => Some((sub[1], sub[2], sub[3])),
                5 => Some((sub[2], sub[3], sub[4])),
                _ => None,
            };
            if let Some((r, g, b)) = rgb {
                *muted_fg = is_muted_rgb(r, g, b);
            }
        }
        _ => {}
    }
}

fn apply_sgr_params(params: &str, dim: &mut bool, muted_fg: &mut bool) {
    if params.is_empty() {
        *dim = false;
        *muted_fg = false;
        return;
    }
    let fields: Vec<&str> = params.split(';').collect();
    let mut i = 0usize;
    while i < fields.len() {
        let field = fields[i];
        if field.is_empty() {
            *dim = false;
            *muted_fg = false;
            i += 1;
            continue;
        }
        if field.contains(':') {
            let parts: Vec<u16> = field
                .split(':')
                .map(|part| part.parse::<u16>().unwrap_or(u16::MAX))
                .collect();
            if parts[0] == 38 {
                apply_color_subparams(&parts[1..], muted_fg);
            }
            i += 1;
            continue;
        }
        let code = field.parse::<u16>().unwrap_or(u16::MAX);
        match code {
            0 => {
                *dim = false;
                *muted_fg = false;
            }
            2 => *dim = true,
            22 => *dim = false,
            39 => *muted_fg = false,
            90 => *muted_fg = true,
            30..=37 | 91..=97 => *muted_fg = false,
            38 => {
                let kind = fields.get(i + 1).and_then(|s| s.parse::<u16>().ok());
                match kind {
                    Some(5) => {
                        if let Some(color) = fields.get(i + 2).and_then(|s| s.parse::<u16>().ok()) {
                            *muted_fg = is_muted_256(color);
                            i += 2;
                        } else {
                            i += 1;
                        }
                    }
                    Some(2) => {
                        let r = fields.get(i + 2).and_then(|s| s.parse::<u16>().ok());
                        let g = fields.get(i + 3).and_then(|s| s.parse::<u16>().ok());
                        let b = fields.get(i + 4).and_then(|s| s.parse::<u16>().ok());
                        if let (Some(r), Some(g), Some(b)) = (r, g, b) {
                            *muted_fg = is_muted_rgb(r, g, b);
                            i += 4;
                        } else {
                            i += 1;
                        }
                    }
                    _ => {}
                }
            }
            48 | 58 => match fields.get(i + 1).and_then(|s| s.parse::<u16>().ok()) {
                Some(5) => i += 2,
                Some(2) => i += 4,
                _ => {}
            },
            _ => {}
        }
        i += 1;
    }
}

fn skip_escape_sequence(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    mut on_sgr: impl FnMut(&str),
) {
    match chars.peek().copied() {
        Some('[') => {
            chars.next();
            let mut params = String::new();
            while let Some(ch) = chars.next() {
                if ('\u{40}'..='\u{7e}').contains(&ch) {
                    if ch == 'm' {
                        on_sgr(&params);
                    }
                    break;
                }
                params.push(ch);
            }
        }
        Some(']') => {
            chars.next();
            while let Some(ch) = chars.next() {
                if ch == '\u{07}' {
                    break;
                }
                if ch == '\u{1b}' && chars.peek() == Some(&'\\') {
                    chars.next();
                    break;
                }
            }
        }
        Some(_) => {
            chars.next();
        }
        None => {}
    }
}

fn strip_ansi_escapes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            skip_escape_sequence(&mut chars, |_| {});
            continue;
        }
        out.push(ch);
    }
    out
}

fn visible_non_ghost_slice(ansi_line: &str, skip_chars: usize, end_chars: usize) -> String {
    let mut out = String::new();
    let mut dim = false;
    let mut muted_fg = false;
    let mut visible_idx = 0usize;
    let mut chars = ansi_line.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            skip_escape_sequence(&mut chars, |params| {
                apply_sgr_params(params, &mut dim, &mut muted_fg);
            });
            continue;
        }
        if visible_idx >= skip_chars && visible_idx < end_chars && !dim && !muted_fg {
            out.push(ch);
        }
        visible_idx += 1;
    }
    out
}

fn is_cursor_picker_line(line: &str) -> bool {
    line.trim_start()
        .strip_prefix('❯')
        .is_some_and(|rest| rest.starts_with(char::is_whitespace))
}

fn is_dismissible_banner_line(line: &str) -> bool {
    line.to_ascii_lowercase().contains("esc to dismiss")
}

fn picker_relevant_lines(screen: &str) -> Vec<String> {
    last_nonempty_lines(screen, STRUCT_LINES)
        .into_iter()
        .filter(|line| !is_dismissible_banner_line(line))
        .collect()
}

fn is_model_picker_open(screen: &str) -> bool {
    let tail = picker_relevant_lines(screen).join("\n");
    if is_picker(&tail) {
        return true;
    }
    let lowered = tail.to_ascii_lowercase();
    MODEL_PICKER_MARKERS
        .iter()
        .any(|marker| lowered.contains(marker))
}

fn is_explicit_picker_screen(screen: &str) -> bool {
    let lines = picker_relevant_lines(screen);
    let tail = lines.join("\n");
    if tail.contains('⎋') {
        return true;
    }
    let lowered = tail.to_ascii_lowercase();
    if MODEL_PICKER_MARKERS
        .iter()
        .any(|marker| lowered.contains(marker))
    {
        return true;
    }
    lines
        .windows(2)
        .any(|pair| is_cursor_picker_line(&pair[0]) && is_cursor_picker_line(&pair[1]))
}

fn has_non_prompt_picker_indicator(agent: &str, screen: &str) -> bool {
    if is_explicit_picker_screen(screen) {
        return true;
    }
    for line in picker_relevant_lines(screen).into_iter().rev() {
        if let PromptLineMatch::Prompt(draft) = match_prompt_line(agent, &line) {
            if draft.is_empty() || is_prompt_placeholder(draft) {
                return false;
            }
        }
        if line
            .trim_start()
            .strip_prefix('❯')
            .is_some_and(|rest| rest.starts_with(char::is_whitespace) && !is_prompt_placeholder(rest))
        {
            return true;
        }
    }
    false
}

fn is_droid_effort_picker_open(screen: &str) -> bool {
    let lowered = last_nonempty(screen, STRUCT_LINES).to_ascii_lowercase();
    lowered.contains("use ↑↓ to navigate") && lowered.contains("esc or q to go back")
}

fn is_any_picker_open(screen: &str) -> bool {
    is_model_picker_open(screen)
        || is_opencode_effort_picker_open(screen)
        || is_droid_effort_picker_open(screen)
}

fn opencode_picker_has_match(screen: &str, filter: &str, provider: Option<&str>) -> bool {
    let lower_screen = screen.to_ascii_lowercase();
    if lower_screen.contains("(no matches)")
        || lower_screen.contains("no models found")
        || lower_screen.contains("no results")
    {
        return false;
    }
    let needle = filter.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return false;
    }
    let mut rows = Vec::new();
    let mut saw_header = false;
    let mut skipped_search_echo = false;
    for line in last_nonempty_lines(screen, 24) {
        let trimmed = line.trim();
        let lower = trimmed.to_ascii_lowercase();
        if !saw_header {
            if lower.contains("select model") || lower == "models" || lower == "search" {
                saw_header = true;
            }
            continue;
        }
        if lower.contains("connect provider")
            || lower.contains("favorite ctrl+f")
            || lower.contains("tab agents")
            || lower.contains("ctrl+p commands")
        {
            break;
        }
        let stripped = trimmed
            .trim_start_matches(|ch: char| {
                matches!(ch, '┃' | '│' | '•' | '●' | '○' | '>' | '›' | '▸' | '❯' | '*')
                    || ch.is_whitespace()
            })
            .trim();
        let row_lower = stripped.to_ascii_lowercase();
        if row_lower.is_empty()
            || row_lower == "search"
            || row_lower == "ask"
            || row_lower == "build"
            || row_lower.starts_with("build · ")
        {
            continue;
        }
        if !skipped_search_echo && row_lower == needle {
            skipped_search_echo = true;
            continue;
        }
        rows.push(row_lower);
    }
    let Some(first_match) = rows.iter().find(|row| row.contains(&needle)) else {
        return false;
    };
    match provider.map(|p| p.trim().to_ascii_lowercase()) {
        Some(prov) if !prov.is_empty() => {
            let after_needle = first_match
                .split_once(&needle)
                .map(|(_, tail)| tail.trim())
                .unwrap_or("");
            if after_needle.is_empty() {
                needle.starts_with(&format!("{prov}/"))
            } else {
                after_needle.contains(&prov)
            }
        }
        _ => true,
    }
}

fn droid_picker_has_match(screen: &str, filter: &str) -> bool {
    let lower_screen = screen.to_ascii_lowercase();
    if lower_screen.contains("(no matches)")
        || lower_screen.contains("no models found")
        || lower_screen.contains("no matching")
        || lower_screen.contains("0 models")
    {
        return false;
    }
    let needle = filter.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return false;
    }
    let mut skipped_search_echo = false;
    for line in last_nonempty_lines(screen, 24) {
        let stripped = line
            .trim()
            .trim_start_matches(|ch: char| {
                matches!(ch, '┃' | '│' | '•' | '●' | '○' | '>' | '›' | '▸' | '❯' | '*')
                    || ch.is_whitespace()
            })
            .trim_end_matches(|ch: char| matches!(ch, '┃' | '│') || ch.is_whitespace());
        let lower = stripped.to_ascii_lowercase();
        if lower.is_empty()
            || lower.contains("type search")
            || lower.contains("↑↓ focus list")
            || lower.contains("enter select")
            || lower.contains("tab switch")
            || lower.contains("esc cancel")
            || lower.contains("select model")
            || lower.contains("use ↑↓ to navigate")
        {
            continue;
        }
        if !skipped_search_echo && lower == needle {
            skipped_search_echo = true;
            continue;
        }
        if lower.contains(&needle) {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PiFooter {
    provider: Option<String>,
    model: String,
    effort: Option<String>,
}

fn parse_pi_footer(screen: &str) -> Option<PiFooter> {
    for line in last_nonempty_lines(screen, 4).into_iter().rev() {
        let Some((before_bullet, after_bullet)) = line.rsplit_once('•') else {
            continue;
        };
        let before_bullet = before_bullet.trim_end();
        let Some(open_idx) = before_bullet.rfind('(') else {
            continue;
        };
        let after_open = &before_bullet[open_idx + 1..];
        let Some((provider, rest)) = after_open.split_once(')') else {
            continue;
        };
        let model = rest.trim();
        let provider = provider.trim();
        if model.is_empty() || model.chars().any(char::is_whitespace) {
            continue;
        }
        let provider = (!provider.is_empty()).then(|| provider.to_owned());
        let effort = after_bullet
            .trim()
            .split(|ch: char| ch.is_whitespace() || matches!(ch, '·' | '|' | '│'))
            .find(|tok| !tok.is_empty())
            .map(str::to_owned);
        return Some(PiFooter {
            provider,
            model: model.to_owned(),
            effort,
        });
    }
    None
}

fn pi_footer_matches_requested(footer: &PiFooter, requested: &str) -> bool {
    let requested = requested.trim();
    if let Some((req_prov, req_model)) = requested.split_once('/') {
        footer.model.eq_ignore_ascii_case(req_model)
            && footer
                .provider
                .as_deref()
                .is_some_and(|p| p.eq_ignore_ascii_case(req_prov))
    } else {
        footer.model.eq_ignore_ascii_case(requested)
    }
}

fn format_pi_footer(footer: &PiFooter) -> String {
    let model = match &footer.provider {
        Some(provider) => format!("{provider}/{}", footer.model),
        None => footer.model.clone(),
    };
    match &footer.effort {
        Some(effort) => format!("{model} • {effort}"),
        None => model,
    }
}

fn dismiss_picker_with_escape(
    pane: &str,
    commands_sent: &mut Vec<String>,
    capture: &mut impl FnMut() -> Result<String>,
    press_key: &mut impl FnMut(&str) -> Result<()>,
    sleep_ms: &mut impl FnMut(u64),
) -> Result<()> {
    for _ in 0..MAX_ESCAPE_DISMISS_ATTEMPTS {
        press_key("Escape").with_context(|| {
            format!(
                "dismissing open picker in pane {} after sending {:?}",
                pane, commands_sent
            )
        })?;
        commands_sent.push("Escape".to_owned());
        sleep_ms(PICKER_POLL_INTERVAL_MS);
        let after = capture().with_context(|| {
            format!(
                "verifying picker dismissal in pane {} after sending {:?}",
                pane, commands_sent
            )
        })?;
        if !is_any_picker_open(&strip_ansi_escapes(&after)) {
            return Ok(());
        }
    }
    Ok(())
}

fn is_opencode_effort_picker_open(screen: &str) -> bool {
    let lines = last_nonempty_lines(screen, STRUCT_LINES);
    let lowered = lines.join("\n").to_ascii_lowercase();
    if lowered.contains("connect provider") || lowered.contains("favorite ctrl+f") {
        return false;
    }
    if lowered.contains("select variant") {
        return true;
    }
    let mut has_default = false;
    let mut level_count = 0usize;
    for line in lines {
        let token = line
            .trim()
            .trim_start_matches(|ch: char| {
                matches!(ch, '>' | '›' | '▸' | '❯' | '•' | '●' | '○' | '│' | '┃' | '*')
                    || ch.is_whitespace()
            })
            .trim_end_matches(|ch: char| matches!(ch, '│' | '┃') || ch.is_whitespace())
            .to_ascii_lowercase();
        if token == "default" {
            has_default = true;
        } else if matches!(
            token.as_str(),
            "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
        ) {
            level_count += 1;
        }
    }
    has_default && level_count >= 2
}

fn effort_glyph_from_model_segment(segment: &str) -> Option<(char, &str, &str)> {
    let trimmed = segment.trim();
    let mut tokens = trimmed.split_whitespace();
    let glyph_token = tokens.next()?;
    let mut chars = glyph_token.chars();
    let glyph = chars.next()?;
    if chars.next().is_some() || !OMP_EFFORT_GLYPHS.contains(&glyph) {
        return None;
    }
    let model = tokens.next()?;
    let rest_after_glyph = &trimmed[glyph_token.len()..];
    let model_end = rest_after_glyph.find(model)? + model.len();
    Some((glyph, model, rest_after_glyph[model_end..].trim()))
}

fn is_compact_omp_timer(token: &str) -> bool {
    let mut chars = token.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_digit()
        && chars.all(|ch| ch.is_ascii_digit() || matches!(ch, 'h' | 'm' | 's' | ':' | '.'))
}

fn parse_omp_status_line_info(line: &str) -> Option<(char, String)> {
    let trimmed = line.trim();
    let after_pi = trimmed.strip_prefix('π')?;
    if !after_pi.starts_with(|ch: char| ch.is_whitespace() || ch == '>') {
        return None;
    }
    let mut parts = after_pi.split('>');
    let first = parts.next()?.trim();
    let second = parts.next()?.trim();
    let third = parts.next();
    if let Some((glyph, model, _)) = effort_glyph_from_model_segment(first) {
        if third.is_some() || second.contains('📁') {
            return Some((glyph, model.to_owned()));
        }
        return None;
    }
    if !(first.is_empty() || is_compact_omp_timer(first)) {
        return None;
    }
    let (glyph, model, after_model) = effort_glyph_from_model_segment(second)?;
    if third.is_some() || after_model.contains('📁') {
        return Some((glyph, model.to_owned()));
    }
    None
}

fn parse_omp_status_line_line(line: &str) -> Option<char> {
    parse_omp_status_line_info(line).map(|(glyph, _)| glyph)
}

fn parse_omp_status_line(screen: &str) -> Option<(char, String)> {
    let lines = last_nonempty_lines(screen, OMP_STATUS_SCAN_LINES);
    let mut saw_footer_line = false;
    for (idx, line) in lines.iter().enumerate().rev() {
        if line.trim_start().starts_with("╰─") {
            if saw_footer_line {
                return None;
            }
            if idx > 0 {
                return parse_omp_status_line_info(&lines[idx - 1]);
            }
            return None;
        }
        if let Some(info) = parse_omp_status_line_info(line) {
            return Some(info);
        }
        saw_footer_line = true;
    }
    None
}

fn parse_omp_status_line_effort(screen: &str) -> Option<char> {
    parse_omp_status_line(screen).map(|(glyph, _)| glyph)
}

enum PromptLineMatch<'a> {
    Prompt(&'a str),
    TopBorder,
    BottomBorder,
    HorizontalRule,
    NoMatch,
}

fn is_box_rule_chars(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|ch| ch.is_whitespace() || is_box_char(ch))
}

fn strip_spaced_prompt_prefix(line: &str, prefix: char) -> Option<&str> {
    let rest = line.trim_start().strip_prefix(prefix)?;
    if rest.is_empty() || rest.starts_with(char::is_whitespace) {
        Some(rest)
    } else {
        None
    }
}

fn match_prompt_line<'a>(agent: &str, line: &'a str) -> PromptLineMatch<'a> {
    let trimmed_start = line.trim_start();
    let trimmed = trimmed_start.trim_end();
    match agent {
        "omp" | "pi" | "rpi" => {
            if trimmed_start.starts_with('╭') {
                return PromptLineMatch::TopBorder;
            }
            if let Some(rest) = trimmed_start.strip_prefix("╰─") {
                let inner = rest.trim();
                if inner.is_empty() {
                    return PromptLineMatch::Prompt("");
                }
                if !is_box_rule_chars(inner) {
                    return PromptLineMatch::Prompt(inner);
                }
                if rest.starts_with(char::is_whitespace) {
                    return PromptLineMatch::Prompt("");
                }
                return PromptLineMatch::BottomBorder;
            }
            if trimmed.starts_with('╰') && is_box_rule_chars(trimmed) {
                return PromptLineMatch::BottomBorder;
            }
            if trimmed.starts_with(['─', '━', '═']) && is_box_rule_chars(trimmed) {
                return PromptLineMatch::HorizontalRule;
            }
            PromptLineMatch::NoMatch
        }
        "agent" => {
            if trimmed.starts_with(['─', '━', '═']) && is_box_rule_chars(trimmed) {
                return PromptLineMatch::HorizontalRule;
            }
            match strip_spaced_prompt_prefix(line, '→') {
                Some(rest) => PromptLineMatch::Prompt(rest.trim()),
                None => PromptLineMatch::NoMatch,
            }
        }
        "claude" | "codex" | "antigravity" | "droid" | "grok" | "opencode" => {
            if matches!(agent, "droid" | "grok") {
                if trimmed_start.starts_with(['╭', '┌']) {
                    return PromptLineMatch::TopBorder;
                }
                if trimmed_start.starts_with(['╰', '└']) {
                    return PromptLineMatch::BottomBorder;
                }
            }
            if trimmed.starts_with(['─', '━', '═']) && is_box_rule_chars(trimmed) {
                return PromptLineMatch::HorizontalRule;
            }
            let candidate = if matches!(agent, "droid" | "grok") && trimmed_start.starts_with('│') {
                let rest = trimmed_start.strip_prefix('│').unwrap_or(trimmed_start);
                rest.trim_end().strip_suffix('│').unwrap_or(rest)
            } else {
                line
            };
            match strip_spaced_prompt_prefix(candidate, '❯')
                .or_else(|| strip_spaced_prompt_prefix(candidate, '›'))
                .or_else(|| strip_spaced_prompt_prefix(candidate, '>'))
            {
                Some(rest) => PromptLineMatch::Prompt(rest.trim()),
                None => PromptLineMatch::NoMatch,
            }
        }
        _ => PromptLineMatch::NoMatch,
    }
}

fn omp_box_row_text(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    let inner = trimmed.strip_prefix('│')?.strip_suffix('│')?;
    Some(inner.trim())
}

fn join_draft_lines(head: Option<&str>, pending_reversed: &[String]) -> Option<String> {
    let mut parts = Vec::with_capacity(pending_reversed.len() + 1);
    if let Some(first) = head.filter(|text| !text.is_empty() && !is_prompt_placeholder(text)) {
        parts.push(first);
    }
    for line in pending_reversed.iter().rev() {
        if !line.is_empty() && !is_prompt_placeholder(line) {
            parts.push(line.as_str());
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
}

fn is_prompt_placeholder(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase();
    let without_hint = match lower.strip_suffix("ctrl+c to stop") {
        Some(prefix) => {
            let before = prefix.trim_end();
            if matches!(before, "add a follow-up" | "add a followup") {
                before
            } else {
                lower.as_str()
            }
        }
        None => lower.as_str(),
    };
    let normalized = without_hint
        .trim_end_matches(|ch| matches!(ch, '.' | '…'))
        .trim();
    if normalized.starts_with("try \"") && normalized.ends_with('"') {
        return true;
    }
    matches!(
        normalized,
        "" | "type a message"
            | "type your message"
            | "ask anything"
            | "ask codex to do anything"
            | "ask a question"
            | "ask anything, @ to add context, / for commands"
            | "message"
            | "send a message"
            | "write a message"
            | "enter a message"
            | "enter prompt"
            | "add a follow-up"
            | "add a followup"
            | "plan, search, build anything"
            | "type a message or /help"
            | "type a prompt"
            | "what can i help you with?"
            | "how can i help?"
    )
}

fn is_prompt_footer_chrome(line: &str) -> bool {
    if is_chrome_line(line) || parse_omp_status_line_line(line).is_some() {
        return true;
    }
    let trimmed = line.trim();
    if trimmed.contains('📁') || trimmed.contains(" · /") || trimmed.contains(" · ~/") {
        return true;
    }
    let folded = trimmed.to_ascii_lowercase();
    folded.contains("for shortcuts")
        || folded.contains("shift+tab")
        || folded.contains("esc to ")
        || folded.contains("ctrl+")
        || folded.contains("auto-accept")
        || folded.contains("bypass permissions")
        || folded.contains("% left")
        || folded.contains("% context")
}

fn last_nonempty_ansi_pairs(screen: &str, count: usize) -> Vec<(&str, String)> {
    let mut pairs: Vec<(&str, String)> = screen
        .lines()
        .filter_map(|raw| {
            let plain = strip_ansi_escapes(raw);
            if plain.trim().is_empty() {
                None
            } else {
                Some((raw, plain))
            }
        })
        .rev()
        .take(count)
        .collect();
    pairs.reverse();
    pairs
}

fn is_droid_footer_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('│') {
        return false;
    }
    let folded = trimmed.to_ascii_lowercase();
    let has_ide_token = folded
        .split(|ch: char| !ch.is_alphanumeric())
        .any(|tok| tok == "ide");
    if (folded.contains("% ctx")
        || folded.contains("context")
        || folded.contains("tokens")
        || has_ide_token)
        && (trimmed.contains('·') || trimmed.contains('('))
    {
        return true;
    }
    let Some((before_dot, after_dot)) = trimmed.split_once('·') else {
        return false;
    };
    let after_mode = after_dot
        .split('·')
        .next()
        .unwrap_or(after_dot)
        .trim()
        .to_ascii_lowercase();
    let mode_base = after_mode
        .split_once('(')
        .map(|(m, _)| m.trim())
        .unwrap_or(after_mode.as_str());
    matches!(
        mode_base,
        "auto" | "low" | "medium" | "high" | "xhigh" | "max" | "off"
    ) && (before_dot.contains('(') || before_dot.to_ascii_lowercase().contains("model"))
}

fn is_grok_footer_line(line: &str) -> bool {
    if parse_grok_footer(line).is_some() {
        return true;
    }
    let lower = line.trim().to_ascii_lowercase();
    (lower.contains("signed in with") && lower.contains("grok")) || lower.contains("grok build")
}

fn is_agent_footer_line(agent: &str, line: &str) -> bool {
    match agent {
        "agent" => true,
        "droid" => is_droid_footer_line(line),
        "pi" => parse_pi_footer(line).is_some(),
        "claude" => parse_claude_effort_status(line).is_some(),
        "opencode" => parse_opencode_status(line).is_some(),
        "antigravity" => parse_antigravity_status_line(line).is_some(),
        "grok" => is_grok_footer_line(line),
        "codex" => parse_codex_footer(line).is_some(),
        _ => false,
    }
}

fn detect_populated_prompt_draft(agent: &str, screen: &str) -> Option<String> {
    let is_omp_family = matches!(agent, "omp" | "pi" | "rpi");
    let is_boxed_cli = matches!(agent, "droid" | "grok");
    let mut pending_lines = Vec::new();
    let mut in_prompt_box = false;
    let mut saw_bottom_rule = false;

    for (raw_line, plain_line) in last_nonempty_ansi_pairs(screen, PROMPT_SCAN_LINES)
        .into_iter()
        .rev()
    {
        let line_match = match_prompt_line(agent, &plain_line);
        if in_prompt_box
            && matches!(line_match, PromptLineMatch::NoMatch)
            && omp_box_row_text(&plain_line).is_some()
        {
            let leading_ws = plain_line.chars().take_while(|ch| ch.is_whitespace()).count();
            let end_col = plain_line.trim_end().chars().count().saturating_sub(1);
            let inner = visible_non_ghost_slice(raw_line, leading_ws + 1, end_col);
            let inner = inner.trim();
            if !inner.is_empty() && !is_prompt_placeholder(inner) {
                pending_lines.push(inner.to_owned());
            }
            continue;
        }
        match line_match {
            PromptLineMatch::Prompt(plain_draft) => {
                if plain_draft.is_empty() || is_prompt_placeholder(plain_draft) {
                    return join_draft_lines(Some(""), &pending_lines);
                }
                let leading_ws = plain_line.chars().take_while(|ch| ch.is_whitespace()).count();
                let box_prefix = if is_boxed_cli {
                    if let Some(after_bar) = plain_line.trim_start().strip_prefix('│') {
                        1 + after_bar.chars().take_while(|ch| ch.is_whitespace()).count()
                    } else {
                        0
                    }
                } else {
                    0
                };
                let prefix_chars = if is_omp_family { 2 } else { 1 };
                let end_col = if box_prefix > 0 && plain_line.trim_end().ends_with('│') {
                    plain_line.trim_end().chars().count().saturating_sub(1)
                } else {
                    usize::MAX
                };
                let visible = visible_non_ghost_slice(
                    raw_line,
                    leading_ws + box_prefix + prefix_chars,
                    end_col,
                );
                return join_draft_lines(Some(visible.trim()), &pending_lines);
            }
            PromptLineMatch::TopBorder => {
                return if in_prompt_box {
                    join_draft_lines(None, &pending_lines)
                } else {
                    None
                };
            }
            PromptLineMatch::BottomBorder => {
                if is_boxed_cli {
                    pending_lines.clear();
                }
                in_prompt_box = true;
                saw_bottom_rule = true;
            }
            PromptLineMatch::HorizontalRule => {
                pending_lines.clear();
                saw_bottom_rule = true;
            }
            PromptLineMatch::NoMatch => {
                if pending_lines.is_empty()
                    && !in_prompt_box
                    && (is_prompt_footer_chrome(&plain_line)
                        || is_agent_footer_line(agent, &plain_line))
                {
                    continue;
                }
                let is_indented = plain_line.starts_with(char::is_whitespace);
                if is_indented || saw_bottom_rule || (is_omp_family && !in_prompt_box) {
                    let visible = visible_non_ghost_slice(raw_line, 0, usize::MAX);
                    let trimmed = visible.trim();
                    if !trimmed.is_empty() {
                        pending_lines.push(trimmed.to_owned());
                    }
                    continue;
                }
                break;
            }
        }
    }
    if in_prompt_box {
        join_draft_lines(None, &pending_lines)
    } else {
        None
    }
}

fn command_still_in_prompt(agent: &str, screen: &str, command: &str) -> bool {
    let target = command.trim();
    if target.is_empty() {
        return false;
    }
    if detect_populated_prompt_draft(agent, screen)
        .is_some_and(|draft| draft.lines().any(|line| line.trim() == target))
    {
        return true;
    }
    let mut in_rule_box = false;
    for line in last_nonempty_lines(screen, PROMPT_SCAN_LINES).into_iter().rev() {
        let trimmed = line.trim();
        if trimmed.starts_with(['─', '━', '═']) && is_box_rule_chars(trimmed) {
            if in_rule_box {
                return false;
            }
            in_rule_box = true;
            continue;
        }
        if in_rule_box && trimmed == target {
            return true;
        }
    }
    false
}

fn strip_prompt_chars(line: &str) -> &str {
    line.trim_start_matches(|ch: char| {
        matches!(ch, '❯' | '›' | '>' | '╰' | '─' | '│' | '┃' | '→') || ch.is_whitespace()
    })
}

fn strip_ack_bullet_prefix(line: &str) -> &str {
    line.trim().trim_start_matches(|ch: char| {
        matches!(ch, '⎿' | '•' | '●' | '✓' | '✔' | '▸' | '›' | '→' | '·') || ch.is_whitespace()
    })
}

fn has_negation_or_error_text(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    [
        "failed to",
        "could not",
        "unable to",
        "cannot",
        "can't",
        "error",
        "invalid",
        "unknown",
        "not changed",
        "not found",
        "rejected",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

fn is_switch_error_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    let unprefixed = strip_prompt_chars(trimmed);
    if unprefixed.starts_with('/') {
        return false;
    }
    let lower = strip_ack_bullet_prefix(trimmed).to_ascii_lowercase();
    lower.contains("unknown model:")
        || lower.contains("unknown model ")
        || lower.contains("cannot switch model:")
        || lower.contains("invalid model")
        || lower.contains("is unavailable")
        || lower.contains("model not found")
        || lower.contains("invalid effort")
        || lower.contains("invalid thinking")
        || lower.contains("unknown effort")
        || lower.contains("unknown thinking")
        || lower.contains("model not changed")
        || lower.contains("effort not changed")
        || lower.contains("thinking not changed")
        || lower.contains("unknown provider for model")
        || lower.contains("failed to set model")
        || lower.contains("failed to set effort")
        || lower.contains("failed to set thinking")
        || lower.contains("failed to switch model")
        || lower.contains("failed to change model")
        || lower.contains("could not set model")
        || lower.contains("could not set effort")
        || lower.contains("unable to set model")
        || lower.contains("unable to set effort")
        || lower.contains("cannot set model")
        || lower.contains("cannot set effort")
        || lower.contains("can't set model")
        || lower.contains("can't set effort")
        || lower.contains("model rejected")
        || lower.contains("effort rejected")
        || (lower.contains("model") && lower.contains(" not found"))
}

fn new_non_prompt_lines<'a>(before: &str, after: &'a str) -> Vec<&'a str> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for line in before.lines().map(str::trim).filter(|l| !l.is_empty()) {
        *counts.entry(line).or_insert(0) += 1;
    }
    let mut out = Vec::new();
    for line in after.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Some(count) = counts.get_mut(line) {
            if *count > 0 {
                *count -= 1;
                continue;
            }
        }
        if strip_prompt_chars(line).starts_with('/') {
            continue;
        }
        out.push(line);
    }
    out
}

fn detect_new_switch_error(before: &str, after: &str) -> Option<String> {
    new_non_prompt_lines(before, after)
        .into_iter()
        .find(|line| is_switch_error_line(line))
        .map(str::to_owned)
}

fn normalize_effort_key(level: &str) -> Option<&'static str> {
    match level.trim().to_ascii_lowercase().as_str() {
        "minimal" | "min" => Some("minimal"),
        "low" => Some("low"),
        "medium" | "med" => Some("medium"),
        "high" => Some("high"),
        "xhigh" | "extra-high" | "extrahigh" | "extra high" => Some("xhigh"),
        "max" => Some("max"),
        "off" | "none" => Some("off"),
        "auto" => Some("auto"),
        _ => None,
    }
}

fn is_known_effort_keyword(level: &str) -> bool {
    normalize_effort_key(level).is_some()
}

fn effort_matches(observed: &str, requested: &str) -> bool {
    match (normalize_effort_key(observed), normalize_effort_key(requested)) {
        (Some(obs), Some(req)) => obs == req,
        _ => observed.trim().eq_ignore_ascii_case(requested.trim()),
    }
}

fn normalized_model_tokens(text: &str) -> Vec<String> {
    text.split(|ch: char| !ch.is_alphanumeric())
        .filter(|part| !part.is_empty())
        .map(|part| part.to_ascii_lowercase())
        .collect()
}

fn strip_trailing_paren(text: &str) -> (&str, Option<&str>) {
    let trimmed = text.trim();
    let Some(open) = trimmed.rfind('(') else {
        return (trimmed, None);
    };
    if !trimmed.ends_with(')') || open == 0 {
        return (trimmed, None);
    }
    let base = trimmed[..open].trim();
    let inner = trimmed[open + 1..trimmed.len() - 1].trim();
    if base.is_empty() || inner.is_empty() {
        (trimmed, None)
    } else {
        (base, Some(inner))
    }
}

fn extract_provider_and_model(text: &str) -> (Option<&str>, &str) {
    let trimmed = text.trim();
    if let Some((prov, model)) = trimmed.split_once('/') {
        let prov = prov.trim();
        let model = model.trim();
        if !prov.is_empty() && !model.is_empty() {
            return (Some(prov), model);
        }
    }
    let (base, paren) = strip_trailing_paren(trimmed);
    if let Some(inner) = paren {
        if !is_known_effort_keyword(inner) {
            return (Some(inner), base);
        }
    }
    (None, trimmed)
}

fn is_claude_alias(tokens: &[String]) -> bool {
    tokens.len() == 1 && matches!(tokens[0].as_str(), "opus" | "sonnet" | "haiku" | "default")
}

fn alias_matches_model_family(alias: &str, obs_tokens: &[String]) -> bool {
    obs_tokens.first().is_some_and(|t| t == alias)
        || (obs_tokens.len() >= 2 && obs_tokens[0] == "claude" && obs_tokens[1] == alias)
}

fn tokens_match_candidate_strict(
    observed: &str,
    obs_prov: Option<&str>,
    obs_base: &str,
    candidate: &str,
    expected_prov: Option<&str>,
) -> bool {
    let obs_tokens = normalized_model_tokens(observed);
    let cand_tokens = normalized_model_tokens(candidate);
    if obs_tokens.is_empty() || cand_tokens.is_empty() {
        return false;
    }
    if obs_tokens == cand_tokens {
        return true;
    }
    let (cand_prov, cand_base) = extract_provider_and_model(candidate);
    let obs_base_tokens = normalized_model_tokens(obs_base);
    let cand_base_tokens = normalized_model_tokens(cand_base);
    if obs_base_tokens.is_empty() || cand_base_tokens.is_empty() {
        return false;
    }
    if let (Some(op), Some(cp)) = (obs_prov, cand_prov) {
        if normalized_model_tokens(op) != normalized_model_tokens(cp) {
            return false;
        }
    }
    if obs_base_tokens == cand_base_tokens {
        return true;
    }
    if cand_prov.is_none() && expected_prov.is_none() && is_claude_alias(&cand_base_tokens) {
        return alias_matches_model_family(&cand_base_tokens[0], &obs_base_tokens);
    }
    false
}

fn tokens_match_model(observed: &str, requested: &str, resolved_label: Option<&str>) -> bool {
    let obs_trimmed = observed.trim();
    if obs_trimmed.is_empty() {
        return false;
    }
    let cleaned_label = resolved_label
        .map(|l| l.replace('\u{200b}', ""))
        .and_then(|l| {
            let trimmed = l.trim().to_owned();
            (!trimmed.is_empty()).then_some(trimmed)
        });
    let (obs_prov, obs_base) = extract_provider_and_model(obs_trimmed);
    let (req_prov, _) = extract_provider_and_model(requested);
    let label_prov = cleaned_label
        .as_deref()
        .and_then(|l| extract_provider_and_model(l).0);
    let expected_prov = req_prov.or(label_prov);
    if let (Some(op), Some(ep)) = (obs_prov, expected_prov) {
        if normalized_model_tokens(op) != normalized_model_tokens(ep) {
            return false;
        }
    }
    if tokens_match_candidate_strict(obs_trimmed, obs_prov, obs_base, requested, expected_prov) {
        return true;
    }
    cleaned_label.as_deref().is_some_and(|label| {
        tokens_match_candidate_strict(obs_trimmed, obs_prov, obs_base, label, expected_prov)
    })
}

fn strip_anchored_ack<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    debug_assert!(prefix.is_ascii());
    if has_negation_or_error_text(line) {
        return None;
    }
    let body = strip_ack_bullet_prefix(line);
    let lower = body.to_ascii_lowercase();
    if lower.starts_with(prefix) {
        Some(&body[prefix.len()..])
    } else {
        None
    }
}

fn strip_prefix_ascii_ci<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    debug_assert!(prefix.is_ascii());
    text.get(..prefix.len())
        .filter(|head| head.eq_ignore_ascii_case(prefix))
        .map(|_| &text[prefix.len()..])
}

fn truncate_sentence_boundary(text: &str) -> &str {
    let bytes = text.as_bytes();
    for idx in 0..bytes.len().saturating_sub(1) {
        if bytes[idx] == b'.' && bytes[idx + 1].is_ascii_whitespace() {
            return &text[..idx];
        }
    }
    text
}

fn trim_ack_model_value(raw: &str) -> &str {
    let mut text = raw.trim().trim_start_matches(|ch: char| {
        matches!(ch, '"' | '\'' | '`' | ':') || ch.is_whitespace()
    });
    text = truncate_sentence_boundary(text);
    for sep in [" and ", " · ", " — ", " -- ", "; "] {
        if let Some((head, _)) = text.split_once(sep) {
            text = head;
        }
    }
    let text = text.trim().trim_end_matches(|ch: char| {
        matches!(ch, '.' | ',' | '"' | '\'' | '`') || ch.is_whitespace()
    });
    let (base, paren) = strip_trailing_paren(text);
    if let Some(inner) = paren {
        let lower = inner.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "default" | "temporary" | "recommended" | "session only" | "this session" | "1m context"
        ) {
            return base;
        }
    }
    text
}

fn extract_ack_effort_token(raw: &str) -> Option<&str> {
    let cleaned = raw
        .trim()
        .trim_start_matches(|ch: char| matches!(ch, '"' | '\'' | '`' | ':') || ch.is_whitespace());
    let mut words = cleaned.split_whitespace();
    let first = words
        .next()?
        .trim_end_matches(|ch: char| matches!(ch, '.' | ',' | ';' | ')' | '·' | '"' | '\'' | '`'));
    if first.is_empty() {
        return None;
    }
    if first.eq_ignore_ascii_case("extra") {
        if let Some(second) = words.next() {
            let second = second.trim_end_matches(|ch: char| {
                matches!(ch, '.' | ',' | ';' | ')' | '·' | '"' | '\'' | '`')
            });
            if second.eq_ignore_ascii_case("high") {
                return Some("extra high");
            }
        }
    }
    Some(first)
}

fn split_trailing_effort(text: &str) -> Option<(&str, &str)> {
    let trimmed = text.trim();
    let words: Vec<&str> = trimmed.split_whitespace().collect();
    if words.len() >= 3
        && words[words.len() - 2].eq_ignore_ascii_case("extra")
        && words[words.len() - 1].eq_ignore_ascii_case("high")
    {
        let cut = trimmed.rfind(words[words.len() - 2])?;
        let head = trimmed[..cut].trim();
        return (!head.is_empty()).then_some((head, trimmed[cut..].trim()));
    }
    if words.len() >= 2 && is_known_effort_keyword(words[words.len() - 1]) {
        let cut = trimmed.rfind(words[words.len() - 1])?;
        let head = trimmed[..cut].trim();
        return (!head.is_empty()).then_some((head, trimmed[cut..].trim()));
    }
    None
}

fn strip_trailing_word_ci<'a>(text: &'a str, word: &str) -> Option<&'a str> {
    let trimmed = text.trim();
    let last = trimmed.split_whitespace().last()?;
    if !last.eq_ignore_ascii_case(word) {
        return None;
    }
    let cut = trimmed.rfind(last)?;
    Some(trimmed[..cut].trim())
}

fn strip_suffix_ascii_ci<'a>(text: &'a str, suffix: &str) -> Option<&'a str> {
    debug_assert!(suffix.is_ascii());
    let trimmed = text.trim();
    if trimmed.len() < suffix.len() {
        return None;
    }
    let split = trimmed.len() - suffix.len();
    trimmed
        .get(split..)
        .filter(|tail| tail.eq_ignore_ascii_case(suffix))
        .map(|_| trimmed[..split].trim())
}

fn extract_codex_model_change(raw: &str) -> (&str, Option<&str>) {
    let mut trimmed = trim_ack_model_value(raw);
    for suffix in [" for this session only", " for this session"] {
        if let Some(prefix) = strip_suffix_ascii_ci(trimmed, suffix) {
            trimmed = prefix;
            break;
        }
    }
    let (base, paren) = strip_trailing_paren(trimmed);
    if let Some(inner) = paren {
        if is_known_effort_keyword(inner) {
            return (base, Some(inner));
        }
    }
    let mut candidate = trimmed;
    if let Some(without_effort) = strip_trailing_word_ci(candidate, "effort") {
        candidate = without_effort;
    }
    if let Some(without_reasoning) = strip_trailing_word_ci(candidate, "reasoning") {
        if let Some((head, effort)) = split_trailing_effort(without_reasoning) {
            let model = strip_trailing_word_ci(head, "with").unwrap_or(head);
            if !model.is_empty() {
                return (model, Some(effort));
            }
        }
    }
    if let Some((model, effort)) = split_trailing_effort(trimmed) {
        return (model, Some(effort));
    }
    (trimmed, None)
}

fn parse_rpi_status_header(screen: &str) -> Option<(String, Option<String>)> {
    for line in last_nonempty_lines(screen, 8).into_iter().rev() {
        let Some((before_hex, after_hex)) = line.split_once('⬢') else {
            continue;
        };
        let before = before_hex.trim();
        if !(before.starts_with('╭') || before.starts_with('π') || before.starts_with('>')) {
            continue;
        }
        let segment = after_hex
            .split('>')
            .next()
            .unwrap_or(after_hex)
            .trim_end_matches(|ch: char| {
                matches!(ch, '─' | '╮' | '╯' | '│' | '┃') || ch.is_whitespace()
            })
            .trim();
        if segment.is_empty() {
            continue;
        }
        let mut parts = segment.split('·');
        let model = parts.next()?.trim();
        if model.is_empty() {
            continue;
        }
        let effort = parts.next().and_then(|part| {
            let cleaned = part
                .trim()
                .trim_start_matches(|ch: char| !ch.is_alphanumeric())
                .trim();
            let token = cleaned.split_whitespace().next()?;
            is_known_effort_keyword(token).then(|| token.to_owned())
        });
        return Some((model.to_owned(), effort));
    }
    None
}

fn parse_antigravity_status_line(screen: &str) -> Option<(Option<String>, String)> {
    for line in last_nonempty_lines(screen, 6).into_iter().rev() {
        let trimmed = line.trim().trim_matches(|ch: char| {
            matches!(ch, '│' | '┃' | '╰' | '╯' | '─') || ch.is_whitespace()
        });
        if !trimmed.contains('·') {
            continue;
        }
        let parts: Vec<&str> = trimmed
            .split('·')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .collect();
        if parts.len() < 2 {
            continue;
        }
        let last = parts[parts.len() - 1];
        if !is_known_effort_keyword(last) {
            continue;
        }
        let prev = parts[parts.len() - 2];
        let lower_trimmed = trimmed.to_ascii_lowercase();
        let has_cue = trimmed.starts_with('·')
            || parts.len() >= 3
            || prev.contains('(')
            || lower_trimmed.contains('%')
            || lower_trimmed.contains("ctx")
            || lower_trimmed.contains("context")
            || lower_trimmed.contains("token")
            || lower_trimmed.contains("shortcut")
            || lower_trimmed.contains("shift+tab")
            || lower_trimmed.contains("esc ")
            || parts[..parts.len() - 1]
                .iter()
                .any(|p| p.starts_with('/') || p.starts_with('~'));
        if !has_cue {
            continue;
        }
        let prev_lower = prev.to_ascii_lowercase();
        let model = (!prev.is_empty()
            && !prev.contains('%')
            && !prev.starts_with('/')
            && !prev.starts_with('~')
            && !prev_lower.contains("shortcut")
            && !prev_lower.contains("shift+tab")
            && !prev_lower.contains("esc "))
        .then(|| prev.to_owned());
        return Some((model, last.to_owned()));
    }
    None
}

fn parse_grok_footer(screen: &str) -> Option<(String, String)> {
    for line in last_nonempty_lines(screen, 4).into_iter().rev() {
        let trimmed = line.trim().trim_matches(|ch: char| {
            matches!(ch, '│' | '┃' | '╰' | '╯' | '─') || ch.is_whitespace()
        });
        for (dot_idx, _) in trimmed.rmatch_indices('·') {
            let before_dot = trimmed[..dot_idx].trim_end();
            let Some(before_close) = before_dot.strip_suffix(')') else {
                continue;
            };
            let Some(open_idx) = before_close.rfind('(') else {
                continue;
            };
            let effort = before_close[open_idx + 1..].trim();
            if !is_known_effort_keyword(effort) {
                continue;
            }
            let raw_model = before_close[..open_idx].trim();
            let model = raw_model
                .rsplit(['·', '│', '┃'])
                .next()
                .unwrap_or(raw_model)
                .trim();
            let model = model.rsplit("  ").next().unwrap_or(model).trim();
            if !model.is_empty() {
                return Some((model.to_owned(), effort.to_owned()));
            }
        }
    }
    None
}

fn parse_claude_effort_status(screen: &str) -> Option<String> {
    for line in last_nonempty_lines(screen, 6).into_iter().rev() {
        let lower = line.to_ascii_lowercase();
        let Some(slash_idx) = lower.rfind("/effort") else {
            continue;
        };
        let before_slash = line[..slash_idx].trim_end();
        let Some(before_dot) = before_slash.strip_suffix('·') else {
            continue;
        };
        let Some((_, after_bullet)) = before_dot.rsplit_once('●') else {
            continue;
        };
        let effort = after_bullet.trim();
        if is_known_effort_keyword(effort) {
            return Some(effort.to_owned());
        }
    }
    None
}

fn is_codex_footer_rhs(rhs: &str) -> bool {
    let trimmed = rhs.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.starts_with(['/', '~']) || trimmed.starts_with("./") || trimmed.starts_with("../") {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.contains('%')
        || lower.contains("left")
        || lower.contains("ctx")
        || lower.contains("context")
        || lower.contains("token")
}

fn parse_codex_footer(screen: &str) -> Option<(String, String)> {
    for line in last_nonempty_lines(screen, 4).into_iter().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with(['›', '❯', '>'])
            || trimmed.to_ascii_lowercase().contains("for shortcuts")
        {
            continue;
        }
        let Some((before_dot, after_dot)) = trimmed.split_once('·') else {
            continue;
        };
        if !is_codex_footer_rhs(after_dot) {
            continue;
        }
        if let Some((model, effort)) = split_trailing_effort(before_dot) {
            return Some((model.to_owned(), effort.to_owned()));
        }
    }
    None
}

fn droid_status_lines(screen: &str) -> Vec<String> {
    let lines = last_nonempty_lines(screen, 8);
    let Some(prompt_idx) = lines
        .iter()
        .rposition(|line| matches!(match_prompt_line("droid", line), PromptLineMatch::Prompt(_)))
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if prompt_idx > 0 {
        let prev_idx = if lines[prompt_idx - 1].trim_start().starts_with(['╭', '┌']) {
            (prompt_idx >= 2).then_some(prompt_idx - 2)
        } else {
            Some(prompt_idx - 1)
        };
        if let Some(idx) = prev_idx {
            out.push(lines[idx].clone());
        }
    }
    out.extend(lines[prompt_idx + 1..].iter().cloned());
    out
}

fn droid_status_matches_model(
    screen: &str,
    requested: &str,
    resolved_label: Option<&str>,
) -> (bool, String) {
    let status_lines = droid_status_lines(screen);
    let mut observed = Vec::new();
    for line in status_lines {
        let trimmed = line.trim().trim_matches(|ch: char| {
            matches!(ch, '│' | '┃' | '╰' | '╯' | '─') || ch.is_whitespace()
        });
        if trimmed.is_empty() || is_box_rule_chars(trimmed) {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower.contains("for shortcuts") || lower.contains("shift+tab") {
            continue;
        }
        observed.push(trimmed.to_owned());
        for raw_seg in trimmed.split(['·', '•', '|', '│', '┃']) {
            for part in raw_seg.split("  ") {
                let mut seg = part.trim();
                if let Some(after) = strip_prefix_ascii_ci(seg, "model:") {
                    seg = after.trim();
                }
                if !seg.is_empty() && tokens_match_model(seg, requested, resolved_label) {
                    return (true, seg.to_owned());
                }
            }
        }
    }
    let summary = if observed.is_empty() {
        "no droid status bar".to_owned()
    } else {
        observed.join(" | ")
    };
    (false, summary)
}

fn is_context_window_token(token: &str) -> bool {
    let bytes = token.as_bytes();
    if bytes.len() < 2 {
        return false;
    }
    let last = bytes[bytes.len() - 1];
    matches!(last, b'k' | b'K' | b'm' | b'M')
        && bytes[..bytes.len() - 1].iter().all(|b| b.is_ascii_digit())
}

fn agent_footer_matches_model(
    screen: &str,
    requested: &str,
    resolved_label: Option<&str>,
) -> (bool, String) {
    let lines = last_nonempty_lines(screen, 8);
    let Some(prompt_idx) = lines
        .iter()
        .rposition(|line| matches!(match_prompt_line("agent", line), PromptLineMatch::Prompt(_)))
    else {
        return (false, "no agent prompt/footer".to_owned());
    };
    let expected_base = match resolved_label {
        Some(label) => cursor_picker_query(label),
        None => cursor_picker_query(&requested.replace(['-', '_'], " ")),
    };
    let mut observed = Vec::new();
    for line in &lines[prompt_idx + 1..] {
        let left = line.trim().split("  ").next().unwrap_or("").trim();
        let model_part = left.split('·').next().unwrap_or("").trim();
        if model_part.is_empty()
            || model_part.starts_with('/')
            || model_part.starts_with('~')
            || model_part.to_ascii_lowercase().contains("for shortcuts")
        {
            continue;
        }
        let stripped = strip_prefix_ascii_ci(model_part, "cursor ")
            .map(str::trim)
            .unwrap_or(model_part);
        let mut tokens: Vec<&str> = stripped
            .split_whitespace()
            .filter(|tok| !is_context_window_token(tok))
            .collect();
        while tokens
            .last()
            .is_some_and(|tok| tok.eq_ignore_ascii_case("fast"))
        {
            tokens.pop();
        }
        let compact = tokens.join(" ");
        if compact.is_empty() {
            continue;
        }
        observed.push(compact.clone());
        if tokens_match_model(&compact, requested, resolved_label) {
            return (true, compact);
        }
        let obs_base = cursor_picker_query(&compact);
        if !obs_base.is_empty()
            && !expected_base.is_empty()
            && tokens_match_model(&obs_base, &expected_base, None)
        {
            return (true, compact);
        }
    }
    let summary = if observed.is_empty() {
        "no agent model footer".to_owned()
    } else {
        observed.join(" | ")
    };
    (false, summary)
}

fn strip_trailing_alnum_tokens(text: &str, count: usize) -> &str {
    let mut remaining = count;
    let mut in_token = false;
    let mut cut = text.len();
    for (idx, ch) in text.char_indices().rev() {
        if ch.is_alphanumeric() {
            in_token = true;
            cut = idx;
        } else if in_token {
            remaining -= 1;
            in_token = false;
            if remaining == 0 {
                return text[..cut].trim();
            }
        }
    }
    if in_token && remaining == 1 {
        return text[..cut].trim();
    }
    text.trim()
}

fn opencode_model_matches(
    observed: &str,
    requested: &str,
    resolved_label: Option<&str>,
) -> bool {
    if tokens_match_model(observed, requested, resolved_label) {
        return true;
    }
    let Some((req_prov, _)) = requested.split_once('/') else {
        return false;
    };
    let obs_tokens = normalized_model_tokens(observed);
    let prov_tokens = normalized_model_tokens(req_prov);
    if prov_tokens.is_empty()
        || obs_tokens.len() <= prov_tokens.len()
        || !obs_tokens.ends_with(&prov_tokens)
    {
        return false;
    }
    let stripped = strip_trailing_alnum_tokens(observed, prov_tokens.len());
    !stripped.is_empty() && tokens_match_model(stripped, requested, resolved_label)
}

fn parse_opencode_status(screen: &str) -> Option<(String, String, Option<String>)> {
    for line in last_nonempty_lines(screen, 8).into_iter().rev() {
        let trimmed = line.trim().trim_matches(|ch: char| {
            matches!(ch, '┃' | '│' | '╰' | '╯' | '─') || ch.is_whitespace()
        });
        let mut parts = trimmed.split('·').map(str::trim);
        let Some(mode) = parts.next() else {
            continue;
        };
        if !mode.eq_ignore_ascii_case("build") && !mode.eq_ignore_ascii_case("plan") {
            continue;
        }
        let Some(model_raw) = parts.next() else {
            continue;
        };
        let model = model_raw.split("  ").next().unwrap_or(model_raw).trim();
        if model.is_empty() {
            continue;
        }
        let effort = parts
            .map(|part| part.split("  ").next().unwrap_or(part).trim())
            .find(|part| is_known_effort_keyword(part) || part.eq_ignore_ascii_case("default"))
            .map(str::to_owned);
        return Some((mode.to_owned(), model.to_owned(), effort));
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ConfirmTarget<'a> {
    model: Option<&'a str>,
    effort: Option<&'a str>,
    resolved_label: Option<&'a str>,
}

struct ConfirmCheck {
    confirmed: bool,
    observed: String,
}

enum AckState {
    None,
    Matched(String),
    Contradicted(String),
}

fn check_new_model_acks(
    new_lines: &[&str],
    prefixes: &[&str],
    requested: &str,
    resolved_label: Option<&str>,
) -> AckState {
    let mut state = AckState::None;
    for line in new_lines {
        for prefix in prefixes {
            if let Some(raw) = strip_anchored_ack(line, prefix) {
                let value = trim_ack_model_value(raw);
                if value.is_empty() {
                    continue;
                }
                if tokens_match_model(value, requested, resolved_label) {
                    state = AckState::Matched(value.to_owned());
                } else {
                    state = AckState::Contradicted(value.to_owned());
                }
                break;
            }
        }
    }
    state
}

fn check_new_effort_acks(new_lines: &[&str], prefixes: &[&str], requested: &str) -> AckState {
    let mut state = AckState::None;
    for line in new_lines {
        for prefix in prefixes {
            if let Some(raw) = strip_anchored_ack(line, prefix) {
                let Some(token) = extract_ack_effort_token(raw) else {
                    continue;
                };
                if effort_matches(token, requested) {
                    state = AckState::Matched(token.to_owned());
                } else {
                    state = AckState::Contradicted(token.to_owned());
                }
                break;
            }
        }
    }
    state
}

fn grok_display_matches(observed: &str, requested: &str, resolved_label: Option<&str>) -> bool {
    if tokens_match_model(observed, requested, resolved_label) {
        return true;
    }
    if resolved_label.is_none()
        && !observed.contains('/')
        && !observed.contains('(')
    {
        if let Some(stripped) = requested.strip_prefix("cliproxy-") {
            return tokens_match_model(observed, stripped, None);
        }
    }
    false
}

fn check_grok_model_acks(
    new_lines: &[&str],
    requested: &str,
    resolved_label: Option<&str>,
) -> AckState {
    const PREFIXES: &[&str] = &[
        "model set to ",
        "model changed to ",
        "switched to model ",
        "switched model to ",
    ];
    let mut state = AckState::None;
    for line in new_lines {
        for prefix in PREFIXES {
            if let Some(raw) = strip_anchored_ack(line, prefix) {
                let value = trim_ack_model_value(raw);
                if value.is_empty() {
                    continue;
                }
                if grok_display_matches(value, requested, resolved_label) {
                    state = AckState::Matched(value.to_owned());
                } else {
                    state = AckState::Contradicted(value.to_owned());
                }
                break;
            }
        }
    }
    state
}

fn resolve_ack_or_status(ack: &AckState, status_ok: bool) -> bool {
    match ack {
        AckState::Matched(_) => true,
        AckState::Contradicted(_) => false,
        AckState::None => status_ok,
    }
}

fn confirm_switch_on_screen(
    agent: &str,
    before: &str,
    after: &str,
    target: ConfirmTarget<'_>,
) -> ConfirmCheck {
    let new_lines = new_non_prompt_lines(before, after);
    match agent {
        "omp" => {
            let status = parse_omp_status_line(after);
            let model_ack = match target.model {
                Some(req) => check_new_model_acks(
                    &new_lines,
                    &["session-only model:", "model set to ", "model set:"],
                    req,
                    target.resolved_label,
                ),
                None => AckState::None,
            };
            let model_ok = match target.model {
                None => true,
                Some(req) => resolve_ack_or_status(
                    &model_ack,
                    status
                        .as_ref()
                        .is_some_and(|(_, m)| tokens_match_model(m, req, target.resolved_label)),
                ),
            };
            let effort_ok = match target.effort {
                None => true,
                Some(req) => omp_thinking_glyph(req)
                    .ok()
                    .is_some_and(|glyph| status.as_ref().is_some_and(|(g, _)| *g == glyph)),
            };
            let observed = match model_ack {
                AckState::Contradicted(val) => format!("model ack {val}"),
                _ => status
                    .map(|(g, m)| format!("{g} {m}"))
                    .unwrap_or_else(|| "no omp status line".to_owned()),
            };
            ConfirmCheck {
                confirmed: model_ok && effort_ok,
                observed,
            }
        }
        "pi" => {
            let Some(footer) = parse_pi_footer(after) else {
                return ConfirmCheck {
                    confirmed: false,
                    observed: "no pi footer".to_owned(),
                };
            };
            let model_ok = target
                .model
                .is_none_or(|req| pi_footer_matches_requested(&footer, req));
            let effort_ok = target.effort.is_none_or(|req| {
                footer
                    .effort
                    .as_deref()
                    .is_some_and(|obs| effort_matches(obs, req))
            });
            ConfirmCheck {
                confirmed: model_ok && effort_ok,
                observed: format_pi_footer(&footer),
            }
        }
        "rpi" => {
            let header = parse_rpi_status_header(after);
            let model_ack = match target.model {
                Some(req) => check_new_model_acks(
                    &new_lines,
                    &[
                        "model set to ",
                        "session-only model:",
                        "model set:",
                        "model changed to ",
                        "switched model to ",
                    ],
                    req,
                    target.resolved_label,
                ),
                None => AckState::None,
            };
            let effort_ack = match target.effort {
                Some(req) => check_new_effort_acks(
                    &new_lines,
                    &["thinking level set to ", "thinking set to ", "effort set to "],
                    req,
                ),
                None => AckState::None,
            };
            let model_ok = match target.model {
                None => true,
                Some(req) => resolve_ack_or_status(
                    &model_ack,
                    header
                        .as_ref()
                        .is_some_and(|(m, _)| tokens_match_model(m, req, target.resolved_label)),
                ),
            };
            let effort_ok = match target.effort {
                None => true,
                Some(req) => resolve_ack_or_status(
                    &effort_ack,
                    header
                        .as_ref()
                        .is_some_and(|(_, e)| e.as_deref().is_some_and(|obs| effort_matches(obs, req))),
                ),
            };
            let observed = match (&model_ack, &effort_ack) {
                (AckState::Contradicted(m), _) => format!("model ack {m}"),
                (_, AckState::Contradicted(e)) => format!("effort ack {e}"),
                _ => header
                    .map(|(m, e)| match e {
                        Some(effort) => format!("⬢ {m} · {effort}"),
                        None => format!("⬢ {m}"),
                    })
                    .unwrap_or_else(|| "no rpi status header".to_owned()),
            };
            ConfirmCheck {
                confirmed: model_ok && effort_ok,
                observed,
            }
        }
        "antigravity" => {
            let status = parse_antigravity_status_line(after);
            let model_ack = match target.model {
                Some(req) => check_new_model_acks(
                    &new_lines,
                    &["model set to "],
                    req,
                    target.resolved_label,
                ),
                None => AckState::None,
            };
            let effort_ack = match target.effort {
                Some(req) => check_new_effort_acks(&new_lines, &["effort set to "], req),
                None => AckState::None,
            };
            let model_ok = match target.model {
                None => true,
                Some(req) => resolve_ack_or_status(
                    &model_ack,
                    status.as_ref().is_some_and(|(m, _)| {
                        m.as_deref()
                            .is_some_and(|obs| tokens_match_model(obs, req, target.resolved_label))
                    }),
                ),
            };
            let effort_ok = match target.effort {
                None => true,
                Some(req) => resolve_ack_or_status(
                    &effort_ack,
                    status.as_ref().is_some_and(|(_, e)| effort_matches(e, req)),
                ),
            };
            let observed = match (&model_ack, &effort_ack) {
                (AckState::Contradicted(m), _) => format!("model ack {m}"),
                (_, AckState::Contradicted(e)) => format!("effort ack {e}"),
                _ => status
                    .map(|(m, e)| match m {
                        Some(model) => format!("{model} · {e}"),
                        None => e,
                    })
                    .unwrap_or_else(|| "no antigravity status line".to_owned()),
            };
            ConfirmCheck {
                confirmed: model_ok && effort_ok,
                observed,
            }
        }
        "grok" => {
            let footer = parse_grok_footer(after);
            let model_ack = match target.model {
                Some(req) => check_grok_model_acks(&new_lines, req, target.resolved_label),
                None => AckState::None,
            };
            let effort_ack = match target.effort {
                Some(req) => check_new_effort_acks(
                    &new_lines,
                    &["effort set to ", "reasoning effort set to ", "set effort to "],
                    req,
                ),
                None => AckState::None,
            };
            let model_ok = match target.model {
                None => true,
                Some(req) => resolve_ack_or_status(
                    &model_ack,
                    footer
                        .as_ref()
                        .is_some_and(|(m, _)| grok_display_matches(m, req, target.resolved_label)),
                ),
            };
            let effort_ok = match target.effort {
                None => true,
                Some(req) => resolve_ack_or_status(
                    &effort_ack,
                    footer.as_ref().is_some_and(|(_, e)| effort_matches(e, req)),
                ),
            };
            let observed = match (&model_ack, &effort_ack) {
                (AckState::Contradicted(m), _) => format!("model ack {m}"),
                (_, AckState::Contradicted(e)) => format!("effort ack {e}"),
                _ => footer
                    .map(|(m, e)| format!("{m} ({e})"))
                    .unwrap_or_else(|| "no grok footer".to_owned()),
            };
            ConfirmCheck {
                confirmed: model_ok && effort_ok,
                observed,
            }
        }
        "claude" => {
            let model_ack = match target.model {
                Some(req) => check_new_model_acks(
                    &new_lines,
                    &["set model to "],
                    req,
                    target.resolved_label,
                ),
                None => AckState::None,
            };
            let model_ok = target.model.is_none() || matches!(model_ack, AckState::Matched(_));
            let effort_status = parse_claude_effort_status(after);
            let effort_ack = match target.effort {
                Some(req) => check_new_effort_acks(&new_lines, &["set effort level to "], req),
                None => AckState::None,
            };
            let effort_ok = match target.effort {
                None => true,
                Some(req) => resolve_ack_or_status(
                    &effort_ack,
                    effort_status
                        .as_deref()
                        .is_some_and(|obs| effort_matches(obs, req)),
                ),
            };
            let observed = match (model_ack, effort_ack, effort_status) {
                (AckState::Contradicted(m), _, _) => format!("model ack {m}"),
                (_, AckState::Contradicted(e), _) => format!("effort ack {e}"),
                (AckState::Matched(m), AckState::Matched(e), _) => format!("{m} · {e}"),
                (AckState::Matched(m), AckState::None, Some(e)) => format!("{m} · ● {e} · /effort"),
                (AckState::Matched(m), AckState::None, None) => m,
                (AckState::None, AckState::Matched(e), _) => e,
                (AckState::None, AckState::None, Some(e)) => format!("● {e} · /effort"),
                (AckState::None, AckState::None, None) => {
                    "no matching claude confirmation line".to_owned()
                }
            };
            ConfirmCheck {
                confirmed: model_ok && effort_ok,
                observed,
            }
        }
        "codex" => {
            let footer = parse_codex_footer(after);
            let mut model_ack = AckState::None;
            let mut effort_ack = AckState::None;
            let mut ack_summary = None;
            for line in &new_lines {
                if let Some(raw) = strip_anchored_ack(line, "model changed to ") {
                    let (obs_model, obs_effort) = extract_codex_model_change(raw);
                    if let Some(req) = target.model {
                        model_ack = if tokens_match_model(obs_model, req, target.resolved_label) {
                            AckState::Matched(obs_model.to_owned())
                        } else {
                            AckState::Contradicted(obs_model.to_owned())
                        };
                    }
                    if let Some(req) = target.effort {
                        if let Some(obs) = obs_effort {
                            effort_ack = if effort_matches(obs, req) {
                                AckState::Matched(obs.to_owned())
                            } else {
                                AckState::Contradicted(obs.to_owned())
                            };
                        }
                    }
                    ack_summary = Some(match obs_effort {
                        Some(e) => format!("{obs_model} {e}"),
                        None => obs_model.to_owned(),
                    });
                }
                if let Some(req) = target.effort {
                    for prefix in ["reasoning effort set to ", "effort set to "] {
                        if let Some(raw) = strip_anchored_ack(line, prefix) {
                            if let Some(obs) = extract_ack_effort_token(raw) {
                                effort_ack = if effort_matches(obs, req) {
                                    AckState::Matched(obs.to_owned())
                                } else {
                                    AckState::Contradicted(obs.to_owned())
                                };
                            }
                        }
                    }
                }
            }
            let model_ok = match target.model {
                None => true,
                Some(req) => resolve_ack_or_status(
                    &model_ack,
                    footer
                        .as_ref()
                        .is_some_and(|(m, _)| tokens_match_model(m, req, target.resolved_label)),
                ),
            };
            let effort_ok = match target.effort {
                None => true,
                Some(req) => resolve_ack_or_status(
                    &effort_ack,
                    footer.as_ref().is_some_and(|(_, e)| effort_matches(e, req)),
                ),
            };
            let observed = ack_summary
                .or_else(|| footer.map(|(m, e)| format!("{m} {e}")))
                .unwrap_or_else(|| "no codex confirmation or footer".to_owned());
            ConfirmCheck {
                confirmed: model_ok && effort_ok,
                observed,
            }
        }
        "droid" => match target.model {
            Some(req) => {
                let (confirmed, observed) =
                    droid_status_matches_model(after, req, target.resolved_label);
                ConfirmCheck {
                    confirmed,
                    observed,
                }
            }
            None => ConfirmCheck {
                confirmed: false,
                observed: "no requested droid model".to_owned(),
            },
        },
        "agent" => match target.model {
            Some(req) => {
                let (confirmed, observed) =
                    agent_footer_matches_model(after, req, target.resolved_label);
                ConfirmCheck {
                    confirmed,
                    observed,
                }
            }
            None => ConfirmCheck {
                confirmed: false,
                observed: "no requested agent model".to_owned(),
            },
        },
        "opencode" => {
            let Some((mode, model, effort)) = parse_opencode_status(after) else {
                return ConfirmCheck {
                    confirmed: false,
                    observed: "no opencode Build/Plan status line".to_owned(),
                };
            };
            let model_ok = target
                .model
                .is_none_or(|req| opencode_model_matches(&model, req, target.resolved_label));
            let effort_ok = target.effort.is_none_or(|req| {
                effort
                    .as_deref()
                    .is_some_and(|obs| effort_matches(obs, req))
            });
            let observed = match effort {
                Some(e) => format!("{mode} · {model} · {e}"),
                None => format!("{mode} · {model}"),
            };
            ConfirmCheck {
                confirmed: model_ok && effort_ok,
                observed,
            }
        }
        _ => ConfirmCheck {
            confirmed: false,
            observed: format!("unsupported confirmation agent {agent}"),
        },
    }
}

fn unconfirmed_error(
    agent: &LiveAgent,
    target: ConfirmTarget<'_>,
    commands_sent: &[String],
    observed: &str,
) -> anyhow::Error {
    match (target.model, target.effort) {
        (Some(model), Some(effort)) => anyhow::anyhow!(
            "model/effort switch to {model:?} / {effort:?} unconfirmed in pane {} ({}) after sending {commands_sent:?} (observed: {observed})",
            agent.pane,
            agent.agent
        ),
        (Some(model), None) => anyhow::anyhow!(
            "model switch to {model:?} unconfirmed in pane {} ({}) after sending {commands_sent:?} (observed: {observed})",
            agent.pane,
            agent.agent
        ),
        (None, Some(effort)) => anyhow::anyhow!(
            "effort switch to {effort:?} unconfirmed in pane {} ({}) after sending {commands_sent:?} (observed: {observed})",
            agent.pane,
            agent.agent
        ),
        (None, None) => anyhow::anyhow!(
            "switch unconfirmed in pane {} ({}) after sending {commands_sent:?} (observed: {observed})",
            agent.pane,
            agent.agent
        ),
    }
}

fn command_confirm_target<'a>(
    agent: &str,
    plan: &'a SwitchModelPlan,
    command: &str,
) -> ConfirmTarget<'a> {
    if command.starts_with("/model ") {
        ConfirmTarget {
            model: plan.expected_model.as_deref(),
            effort: (agent == "codex")
                .then_some(plan.expected_effort.as_deref())
                .flatten(),
            resolved_label: plan.resolved_label.as_deref(),
        }
    } else {
        ConfirmTarget {
            model: (agent == "pi")
                .then_some(plan.expected_model.as_deref())
                .flatten(),
            effort: plan.expected_effort.as_deref(),
            resolved_label: plan.resolved_label.as_deref(),
        }
    }
}

struct PaneSwitchLock {
    #[cfg(unix)]
    file: fs::File,
    #[cfg(not(unix))]
    path: PathBuf,
}

impl Drop for PaneSwitchLock {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            unsafe {
                libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
            }
        }
        #[cfg(not(unix))]
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn pane_switch_lock_path(lock_dir: &std::path::Path, host: &str, pane: &str) -> PathBuf {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&(host.len() as u64).to_le_bytes());
    hasher.update(host.as_bytes());
    hasher.update(&(pane.len() as u64).to_le_bytes());
    hasher.update(pane.as_bytes());
    lock_dir.join(format!("switch-{}.lock", hasher.finalize().to_hex()))
}

fn ensure_lock_dir(lock_dir: &std::path::Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};
        match fs::DirBuilder::new().mode(0o700).create(lock_dir) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if let Some(parent) = lock_dir.parent() {
                    fs::create_dir_all(parent).with_context(|| {
                        format!("creating lock parent directory {}", parent.display())
                    })?;
                }
                match fs::DirBuilder::new().mode(0o700).create(lock_dir) {
                    Ok(()) => {}
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(err) => {
                        return Err(err).with_context(|| {
                            format!("creating lock directory {}", lock_dir.display())
                        });
                    }
                }
            }
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("creating lock directory {}", lock_dir.display()));
            }
        }
        let meta = fs::symlink_metadata(lock_dir)
            .with_context(|| format!("inspecting lock directory {}", lock_dir.display()))?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            bail!("lock directory {} is not a real directory", lock_dir.display());
        }
        if meta.uid() != unsafe { libc::geteuid() } {
            bail!(
                "lock directory {} is not owned by the current user",
                lock_dir.display()
            );
        }
        if (meta.mode() & 0o077) != 0 {
            bail!(
                "lock directory {} has insecure permissions ({:o}); expected 0700",
                lock_dir.display(),
                meta.mode() & 0o777
            );
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(lock_dir)
            .with_context(|| format!("creating lock directory {}", lock_dir.display()))
    }
}

fn acquire_pane_switch_lock_in(
    lock_dir: &std::path::Path,
    host: &str,
    pane: &str,
    timeout: std::time::Duration,
) -> Result<PaneSwitchLock> {
    ensure_lock_dir(lock_dir)?;
    let path = pane_switch_lock_path(lock_dir, host, pane);
    let deadline = std::time::Instant::now() + timeout;
    let poll = std::time::Duration::from_millis(SWITCH_LOCK_POLL_MS);

    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        use std::os::unix::io::AsRawFd;
        // Keep the flocked inode on disk so concurrent waiters always serialize on one file.
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&path)
            .with_context(|| format!("opening switch lock {}", path.display()))?;
        let meta = file
            .metadata()
            .with_context(|| format!("inspecting switch lock {}", path.display()))?;
        if !meta.file_type().is_file() {
            bail!("switch lock {} is not a regular file", path.display());
        }
        if meta.uid() != unsafe { libc::geteuid() } {
            bail!(
                "switch lock {} is not owned by the current user",
                path.display()
            );
        }
        if (meta.mode() & 0o077) != 0 {
            bail!(
                "switch lock {} has insecure permissions ({:o}); expected 0600",
                path.display(),
                meta.mode() & 0o777
            );
        }
        loop {
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                return Ok(PaneSwitchLock { file });
            }
            let err = io::Error::last_os_error();
            match err.kind() {
                io::ErrorKind::Interrupted => continue,
                io::ErrorKind::WouldBlock => {
                    let now = std::time::Instant::now();
                    if now >= deadline {
                        bail!(
                            "pane {pane} on {host} is busy with another model switch; retry after it completes"
                        );
                    }
                    std::thread::sleep(poll.min(deadline - now));
                }
                _ => {
                    return Err(err)
                        .with_context(|| format!("locking switch file {}", path.display()));
                }
            }
        }
    }

    #[cfg(not(unix))]
    {
        loop {
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(_) => return Ok(PaneSwitchLock { path }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                    let now = std::time::Instant::now();
                    if now >= deadline {
                        bail!(
                            "pane {pane} on {host} is busy with another model switch; retry after it completes"
                        );
                    }
                    std::thread::sleep(poll.min(deadline - now));
                }
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("creating switch lock {}", path.display()));
                }
            }
        }
    }
}

fn default_switch_lock_dir() -> PathBuf {
    #[cfg(unix)]
    {
        env::temp_dir().join(format!("agent-loader-locks-{}", unsafe { libc::geteuid() }))
    }
    #[cfg(not(unix))]
    {
        env::temp_dir().join("agent-loader-locks")
    }
}

fn acquire_pane_switch_lock(host: &str, pane: &str) -> Result<PaneSwitchLock> {
    acquire_pane_switch_lock_in(
        &default_switch_lock_dir(),
        host,
        pane,
        std::time::Duration::from_millis(SWITCH_LOCK_WAIT_MS),
    )
}

fn parse_pane_status_line(text: &str, expected_pane: &str) -> Result<i32> {
    let mut parts = text.trim().split_whitespace();
    let (Some(pane_id), Some(dead), Some(pid_text)) = (parts.next(), parts.next(), parts.next())
    else {
        bail!("unexpected tmux pane status output for {expected_pane}");
    };
    if parts.next().is_some() {
        bail!("unexpected trailing fields in tmux pane status output for {expected_pane}");
    }
    if pane_id != expected_pane {
        bail!("tmux returned pane {pane_id} while verifying {expected_pane}");
    }
    if dead != "0" {
        bail!("pane {expected_pane} is no longer alive (pane_dead={dead})");
    }
    let pid = pid_text
        .parse::<i32>()
        .with_context(|| format!("invalid pane pid {pid_text:?} for {expected_pane}"))?;
    if pid <= 0 {
        bail!("invalid non-positive pane pid {pid} for {expected_pane}");
    }
    Ok(pid)
}

fn verify_pane_agent(host: &str, pane_id: &str, expected_agent: &str) -> Result<()> {
    let output = tmux_on(
        host,
        &[
            "display-message",
            "-p",
            "-t",
            pane_id,
            "#{pane_id} #{pane_dead} #{pane_pid}",
        ],
    )?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("pane {pane_id} on {host} is unavailable: {}", stderr.trim());
    }
    let pane_pid = parse_pane_status_line(&String::from_utf8_lossy(&output.stdout), pane_id)?;
    let processes = if host == "local" {
        list_processes()?
    } else {
        let ps = crate::remote::shell_output(
            host,
            &["ps", "-axo", "pid=,ppid=,pgid=,tpgid=,comm=,args="],
            false,
        )
        .with_context(|| format!("could not list processes on {host}"))?;
        if !ps.status.success() {
            let stderr = String::from_utf8_lossy(&ps.stderr);
            bail!("listing processes on {host} failed: {}", stderr.trim());
        }
        parse_processes(&String::from_utf8_lossy(&ps.stdout))
    };
    let job = foreground_job(pane_pid, &processes);
    let actual = identify_agent(&job, group_leader(&job)).ok_or_else(|| {
        anyhow::anyhow!("pane {pane_id} on {host} no longer has a live agent in the foreground")
    })?;
    if actual != expected_agent {
        bail!(
            "pane {pane_id} on {host} foreground agent changed from {expected_agent:?} to {actual:?}; aborting model switch"
        );
    }
    Ok(())
}

fn execute_switch_model_plan(
    agent: &LiveAgent,
    plan: &SwitchModelPlan,
    mut capture: impl FnMut() -> Result<String>,
    mut deliver_step: impl FnMut(&str) -> Result<()>,
    mut type_text: impl FnMut(&str) -> Result<()>,
    mut press_key: impl FnMut(&str) -> Result<()>,
    mut sleep_ms: impl FnMut(u64),
) -> Result<Vec<String>> {
    if is_web_only_live_agent(agent) {
        bail!(
            "pane {} ({}) is a web-only launcher and does not support live TUI model switching",
            agent.pane,
            agent.session
        );
    }
    let initial = capture().with_context(|| {
        format!(
            "capturing pane {} ({}) before switching model",
            agent.pane, agent.agent
        )
    })?;
    let plain_initial = strip_ansi_escapes(&initial);
    if plain_initial.trim().is_empty() {
        bail!(
            "pane {} ({}) returned an empty capture; refusing to send model switch command",
            agent.pane,
            agent.agent
        );
    }
    if is_explicit_picker_screen(&plain_initial) {
        bail!(
            "pane {} ({}) currently has an interactive picker open; dismiss it before switching models",
            agent.pane,
            agent.agent
        );
    }
    let is_cycle_only = !plan.steps.is_empty()
        && plan
            .steps
            .iter()
            .all(|step| matches!(step.kind, SwitchModelStepKind::CycleOmpThinking(_)));
    if !is_cycle_only && detect_populated_prompt_draft(&agent.agent, &initial).is_some() {
        bail!(
            "pane prompt already contains an unsent draft; clear or submit it before switching model (pane {} {})",
            agent.pane,
            agent.agent
        );
    }
    if has_non_prompt_picker_indicator(&agent.agent, &plain_initial) {
        bail!(
            "pane {} ({}) currently has an interactive picker open; dismiss it before switching models",
            agent.pane,
            agent.agent
        );
    }

    let mut plain_before_cmd = plain_initial.clone();
    let mut model_confirmed = false;
    let mut commands_sent = Vec::with_capacity(plan.steps.len());
    for (step_idx, step) in plan.steps.iter().enumerate() {
        match &step.kind {
            SwitchModelStepKind::Command(text) => {
                if step.delay_before_ms > 0 {
                    sleep_ms(step.delay_before_ms);
                }
                deliver_step(text).with_context(|| {
                    if commands_sent.is_empty() {
                        format!("delivering {:?} to pane {}", text, agent.pane)
                    } else {
                        format!(
                            "delivering {:?} to pane {} after already sending {:?}",
                            text, agent.pane, commands_sent
                        )
                    }
                })?;
                commands_sent.push(text.clone());

                if text.starts_with('/') && text.contains(' ') {
                    let has_pending_confirm = matches!(
                        plan.steps.get(step_idx + 1).map(|next| &next.kind),
                        Some(SwitchModelStepKind::ConfirmIfPicker { .. })
                    );
                    let step_target = command_confirm_target(&agent.agent, plan, text);
                    let mut enter_retried = false;
                    let mut step_confirmed = false;
                    let mut confirm_attempts = 0usize;
                    let mut startup_waits = 0usize;
                    let mut last_plain = plain_before_cmd.clone();
                    let mut last_observed = "no status change".to_owned();
                    while confirm_attempts < COMMAND_CONFIRM_POLL_ATTEMPTS {
                        sleep_ms(COMMAND_SETTLE_DELAY_MS);
                        let after = capture().with_context(|| {
                            format!(
                                "verifying command {:?} in pane {} after sending {:?}",
                                text, agent.pane, commands_sent
                            )
                        })?;
                        let mut plain_after = strip_ansi_escapes(&after);
                        if agent.agent == "codex"
                            && startup_waits < CODEX_STARTUP_POLL_ATTEMPTS
                            && plain_after
                                .to_ascii_lowercase()
                                .contains("waiting for startup")
                        {
                            startup_waits += 1;
                            last_observed = "waiting for startup".to_owned();
                            last_plain = plain_after;
                            continue;
                        }
                        confirm_attempts += 1;
                        if command_still_in_prompt(&agent.agent, &plain_after, text) {
                            if enter_retried {
                                bail!(
                                    "command {:?} remained unsubmitted in pane {} ({}) prompt after retry",
                                    text,
                                    agent.pane,
                                    agent.agent
                                );
                            }
                            press_key("C-m").with_context(|| {
                                format!(
                                    "resubmitting {:?} in pane {} after it stayed in prompt",
                                    text, agent.pane
                                )
                            })?;
                            commands_sent.push("C-m".to_owned());
                            enter_retried = true;
                            sleep_ms(COMMAND_SETTLE_DELAY_MS);
                            let retry_after = capture().with_context(|| {
                                format!(
                                    "verifying resubmitted command {:?} in pane {}",
                                    text, agent.pane
                                )
                            })?;
                            plain_after = strip_ansi_escapes(&retry_after);
                            if command_still_in_prompt(&agent.agent, &plain_after, text) {
                                bail!(
                                    "command {:?} remained unsubmitted in pane {} ({}) prompt after retry",
                                    text,
                                    agent.pane,
                                    agent.agent
                                );
                            }
                        }
                        if agent.agent == "agent"
                            && plain_after.to_ascii_lowercase().contains("(no matches)")
                        {
                            dismiss_picker_with_escape(
                                &agent.pane,
                                &mut commands_sent,
                                &mut capture,
                                &mut press_key,
                                &mut sleep_ms,
                            )?;
                            bail!(
                                "model command {:?} had no matches in pane {} (agent); dismissed picker",
                                text,
                                agent.pane
                            );
                        }
                        if let Some(err_line) =
                            detect_new_switch_error(&plain_before_cmd, &plain_after)
                        {
                            bail!(
                                "command {:?} rejected by {} in pane {}: {}",
                                text,
                                agent.agent,
                                agent.pane,
                                err_line
                            );
                        }
                        if has_pending_confirm && is_model_picker_open(&plain_after) {
                            last_plain = plain_after;
                            break;
                        }
                        let check = confirm_switch_on_screen(
                            &agent.agent,
                            &plain_before_cmd,
                            &plain_after,
                            step_target,
                        );
                        last_observed = check.observed;
                        last_plain = plain_after;
                        if check.confirmed {
                            step_confirmed = true;
                            break;
                        }
                    }
                    plain_before_cmd = last_plain;
                    if step_confirmed && has_pending_confirm {
                        model_confirmed = true;
                    }
                    if !step_confirmed && !has_pending_confirm {
                        return Err(unconfirmed_error(
                            agent,
                            step_target,
                            &commands_sent,
                            &last_observed,
                        ));
                    }
                }
            }
            SwitchModelStepKind::ConfirmIfPicker { required } => {
                let target = ConfirmTarget {
                    model: plan.expected_model.as_deref(),
                    effort: None,
                    resolved_label: plan.resolved_label.as_deref(),
                };
                if model_confirmed && !is_model_picker_open(&plain_before_cmd) {
                    continue;
                }
                let attempts = if *required {
                    PICKER_WAIT_ATTEMPTS
                } else {
                    OPTIONAL_PICKER_WAIT_ATTEMPTS
                };
                let mut opened = false;
                let mut last_plain = plain_before_cmd.clone();
                let mut last_observed = "no status change".to_owned();
                for _ in 0..attempts {
                    sleep_ms(step.delay_before_ms);
                    let after = capture().with_context(|| {
                        format!(
                            "checking picker state in pane {} after sending {:?}",
                            agent.pane, commands_sent
                        )
                    })?;
                    last_plain = strip_ansi_escapes(&after);
                    if is_model_picker_open(&last_plain) {
                        opened = true;
                        break;
                    }
                    if !*required {
                        if let Some(err_line) =
                            detect_new_switch_error(&plain_before_cmd, &last_plain)
                        {
                            bail!(
                                "model switch rejected by {} in pane {}: {}",
                                agent.agent,
                                agent.pane,
                                err_line
                            );
                        }
                        if agent.agent == "agent"
                            && last_plain.to_ascii_lowercase().contains("(no matches)")
                        {
                            dismiss_picker_with_escape(
                                &agent.pane,
                                &mut commands_sent,
                                &mut capture,
                                &mut press_key,
                                &mut sleep_ms,
                            )?;
                            bail!(
                                "model picker had no matches in pane {} (agent); dismissed picker",
                                agent.pane
                            );
                        }
                        let check = confirm_switch_on_screen(
                            &agent.agent,
                            &plain_before_cmd,
                            &last_plain,
                            target,
                        );
                        last_observed = check.observed;
                        if check.confirmed {
                            model_confirmed = true;
                            plain_before_cmd = last_plain.clone();
                            break;
                        }
                    }
                }
                if model_confirmed {
                    continue;
                }
                if opened {
                    if agent.agent == "agent"
                        && last_plain.to_ascii_lowercase().contains("(no matches)")
                    {
                        dismiss_picker_with_escape(
                            &agent.pane,
                            &mut commands_sent,
                            &mut capture,
                            &mut press_key,
                            &mut sleep_ms,
                        )?;
                        bail!(
                            "model picker had no matches in pane {} (agent); dismissed picker",
                            agent.pane
                        );
                    }
                    press_key("C-m").with_context(|| {
                        format!(
                            "confirming picker selection in pane {} after sending {:?}",
                            agent.pane, commands_sent
                        )
                    })?;
                    commands_sent.push("C-m".to_owned());
                    let mut confirmed = false;
                    for attempt in 0..PICKER_CONFIRM_POLL_ATTEMPTS {
                        sleep_ms(COMMAND_SETTLE_DELAY_MS);
                        let after = capture().with_context(|| {
                            format!(
                                "verifying picker closed in pane {} after sending {:?}",
                                agent.pane, commands_sent
                            )
                        })?;
                        let plain_after = strip_ansi_escapes(&after);
                        if is_model_picker_open(&plain_after) {
                            if attempt + 1 == PICKER_CONFIRM_POLL_ATTEMPTS {
                                dismiss_picker_with_escape(
                                    &agent.pane,
                                    &mut commands_sent,
                                    &mut capture,
                                    &mut press_key,
                                    &mut sleep_ms,
                                )?;
                                bail!(
                                    "model picker did not close in pane {} ({}); dismissed open picker",
                                    agent.pane,
                                    agent.agent
                                );
                            }
                            continue;
                        }
                        if let Some(err_line) =
                            detect_new_switch_error(&plain_before_cmd, &plain_after)
                        {
                            bail!(
                                "picker selection rejected by {} in pane {}: {}",
                                agent.agent,
                                agent.pane,
                                err_line
                            );
                        }
                        let check = confirm_switch_on_screen(
                            &agent.agent,
                            &plain_before_cmd,
                            &plain_after,
                            target,
                        );
                        last_observed = check.observed;
                        last_plain = plain_after;
                        if check.confirmed {
                            confirmed = true;
                            break;
                        }
                    }
                    plain_before_cmd = last_plain;
                    if !confirmed {
                        return Err(unconfirmed_error(
                            agent,
                            target,
                            &commands_sent,
                            &last_observed,
                        ));
                    }
                    model_confirmed = true;
                } else if *required {
                    bail!(
                        "model picker did not appear in pane {} ({}) after sending {:?}",
                        agent.pane,
                        agent.agent,
                        commands_sent
                    );
                } else {
                    return Err(unconfirmed_error(
                        agent,
                        target,
                        &commands_sent,
                        &last_observed,
                    ));
                }
            }
            SwitchModelStepKind::FilterPicker {
                requested,
                filter,
                provider,
            } => {
                let mut opened = false;
                for _ in 0..PICKER_WAIT_ATTEMPTS {
                    sleep_ms(step.delay_before_ms);
                    let after = capture().with_context(|| {
                        format!(
                            "verifying model picker in pane {} after sending {:?}",
                            agent.pane, commands_sent
                        )
                    })?;
                    if is_model_picker_open(&strip_ansi_escapes(&after)) {
                        opened = true;
                        break;
                    }
                }
                if !opened {
                    bail!(
                        "model picker did not appear in pane {} ({}) after sending {:?}; refusing to type filter text",
                        agent.pane,
                        agent.agent,
                        commands_sent
                    );
                }
                type_text(filter).with_context(|| {
                    format!(
                        "typing filter {:?} into pane {} after sending {:?}",
                        filter, agent.pane, commands_sent
                    )
                })?;
                commands_sent.push(filter.clone());
                sleep_ms(COMMAND_SETTLE_DELAY_MS);
                let filtered = capture().with_context(|| {
                    format!(
                        "inspecting filtered picker in pane {} after typing {:?}",
                        agent.pane, filter
                    )
                })?;
                let plain_filtered = strip_ansi_escapes(&filtered);
                let matched = match agent.agent.as_str() {
                    "opencode" => {
                        opencode_picker_has_match(&plain_filtered, filter, provider.as_deref())
                    }
                    "droid" => droid_picker_has_match(&plain_filtered, filter),
                    _ => !plain_filtered.to_ascii_lowercase().contains("(no matches)"),
                };
                if !matched {
                    dismiss_picker_with_escape(
                        &agent.pane,
                        &mut commands_sent,
                        &mut capture,
                        &mut press_key,
                        &mut sleep_ms,
                    )?;
                    bail!(
                        "model {:?} (filter {:?}) had no matching entry in pane {} ({}); dismissed open picker",
                        requested,
                        filter,
                        agent.pane,
                        agent.agent
                    );
                }
                if agent.agent == "droid" {
                    press_key("Down").with_context(|| {
                        format!(
                            "focusing droid model list in pane {} after typing {:?}",
                            agent.pane, filter
                        )
                    })?;
                    commands_sent.push("Down".to_owned());
                    sleep_ms(DROID_FOCUS_DELAY_MS);
                }
                press_key("C-m").with_context(|| {
                    format!(
                        "confirming filtered model {:?} in pane {}",
                        filter, agent.pane
                    )
                })?;
                commands_sent.push("C-m".to_owned());
                let target = ConfirmTarget {
                    model: plan.expected_model.as_deref().or(Some(requested.as_str())),
                    effort: None,
                    resolved_label: plan.resolved_label.as_deref(),
                };
                let mut droid_effort_confirmed = false;
                let mut confirmed = false;
                let mut last_plain = plain_before_cmd.clone();
                let mut last_observed = "no status change".to_owned();
                for attempt in 0..PICKER_CONFIRM_POLL_ATTEMPTS {
                    sleep_ms(COMMAND_SETTLE_DELAY_MS);
                    let after = capture().with_context(|| {
                        format!(
                            "verifying picker closed in pane {} after selecting {:?}",
                            agent.pane, filter
                        )
                    })?;
                    let mut plain_after = strip_ansi_escapes(&after);
                    if agent.agent == "droid"
                        && !droid_effort_confirmed
                        && is_droid_effort_picker_open(&plain_after)
                    {
                        press_key("C-m").with_context(|| {
                            format!(
                                "confirming droid reasoning effort in pane {} after selecting {:?}",
                                agent.pane, filter
                            )
                        })?;
                        commands_sent.push("C-m".to_owned());
                        droid_effort_confirmed = true;
                        sleep_ms(COMMAND_SETTLE_DELAY_MS);
                        let post_effort = capture().with_context(|| {
                            format!(
                                "verifying droid effort picker closed in pane {}",
                                agent.pane
                            )
                        })?;
                        plain_after = strip_ansi_escapes(&post_effort);
                    }
                    if agent.agent == "opencode" && is_opencode_effort_picker_open(&plain_after) {
                        last_plain = plain_after;
                        confirmed = true;
                        break;
                    }
                    let still_open = if agent.agent == "opencode" {
                        is_model_picker_open(&plain_after)
                    } else {
                        is_any_picker_open(&plain_after)
                    };
                    if still_open {
                        if attempt + 1 == PICKER_CONFIRM_POLL_ATTEMPTS {
                            dismiss_picker_with_escape(
                                &agent.pane,
                                &mut commands_sent,
                                &mut capture,
                                &mut press_key,
                                &mut sleep_ms,
                            )?;
                            bail!(
                                "model {:?} (filter {:?}) did not close picker in pane {} ({}); dismissed open picker",
                                requested,
                                filter,
                                agent.pane,
                                agent.agent
                            );
                        }
                        continue;
                    }
                    if let Some(err_line) =
                        detect_new_switch_error(&plain_before_cmd, &plain_after)
                    {
                        bail!(
                            "model {:?} rejected by {} in pane {}: {}",
                            requested,
                            agent.agent,
                            agent.pane,
                            err_line
                        );
                    }
                    if agent.agent == "opencode" {
                        last_plain = plain_after;
                        confirmed = true;
                        break;
                    }
                    let check = confirm_switch_on_screen(
                        &agent.agent,
                        &plain_before_cmd,
                        &plain_after,
                        target,
                    );
                    last_observed = check.observed;
                    last_plain = plain_after;
                    if check.confirmed {
                        confirmed = true;
                        break;
                    }
                }
                if agent.agent != "opencode" {
                    plain_before_cmd = last_plain;
                }
                if !confirmed {
                    return Err(unconfirmed_error(
                        agent,
                        target,
                        &commands_sent,
                        &last_observed,
                    ));
                }
            }
            SwitchModelStepKind::OpenCodeEffortPicker(effort) => {
                let target = ConfirmTarget {
                    model: plan.expected_model.as_deref(),
                    effort: effort.as_deref(),
                    resolved_label: plan.resolved_label.as_deref(),
                };
                let mut opened = false;
                for _ in 0..OPTIONAL_PICKER_WAIT_ATTEMPTS {
                    sleep_ms(step.delay_before_ms);
                    let after = capture().with_context(|| {
                        format!(
                            "checking effort sub-picker in pane {} after sending {:?}",
                            agent.pane, commands_sent
                        )
                    })?;
                    if is_opencode_effort_picker_open(&strip_ansi_escapes(&after)) {
                        opened = true;
                        break;
                    }
                }
                if opened {
                    match effort.as_deref() {
                        Some(level) => {
                            deliver_step(level).with_context(|| {
                                format!(
                                    "selecting effort {:?} in pane {} after sending {:?}",
                                    level, agent.pane, commands_sent
                                )
                            })?;
                            commands_sent.push(level.to_owned());
                        }
                        None => {
                            press_key("C-m").with_context(|| {
                                format!(
                                    "confirming default effort in pane {} after sending {:?}",
                                    agent.pane, commands_sent
                                )
                            })?;
                            commands_sent.push("C-m".to_owned());
                        }
                    }
                    let mut confirmed = false;
                    let mut last_plain = plain_before_cmd.clone();
                    let mut last_observed = "no status change".to_owned();
                    for attempt in 0..PICKER_CONFIRM_POLL_ATTEMPTS {
                        sleep_ms(COMMAND_SETTLE_DELAY_MS);
                        let after = capture().with_context(|| {
                            format!(
                                "verifying effort picker closed in pane {} after sending {:?}",
                                agent.pane, commands_sent
                            )
                        })?;
                        let plain_after = strip_ansi_escapes(&after);
                        if is_opencode_effort_picker_open(&plain_after) {
                            if attempt + 1 == PICKER_CONFIRM_POLL_ATTEMPTS {
                                press_key("Escape").with_context(|| {
                                    format!(
                                        "dismissing effort picker in pane {} after sending {:?}",
                                        agent.pane, commands_sent
                                    )
                                })?;
                                commands_sent.push("Escape".to_owned());
                                bail!(
                                    "effort {:?} did not close effort picker in pane {} ({}); dismissed open picker",
                                    effort,
                                    agent.pane,
                                    agent.agent
                                );
                            }
                            continue;
                        }
                        if let Some(err_line) =
                            detect_new_switch_error(&plain_before_cmd, &plain_after)
                        {
                            bail!(
                                "effort {:?} rejected by {} in pane {}: {}",
                                effort,
                                agent.agent,
                                agent.pane,
                                err_line
                            );
                        }
                        let check = confirm_switch_on_screen(
                            "opencode",
                            &plain_before_cmd,
                            &plain_after,
                            target,
                        );
                        last_observed = check.observed;
                        last_plain = plain_after;
                        if check.confirmed {
                            confirmed = true;
                            break;
                        }
                    }
                    plain_before_cmd = last_plain;
                    if !confirmed {
                        return Err(unconfirmed_error(
                            agent,
                            target,
                            &commands_sent,
                            &last_observed,
                        ));
                    }
                } else if effort.is_some() {
                    let after = capture().with_context(|| {
                        format!(
                            "checking opencode status in pane {} after effort picker did not appear",
                            agent.pane
                        )
                    })?;
                    let plain_after = strip_ansi_escapes(&after);
                    if let Some(err_line) =
                        detect_new_switch_error(&plain_before_cmd, &plain_after)
                    {
                        bail!(
                            "effort {:?} rejected by {} in pane {}: {}",
                            effort,
                            agent.agent,
                            agent.pane,
                            err_line
                        );
                    }
                    if confirm_switch_on_screen("opencode", &plain_before_cmd, &plain_after, target)
                        .confirmed
                    {
                        plain_before_cmd = plain_after;
                        continue;
                    }
                    bail!(
                        "effort sub-picker did not appear in pane {} ({}) after sending {:?}",
                        agent.pane,
                        agent.agent,
                        commands_sent
                    );
                } else {
                    let mut confirmed = false;
                    let mut last_observed = "no status change".to_owned();
                    let mut last_plain = plain_before_cmd.clone();
                    for attempt in 0..=PICKER_CONFIRM_POLL_ATTEMPTS {
                        if attempt > 0 {
                            sleep_ms(COMMAND_SETTLE_DELAY_MS);
                        }
                        let after = capture().with_context(|| {
                            format!(
                                "confirming opencode model in pane {} after sending {:?}",
                                agent.pane, commands_sent
                            )
                        })?;
                        let plain_after = strip_ansi_escapes(&after);
                        if let Some(err_line) =
                            detect_new_switch_error(&plain_before_cmd, &plain_after)
                        {
                            bail!(
                                "model switch rejected by opencode in pane {}: {}",
                                agent.pane,
                                err_line
                            );
                        }
                        let check = confirm_switch_on_screen(
                            "opencode",
                            &plain_before_cmd,
                            &plain_after,
                            target,
                        );
                        last_observed = check.observed;
                        last_plain = plain_after;
                        if check.confirmed {
                            confirmed = true;
                            break;
                        }
                    }
                    plain_before_cmd = last_plain;
                    if !confirmed {
                        return Err(unconfirmed_error(
                            agent,
                            target,
                            &commands_sent,
                            &last_observed,
                        ));
                    }
                }
            }
            SwitchModelStepKind::CycleOmpThinking(level) => {
                if step.delay_before_ms > 0 {
                    sleep_ms(step.delay_before_ms);
                }
                let target_glyph = omp_thinking_glyph(level)?;
                let mut screen = capture().with_context(|| {
                    format!(
                        "capturing pane {} before cycling omp thinking level",
                        agent.pane
                    )
                })?;
                let mut current = parse_omp_status_line_effort(&strip_ansi_escapes(&screen))
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "could not identify omp status bar effort in pane {}; refusing to assume effort {:?}",
                            agent.pane,
                            level
                        )
                    })?;
                if current != target_glyph {
                    let mut matched = false;
                    for _ in 0..OMP_MAX_CYCLE_PRESSES {
                        press_key("BTab").with_context(|| {
                            format!(
                                "cycling omp thinking effort in pane {} after sending {:?}",
                                agent.pane, commands_sent
                            )
                        })?;
                        commands_sent.push("BTab".to_owned());
                        sleep_ms(OMP_CYCLE_DELAY_MS);
                        screen = capture().with_context(|| {
                            format!(
                                "capturing pane {} while cycling omp thinking level",
                                agent.pane
                            )
                        })?;
                        current = parse_omp_status_line_effort(&strip_ansi_escapes(&screen))
                            .ok_or_else(|| {
                                anyhow::anyhow!(
                                    "lost omp status bar effort in pane {} after sending {:?}",
                                    agent.pane,
                                    commands_sent
                                )
                            })?;
                        if current == target_glyph {
                            matched = true;
                            break;
                        }
                    }
                    if !matched {
                        bail!(
                            "omp thinking level {:?} ({}) not available for current model in pane {} after {} BTab presses (last observed {})",
                            level,
                            target_glyph,
                            agent.pane,
                            OMP_MAX_CYCLE_PRESSES,
                            current
                        );
                    }
                }
            }
        }
    }
    Ok(commands_sent)
}

pub fn run_switch_model(options: &SwitchModelOptions) -> Result<SwitchModelResult> {
    let host = options
        .host
        .as_deref()
        .filter(|host| *host != "local")
        .unwrap_or("local");
    let agents = scan_host(host, GitMode::Off)?;
    let agent = resolve_agent(&agents, options.target.as_deref(), options.session.as_deref())?;
    let plan = resolve_switch_plan_with_home(
        &agent.agent,
        options.model.as_deref(),
        options.effort.as_deref(),
        current_home_dir().as_deref(),
    )?;

    let _switch_lock = acquire_pane_switch_lock(host, &agent.pane)?;
    verify_pane_agent(host, &agent.pane, &agent.agent)?;
    leave_copy_mode(host, &agent.pane);
    let commands_sent = execute_switch_model_plan(
        agent,
        &plan,
        || capture_on_checked(host, &agent.pane),
        |text| {
            deliver_command(host, &agent.pane, text, || {
                verify_pane_agent(host, &agent.pane, &agent.agent)
            })
        },
        |text| {
            verify_pane_agent(host, &agent.pane, &agent.agent)?;
            send_literal(host, &agent.pane, text)
        },
        |key| {
            verify_pane_agent(host, &agent.pane, &agent.agent)?;
            send_key(host, &agent.pane, key)
        },
        |ms| std::thread::sleep(std::time::Duration::from_millis(ms)),
    )?;

    Ok(SwitchModelResult {
        ok: true,
        host: host.to_owned(),
        session: agent.session.clone(),
        window: agent.window.clone(),
        pane: agent.pane.clone(),
        target: agent.target.clone(),
        agent: agent.agent.clone(),
        model: options.model.clone(),
        effort: options.effort.clone(),
        method: plan.method.to_owned(),
        commands_sent,
    })
}

pub fn run_list(options: &ListOptions) -> Result<()> {
    let mode = if options.diff {
        GitMode::Diff
    } else {
        GitMode::Status
    };
    let scan = collect_agents(&options.hosts, mode);
    if options.json {
        for agent in &scan.agents {
            println!("{}", serde_json::to_string(agent)?);
        }
    } else if scan.agents.is_empty() {
        println!("no live agents");
    } else {
        print!("{}", format_table(&scan.agents, use_color()));
        if options.diff {
            print_diffs(&scan.agents);
        }
    }
    if scan.failed {
        bail!("one or more hosts failed");
    }
    Ok(())
}

pub fn run_attach(options: &AttachOptions) -> Result<()> {
    let scan = collect_agents(&options.hosts, GitMode::Status);
    if scan.agents.is_empty() {
        if scan.failed {
            bail!("one or more hosts failed");
        }
        bail!("no live agents");
    }
    if options.all {
        return attach_all(&scan.agents);
    }
    if let Some(target) = options.target.as_deref() {
        let agent = resolve_agent(&scan.agents, Some(target), None)?;
        attach_agent(agent)
    } else {
        pick_and_attach(&scan.agents, &options.query)
    }
}

pub fn run_watch(options: &WatchOptions) -> Result<()> {
    let interval = options.interval.max(1);
    let tty = io::stdout().is_terminal();
    let mode = if options.no_git {
        GitMode::Off
    } else {
        GitMode::Status
    };
    loop {
        let scan = collect_agents(&options.hosts, mode);
        let frame = render_watch_frame(
            &options.label,
            &scan.agents,
            interval,
            &scan.failed_hosts,
            use_color(),
        );
        if tty {
            print!("\x1b[2J\x1b[H");
        }
        print!("{frame}");
        if !tty {
            println!("---");
        }
        let _ = io::stdout().flush();
        std::thread::sleep(std::time::Duration::from_secs(interval));
    }
}

fn render_watch_frame(
    label: &str,
    agents: &[LiveAgent],
    interval: u64,
    failed_hosts: &[String],
    color: bool,
) -> String {
    let mut out = format_summary(label, agents, interval, failed_hosts, color);
    out.push('\n');
    if agents.is_empty() {
        out.push_str("no live agents\n");
    } else {
        out.push_str(&format_table(agents, color));
    }
    out
}

pub fn run_send(options: &SendOptions) -> Result<()> {
    let host = options
        .host
        .as_deref()
        .filter(|host| *host != "local")
        .unwrap_or("local");
    let agents = scan_host(host, GitMode::Off)?;
    let agent = resolve_agent(&agents, options.target.as_deref(), options.session.as_deref())?;
    deliver(
        host,
        &agent.pane,
        options.message.as_bytes(),
        options.submit,
    )
}

pub fn run_keep(options: &KeepOptions) -> Result<()> {
    let interval = options.interval.max(1);
    let max_ticks = options.max_ticks.or_else(keep_max_ticks_from_env);
    let mut ticks = 0u64;
    loop {
        keep_once(options)?;
        ticks += 1;
        if max_ticks.is_some_and(|max| ticks >= max) {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_secs(interval));
    }
}

fn keep_max_ticks_from_env() -> Option<u64> {
    env::var("AL_SUPERVISE_MAX_TICKS")
        .ok()
        .and_then(|value| value.parse().ok())
        .filter(|ticks: &u64| *ticks > 0)
}

fn nonempty_selector(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn has_keep_selector(options: &KeepOptions) -> bool {
    nonempty_selector(options.target.as_deref()).is_some()
        || nonempty_selector(options.session.as_deref()).is_some()
}

fn keep_once(options: &KeepOptions) -> Result<()> {
    let hosts = if options.hosts.is_empty() {
        vec!["local".to_owned()]
    } else {
        options.hosts.clone()
    };
    let mut scanned = false;
    let mut any = false;
    let mut scan_error: Option<String> = None;
    let mut resolve_error: Option<String> = None;
    for host in &hosts {
        let host = if host == "local" { "local" } else { host.as_str() };
        let agents = match scan_host(host, GitMode::Off) {
            Ok(agents) => agents,
            Err(error) => {
                println!("al supervise  keep  scan {host}  {error}");
                scan_error.get_or_insert_with(|| format!("scan {host}: {error}"));
                continue;
            }
        };
        scanned = true;
        let selected = match resolve_keep_agents(
            &agents,
            options.target.as_deref(),
            options.session.as_deref(),
        ) {
            Ok(selected) => selected,
            Err(error) => {
                println!("al supervise  keep  {host}  {error}");
                resolve_error.get_or_insert_with(|| format!("{host}: {error}"));
                continue;
            }
        };
        any |= !selected.is_empty();
        for agent in selected {
            if let Err(error) = keep_agent(host, agent, &options.message) {
                println!(
                    "al supervise  keep {}  {} error  {error}",
                    agent.session, agent.pane
                );
            }
        }
    }
    keep_outcome(options, scanned, any, resolve_error.or(scan_error))
}

fn keep_outcome(
    options: &KeepOptions,
    scanned: bool,
    any: bool,
    first_error: Option<String>,
) -> Result<()> {
    if !any && has_keep_selector(options) {
        let detail = first_error.unwrap_or_else(|| "no live agents".to_owned());
        bail!("selection matched no live agent ({detail})");
    }
    if scanned && !any {
        println!("al supervise  keep  no live agents");
    }
    Ok(())
}

fn keep_agent(host: &str, agent: &LiveAgent, message: &str) -> Result<()> {
    let screen = capture_on(host, &agent.pane);
    if screen.trim().is_empty() {
        println!(
            "al supervise  keep {}  {} {}  skip empty capture",
            agent.session,
            agent.pane,
            agent.state.as_str()
        );
        return Ok(());
    }
    let action = keep_action(agent.state, &screen);
    println!(
        "al supervise  keep {}  {} {}  {}",
        agent.session,
        agent.pane,
        agent.state.as_str(),
        action.as_str()
    );
    if action != KeepAction::Nudge {
        return Ok(());
    }
    leave_copy_mode(host, &agent.pane);
    if keep_composer_dirty(&screen, message) {
        send_key(host, &agent.pane, "C-u")?;
    }
    deliver(host, &agent.pane, message.as_bytes(), true)?;
    for attempt in 1..=KEEP_SUBMIT_RETRIES {
        std::thread::sleep(std::time::Duration::from_millis(KEEP_SUBMIT_WAIT_MS));
        let after = capture_on(host, &agent.pane);
        if keep_submit_landed(&after, message) {
            println!(
                "al supervise  keep {}  {} submitted",
                agent.session, agent.pane
            );
            return Ok(());
        }
        if attempt < KEEP_SUBMIT_RETRIES {
            send_key(host, &agent.pane, "C-m")?;
        }
    }
    println!(
        "al supervise  keep {}  {} submit unconfirmed",
        agent.session, agent.pane
    );
    Ok(())
}

fn keep_action(_state: AgentState, screen: &str) -> KeepAction {
    if is_picker(&last_nonempty(screen, STRUCT_LINES)) {
        return KeepAction::SkipPicker;
    }
    let footer = last_nonempty(screen, KEEP_FOOTER_LINES);
    let words = last_nonempty(screen, WORD_LINES);
    if is_working_now(&footer, &words) {
        return KeepAction::SkipWorking;
    }
    if is_asking(screen) {
        return KeepAction::SkipAsking;
    }
    KeepAction::Nudge
}

fn composer_has_unknown_paste(text: &str) -> bool {
    text.contains("[Pasted text")
}

fn is_composer_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    let folded = trimmed.to_ascii_lowercase();
    trimmed.starts_with('→')
        || trimmed.contains("[Pasted text")
        || folded.contains("add a follow-up")
        || folded.contains("add a followup")
}

fn composer_text(screen: &str) -> String {
    last_nonempty_lines(screen, STRUCT_LINES)
        .into_iter()
        .skip_while(|line| !is_composer_line(line))
        .collect::<Vec<_>>()
        .join("\n")
}

fn keep_composer_dirty(screen: &str, message: &str) -> bool {
    let composer = composer_text(screen);
    composer_has_unknown_paste(&composer)
        || (!message.is_empty() && composer.contains(message))
}

fn keep_still_unsent(screen: &str, message: &str) -> bool {
    keep_composer_dirty(screen, message)
}

fn keep_submit_landed(screen: &str, message: &str) -> bool {
    !keep_still_unsent(screen, message)
}

fn capture_on(host: &str, pane: &str) -> String {
    match tmux_on(
        host,
        &[
            "capture-pane",
            "-p",
            "-J",
            "-S",
            "-30",
            "-E",
            "-",
            "-t",
            pane,
        ],
    ) {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).into_owned()
        }
        _ => String::new(),
    }
}

fn leave_copy_mode(host: &str, pane: &str) {
    let _ = tmux_on(host, &["send-keys", "-t", pane, "-X", "cancel"]);
}

fn send_key(host: &str, pane: &str, key: &str) -> Result<()> {
    send_keys(host, pane, &[key])
}

fn send_keys(host: &str, pane: &str, keys: &[&str]) -> Result<()> {
    let mut args = vec!["send-keys", "-t", pane];
    args.extend(keys.iter().copied());
    let sent = tmux_on(host, &args)?;
    if sent.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&sent.stderr);
    if stderr.contains("not in a mode") {
        leave_copy_mode(host, pane);
        let retry = tmux_on(host, &args)?;
        if retry.status.success() {
            return Ok(());
        }
        bail!(
            "tmux send-keys {} failed: {}",
            keys.join(" "),
            String::from_utf8_lossy(&retry.stderr)
        );
    }
    bail!("tmux send-keys {} failed: {}", keys.join(" "), stderr.trim());
}

pub fn run_diff(options: &DiffOptions) -> Result<()> {
    let host = options
        .host
        .as_deref()
        .filter(|host| *host != "local")
        .unwrap_or("local");
    let agents = scan_host(host, GitMode::Diff)?;
    let agent = resolve_agent(&agents, options.target.as_deref(), options.session.as_deref())?;
    let cwd = if agent.cwd.is_empty() {
        "-"
    } else {
        agent.cwd.as_str()
    };
    if agent.diff_summary.is_empty() {
        println!("== {} {cwd} ==", agent.host);
    } else {
        println!("== {} {cwd} {} ==", agent.host, agent.diff_summary);
    }
    match agent
        .diff
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        Some(diff) => println!("{diff}"),
        None if agent.diff_summary == "-" => {
            bail!("not a git worktree: {cwd}")
        }
        None if agent.diff_summary.is_empty() => {}
        None => println!("(no textual diff)"),
    }
    Ok(())
}

struct HostScan {
    agents: Vec<LiveAgent>,
    failed: bool,
    failed_hosts: Vec<String>,
}

fn collect_agents(hosts: &[String], mode: GitMode) -> HostScan {
    if hosts.is_empty() {
        return match scan_host("local", mode) {
            Ok(agents) => HostScan {
                agents,
                failed: false,
                failed_hosts: Vec::new(),
            },
            Err(error) => {
                eprintln!("al: scan failed for host \"local\": {error}");
                HostScan {
                    agents: Vec::new(),
                    failed: true,
                    failed_hosts: vec!["local".to_owned()],
                }
            }
        };
    }
    if hosts.len() == 1 {
        let host = &hosts[0];
        return match scan_host(host, mode) {
            Ok(agents) => HostScan {
                agents,
                failed: false,
                failed_hosts: Vec::new(),
            },
            Err(error) => {
                eprintln!("al: scan failed for host {host:?}: {error}");
                HostScan {
                    agents: Vec::new(),
                    failed: true,
                    failed_hosts: vec![host.clone()],
                }
            }
        };
    }

    let mut agents = Vec::new();
    let mut failed_hosts = Vec::new();
    std::thread::scope(|scope| {
        let handles: Vec<_> = hosts
            .iter()
            .map(|host| {
                scope.spawn(|| match scan_host(host, mode) {
                    Ok(rows) => Ok(rows),
                    Err(error) => Err((host.clone(), error)),
                })
            })
            .collect();
        for handle in handles {
            match handle.join().expect("host scan thread") {
                Ok(rows) => agents.extend(rows),
                Err((host, error)) => {
                    eprintln!("al: scan failed for host {host:?}: {error}");
                    failed_hosts.push(host);
                }
            }
        }
    });
    HostScan {
        agents,
        failed: !failed_hosts.is_empty(),
        failed_hosts,
    }
}

fn scan_host(host: &str, mode: GitMode) -> Result<Vec<LiveAgent>> {
    let mut snapshot = if host == "local" {
        collect_local_snapshot()
    } else {
        collect_remote_snapshot(host, mode)?
    };
    let mut agents = agents_from_snapshot(host, &snapshot);
    if host == "local" && mode.want_status() {
        snapshot.gits = local_gits_for(&agents, mode.want_diff());
    }
    attach_git(&mut agents, &snapshot, mode);
    Ok(agents)
}

fn collect_local_snapshot() -> Snapshot {
    let mut snapshot = Snapshot {
        panes: list_panes().unwrap_or_default(),
        processes: list_processes().unwrap_or_default(),
        ..Snapshot::default()
    };
    let mut pids: Vec<i32> = snapshot.panes.iter().map(|pane| pane.pid).collect();
    for pane in &snapshot.panes {
        for process in foreground_job(pane.pid, &snapshot.processes) {
            pids.push(process.pid);
        }
    }
    pids.sort_unstable();
    pids.dedup();
    for pid in pids {
        if let Some(cwd) = process_cwd(pid) {
            snapshot.proc_cwds.insert(pid, cwd);
        }
    }
    for pane in &snapshot.panes {
        snapshot
            .captures
            .insert(pane.pane_id.clone(), capture_pane(&pane.pane_id));
    }
    snapshot
}

fn collect_remote_snapshot(host: &str, mode: GitMode) -> Result<Snapshot> {
    let output = crate::remote::spawn_with(
        host,
        &["sh", "-s", "--", mode.remote_arg()],
        false,
        |command| {
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
        },
    )
    .and_then(|mut child| {
        if let Some(stdin) = child.stdin.as_mut() {
            stdin.write_all(REMOTE_DUMP_SCRIPT.as_bytes())?;
        }
        child.wait_with_output()
    })
    .with_context(|| {
        format!(
            "could not run {} to {host}",
            crate::remote::preferred_for(host).as_str()
        )
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "{} {host} exited with {}{}",
            crate::remote::preferred_for(host).as_str(),
            output.status,
            if stderr.trim().is_empty() {
                String::new()
            } else {
                format!(": {}", stderr.trim())
            }
        );
    }
    parse_snapshot(&String::from_utf8_lossy(&output.stdout))
}

fn agents_from_snapshot(host: &str, snapshot: &Snapshot) -> Vec<LiveAgent> {
    let now = unix_now();
    let _lock = PANE_MEMORY_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut memory = load_memory();
    let mut agents = Vec::new();
    for pane in &snapshot.panes {
        let job = foreground_job(pane.pid, &snapshot.processes);
        let Some(agent) = identify_agent(&job, group_leader(&job)) else {
            continue;
        };
        let capture = snapshot
            .captures
            .get(&pane.pane_id)
            .cloned()
            .unwrap_or_default();
        let key = format!("{host}:{}", pane.pane_id);
        let hash = content_hash(&pane_activity_key(&capture, &pane.title));
        let previous = memory.get(&key).cloned().unwrap_or_default();
        let changed = previous.hash != 0 && previous.hash != hash;
        let changed_at = if previous.hash == 0 || changed {
            now
        } else {
            previous.changed_at
        };
        memory.insert(key, PaneMemory { hash, changed_at });
        let cwd = agent_cwd(pane, &job, &snapshot.proc_cwds);
        let state = classify_screen(&capture, &pane.title, changed);
        agents.push(LiveAgent {
            host: host.to_owned(),
            session: pane.session.clone(),
            window: pane.window.clone(),
            pane: pane.pane_id.clone(),
            target: format!("{}:{}.{}", pane.session, pane.window_index, pane.pane_index),
            cwd,
            agent,
            branch: String::new(),
            diff_summary: "-".to_owned(),
            diff: None,
            state,
            idle_secs: idle_since(now, pane.activity),
            snippet: snippet(&capture),
        });
    }
    save_memory(&memory);
    agents.sort_by(|left, right| {
        left.state
            .cmp(&right.state)
            .then_with(|| left.cwd.cmp(&right.cwd))
            .then_with(|| left.agent.cmp(&right.agent))
            .then_with(|| left.pane.cmp(&right.pane))
    });
    agents
}

fn agent_cwd(pane: &Pane, job: &[Process], proc_cwds: &HashMap<i32, String>) -> String {
    for process in job {
        if identify_process(process).is_some() {
            if let Some(cwd) = proc_cwds.get(&process.pid) {
                if !cwd.is_empty() {
                    return cwd.clone();
                }
            }
        }
    }
    proc_cwds
        .get(&pane.pid)
        .filter(|cwd| !cwd.is_empty())
        .cloned()
        .unwrap_or_else(|| pane.cwd.clone())
}

fn attach_git(agents: &mut [LiveAgent], snapshot: &Snapshot, mode: GitMode) {
    if !mode.want_status() {
        for agent in agents {
            agent.branch.clear();
            agent.diff_summary.clear();
            agent.diff = None;
        }
        return;
    }
    let pane_cwd: HashMap<&str, &str> = snapshot
        .panes
        .iter()
        .map(|pane| (pane.pane_id.as_str(), pane.cwd.as_str()))
        .collect();
    for agent in agents {
        let git = snapshot.gits.get(&agent.cwd).or_else(|| {
            pane_cwd
                .get(agent.pane.as_str())
                .and_then(|cwd| snapshot.gits.get(*cwd))
        });
        let Some(git) = git else {
            continue;
        };
        agent.branch = git.branch.clone();
        agent.diff_summary = git.summary();
        if mode.want_diff() {
            agent.diff = git.diff.clone();
        }
    }
}

fn local_gits_for(agents: &[LiveAgent], want_diff: bool) -> HashMap<String, GitInfo> {
    let mut gits = HashMap::new();
    for agent in agents {
        if agent.cwd.is_empty() || gits.contains_key(&agent.cwd) {
            continue;
        }
        gits.insert(agent.cwd.clone(), inspect_git(&agent.cwd, want_diff));
    }
    gits
}

fn inspect_git(cwd: &str, want_diff: bool) -> GitInfo {
    if cwd.is_empty() {
        return GitInfo::default();
    }
    let Ok(inside) = git_stdout(cwd, &["rev-parse", "--is-inside-work-tree"]) else {
        return GitInfo::default();
    };
    if inside.trim() != "true" {
        return GitInfo::default();
    }
    let status = git_stdout(cwd, &["status", "--porcelain=v1", "-b"]).unwrap_or_default();
    let stat = git_stdout(cwd, &["diff", "--shortstat", "HEAD"]).unwrap_or_default();
    let mut body = status;
    body.push_str("\n--STAT--\n");
    body.push_str(&stat);
    if want_diff {
        if let Ok(untracked) = git_stdout(cwd, &["ls-files", "--others", "--exclude-standard"]) {
            if !untracked.trim().is_empty() {
                body.push_str("\n--UNTRACKED--\n");
                body.push_str(&untracked);
            }
        }
        let diff = git_stdout(cwd, &["diff", "--no-color", "HEAD"]).unwrap_or_default();
        body.push_str("\n--DIFF--\n");
        body.push_str(&diff);
    }
    parse_git_body(&body)
}

fn git_stdout(cwd: &str, args: &[&str]) -> Result<String> {
    let cwd = if cwd.starts_with('-') {
        format!("./{cwd}")
    } else {
        cwd.to_owned()
    };
    let output = Command::new("git")
        .args(["--no-pager", "-C", &cwd])
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_PREFIX")
        .env_remove("GIT_COMMON_DIR")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .context("could not run git")?;
    if !output.status.success() {
        bail!("git exited {}", output.status);
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum GitPart {
    Status,
    Stat,
    Untracked,
    Diff,
}

fn parse_git_body(body: &str) -> GitInfo {
    if body.trim().is_empty() {
        return GitInfo::default();
    }
    let mut info = GitInfo {
        inside: true,
        ..GitInfo::default()
    };
    let mut part = GitPart::Status;
    let mut status = String::new();
    let mut stat = String::new();
    let mut diff = String::new();
    let mut untracked = String::new();
    for line in body.lines() {
        if part != GitPart::Diff {
            if line == "--STAT--" && part == GitPart::Status {
                part = GitPart::Stat;
                continue;
            }
            if line == "--UNTRACKED--" && part < GitPart::Untracked {
                part = GitPart::Untracked;
                continue;
            }
            if line == "--DIFF--" {
                part = GitPart::Diff;
                continue;
            }
        }
        match part {
            GitPart::Stat => {
                stat.push_str(line);
                stat.push('\n');
            }
            GitPart::Diff => {
                diff.push_str(line);
                diff.push('\n');
            }
            GitPart::Untracked => {
                untracked.push_str(line);
                untracked.push('\n');
            }
            GitPart::Status => {
                status.push_str(line);
                status.push('\n');
            }
        }
    }
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("## ") {
            info.branch = rest
                .split("...")
                .next()
                .unwrap_or(rest)
                .split_whitespace()
                .next()
                .unwrap_or(rest)
                .to_owned();
            continue;
        }
        if line.len() < 2 {
            continue;
        }
        let code = &line[..2];
        if code == "??" {
            info.untracked += 1;
        } else if code != "!!" && !line.trim().is_empty() {
            info.files += 1;
        }
    }
    let (stat_files, insertions, deletions) = parse_shortstat(stat.trim());
    if stat_files > 0 {
        info.files = info.files.max(stat_files);
    }
    info.insertions = insertions;
    info.deletions = deletions;
    if !diff.trim().is_empty() || !untracked.trim().is_empty() {
        let mut text = diff;
        if !untracked.trim().is_empty() {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str("Untracked:\n");
            text.push_str(untracked.trim_end());
            text.push('\n');
        }
        info.diff = Some(text);
    }
    info
}

fn parse_shortstat(text: &str) -> (u32, u32, u32) {
    let mut files = 0;
    let mut insertions = 0;
    let mut deletions = 0;
    for part in text.split(',') {
        let part = part.trim();
        let count = part
            .split_whitespace()
            .next()
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        if part.contains("file") {
            files = count;
        } else if part.contains("insertion") {
            insertions = count;
        } else if part.contains("deletion") {
            deletions = count;
        }
    }
    (files, insertions, deletions)
}

fn scoped_agents<'a>(
    agents: &'a [LiveAgent],
    session: Option<&str>,
) -> Result<Vec<&'a LiveAgent>> {
    match nonempty_selector(session) {
        Some(session) => {
            let scoped: Vec<&LiveAgent> = agents
                .iter()
                .filter(|agent| agent.session == session)
                .collect();
            if scoped.is_empty() {
                bail!("no live agent in tmux session {session:?}");
            }
            Ok(scoped)
        }
        None => Ok(agents.iter().collect()),
    }
}

fn matching_agents<'a>(agents: &[&'a LiveAgent], target: &str) -> Vec<&'a LiveAgent> {
    agents
        .iter()
        .copied()
        .filter(|agent| {
            agent.pane == target
                || agent.target == target
                || agent.agent == target
                || agent.session == target
                || agent.window == target
                || agent.cwd == target
                || short_cwd(&agent.cwd) == target
        })
        .collect()
}

fn names_tmux_session(matches: &[&LiveAgent], target: &str) -> bool {
    !matches.is_empty() && matches.iter().all(|agent| agent.session == target)
}

fn unique_agent<'a>(matches: Vec<&'a LiveAgent>, target: &str) -> Result<&'a LiveAgent> {
    match matches.as_slice() {
        [agent] => Ok(*agent),
        [] => bail!("no live agent matches {target:?}"),
        _ => bail!(
            "ambiguous target {target:?}: {}",
            matches
                .iter()
                .map(|agent| format!("{} {} {}", agent.agent, agent.cwd, agent.pane))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn resolve_agent<'a>(
    agents: &'a [LiveAgent],
    target: Option<&str>,
    session: Option<&str>,
) -> Result<&'a LiveAgent> {
    let scoped = scoped_agents(agents, session)?;
    let Some(target) = nonempty_selector(target) else {
        return attention_agent(&scoped);
    };
    if target == "attention" {
        return attention_agent(&scoped);
    }
    let matches = matching_agents(&scoped, target);
    if names_tmux_session(&matches, target) {
        return attention_agent(&matches).or_else(|_| {
            matches
                .first()
                .copied()
                .ok_or_else(|| anyhow::anyhow!("no live agent matches {target:?}"))
        });
    }
    unique_agent(matches, target)
}

fn resolve_keep_agents<'a>(
    agents: &'a [LiveAgent],
    target: Option<&str>,
    session: Option<&str>,
) -> Result<Vec<&'a LiveAgent>> {
    let scoped = scoped_agents(agents, session)?;
    let Some(target) = nonempty_selector(target) else {
        return Ok(scoped);
    };
    if target == "attention" {
        return Ok(vec![attention_agent(&scoped)?]);
    }
    let matches = matching_agents(&scoped, target);
    if names_tmux_session(&matches, target) {
        return Ok(matches);
    }
    Ok(vec![unique_agent(matches, target)?])
}

fn attention_agent<'a>(agents: &[&'a LiveAgent]) -> Result<&'a LiveAgent> {
    if agents.is_empty() {
        bail!("no live agents on this host");
    }
    agents
        .iter()
        .copied()
        .find(|agent| agent.state == AgentState::Blocked)
        .or_else(|| {
            agents
                .iter()
                .copied()
                .find(|agent| agent.state == AgentState::Asking)
        })
        .ok_or_else(|| {
            let summary = agents
                .iter()
                .map(|agent| format!("{}:{}", agent.agent, agent.state.as_str()))
                .collect::<Vec<_>>()
                .join(", ");
            anyhow::anyhow!("no blocked or asking agent on this host ({summary})")
        })
}

fn deliver_with_enter_keys(
    host: &str,
    pane: &str,
    message: &[u8],
    enter_keys: &[&str],
) -> Result<()> {
    if message.contains(&0) {
        bail!("message contains a NUL byte");
    }
    let buffer = format!("al-live-{}", std::process::id());
    let mut load = if host == "local" {
        Command::new("tmux")
            .args(["load-buffer", "-b", &buffer, "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
    } else {
        crate::remote::spawn_with(
            host,
            &["tmux", "load-buffer", "-b", &buffer, "-"],
            false,
            |command| {
                command
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .stderr(Stdio::piped());
            },
        )
    }
    .context("could not start tmux load-buffer")?;
    {
        let stdin = load.stdin.as_mut().context("tmux load-buffer stdin")?;
        stdin.write_all(message)?;
    }
    let loaded = load.wait_with_output()?;
    if !loaded.status.success() {
        bail!(
            "tmux load-buffer failed: {}",
            String::from_utf8_lossy(&loaded.stderr)
        );
    }
    let paste = tmux_on(host, &["paste-buffer", "-d", "-b", &buffer, "-t", pane])?;
    if !paste.status.success() {
        let _ = tmux_on(host, &["delete-buffer", "-b", &buffer]);
        bail!(
            "tmux paste-buffer failed: {}",
            String::from_utf8_lossy(&paste.stderr)
        );
    }
    if !enter_keys.is_empty() {
        send_keys(host, pane, enter_keys)?;
    }
    Ok(())
}

fn deliver(host: &str, pane: &str, message: &[u8], submit: bool) -> Result<()> {
    let keys: &[&str] = if submit { &["C-m", "C-m"] } else { &[] };
    deliver_with_enter_keys(host, pane, message, keys)
}

fn send_literal(host: &str, pane: &str, text: &str) -> Result<()> {
    if text.as_bytes().contains(&0) {
        bail!("command contains a NUL byte");
    }
    let literal = tmux_on(host, &["send-keys", "-t", pane, "-l", "--", text])?;
    if !literal.status.success() {
        bail!(
            "tmux send-keys -l failed: {}",
            String::from_utf8_lossy(&literal.stderr).trim()
        );
    }
    Ok(())
}

fn deliver_command(
    host: &str,
    pane: &str,
    command: &str,
    verify_before_submit: impl FnOnce() -> Result<()>,
) -> Result<()> {
    send_literal(host, pane, command)?;
    std::thread::sleep(std::time::Duration::from_millis(COMMAND_SUBMIT_DELAY_MS));
    verify_before_submit()?;
    send_key(host, pane, "C-m")
}

fn tmux_on(host: &str, args: &[&str]) -> Result<std::process::Output> {
    if host == "local" {
        Command::new("tmux")
            .args(args)
            .output()
            .context("could not run tmux")
    } else {
        let mut remote = Vec::with_capacity(args.len() + 1);
        remote.push("tmux");
        remote.extend(args.iter().copied());
        crate::remote::shell_output(host, &remote, false)
            .with_context(|| format!("could not run tmux on {host}"))
    }
}

const REMOTE_DUMP_SCRIPT: &str = r#"
TOKEN=$(od -An -N8 -tx1 /dev/urandom 2>/dev/null | tr -d ' \n')
[ "${#TOKEN}" -ge 8 ] || TOKEN="t$$"
printf '%s %s\n' 'AL_LIVE_1' "$TOKEN"
printf '%s\n' 'PANES'
tmux list-panes -a -F '#{pane_id}	#{session_name}	#{window_name}	#{window_index}	#{pane_index}	#{pane_pid}	#{pane_current_path}	#{pane_activity}	#{pane_title}' 2>/dev/null || true
printf '%s\n' 'PS'
ps -axo pid=,ppid=,pgid=,tpgid=,comm=,args= 2>/dev/null || true
PANE_PIDS=$(tmux list-panes -a -F '#{pane_pid}' 2>/dev/null || true)
TREE_PIDS=$(ps -axo pid=,ppid= 2>/dev/null | awk -v panes="$PANE_PIDS" '
BEGIN {
  n = split(panes, a, /[[:space:]]+/)
  for (i = 1; i <= n; i++) if (a[i] != "") keep[a[i]] = 1
}
{
  pid = $1 + 0
  ppid = $2 + 0
  if (pid == 0) next
  parent[pid] = ppid
  list[++count] = pid
}
END {
  changed = 1
  while (changed) {
    changed = 0
    for (i = 1; i <= count; i++) {
      pid = list[i]
      if (keep[pid]) continue
      if (parent[pid] in keep) { keep[pid] = 1; changed = 1 }
    }
  }
  for (pid in keep) print pid
}')
pid_cwd() {
  if [ -d "/proc/$$" ]; then
    readlink "/proc/$1/cwd" 2>/dev/null
  elif [ -x /usr/sbin/lsof ]; then
    _lsof_out=$(/usr/sbin/lsof -a -d cwd -p "$1" -Fn 2>/dev/null) || return 1
    printf '%s\n' "$_lsof_out" | awk '/^n.+/ { print substr($0, 2); exit }'
  else
    return 1
  fi
}
printf '%s\n' 'CWDS'
printf '%s\n' "$TREE_PIDS" | while read -r pid; do
  [ -n "$pid" ] || continue
  cwd=$(pid_cwd "$pid") || continue
  [ -n "$cwd" ] || continue
  printf '%s\t%s\n' "$pid" "$cwd"
done
tmux list-panes -a -F '#{pane_id}' 2>/dev/null | while read -r pane; do
  printf '%s\n' "CAPTURE $TOKEN $pane"
  tmux capture-pane -p -J -S - -E - -t "$pane" 2>/dev/null || true
  printf '\n%s\n' "ENDCAPTURE $TOKEN $pane"
done
MODE=${1:-status}
if [ "$MODE" = status ] || [ "$MODE" = diff ]; then
  printf '%s\n' 'GITS'
  {
    tmux list-panes -a -F '#{pane_current_path}' 2>/dev/null || true
    printf '%s\n' "$TREE_PIDS" | while read -r pid; do
      [ -n "$pid" ] || continue
      pid_cwd "$pid" || true
    done
  } | awk 'NF && !seen[$0]++' | while IFS= read -r cwd; do
    case $cwd in
      -*) cwd="./$cwd" ;;
    esac
    printf '%s\n' "GIT $TOKEN $cwd"
    if git -C "$cwd" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
      GIT_OPTIONAL_LOCKS=0 GIT_TERMINAL_PROMPT=0 git -C "$cwd" --no-pager status --porcelain=v1 -b 2>/dev/null || true
      printf '%s\n' '--STAT--'
      GIT_OPTIONAL_LOCKS=0 GIT_TERMINAL_PROMPT=0 git -C "$cwd" --no-pager diff --shortstat HEAD 2>/dev/null || true
      if [ "$MODE" = diff ]; then
        untracked=$(GIT_OPTIONAL_LOCKS=0 GIT_TERMINAL_PROMPT=0 git -C "$cwd" --no-pager ls-files --others --exclude-standard 2>/dev/null || true)
        if [ -n "$untracked" ]; then
          printf '%s\n' '--UNTRACKED--'
          printf '%s\n' "$untracked"
        fi
        printf '%s\n' '--DIFF--'
        GIT_OPTIONAL_LOCKS=0 GIT_TERMINAL_PROMPT=0 git -C "$cwd" --no-pager diff --no-color HEAD 2>/dev/null || true
      fi
    fi
    printf '\n%s\n' "ENDGIT $TOKEN $cwd"
  done
fi
"#;

fn parse_dump_header(line: &str) -> Result<Option<String>> {
    let Some(rest) = line.strip_prefix(DUMP_VERSION) else {
        bail!("unexpected live dump from remote host");
    };
    let rest = rest.trim();
    if rest.is_empty() {
        Ok(None)
    } else if rest.chars().any(char::is_whitespace) {
        bail!("unexpected live dump from remote host");
    } else {
        Ok(Some(rest.to_owned()))
    }
}

fn frame_id<'a>(line: &'a str, prefix: &str, token: Option<&str>) -> Option<&'a str> {
    let rest = line.strip_prefix(prefix)?;
    match token {
        Some(token) => rest.strip_prefix(token)?.strip_prefix(' '),
        None => Some(rest),
    }
}

fn parse_snapshot(text: &str) -> Result<Snapshot> {
    let mut lines = text.lines();
    let token = parse_dump_header(lines.next().unwrap_or_default())?;
    let token = token.as_deref();
    let mut snapshot = Snapshot::default();
    let mut section = "";
    let mut capture_pane = None;
    let mut capture = String::new();
    let mut git_cwd = None;
    let mut git_body = String::new();
    for line in lines {
        if capture_pane.is_some() {
            if let Some(pane) = frame_id(line, "ENDCAPTURE ", token) {
                if Some(pane) == capture_pane.as_deref() {
                    snapshot
                        .captures
                        .insert(pane.to_owned(), capture.trim_end_matches('\n').to_owned());
                    capture_pane = None;
                    capture.clear();
                    continue;
                }
            }
            if !capture.is_empty() {
                capture.push('\n');
            }
            capture.push_str(line);
            continue;
        }
        if git_cwd.is_some() {
            if let Some(cwd) = frame_id(line, "ENDGIT ", token) {
                if Some(cwd) == git_cwd.as_deref() {
                    snapshot
                        .gits
                        .insert(cwd.to_owned(), parse_git_body(&git_body));
                    git_cwd = None;
                    git_body.clear();
                    continue;
                }
            }
            if !git_body.is_empty() {
                git_body.push('\n');
            }
            git_body.push_str(line);
            continue;
        }
        if line == "PANES" || line == "PS" || line == "CWDS" || line == "GITS" {
            section = line;
            continue;
        }
        if let Some(pane) = frame_id(line, "CAPTURE ", token) {
            capture_pane = Some(pane.to_owned());
            capture.clear();
            continue;
        }
        if let Some(cwd) = frame_id(line, "GIT ", token) {
            git_cwd = Some(cwd.to_owned());
            git_body.clear();
            continue;
        }
        match section {
            "PANES" => {
                if let Some(pane) = parse_pane_line(line) {
                    snapshot.panes.push(pane);
                }
            }
            "PS" => snapshot
                .processes
                .extend(parse_processes(&format!("{line}\n"))),
            "CWDS" => {
                let mut fields = line.splitn(2, '\t');
                if let (Some(pid), Some(cwd)) = (fields.next(), fields.next()) {
                    if let Ok(pid) = pid.trim().parse() {
                        snapshot.proc_cwds.insert(pid, cwd.to_owned());
                    }
                }
            }
            _ => {}
        }
    }
    Ok(snapshot)
}

fn parse_panes(text: &str) -> Vec<Pane> {
    text.lines().filter_map(parse_pane_line).collect()
}

fn parse_pane_line(line: &str) -> Option<Pane> {
    let mut fields = line.splitn(9, '\t');
    let pane_id = fields.next()?;
    if !pane_id.starts_with('%') {
        return None;
    }
    let session = fields.next()?;
    let window = fields.next()?;
    let window_index = fields.next()?;
    let pane_index = fields.next()?;
    let pid = fields.next()?.parse().ok()?;
    let cwd = fields.next().unwrap_or("").to_owned();
    let eighth = fields.next().unwrap_or("");
    let (activity, title) = match fields.next() {
        Some(title) => (eighth.parse().unwrap_or(0), title.to_owned()),
        None => (0, eighth.to_owned()),
    };
    Some(Pane {
        pane_id: pane_id.to_owned(),
        session: session.to_owned(),
        window: window.to_owned(),
        window_index: window_index.to_owned(),
        pane_index: pane_index.to_owned(),
        pid,
        cwd,
        activity,
        title,
    })
}

fn list_panes() -> Result<Vec<Pane>> {
    let output = Command::new("tmux")
        .args([
            "list-panes",
            "-a",
            "-F",
            "#{pane_id}\t#{session_name}\t#{window_name}\t#{window_index}\t#{pane_index}\t#{pane_pid}\t#{pane_current_path}\t#{pane_activity}\t#{pane_title}",
        ])
        .output();
    let output = match output {
        Ok(output) if output.status.success() => output,
        _ => return Ok(Vec::new()),
    };
    Ok(parse_panes(&String::from_utf8_lossy(&output.stdout)))
}

fn capture_pane(pane_id: &str) -> String {
    let output = Command::new("tmux")
        .args([
            "capture-pane",
            "-p",
            "-J",
            "-S",
            "-",
            "-E",
            "-",
            "-t",
            pane_id,
        ])
        .output();
    match output {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).into_owned()
        }
        _ => String::new(),
    }
}

#[cfg(target_os = "macos")]
const MAX_LSOF_CWD_BYTES: u64 = 16 * 1024;

#[cfg(any(target_os = "macos", test))]
fn parse_lsof_cwd_output(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        line.strip_prefix('n')
            .filter(|path| !path.is_empty())
            .map(str::to_owned)
    })
}

#[cfg(target_os = "macos")]
fn process_cwd(pid: i32) -> Option<String> {
    use std::io::Read;

    if pid <= 0 {
        return None;
    }
    let mut child = Command::new("/usr/sbin/lsof")
        .args(["-a", "-d", "cwd", "-p", &pid.to_string(), "-Fn"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut buf = Vec::new();
    let read_result = child
        .stdout
        .take()
        .map(|stdout| stdout.take(MAX_LSOF_CWD_BYTES + 1).read_to_end(&mut buf));
    if buf.len() as u64 > MAX_LSOF_CWD_BYTES {
        let _ = child.kill();
    }
    let status = child.wait().ok()?;
    if !matches!(read_result, Some(Ok(_)))
        || !status.success()
        || buf.len() as u64 > MAX_LSOF_CWD_BYTES
    {
        return None;
    }
    let output = std::str::from_utf8(&buf).ok()?;
    parse_lsof_cwd_output(output)
}

#[cfg(not(target_os = "macos"))]
fn process_cwd(pid: i32) -> Option<String> {
    fs::read_link(format!("/proc/{pid}/cwd"))
        .ok()
        .and_then(|path| path.to_str().map(str::to_owned))
}

fn list_processes() -> Result<Vec<Process>> {
    let output = Command::new("ps")
        .args(["-axo", "pid=,ppid=,pgid=,tpgid=,comm=,args="])
        .output()
        .context("could not list processes")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("listing processes failed: {}", stderr.trim());
    }
    Ok(parse_processes(&String::from_utf8_lossy(&output.stdout)))
}

pub fn parse_processes(text: &str) -> Vec<Process> {
    let mut processes = Vec::new();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let (Some(pid), Some(ppid), Some(pgid), Some(tpgid), Some(command)) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) else {
            continue;
        };
        let argv_text = parts.collect::<Vec<_>>().join(" ");
        let argv = shlex_split(if argv_text.is_empty() {
            command
        } else {
            &argv_text
        });
        let Ok(pid) = pid.parse() else { continue };
        let Ok(ppid) = ppid.parse() else { continue };
        let Ok(pgid) = pgid.parse() else { continue };
        let Ok(tpgid) = tpgid.parse() else { continue };
        processes.push(Process {
            pid,
            ppid,
            pgid,
            tpgid,
            command: command.to_owned(),
            argv,
        });
    }
    processes
}

fn foreground_job(pane_pid: i32, processes: &[Process]) -> Vec<Process> {
    let mut descendants = vec![pane_pid];
    let mut changed = true;
    while changed {
        changed = false;
        for process in processes {
            if descendants.contains(&process.ppid) && !descendants.contains(&process.pid) {
                descendants.push(process.pid);
                changed = true;
            }
        }
    }
    let shell = processes.iter().find(|process| process.pid == pane_pid);
    let tpgid = shell.and_then(|process| (process.tpgid > 0).then_some(process.tpgid));
    let job: Vec<Process> = processes
        .iter()
        .filter(|process| {
            descendants.contains(&process.pid) && tpgid.is_none_or(|leader| process.pgid == leader)
        })
        .cloned()
        .collect();
    if job.is_empty() {
        processes
            .iter()
            .filter(|process| descendants.contains(&process.pid) && process.pid != pane_pid)
            .cloned()
            .collect()
    } else {
        job
    }
}

fn group_leader(job: &[Process]) -> Option<i32> {
    job.first()
        .map(|process| process.pgid)
        .filter(|pgid| *pgid > 0)
}

pub fn identify_agent(processes: &[Process], group_leader: Option<i32>) -> Option<String> {
    if let Some(leader) = group_leader {
        if let Some(process) = processes.iter().find(|process| process.pid == leader) {
            if let Some(agent) = identify_process(process) {
                return Some(agent);
            }
        }
    }
    let mut best: Option<(u8, String)> = None;
    for process in processes {
        let Some(agent) = identify_process(process) else {
            continue;
        };
        let score = if canonical_agent(&process.command).is_none() {
            3
        } else {
            2
        };
        if best
            .as_ref()
            .is_none_or(|(best_score, _)| score > *best_score)
        {
            best = Some((score, agent));
        }
    }
    best.map(|(_, agent)| agent)
}

fn identify_process(process: &Process) -> Option<String> {
    if let Some(agent) = canonical_agent(&process.command) {
        return Some(agent.to_owned());
    }
    let runtime = normalize_program(&process.command);
    if RUNTIMES.contains(&runtime.as_str()) || runtime.starts_with("python") {
        if let Some(agent) = wrapped_agent(&runtime, &process.argv) {
            return Some(agent.to_owned());
        }
    }
    process
        .argv
        .first()
        .and_then(|value| agent_from_path(value).map(str::to_owned))
}

fn wrapped_agent(runtime: &str, argv: &[String]) -> Option<&'static str> {
    if argv.is_empty() {
        return None;
    }
    let args = &argv[1..];
    let value_options = [
        "-r",
        "--require",
        "--loader",
        "--import",
        "--experimental-loader",
        "--inspect-port",
        "-W",
        "-X",
        "-S",
        "-L",
        "-o",
    ];
    let eval_options: &[&str] = if matches!(runtime, "node" | "bun") {
        &["-e", "--eval", "-p", "--print"]
    } else {
        &["-c"]
    };
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--" {
            return args.get(index + 1).and_then(|value| agent_from_path(value));
        }
        if matches!(runtime, "sh" | "bash" | "zsh" | "fish") && arg == "-c" {
            let token = args
                .get(index + 1)
                .and_then(|command| first_command_token(command))?;
            return agent_from_path(&token);
        }
        if eval_options.contains(&arg.as_str())
            || eval_options
                .iter()
                .any(|flag| flag.starts_with("--") && arg.starts_with(&format!("{flag}=")))
        {
            return None;
        }
        if runtime.starts_with("python") && arg == "-m" {
            return None;
        }
        if arg.starts_with('-') {
            index += if value_options.contains(&arg.as_str()) {
                2
            } else {
                1
            };
            continue;
        }
        return agent_from_path(arg);
    }
    None
}

fn first_command_token(command: &str) -> Option<String> {
    let mut tokens = shlex_split(command);
    while tokens
        .first()
        .is_some_and(|token| matches!(token.as_str(), "&" | "." | "call" | "exec" | "command"))
    {
        tokens.remove(0);
    }
    tokens.into_iter().next()
}

fn agent_from_path(value: &str) -> Option<&'static str> {
    let cleaned = value.trim_matches(|ch| ch == '"' || ch == '\'');
    if let Some(agent) = canonical_agent(cleaned) {
        return Some(agent);
    }
    let components: Vec<String> = cleaned
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .map(normalize_program)
        .collect();
    let package = [
        "node_modules",
        "@earendil-works",
        "pi-coding-agent",
        "dist",
        "cli",
    ];
    if components
        .windows(package.len())
        .any(|window| window == package)
        || components.iter().any(|part| part == "pi-coding-agent")
    {
        return Some("pi");
    }
    None
}

fn canonical_agent(value: &str) -> Option<&'static str> {
    let name = normalize_program(value);
    AGENT_ALIASES
        .iter()
        .find(|(alias, _)| *alias == name)
        .map(|(_, agent)| *agent)
}

fn agent_from_tmux_name(name: &str) -> Option<&'static str> {
    NAME_PREFIXES
        .iter()
        .find(|(prefix, _)| name.starts_with(prefix))
        .map(|(_, agent)| *agent)
}

fn normalize_program(value: &str) -> String {
    let name = value
        .trim_matches(|ch| ch == '"' || ch == '\'')
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(value)
        .to_ascii_lowercase();
    for suffix in [".exe", ".cmd", ".bat", ".ps1", ".js"] {
        if let Some(stripped) = name.strip_suffix(suffix) {
            return stripped.to_owned();
        }
    }
    name
}

pub fn classify_screen(text: &str, title: &str, hash_changed: bool) -> AgentState {
    let structural = last_nonempty(text, STRUCT_LINES);
    let words = last_nonempty(text, WORD_LINES);
    if is_picker(&structural) || is_asking(text) {
        return AgentState::Asking;
    }
    if is_blocked(&words) {
        return AgentState::Blocked;
    }
    if is_working_now(&structural, &words) || is_working_now(title, title) {
        return AgentState::Working;
    }
    if hash_changed {
        return AgentState::Working;
    }
    AgentState::Idle
}

fn is_working_now(structural: &str, words: &str) -> bool {
    is_working_struct(structural) || is_working_words(words)
}

fn is_working_struct(text: &str) -> bool {
    if text
        .chars()
        .any(|ch| SPINNERS.contains(ch) || ('\u{2800}'..='\u{28FF}').contains(&ch))
    {
        return true;
    }
    let folded = text.to_ascii_lowercase();
    folded.contains("working...")
        || folded.contains("esc to interrupt")
        || folded.contains("ctrl+c to stop")
}

fn is_working_words(text: &str) -> bool {
    let folded = text.to_ascii_lowercase();
    folded.contains("thinking") || folded.contains("generating")
}

fn is_blocked(text: &str) -> bool {
    text.contains("FAILED")
        || has_word(text, "blocked")
        || has_word(text, "eacces")
        || text.to_ascii_lowercase().contains("needs attention")
        || text.to_ascii_lowercase().contains("permission denied")
        || text.to_ascii_lowercase().contains("panic!")
}

fn has_word(text: &str, word: &str) -> bool {
    text.to_ascii_lowercase()
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .any(|token| token == word)
}

fn is_asking(text: &str) -> bool {
    let last = last_nonempty(text, 1);
    let trimmed = last.trim();
    let folded = trimmed.to_ascii_lowercase();
    trimmed.ends_with('?')
        || trimmed.contains('❓')
        || folded.contains("which ")
        || folded.contains("how should")
        || folded.contains("please confirm")
        || folded.contains("confirm?")
        || folded
            .split(|ch: char| !ch.is_ascii_alphanumeric())
            .next_back()
            == Some("confirm")
}

fn is_picker(text: &str) -> bool {
    text.contains('⎋') || text.lines().any(|line| line.trim_start().starts_with("❯ "))
}

fn last_nonempty(text: &str, count: usize) -> String {
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .rev()
        .take(count)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n")
}

fn snippet(text: &str) -> String {
    let lines = last_nonempty_lines(text, SNIPPET_SCAN);
    let line = lines
        .iter()
        .rev()
        .map(|line| clean_visible(line))
        .find(|line| !is_chrome_line(line))
        .unwrap_or_default();
    ellipsize(&line, SNIPPET_CHARS)
}

fn last_nonempty_lines(text: &str, count: usize) -> Vec<String> {
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .rev()
        .take(count)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .map(str::to_owned)
        .collect()
}

fn clean_visible(line: &str) -> String {
    let cleaned: String = line
        .chars()
        .filter(|ch| *ch >= ' ' && *ch != '\u{7f}')
        .collect();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_chrome_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return true;
    }
    let letters = trimmed.chars().filter(|ch| ch.is_alphabetic()).count();
    let boxes = trimmed.chars().filter(|ch| is_box_char(*ch)).count();
    if boxes > 0 && boxes >= letters {
        return true;
    }
    if trimmed.starts_with(['╰', '╭', '┌', '└', '│', '┃', '├', '┤']) {
        return true;
    }
    if looks_like_path_status(trimmed)
        || looks_like_shell_prompt(trimmed)
        || looks_like_usage_bar(trimmed)
    {
        return true;
    }
    if trimmed.contains("Add a follow-up") || trimmed.contains("ctrl+c to stop") {
        return true;
    }
    if trimmed.starts_with("Goal active") {
        return true;
    }
    if trimmed.eq_ignore_ascii_case("1 task")
        || trimmed
            .strip_suffix(" tasks")
            .is_some_and(|count| count.chars().all(|ch| ch.is_ascii_digit()))
    {
        return true;
    }
    if trimmed.starts_with("Cursor ")
        && (trimmed.contains('%')
            || trimmed.contains("files edited")
            || trimmed.contains("Run Everything"))
    {
        return true;
    }
    if looks_like_resume_command(trimmed) || trimmed.starts_with("Resume this session with") {
        return true;
    }
    false
}

fn is_box_char(ch: char) -> bool {
    matches!(ch, '\u{2500}'..='\u{259F}')
}

fn looks_like_path_status(line: &str) -> bool {
    if !(line.starts_with("~/") || line.starts_with('/')) {
        return false;
    }
    line.contains('·') || line.contains(" • ") || (line.contains(" (") && line.ends_with(')'))
}

fn looks_like_shell_prompt(line: &str) -> bool {
    (line.contains('@')
        && (line.ends_with('>') || line.ends_with('$') || line.ends_with('%'))
        && (line.contains("~/") || line.contains(" ~") || line.contains('(')))
        || (line.starts_with('(') && line.contains('@') && line.ends_with('>'))
}

fn looks_like_resume_command(line: &str) -> bool {
    let Some(id) = line
        .split_whitespace()
        .skip_while(|token| *token != "--resume")
        .nth(1)
    else {
        return false;
    };
    id.len() >= 16 && id.chars().all(|ch| ch.is_ascii_hexdigit() || ch == '-')
}

fn looks_like_usage_bar(line: &str) -> bool {
    let arrows = line.bytes().filter(|byte| *byte == b'>').count();
    (line.contains('↑') && line.contains('↓'))
        || (arrows >= 2
            && (line.contains('$')
                || line.contains('%')
                || line.contains('📁')
                || line.contains("Goal")))
}

fn ellipsize(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let kept: String = text.chars().take(max_chars.saturating_sub(3)).collect();
    format!("{kept}...")
}

fn idle_since(now: u64, activity: u64) -> u64 {
    if activity == 0 || activity > now {
        0
    } else {
        now.saturating_sub(activity)
    }
}

fn format_idle(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86400)
    }
}

fn pick_and_attach(agents: &[LiveAgent], query: &str) -> Result<()> {
    if agents.is_empty() {
        bail!("no live agents");
    }
    let color = crate::picker::use_color_for_picker();
    let lines: Vec<String> = agents
        .iter()
        .map(|agent| format_live_picker_line(agent, color))
        .collect();
    match crate::picker::pick_tsv_line(&lines, "agents> ", Some(query))? {
        crate::picker::LineOutcome::Cancelled => bail!("no live agent selected"),
        crate::picker::LineOutcome::Error(code) => bail!("fzf exited {code}"),
        crate::picker::LineOutcome::Selected(line) => {
            let key = parse_live_picker_line(&line)?;
            let agent = agents
                .iter()
                .find(|agent| agent.host == key.host && agent.pane == key.pane)
                .ok_or_else(|| anyhow::anyhow!("selected pane is no longer live"))?;
            attach_agent(agent)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PickerKey {
    host: String,
    pane: String,
    session: String,
    target: String,
}

fn format_live_picker_line(agent: &LiveAgent, color: bool) -> String {
    let state = agent.state.as_str();
    let cwd = short_cwd(&agent.cwd);
    let branch = if agent.branch.is_empty() {
        "-"
    } else {
        agent.branch.as_str()
    };
    let host = if agent.host == "local" {
        String::new()
    } else {
        format!("{}  ", agent.host)
    };
    let state_cell = if color {
        format!("{}{state:<8}\x1b[0m", agent.state.color())
    } else {
        format!("{state:<8}")
    };
    let session = if agent.session.is_empty() || numeric_session(&agent.session) {
        "-"
    } else {
        agent.session.as_str()
    };
    let idle = if agent.idle_secs == 0 {
        "-".to_owned()
    } else {
        format_idle(agent.idle_secs)
    };
    let snippet = if agent.snippet.is_empty() {
        "-"
    } else {
        agent.snippet.as_str()
    };
    let display = sanitize_picker(&format!(
        "{state_cell} {:<6} {host}{cwd} · {branch}  {}  {}  {session}  {idle}  {snippet}",
        agent.agent, agent.diff_summary, agent.pane
    ));
    format!(
        "{display}\t{}\t{}\t{}\t{}",
        sanitize_picker(&agent.host),
        sanitize_picker(&agent.pane),
        sanitize_picker(&agent.session),
        sanitize_picker(&attach_target(agent))
    )
}

fn parse_live_picker_line(line: &str) -> Result<PickerKey> {
    let fields: Vec<&str> = line.split('\t').collect();
    if fields.len() < 5 {
        bail!("invalid live picker selection");
    }
    Ok(PickerKey {
        host: fields[1].to_owned(),
        pane: fields[2].to_owned(),
        session: fields[3].to_owned(),
        target: fields[4].to_owned(),
    })
}

fn sanitize_picker(text: &str) -> String {
    text.chars()
        .map(|ch| match ch {
            '\t' | '\n' | '\r' => ' ',
            other => other,
        })
        .collect()
}

fn attach_all(agents: &[LiveAgent]) -> Result<()> {
    let plan = attach_all_plan(agents);
    if plan.is_empty() {
        bail!("no live agents");
    }
    let mut aggregates: Vec<String> = Vec::new();
    for (host, sessions) in &plan {
        aggregates.push(create_host_aggregator(host, sessions)?);
    }
    attach_local_session(&aggregates[0])
}

fn attach_all_plan(agents: &[LiveAgent]) -> Vec<(String, Vec<String>)> {
    let mut hosts: Vec<String> = Vec::new();
    for agent in agents {
        if !hosts.iter().any(|host| host == &agent.host) {
            hosts.push(agent.host.clone());
        }
    }
    hosts.sort_by(|left, right| host_rank(left).cmp(&host_rank(right)).then(left.cmp(right)));
    hosts
        .into_iter()
        .map(|host| {
            let mut sessions = Vec::new();
            for agent in agents {
                if agent.host == host && !sessions.iter().any(|session| session == &agent.session) {
                    sessions.push(agent.session.clone());
                }
            }
            sessions.sort();
            (host, sessions)
        })
        .filter(|(_, sessions)| !sessions.is_empty())
        .collect()
}

const AGGREGATOR_MARKER: &str = "@al-aggregator";
const AGGREGATE_HOST_OPTION: &str = "@al-host";
const AGGREGATE_SESSION_OPTION: &str = "@al-session";

/// Create or reuse the local aggregate tmux session for `host` and return its
/// session name. Never kills or renames tmux state; foreign sessions keep their name.
fn create_host_aggregator(host: &str, sessions: &[String]) -> Result<String> {
    if let Some(aggregate) = find_aggregate_session(host)? {
        append_missing_aggregate_windows(host, &aggregate, sessions)?;
        return Ok(aggregate);
    }
    let name = free_aggregate_name(host)?;
    let Some(first) = sessions.first() else {
        bail!("no sessions to attach for {host}");
    };
    let window = free_window_name(&sanitize_tmux_name(first), &[]);
    let output = Command::new("tmux")
        .args([
            "new-session",
            "-dP",
            "-F",
            "#{window_id}",
            "-s",
            &name,
            "-n",
            &window,
            "--",
        ])
        .args(session_attach_command(host, first))
        .output()
        .with_context(|| format!("could not create tmux aggregate for {host}"))?;
    let window_id = parse_window_id(&String::from_utf8_lossy(&output.stdout));
    if let Some(window_id) = window_id.as_deref() {
        let marking = set_aggregate_window_options(&name, window_id, host, first)
            .and_then(|_| set_aggregate_markers(&name, host));
        if let Err(error) = marking {
            if !output.status.success() {
                return Err(error.context(format!(
                    "could not create tmux aggregate for {host} (exit {})",
                    output.status.code().unwrap_or(1)
                )));
            }
            return Err(error);
        }
    } else if output.status.success() {
        bail!("could not create tmux aggregate for {host}: tmux returned no window id");
    }
    if !output.status.success() {
        bail!(
            "could not create tmux aggregate for {host} (exit {}): {}",
            output.status.code().unwrap_or(1),
            tmux_error_line(&output.stderr)
        );
    }
    append_missing_aggregate_windows(host, &name, sessions)?;
    Ok(name)
}

fn find_aggregate_session(host: &str) -> Result<Option<String>> {
    let output = Command::new("tmux")
        .args([
            "list-sessions",
            "-F",
            &format!(
                "#{{session_name}}\t#{{{AGGREGATOR_MARKER}}}\t#{{{AGGREGATE_HOST_OPTION}}}"
            ),
        ])
        .output()
        .context("could not run tmux")?;
    if !output.status.success() {
        return Ok(None);
    }
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let mut fields = line.splitn(3, '\t');
        let (Some(name), Some(marker), Some(marker_host)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if marker == "1" && marker_host == host {
            return Ok(Some(name.to_owned()));
        }
    }
    Ok(None)
}

fn free_aggregate_name(host: &str) -> Result<String> {
    let base = escape_tmux_session_name(host);
    if !aggregate_session_exists(&base)? {
        return Ok(base);
    }
    for index in 2.. {
        let candidate = format!("{base}-{index}");
        if !aggregate_session_exists(&candidate)? {
            return Ok(candidate);
        }
    }
    unreachable!("aggregate session name search");
}

fn aggregate_session_exists(name: &str) -> Result<bool> {
    let output = Command::new("tmux")
        .args(["has-session", "-t", &format!("={name}")])
        .stderr(Stdio::null())
        .output()
        .context("could not run tmux")?;
    Ok(output.status.success())
}

/// Collision-free tmux session name for a host: bytes outside `[A-Za-z0-9-]`
/// become `_<hex>` of their UTF-8 encoding (`_` becomes `_5f`), so the mapping
/// is injective and tmux target separators never appear.
fn escape_tmux_session_name(host: &str) -> String {
    let mut escaped = String::with_capacity(host.len());
    for byte in host.as_bytes() {
        match *byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' => escaped.push(*byte as char),
            b'_' => escaped.push_str("_5f"),
            byte => escaped.push_str(&format!("_{byte:02x}")),
        }
    }
    if escaped.is_empty() {
        "host".to_owned()
    } else {
        escaped
    }
}

/// Append one window per wanted session whose host+session markers are absent.
fn append_missing_aggregate_windows(
    host: &str,
    aggregate: &str,
    sessions: &[String],
) -> Result<()> {
    let output = Command::new("tmux")
        .args([
            "list-windows",
            "-t",
            &format!("={aggregate}"),
            "-F",
            &format!(
                "#{{window_name}}\t#{{{AGGREGATE_HOST_OPTION}}}\t#{{{AGGREGATE_SESSION_OPTION}}}"
            ),
        ])
        .output()
        .context("could not run tmux")?;
    if !output.status.success() {
        bail!("could not list windows of aggregate {aggregate}");
    }
    let mut taken: Vec<String> = Vec::new();
    let mut marked: HashSet<(String, String)> = HashSet::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let mut fields = line.splitn(3, '\t');
        let Some(name) = fields.next() else {
            continue;
        };
        taken.push(name.to_owned());
        let marker_host = fields.next().unwrap_or_default();
        let marker_session = fields.next().unwrap_or_default();
        if !marker_host.is_empty() && !marker_session.is_empty() {
            marked.insert((marker_host.to_owned(), marker_session.to_owned()));
        }
    }
    for session in sessions {
        if marked.contains(&(host.to_owned(), session.clone())) {
            continue;
        }
        let window = free_window_name(&sanitize_tmux_name(session), &taken);
        let output = Command::new("tmux")
            .args([
                "new-window",
                "-dP",
                "-F",
                "#{window_id}",
                "-t",
                &format!("={aggregate}"),
                "-n",
                &window,
                "--",
            ])
            .args(session_attach_command(host, session))
            .output()
            .with_context(|| format!("could not create tmux window for {host} {session}"))?;
        taken.push(window.clone());
        let window_id = parse_window_id(&String::from_utf8_lossy(&output.stdout));
        if let Some(window_id) = window_id.as_deref() {
            if let Err(error) = set_aggregate_window_options(aggregate, window_id, host, session) {
                if !output.status.success() {
                    return Err(error.context(format!(
                        "could not create tmux window for {host} {session} (exit {})",
                        output.status.code().unwrap_or(1)
                    )));
                }
                return Err(error);
            }
            marked.insert((host.to_owned(), session.clone()));
        } else if output.status.success() {
            bail!(
                "could not create tmux window for {host} {session}: tmux returned no window id"
            );
        }
        if !output.status.success() {
            bail!(
                "could not create tmux window for {host} {session} (exit {}): {}",
                output.status.code().unwrap_or(1),
                tmux_error_line(&output.stderr)
            );
        }
    }
    Ok(())
}

/// Validate tmux `-F #{window_id}` stdout: exactly `@` plus ASCII digits.
fn parse_window_id(stdout: &str) -> Option<String> {
    let id = stdout.trim();
    let digits = id.strip_prefix('@')?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(id.to_owned())
}

/// Bounded printable first line of command stderr for error messages. Stderr
/// may embed hook script or user input; only the first line is used, control
/// characters stripped, length-capped.
fn tmux_error_line(stderr: &[u8]) -> String {
    let decoded = String::from_utf8_lossy(stderr);
    let line = decoded
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or_default();
    line.chars().filter(|ch| !ch.is_control()).take(200).collect()
}

fn set_aggregate_window_options(
    aggregate: &str,
    window_id: &str,
    host: &str,
    session: &str,
) -> Result<()> {
    let target = format!("={aggregate}:{window_id}");
    tmux_ok(&["set-option", "-w", "-t", &target, AGGREGATE_HOST_OPTION, host])?;
    tmux_ok(&["set-option", "-w", "-t", &target, AGGREGATE_SESSION_OPTION, session])
}

fn set_aggregate_markers(aggregate: &str, host: &str) -> Result<()> {
    // tmux does not honor the `=` exact-match prefix on default-scope
    // set-option session targets; escaped names contain no glob characters,
    // so the plain target is exact.
    tmux_ok(&["set-option", "-t", aggregate, AGGREGATOR_MARKER, "1"])?;
    tmux_ok(&["set-option", "-t", aggregate, AGGREGATE_HOST_OPTION, host])
}

fn tmux_ok(args: &[&str]) -> Result<()> {
    let status = Command::new("tmux")
        .args(args)
        .status()
        .context("could not run tmux")?;
    if !status.success() {
        bail!(
            "tmux {} failed (exit {})",
            args.first().copied().unwrap_or_default(),
            status.code().unwrap_or(1)
        );
    }
    Ok(())
}

fn free_window_name(base: &str, taken: &[String]) -> String {
    if !taken.iter().any(|name| name == base) {
        return base.to_owned();
    }
    for index in 2.. {
        let candidate = format!("{base}-{index}");
        if !taken.iter().any(|name| *name == candidate) {
            return candidate;
        }
    }
    unreachable!("window name search");
}

fn session_attach_command(host: &str, session: &str) -> Vec<String> {
    let target = format!("={}", session.trim_start_matches('='));
    if host == "local" {
        vec![
            "env".into(),
            "-u".into(),
            "TMUX".into(),
            "tmux".into(),
            "attach-session".into(),
            "-t".into(),
            target,
        ]
    } else {
        crate::remote::shell_argv(host, &["tmux", "attach-session", "-t", &target], true)
    }
}

fn sanitize_tmux_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|ch| match ch {
            '.' | ':' | '\n' | '\r' | '\t' => '-',
            other => other,
        })
        .collect();
    if cleaned.is_empty() {
        "session".to_owned()
    } else {
        cleaned
    }
}

fn attach_local_session(name: &str) -> Result<()> {
    let target = format!("={name}");
    let argv = if env::var_os("TMUX").is_some() {
        vec!["tmux", "switch-client", "-t", &target]
    } else {
        vec!["tmux", "attach-session", "-t", &target]
    };
    let status = Command::new(argv[0])
        .args(&argv[1..])
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .context("could not attach to host session")?;
    if status.success() {
        Ok(())
    } else {
        bail!("attach exited {}", status.code().unwrap_or(1))
    }
}

fn attach_target(agent: &LiveAgent) -> String {
    if agent.target.is_empty() {
        format!("={}", agent.session.trim_start_matches('='))
    } else {
        format!("={}", agent.target.trim_start_matches('='))
    }
}

fn attach_agent(agent: &LiveAgent) -> Result<()> {
    let argv = attach_argv(agent, env::var_os("TMUX").is_some());
    let status = Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .with_context(|| format!("could not run {}", argv[0]))?;
    if status.success() {
        Ok(())
    } else {
        bail!("attach exited {}", status.code().unwrap_or(1))
    }
}

fn attach_argv(agent: &LiveAgent, inside_tmux: bool) -> Vec<String> {
    let target = attach_target(agent);
    if agent.host != "local" {
        crate::remote::shell_argv(
            &agent.host,
            &["tmux", "attach-session", "-t", &target],
            true,
        )
    } else if inside_tmux {
        vec!["tmux".into(), "switch-client".into(), "-t".into(), target]
    } else {
        vec!["tmux".into(), "attach-session".into(), "-t".into(), target]
    }
}

fn pane_activity_key(capture: &str, title: &str) -> String {
    let title = clean_visible(title);
    let title = if is_chrome_line(&title) {
        String::new()
    } else {
        title
    };
    format!("{title}\n{}", activity_body(capture))
}

fn activity_body(capture: &str) -> String {
    last_nonempty_lines(capture, STRUCT_LINES)
        .into_iter()
        .map(|line| clean_visible(&line))
        .filter(|line| !is_chrome_line(line))
        .collect::<Vec<_>>()
        .join("\n")
}

fn content_hash(text: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

fn format_summary(
    label: &str,
    agents: &[LiveAgent],
    interval: u64,
    failed_hosts: &[String],
    color: bool,
) -> String {
    let mut blocked = 0;
    let mut asking = 0;
    let mut working = 0;
    let mut idle = 0;
    for agent in agents {
        match agent.state {
            AgentState::Blocked => blocked += 1,
            AgentState::Asking => asking += 1,
            AgentState::Working => working += 1,
            AgentState::Idle | AgentState::Unknown => idle += 1,
        }
    }
    let mut line = format!(
        "al {label}  {} agents  {blocked} blocked  {asking} asking  {working} working  {idle} idle  {interval}s",
        agents.len()
    );
    if !failed_hosts.is_empty() {
        line.push_str("  failed: ");
        line.push_str(&failed_hosts.join(","));
    }
    if color {
        format!("\x1b[1m{line}\x1b[0m")
    } else {
        line
    }
}

fn format_table(agents: &[LiveAgent], color: bool) -> String {
    let groups = grouped_agents(agents);
    if groups.is_empty() {
        return String::new();
    }
    let multi_host = groups
        .iter()
        .map(|group| group.host)
        .collect::<HashSet<_>>()
        .len()
        > 1;
    let mut rows: Vec<Vec<String>> = groups
        .iter()
        .flat_map(|group| group.agents.iter().copied().map(pane_cells))
        .collect();
    let snippet_idx = rows.first().map(|row| row.len() - 1).unwrap_or(0);
    let idle_idx = snippet_idx.saturating_sub(1);
    let widths: Vec<usize> = (0..snippet_idx)
        .map(|index| {
            rows.iter()
                .map(|row| display_width(&row[index]))
                .max()
                .unwrap_or(0)
        })
        .collect();
    let indent = if multi_host { "    " } else { "  " };
    let used = indent.len() + widths.iter().sum::<usize>() + widths.len().saturating_mul(2);
    let snippet_budget = terminal_columns().saturating_sub(used).max(24);
    for row in &mut rows {
        if let Some(snippet) = row.get_mut(snippet_idx) {
            *snippet = ellipsize_width(snippet, snippet_budget);
        }
    }
    let mut out = String::new();
    let mut current_host = "";
    let mut row_index = 0;
    for group in &groups {
        if multi_host && group.host != current_host {
            if !out.is_empty() {
                out.push('\n');
            }
            if color {
                out.push_str("\x1b[1m");
                out.push_str(group.host);
                out.push_str("\x1b[0m\n");
            } else {
                out.push_str(group.host);
                out.push('\n');
            }
            current_host = group.host;
        } else if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&group_header(group, multi_host, color));
        out.push('\n');
        for agent in &group.agents {
            let mut cells = rows[row_index].clone();
            row_index += 1;
            if color {
                let padded = pad_cell(&cells[0], widths[0]);
                cells[0] = format!("{}{padded}\x1b[0m", agent.state.color());
            }
            out.push_str(indent);
            out.push_str(&join_row(&cells, &widths, idle_idx));
            out.push('\n');
        }
    }
    out
}

struct AgentGroup<'a> {
    host: &'a str,
    cwd: &'a str,
    agents: Vec<&'a LiveAgent>,
}

fn grouped_agents<'a>(agents: &'a [LiveAgent]) -> Vec<AgentGroup<'a>> {
    let mut groups: Vec<AgentGroup<'a>> = Vec::new();
    for agent in agents {
        if let Some(group) = groups
            .iter_mut()
            .find(|group| group.host == agent.host && group.cwd == agent.cwd)
        {
            group.agents.push(agent);
            continue;
        }
        groups.push(AgentGroup {
            host: &agent.host,
            cwd: &agent.cwd,
            agents: vec![agent],
        });
    }
    let multi_host = groups
        .iter()
        .map(|group| group.host)
        .collect::<HashSet<_>>()
        .len()
        > 1;
    for group in &mut groups {
        group.agents.sort_by(|left, right| {
            left.state
                .cmp(&right.state)
                .then_with(|| left.agent.cmp(&right.agent))
                .then_with(|| left.pane.cmp(&right.pane))
        });
    }
    groups.sort_by(|left, right| {
        let left_state = left
            .agents
            .iter()
            .map(|agent| agent.state)
            .min()
            .unwrap_or(AgentState::Unknown);
        let right_state = right
            .agents
            .iter()
            .map(|agent| agent.state)
            .min()
            .unwrap_or(AgentState::Unknown);
        if multi_host {
            host_rank(left.host)
                .cmp(&host_rank(right.host))
                .then(left.host.cmp(right.host))
                .then(left_state.cmp(&right_state))
                .then(left.cwd.cmp(right.cwd))
        } else {
            left_state.cmp(&right_state).then(left.cwd.cmp(right.cwd))
        }
    });
    groups
}

fn host_rank(host: &str) -> u8 {
    if host == "local" {
        0
    } else {
        1
    }
}

fn group_header(group: &AgentGroup<'_>, multi_host: bool, color: bool) -> String {
    let cwd = short_cwd(group.cwd);
    let first = group.agents[0];
    let title = if first.branch.is_empty() {
        cwd.clone()
    } else {
        format!("{cwd} · {}", first.branch)
    };
    let diff = first.diff_summary.as_str();
    let indent = if multi_host { "  " } else { "" };
    if !color {
        return if diff.is_empty() {
            format!("{indent}{title}")
        } else {
            format!("{indent}{title}  {diff}")
        };
    }
    let title = format!("\x1b[1m{title}\x1b[0m");
    if diff.is_empty() {
        return format!("{indent}{title}");
    }
    let diff = if diff == "-" {
        format!("\x1b[90m{diff}\x1b[0m")
    } else {
        format!("\x1b[33m{diff}\x1b[0m")
    };
    format!("{indent}{title}  {diff}")
}

fn pane_cells(agent: &LiveAgent) -> Vec<String> {
    vec![
        agent.state.as_str().to_owned(),
        agent.agent.clone(),
        agent.pane.clone(),
        if agent.session.is_empty() || numeric_session(&agent.session) {
            "-".to_owned()
        } else {
            ellipsize(&agent.session, SESSION_CHARS)
        },
        if agent.idle_secs == 0 {
            "-".to_owned()
        } else {
            format_idle(agent.idle_secs)
        },
        if agent.snippet.is_empty() {
            "-".to_owned()
        } else {
            agent.snippet.clone()
        },
    ]
}

fn numeric_session(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|character| character.is_ascii_digit())
}

fn join_row(cells: &[String], widths: &[usize], right_align_idx: usize) -> String {
    cells
        .iter()
        .enumerate()
        .map(|(index, cell)| match widths.get(index).copied() {
            None | Some(0) => cell.clone(),
            Some(width) if index == right_align_idx => pad_cell_left(cell, width),
            Some(width) => pad_cell(cell, width),
        })
        .collect::<Vec<_>>()
        .join("  ")
}

fn pad_cell(text: &str, width: usize) -> String {
    let len = display_width(text);
    if len >= width {
        text.to_owned()
    } else {
        format!("{text}{}", " ".repeat(width - len))
    }
}

fn pad_cell_left(text: &str, width: usize) -> String {
    let len = display_width(text);
    if len >= width {
        text.to_owned()
    } else {
        format!("{}{text}", " ".repeat(width - len))
    }
}

fn display_width(text: &str) -> usize {
    text.chars().map(char_display_width).sum()
}

fn char_display_width(ch: char) -> usize {
    if ch < ' ' || ch == '\u{7f}' {
        0
    } else if is_wide(ch) {
        2
    } else {
        1
    }
}

fn is_wide(ch: char) -> bool {
    matches!(
        ch,
        '\u{1100}'..='\u{115F}'
            | '\u{2329}'
            | '\u{232A}'
            | '\u{2E80}'..='\u{A4CF}'
            | '\u{AC00}'..='\u{D7A3}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{FE10}'..='\u{FE19}'
            | '\u{FE30}'..='\u{FE6F}'
            | '\u{FF00}'..='\u{FF60}'
            | '\u{FFE0}'..='\u{FFE6}'
            | '\u{1F300}'..='\u{1FAFF}'
    )
}

fn ellipsize_width(text: &str, max_cols: usize) -> String {
    if display_width(text) <= max_cols {
        return text.to_owned();
    }
    let keep = max_cols.saturating_sub(1);
    let mut out = String::new();
    let mut width = 0;
    for ch in text.chars() {
        let next = char_display_width(ch);
        if width + next > keep {
            break;
        }
        out.push(ch);
        width += next;
    }
    out.push('…');
    out
}

fn terminal_columns() -> usize {
    if let Ok(value) = env::var("COLUMNS") {
        if let Ok(width) = value.parse::<usize>() {
            if width >= 40 {
                return width;
            }
        }
    }
    #[cfg(unix)]
    {
        let mut size = libc::winsize {
            ws_row: 0,
            ws_col: 0,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: TIOCGWINSZ writes a winsize; STDOUT_FILENO is a live fd.
        if unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) } == 0 {
            let width = usize::from(size.ws_col);
            if width >= 40 {
                return width;
            }
        }
    }
    100
}

fn print_diffs(agents: &[LiveAgent]) {
    let mut seen = HashSet::new();
    for agent in agents {
        if !seen.insert((agent.host.as_str(), agent.cwd.as_str())) {
            continue;
        }
        let cwd = if agent.cwd.is_empty() {
            "-"
        } else {
            agent.cwd.as_str()
        };
        match agent
            .diff
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            Some(diff) => {
                println!();
                println!("== {} {cwd} {} ==", agent.host, agent.diff_summary);
                println!("{diff}");
            }
            None if agent.diff_summary != "-" && !agent.diff_summary.is_empty() => {
                println!();
                println!("== {} {cwd} {} ==", agent.host, agent.diff_summary);
                println!("(no textual diff)");
            }
            _ => {}
        }
    }
}

fn short_cwd(path: &str) -> String {
    if path.is_empty() {
        return "-".to_owned();
    }
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    let shortened = match parts.as_slice() {
        [] => path.to_owned(),
        [one] => (*one).to_owned(),
        [.., parent, name] if parent.eq_ignore_ascii_case("projects") => (*name).to_owned(),
        [.., parent, name] => format!("{parent}/{name}"),
    };
    if shortened.chars().count() <= CWD_CHARS {
        return shortened;
    }
    let kept: String = shortened
        .chars()
        .rev()
        .take(CWD_CHARS.saturating_sub(1))
        .collect();
    format!("…{}", kept.chars().rev().collect::<String>())
}

fn use_color() -> bool {
    io::stdout().is_terminal() && env::var_os("NO_COLOR").is_none()
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn state_dir() -> PathBuf {
    if let Some(dir) = env::var_os("AL_LIVE_STATE_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(runtime) = env::var_os("XDG_RUNTIME_DIR") {
        let path = PathBuf::from(runtime);
        if path.is_dir() {
            return path.join("al-live");
        }
    }
    env::temp_dir().join(format!("al-live-{}", std::process::id()))
}

fn memory_path() -> PathBuf {
    state_dir().join("panes.json")
}

fn load_memory() -> HashMap<String, PaneMemory> {
    let Ok(text) = fs::read_to_string(memory_path()) else {
        return HashMap::new();
    };
    let Ok(value) = serde_json::from_str::<HashMap<String, [u64; 2]>>(&text) else {
        return HashMap::new();
    };
    value
        .into_iter()
        .map(|(pane, [hash, changed_at])| (pane, PaneMemory { hash, changed_at }))
        .collect()
}

fn save_memory(memory: &HashMap<String, PaneMemory>) {
    let path = memory_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let value: HashMap<&str, [u64; 2]> = memory
        .iter()
        .map(|(pane, state)| (pane.as_str(), [state.hash, state.changed_at]))
        .collect();
    if let Ok(text) = serde_json::to_string(&value) {
        let _ = fs::write(path, text);
    }
}

fn shlex_split(value: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut chars = value.chars().peekable();
    let mut quote = None;
    while let Some(ch) = chars.next() {
        if let Some(active) = quote {
            if ch == '\\' && active == '"' {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
                continue;
            }
            if ch == active {
                quote = None;
            } else {
                current.push(ch);
            }
            continue;
        }
        match ch {
            '\'' | '"' => quote = Some(ch),
            ch if ch.is_whitespace() => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(ch),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

pub fn default_interval() -> u64 {
    DEFAULT_INTERVAL
}

#[cfg(test)]
mod tests {
    use super::*;

    fn process(pid: i32, command: &str, argv: &[&str]) -> Process {
        Process {
            pid,
            ppid: 1,
            pgid: pid,
            tpgid: pid,
            command: command.to_owned(),
            argv: argv.iter().map(|value| (*value).to_owned()).collect(),
        }
    }

    #[test]
    fn identifies_direct_and_wrapped_agents() {
        assert_eq!(
            identify_agent(&[process(8, "omlo", &["omlo"])], Some(8)).as_deref(),
            Some("omp")
        );
        assert_eq!(
            identify_agent(&[process(12, "agy", &["agy", "--continue"])], Some(12)).as_deref(),
            Some("antigravity")
        );
        assert_eq!(
            identify_agent(&[process(13, "agyo", &["agyo"])], Some(13)).as_deref(),
            Some("antigravity")
        );
        assert_eq!(
            identify_agent(&[process(17, "oclo", &["oclo", "--continue"])], Some(17))
                .as_deref(),
            Some("opencode")
        );
        assert_eq!(
            identify_agent(&[process(18, "opencode", &["opencode"])], Some(18))
                .as_deref(),
            Some("opencode")
        );
        assert_eq!(
            identify_agent(
                &[process(14, "bash", &["bash", "-c", "exec agy --continue"])],
                Some(14)
            )
            .as_deref(),
            Some("antigravity")
        );
        assert_eq!(
            identify_agent(
                &[process(15, "node", &["node", "/opt/bin/agy"])],
                Some(15)
            )
            .as_deref(),
            Some("antigravity")
        );
        assert_eq!(
            identify_agent(&[process(16, "antigravity", &["antigravity"])], Some(16)),
            None
        );
        assert_eq!(
            identify_agent(
                &[process(
                    9,
                    "node",
                    &["node", "/opt/pi-coding-agent/dist/cli.js"]
                )],
                Some(9)
            )
            .as_deref(),
            Some("pi")
        );
        assert_eq!(
            identify_agent(
                &[process(10, "bash", &["bash", "-c", "exec grok"])],
                Some(10)
            )
            .as_deref(),
            Some("grok")
        );
        assert_eq!(
            identify_agent(
                &[process(11, "node", &["node", "-e", "console.log(1)"])],
                Some(11)
            ),
            None
        );
    }

    #[test]
    fn tmux_names_recover_al_launchers() {
        assert_eq!(agent_from_tmux_name("omlo-sample-app"), Some("omp"));
        assert_eq!(agent_from_tmux_name("pilo-sample-app"), Some("pi"));
        assert_eq!(agent_from_tmux_name("notes"), None);
        assert_eq!(
            agent_from_tmux_name("agyo-sample-app"),
            Some("antigravity")
        );
        assert_eq!(agent_from_tmux_name("oclo-sample-app"), Some("opencode"));
        assert_eq!(agent_from_tmux_name("agy-sample-app"), None);
        assert_eq!(agent_from_tmux_name("antigravity-sample-app"), None);
    }

    #[test]
    fn screen_rules_beat_hash_idle() {
        assert_eq!(
            classify_screen("Working...\nreading src/lib.rs", "", false),
            AgentState::Working
        );
        assert_eq!(
            classify_screen("build failed\nFAILED cargo test", "", false),
            AgentState::Blocked
        );
        assert_eq!(
            classify_screen("Which target should I use?", "", false),
            AgentState::Asking
        );
        assert_eq!(
            classify_screen("1. keep going\n❯ accept", "", false),
            AgentState::Asking
        );
        assert_eq!(classify_screen("›", "", false), AgentState::Idle);
        assert_eq!(classify_screen("›", "", true), AgentState::Working);
        assert_eq!(
            classify_screen("I'll start thinking about the parser.\n", "", false),
            AgentState::Working
        );
        let mut stale = String::new();
        for _ in 0..20 {
            stale.push_str("I'll start thinking about the parser.\n");
            stale.push_str("test result: FAILED\n");
            stale.push_str("[1] example link\n");
        }
        stale.push_str("›\n");
        assert_eq!(classify_screen(&stale, "", false), AgentState::Idle);
        assert_eq!(
            classify_screen("I confirmed the refactor.", "", false),
            AgentState::Idle
        );
        assert_eq!(
            classify_screen("please confirm the path", "", false),
            AgentState::Asking
        );
    }

    #[test]
    fn parse_ps_rows() {
        let processes = parse_processes(
            "    10     1    10    10 omp omp --yolo\n    11    10    10    10 fish fish\n",
        );
        assert_eq!(processes[0].pid, 10);
        assert_eq!(processes[0].command, "omp");
        assert_eq!(processes[0].argv, ["omp", "--yolo"]);
    }

    #[test]
    fn parse_pane_line_keeps_cwd() {
        let pane =
            parse_pane_line("%12\tagents\tomlo-demo\t0\t1\t4242\t/workspace/demo\tomlo").unwrap();
        assert_eq!(pane.pane_id, "%12");
        assert_eq!(pane.cwd, "/workspace/demo");
        assert_eq!(pane.activity, 0);
        assert_eq!(pane.title, "omlo");
    }

    #[test]
    fn parse_snapshot_reads_panes_cwds_and_captures() {
        let snapshot = parse_snapshot(
            "AL_LIVE_1 tok\n\
             PANES\n\
             %3\ts\tw\t0\t0\t9\t/workspace/demo\ttitle\n\
             PS\n\
                 9     1     9     9 omp omp --yolo\n\
             CWDS\n\
             9\t/workspace/agent-cwd\n\
             CAPTURE tok %3\n\
             ENDCAPTURE %3\n\
             Working...\n\
             ENDCAPTURE tok %3\n",
        )
        .unwrap();
        assert_eq!(snapshot.panes[0].cwd, "/workspace/demo");
        assert_eq!(
            snapshot.proc_cwds.get(&9).map(String::as_str),
            Some("/workspace/agent-cwd")
        );
        assert_eq!(
            snapshot.captures.get("%3").map(String::as_str),
            Some("ENDCAPTURE %3\nWorking...")
        );
        assert_eq!(snapshot.processes[0].command, "omp");
    }

    #[test]
    fn agent_cwd_prefers_identified_process() {
        let pane = parse_pane_line("%3\ts\tw\t0\t0\t8\t/workspace/pane\ttitle").unwrap();
        let job = [process(8, "fish", &["fish"]), process(9, "omp", &["omp"])];
        let mut cwds = HashMap::new();
        cwds.insert(8, "/workspace/pane".to_owned());
        cwds.insert(9, "/workspace/agent-cwd".to_owned());
        assert_eq!(agent_cwd(&pane, &job, &cwds), "/workspace/agent-cwd");
    }

    #[test]
    fn keep_action_nudges_idle_and_skips_working_asking_picker() {
        assert_eq!(
            keep_action(AgentState::Idle, "→ Add a follow-up"),
            KeepAction::Nudge
        );
        assert_eq!(
            keep_action(AgentState::Blocked, "FAILED no device"),
            KeepAction::Nudge
        );
        assert_eq!(
            keep_action(AgentState::Working, "ctrl+c to stop"),
            KeepAction::SkipWorking
        );
        assert_eq!(
            keep_action(AgentState::Working, "→ Add a follow-up"),
            KeepAction::Nudge
        );
        assert_eq!(
            keep_action(AgentState::Asking, "Which file should I edit?"),
            KeepAction::SkipAsking
        );
        assert_eq!(
            keep_action(AgentState::Asking, "❯ accept\n❯ reject"),
            KeepAction::SkipPicker
        );
        assert!(composer_has_unknown_paste("→ [Pasted text #236 +7 lines]"));
        assert!(!composer_has_unknown_paste("→ Add a follow-up"));
        assert!(keep_composer_dirty(
            "→ [Pasted text #236 +7 lines]",
            "Continue from GOAL.md"
        ));
        assert!(keep_composer_dirty(
            "→ Add a follow-up\nContinue from GOAL.md",
            "Continue from GOAL.md"
        ));
        assert!(!keep_composer_dirty(
            "→ Add a follow-up",
            "Continue from GOAL.md"
        ));
        assert!(keep_still_unsent(
            "→ Add a follow-up\nContinue from GOAL.md",
            "Continue from GOAL.md"
        ));
        assert!(keep_submit_landed(
            "Working...\nesc to interrupt",
            "Continue from GOAL.md"
        ));
        assert!(keep_submit_landed(
            "Which file should I edit?",
            "Continue from GOAL.md"
        ));
        assert!(!keep_submit_landed(
            "→ Add a follow-up\nContinue from GOAL.md",
            "Continue from GOAL.md"
        ));
        let sitting = "\
Markdown table cells no longer split short ASCII tokens like P0.\n\
  →\n\
    Continue from GOAL.md. Do not idle-wait.\n\
  Cursor Grok 4.6 High · 24.3% · 8 files edited\n\
  ~/Projects/pi-rs · master\n";
        assert!(keep_composer_dirty(sitting, "Continue from GOAL.md"));
        assert!(keep_still_unsent(sitting, "Continue from GOAL.md"));
        assert!(!keep_submit_landed(sitting, "Continue from GOAL.md"));
        assert_eq!(keep_action(AgentState::Working, sitting), KeepAction::Nudge);
        let history_only = "\
Continue from GOAL.md. Do not idle-wait.\n\
                                                                                                   Goal active (1h)\n\
  → Add a follow-up\n\
  Cursor Grok 4.6 High · 24.3% · 8 files edited\n\
  ~/Projects/pi-rs · master\n";
        assert!(!keep_composer_dirty(history_only, "Continue from GOAL.md"));
        assert!(!keep_still_unsent(history_only, "Continue from GOAL.md"));
        assert!(keep_submit_landed(history_only, "Continue from GOAL.md"));
        let leftover_working = "\
⠀⠞ Working\n\
old assistant text\n\
more text\n\
still more\n\
and more\n\
last body\n\
Goal active (1h)\n\
  → Add a follow-up\n\
  Cursor Grok 4.6 High · 24.3%\n\
  ~/Projects/pi-rs · master\n";
        assert_eq!(
            keep_action(AgentState::Working, leftover_working),
            KeepAction::Nudge
        );
    }

    #[test]
    fn attention_agent_prefers_blocked_then_asking() {
        let blocked = live("blocked", AgentState::Blocked, "/workspace/a");
        let asking = live("asking", AgentState::Asking, "/workspace/b");
        let idle = live("idle", AgentState::Idle, "/workspace/c");
        assert_eq!(
            attention_agent(&[&idle, &asking, &blocked]).unwrap().agent,
            "blocked"
        );
        assert_eq!(attention_agent(&[&idle, &asking]).unwrap().agent, "asking");
        assert!(attention_agent(&[&idle]).is_err());
    }

    #[test]
    fn short_cwd_keeps_last_two_components() {
        assert_eq!(short_cwd(""), "-");
        assert_eq!(short_cwd("/workspace/demo"), "workspace/demo");
        assert_eq!(short_cwd("/workspace/projects/sample-app"), "sample-app");
        assert_eq!(
            short_cwd("/home/user/Projects/agent-loader"),
            "agent-loader"
        );
        let truncated = short_cwd("/a/very-long-parent-directory-name/project");
        assert!(truncated.starts_with('…'));
        assert!(truncated.ends_with("project"));
        assert!(truncated.chars().count() <= CWD_CHARS);
    }

    #[test]
    fn snippet_skips_tui_chrome() {
        assert_eq!(
            snippet(
                "I'll edit src/lib.rs\n\
                 Running  1.2k tokens\n\
                 Goal active (1h 2m)\n\
                 ────────────────────────────────\n\
                 Add a follow-up                          ctrl+c to stop\n\
                 Cursor Grok 4.6 High Fast · 10% · 2 files edited\n\
                   ~/Projects/sample-app · main\n"
            ),
            "Running 1.2k tokens"
        );
        assert_eq!(
            snippet(
                "Session compacted 2 times\n\
                 Next I will update the parser\n\
                 > gpt-5 > demo > v1 *3 > $12.00 10%\n\
                 ╰─ you                    \n"
            ),
            "Next I will update the parser"
        );
        assert_eq!(
            snippet(
                "Which file should I edit?\n\
                 ⠹ 10m > ◕ GPT-5.6-Sol > Goal 0 > 📁 demo > mast...\n"
            ),
            "Which file should I edit?"
        );
        assert_eq!(snippet("↑48M ↓7.4M R858M CH99.8% 65.9%/131k (auto)\n"), "");
        assert_eq!(snippet("(3.11.5) user@host ~/P/demo (master)>\n"), "");
        assert_eq!(snippet("~/Projects/demo (v2)\n"), "");
        assert_eq!(
            snippet("I'll edit src/lib.rs\n1 task\n"),
            "I'll edit src/lib.rs"
        );
        assert_eq!(
            snippet("ready\ngrok --resume 00000000-0000-0000-0000-000000000000\n"),
            "ready"
        );
        assert_eq!(snippet("done\nResume this session with:\n"), "done");
    }

    #[test]
    fn ticking_cursor_chrome_does_not_count_as_activity() {
        let idle = "\
Markdown table cells no longer split short ASCII tokens like P0.\n\
\n\
                                                                                                   Goal active (36m 48s)\n\
\n\
  → Add a follow-up\n\
\n\
  Cursor Grok 4.6 High · 24.3% · 8 files edited                                                          Run Everything\n\
  ~/Projects/pi-rs · master\n";
        let later = idle
            .replace("Goal active (36m 48s)", "Goal active (36m 51s)")
            .replace("24.3%", "24.4%");
        assert_eq!(
            pane_activity_key(idle, "al"),
            pane_activity_key(&later, "al")
        );
        assert_eq!(keep_action(AgentState::Idle, idle), KeepAction::Nudge);
        assert_eq!(keep_action(AgentState::Working, idle), KeepAction::Nudge);
        assert_eq!(
            keep_action(
                AgentState::Working,
                "Working...\nesc to interrupt\nGoal active (36m 51s)\nAdd a follow-up                          ctrl+c to stop\n"
            ),
            KeepAction::SkipWorking
        );
    }

    #[test]
    fn format_idle_uses_compact_units() {
        assert_eq!(format_idle(12), "12s");
        assert_eq!(format_idle(3043), "50m");
        assert_eq!(format_idle(7200), "2h");
        assert_eq!(format_idle(90000), "1d");
    }

    #[test]
    fn idle_since_uses_tmux_activity_not_first_sighting() {
        assert_eq!(idle_since(1_000, 875), 125);
        assert_eq!(idle_since(1_000, 0), 0);
        assert_eq!(idle_since(1_000, 1_500), 0);
    }

    #[test]
    fn parse_pane_line_reads_activity_before_title() {
        let pane =
            parse_pane_line("%12\tagents\tomlo-demo\t0\t1\t4242\t/workspace/demo\t875\tomlo")
                .unwrap();
        assert_eq!(pane.activity, 875);
        assert_eq!(pane.title, "omlo");
        assert_eq!(
            parse_pane_line("%12\tagents\tomlo-demo\t0\t1\t4242\t/workspace/demo\tomlo")
                .unwrap()
                .activity,
            0
        );
    }

    #[test]
    fn clean_worktree_summary_is_blank() {
        let git = GitInfo {
            inside: true,
            branch: "main".to_owned(),
            ..GitInfo::default()
        };
        assert_eq!(git.summary(), "");
        let mut agent = live("omp", AgentState::Idle, "/workspace/demo");
        agent.branch = "main".into();
        agent.diff_summary = git.summary();
        let header = group_header(
            &AgentGroup {
                host: "local",
                cwd: "/workspace/demo",
                agents: vec![&agent],
            },
            false,
            false,
        );
        assert_eq!(header, "workspace/demo · main");
        assert!(!header.contains("clean"));
    }

    #[test]
    fn live_picker_line_round_trips_host_pane_and_attach_target() {
        let mut agent = live("omp", AgentState::Asking, "/workspace/Projects/demo");
        agent.host = "host-a".into();
        agent.session = "omlo-demo".into();
        agent.pane = "%12".into();
        agent.target = "omlo-demo:0.1".into();
        agent.branch = "master".into();
        agent.diff_summary = "clean".into();
        agent.snippet = "Which file?\there".into();
        let line = format_live_picker_line(&agent, false);
        assert!(!line.split('\t').next().unwrap().contains('\t'));
        let key = parse_live_picker_line(&line).unwrap();
        assert_eq!(key.host, "host-a");
        assert_eq!(key.pane, "%12");
        assert_eq!(key.session, "omlo-demo");
        assert_eq!(key.target, "=omlo-demo:0.1");
        assert_eq!(attach_target(&agent), "=omlo-demo:0.1");
        assert_eq!(
            crate::remote::argv_with(
                crate::remote::RemoteTool::Mosh,
                "host-a",
                &["tmux", "attach-session", "-t", "=omlo-demo:0.1"],
                true
            ),
            [
                "mosh",
                "--",
                "host-a",
                "tmux",
                "attach-session",
                "-t",
                "=omlo-demo:0.1"
            ]
        );
        assert_eq!(
            crate::remote::argv_with(
                crate::remote::RemoteTool::Ssh,
                "host-a",
                &["tmux", "attach-session", "-t", "=omlo-demo:0.1"],
                true
            ),
            [
                "ssh",
                "-tt",
                "-o",
                "ConnectTimeout=10",
                "-o",
                "ConnectionAttempts=1",
                "--",
                "host-a",
                "tmux",
                "attach-session",
                "-t",
                "=omlo-demo:0.1"
            ]
        );
        agent.host = "local".into();
        assert_eq!(
            attach_argv(&agent, true),
            ["tmux", "switch-client", "-t", "=omlo-demo:0.1"]
        );
        assert_eq!(
            attach_argv(&agent, false),
            ["tmux", "attach-session", "-t", "=omlo-demo:0.1"]
        );
    }

    #[test]
    fn format_table_groups_panes_under_worktree() {
        let mut agent = live("agent", AgentState::Idle, "/workspace/Projects/demo");
        agent.session = "28".into();
        agent.pane = "%8".into();
        agent.branch = "main".into();
        agent.diff_summary = "+12/-3 ?1".into();
        agent.idle_secs = 3043;
        agent.snippet = "Running 1.2k tokens".into();
        let mut other = live("omp", AgentState::Asking, "/workspace/Projects/demo");
        other.session = "omlo-demo".into();
        other.pane = "%9".into();
        other.branch = "main".into();
        other.diff_summary = "+12/-3 ?1".into();
        other.snippet = "Which file?".into();
        let table = format_table(&[agent, other], false);
        assert!(table.contains("demo · main  +12/-3 ?1"), "{table}");
        assert_eq!(table.matches("+12/-3 ?1").count(), 1);
        assert!(table.contains("%8"), "{table}");
        assert!(table.contains("50m"), "{table}");
        assert!(table.contains("Which file?"), "{table}");
        assert!(table.contains("omlo-demo"), "{table}");
        assert!(
            table.lines().any(|line| line.contains("asking")
                && line.contains("omp")
                && line.contains("%9")
                && line.contains("omlo-demo")
                && line.contains("-")
                && line.contains("Which file?")),
            "fixed columns should keep session and idle placeholders: {table}"
        );
        assert!(
            table.lines().any(|line| line.contains("idle")
                && line.contains("%8")
                && line.contains("50m")
                && line.contains("-")),
            "numeric sessions render as -: {table}"
        );
        let colored = format_table(
            &[live("agent", AgentState::Idle, "/workspace/Projects/demo")],
            true,
        );
        assert!(
            colored.contains("\x1b[92midle"),
            "idle should be green: {colored:?}"
        );
    }

    #[test]
    fn format_table_groups_multi_host_blocks() {
        let mut local = live("omp", AgentState::Working, "/workspace/Projects/demo");
        local.host = "local".into();
        local.session = "omlo-demo".into();
        local.pane = "%2".into();
        local.branch = "main".into();
        local.diff_summary = String::new();
        local.snippet = "editing".into();
        let mut remote = live("claude", AgentState::Blocked, "/workspace/Projects/other");
        remote.host = "host-b".into();
        remote.session = "cclo-other".into();
        remote.pane = "%7".into();
        remote.branch = "feat".into();
        remote.diff_summary = "+1/-0".into();
        remote.snippet = "Need approval".into();
        let table = format_table(&[local, remote], false);
        assert!(table.contains("local\n"), "{table}");
        assert!(table.contains("host-b\n"), "{table}");
        assert!(table.contains("demo · main"), "{table}");
        assert!(table.contains("other · feat  +1/-0"), "{table}");
        let local_pos = table.find("local\n").unwrap();
        let remote_pos = table.find("host-b\n").unwrap();
        assert!(local_pos < remote_pos, "{table}");
    }

    #[test]
    fn watch_frame_includes_label_counts_and_failed_hosts() {
        let agent = live("omp", AgentState::Asking, "/workspace/demo");
        let frame = render_watch_frame(
            "watch",
            std::slice::from_ref(&agent),
            3,
            &["host-b".to_owned()],
            false,
        );
        assert!(frame.starts_with("al watch  1 agents"), "{frame}");
        assert!(frame.contains("1 asking"), "{frame}");
        assert!(frame.contains("failed: host-b"), "{frame}");
        assert!(frame.contains("asking"), "{frame}");
        let empty = render_watch_frame("supervise", &[], 5, &[], false);
        assert!(empty.contains("al supervise  0 agents"), "{empty}");
        assert!(empty.contains("no live agents"), "{empty}");
    }

    #[test]
    fn attention_agent_reports_empty_and_idle_hosts_clearly() {
        assert!(attention_agent(&[])
            .unwrap_err()
            .to_string()
            .contains("no live agents"));
        let idle = live("omp", AgentState::Idle, "/workspace/demo");
        let working = live("pi", AgentState::Working, "/workspace/other");
        let err = attention_agent(&[&idle, &working]).unwrap_err().to_string();
        assert!(err.contains("no blocked or asking"), "{err}");
        assert!(err.contains("omp:idle"), "{err}");
        assert!(err.contains("pi:working"), "{err}");
    }

    #[test]
    fn pane_cells_always_use_fixed_placeholders() {
        let mut agent = live("omp", AgentState::Asking, "/workspace/demo");
        agent.session = "12".into();
        agent.idle_secs = 0;
        agent.snippet = String::new();
        assert_eq!(
            pane_cells(&agent),
            [
                "asking".to_owned(),
                "omp".to_owned(),
                "%1".to_owned(),
                "-".to_owned(),
                "-".to_owned(),
                "-".to_owned(),
            ]
        );
        agent.session = "omlo-demo".into();
        agent.idle_secs = 90;
        agent.snippet = "Which file?".into();
        assert_eq!(
            pane_cells(&agent),
            [
                "asking".to_owned(),
                "omp".to_owned(),
                "%1".to_owned(),
                "omlo-demo".to_owned(),
                "1m".to_owned(),
                "Which file?".to_owned(),
            ]
        );
    }

    #[test]
    fn idle_state_uses_a_visible_green() {
        assert_eq!(AgentState::Idle.color(), "\x1b[92m");
        assert_ne!(AgentState::Idle.color(), AgentState::Working.color());
        assert_ne!(AgentState::Idle.color(), AgentState::Asking.color());
        assert_ne!(AgentState::Idle.color(), AgentState::Blocked.color());
    }

    fn live(agent: &str, state: AgentState, cwd: &str) -> LiveAgent {
        LiveAgent {
            host: "local".to_owned(),
            session: "s".to_owned(),
            window: "w".to_owned(),
            pane: "%1".to_owned(),
            target: "s:0.0".to_owned(),
            cwd: cwd.to_owned(),
            agent: agent.to_owned(),
            branch: String::new(),
            diff_summary: "-".to_owned(),
            diff: None,
            state,
            idle_secs: 0,
            snippet: String::new(),
        }
    }

    #[test]
    fn parse_git_body_reads_status_stat_and_diff() {
        let git = parse_git_body(
            "## main...origin/main\n\
             M src/lib.rs\n\
             ?? scratch.rs\n\
             --STAT--\n\
              1 file changed, 12 insertions(+), 3 deletions(-)\n\
             --UNTRACKED--\n\
             scratch.rs\n\
             --DIFF--\n\
             diff --git a/src/lib.rs b/src/lib.rs\n\
             --STAT--\n\
             --DIFF--\n\
             --UNTRACKED--\n\
             still the patch\n",
        );
        assert!(git.inside);
        assert_eq!(git.branch, "main");
        assert_eq!(git.insertions, 12);
        assert_eq!(git.deletions, 3);
        assert_eq!(git.untracked, 1);
        assert_eq!(git.summary(), "+12/-3 ?1");
        assert!(git.diff.as_deref().is_some_and(|diff| {
            diff.contains("diff --git")
                && diff.contains("still the patch")
                && diff.contains("--STAT--")
                && diff.contains("Untracked:")
        }));
    }

    #[test]
    fn parse_git_body_empty_is_not_a_repo() {
        let git = parse_git_body("");
        assert!(!git.inside);
        assert_eq!(git.summary(), "-");
    }

    #[test]
    fn parse_snapshot_reads_git_blocks() {
        let snapshot = parse_snapshot(
            "AL_LIVE_1 tok\n\
             PANES\n\
             %3\ts\tw\t0\t0\t9\t/workspace/demo\ttitle\n\
             GITS\n\
             GIT tok /workspace/demo\n\
             ## feat\n\
              M README.md\n\
             --STAT--\n\
              1 file changed, 4 insertions(+)\n\
             ENDGIT /workspace/demo\n\
             ENDGIT tok /workspace/demo\n",
        )
        .unwrap();
        let git = snapshot.gits.get("/workspace/demo").unwrap();
        assert_eq!(git.branch, "feat");
        assert_eq!(git.insertions, 4);
        assert_eq!(git.summary(), "+4/-0");
    }

    #[test]
    fn inspect_git_reads_dirty_worktree() {
        if Command::new("git").arg("--version").output().is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let git = |args: &[&str]| {
            Command::new("git")
                .args(["-c", "user.name=al", "-c", "user.email=al@example.test"])
                .args(args)
                .current_dir(cwd)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .env("GIT_TERMINAL_PROMPT", "0")
                .status()
                .unwrap()
                .success()
        };
        assert!(git(&["init", "-q"]));
        std::fs::write(cwd.join("README.md"), "one\n").unwrap();
        assert!(git(&["add", "README.md"]));
        assert!(git(&["commit", "-qm", "init"]));
        std::fs::write(cwd.join("README.md"), "two\n").unwrap();
        std::fs::write(cwd.join("scratch.rs"), "fn main() {}\n").unwrap();
        let git = inspect_git(cwd.to_str().unwrap(), true);
        assert!(
            git.inside && (git.insertions > 0 || git.files > 0),
            "{git:?}"
        );
        assert_eq!(git.untracked, 1);
        assert!(git
            .diff
            .as_deref()
            .is_some_and(|diff| diff.contains("README.md") && diff.contains("Untracked:")));
    }

    #[test]
    fn dump_header_and_frame_id_require_token() {
        assert_eq!(parse_dump_header("AL_LIVE_1").unwrap(), None);
        assert_eq!(
            parse_dump_header("AL_LIVE_1 tok").unwrap().as_deref(),
            Some("tok")
        );
        assert!(parse_dump_header("AL_LIVE_1 to ken").is_err());
        assert!(parse_dump_header("NOPE").is_err());
        assert_eq!(
            frame_id("ENDCAPTURE tok %3", "ENDCAPTURE ", Some("tok")),
            Some("%3")
        );
        assert_eq!(frame_id("ENDCAPTURE %3", "ENDCAPTURE ", Some("tok")), None);
        assert_eq!(
            frame_id("GIT tok /workspace/demo", "GIT ", Some("tok")),
            Some("/workspace/demo")
        );
    }

    #[test]
    fn resolve_agent_matches_pane_cwd_and_attention() {
        let blocked = live("omp", AgentState::Blocked, "/workspace/a");
        let asking = live("pi", AgentState::Asking, "/workspace/b");
        let idle = live("agent", AgentState::Idle, "/workspace/demo");
        assert_eq!(
            resolve_agent(&[idle.clone(), asking.clone(), blocked.clone()], None, None)
                .unwrap()
                .agent,
            "omp"
        );
        assert_eq!(
            resolve_agent(std::slice::from_ref(&idle), Some("%1"), None)
                .unwrap()
                .cwd,
            "/workspace/demo"
        );
        assert_eq!(
            resolve_agent(std::slice::from_ref(&idle), Some("workspace/demo"), None)
                .unwrap()
                .agent,
            "agent"
        );
        assert!(resolve_agent(std::slice::from_ref(&idle), Some("s"), None).is_ok());
        assert!(resolve_agent(&[idle.clone(), asking.clone()], Some("pi"), None).is_ok());
        assert!(resolve_agent(&[blocked.clone(), blocked.clone()], Some("omp"), None).is_err());
        assert!(resolve_agent(&[idle.clone()], Some("missing"), None).is_err());

        let mut other = idle.clone();
        other.session = "other".into();
        other.pane = "%2".into();
        other.agent = "omp".into();
        assert_eq!(
            resolve_agent(&[idle.clone(), other.clone()], Some("s"), None)
                .unwrap()
                .agent,
            "agent"
        );
        assert_eq!(
            resolve_agent(&[idle.clone(), other.clone()], Some("omp"), Some("other"))
                .unwrap()
                .pane,
            "%2"
        );
        assert!(resolve_agent(&[idle.clone(), other], Some("omp"), Some("s")).is_err());
        assert!(resolve_agent(std::slice::from_ref(&idle), None, Some("missing")).is_err());
    }

    #[test]
    fn keep_selects_every_agent_in_a_tmux_session() {
        let mut executor = live("omp", AgentState::Idle, "/workspace/demo");
        executor.session = "demo-app".into();
        executor.pane = "%1".into();
        let mut reviewer = live("grok", AgentState::Working, "/workspace/demo");
        reviewer.session = "demo-app".into();
        reviewer.pane = "%2".into();
        reviewer.agent = "grok".into();
        let mut other = live("pi", AgentState::Idle, "/workspace/other");
        other.session = "other".into();
        other.pane = "%3".into();

        let in_session = [executor.clone(), reviewer.clone(), other.clone()];
        let session_only = resolve_keep_agents(&in_session, None, Some("demo-app")).unwrap();
        assert_eq!(
            session_only
                .iter()
                .map(|agent| agent.pane.as_str())
                .collect::<Vec<_>>(),
            ["%1", "%2"]
        );

        let named = resolve_keep_agents(&in_session, Some("demo-app"), None).unwrap();
        assert_eq!(
            named
                .iter()
                .map(|agent| agent.pane.as_str())
                .collect::<Vec<_>>(),
            ["%1", "%2"]
        );

        let pinned = resolve_keep_agents(&in_session, Some("omp"), Some("demo-app")).unwrap();
        assert_eq!(pinned.len(), 1);
        assert_eq!(pinned[0].pane, "%1");

        assert_eq!(
            resolve_agent(&[executor, reviewer], Some("demo-app"), None)
                .unwrap()
                .pane,
            "%1"
        );
        let everyone = resolve_keep_agents(&in_session, None, None).unwrap();
        assert_eq!(everyone.len(), 3);

        assert!(has_keep_selector(&KeepOptions {
            hosts: Vec::new(),
            target: None,
            session: Some("demo-app".to_owned()),
            message: String::new(),
            interval: 5,
            max_ticks: None,
        }));
        assert!(!has_keep_selector(&KeepOptions {
            hosts: Vec::new(),
            target: Some("  ".to_owned()),
            session: Some(String::new()),
            message: String::new(),
            interval: 5,
            max_ticks: None,
        }));
    }

    fn keep_opts(target: Option<&str>, session: Option<&str>) -> KeepOptions {
        KeepOptions {
            hosts: vec!["local".to_owned()],
            target: target.map(str::to_owned),
            session: session.map(str::to_owned),
            message: DEFAULT_KEEP_MESSAGE.to_owned(),
            interval: 5,
            max_ticks: None,
        }
    }

    #[test]
    fn keep_errors_when_selector_matches_nowhere() {
        let agents = [live("omp", AgentState::Idle, "/workspace/demo")];

        // Missing session/target resolve nowhere on any host -> error, not exit 0.
        let err = keep_outcome(
            &keep_opts(None, Some("no-such")),
            true,
            false,
            Some("local: no live agent in tmux session \"no-such\"".to_owned()),
        )
        .unwrap_err();
        assert!(err.to_string().contains("no-such"), "{err}");

        let err = keep_outcome(
            &keep_opts(Some("missing"), None),
            true,
            false,
            Some("local: no live agent matches \"missing\"".to_owned()),
        )
        .unwrap_err();
        assert!(err.to_string().contains("missing"), "{err}");

        // A selector still errors when every host failed to scan; keep scan detail.
        let err = keep_outcome(
            &keep_opts(Some("missing"), None),
            false,
            false,
            Some("scan local: tmux unavailable".to_owned()),
        )
        .unwrap_err();
        assert!(err.to_string().contains("tmux unavailable"), "{err}");

        // A selector matching any host stays a success even if others had none.
        assert!(keep_outcome(&keep_opts(Some("demo"), None), true, true, None).is_ok());

        // Selector matching agents that all resolve (skipped ones still count).
        assert_eq!(
            resolve_keep_agents(&agents, Some("omp"), None).unwrap().len(),
            1
        );

        // Bare supervise with no agents remains a non-error monitor tick.
        assert!(keep_outcome(&keep_opts(None, None), true, false, None).is_ok());
    }

    #[test]
    fn attach_git_falls_back_to_pane_cwd() {
        let mut agent = live("omp", AgentState::Idle, "/workspace/agent-cwd");
        agent.pane = "%9".to_owned();
        let mut snapshot = Snapshot::default();
        snapshot
            .panes
            .push(parse_pane_line("%9\ts\tw\t0\t0\t8\t/workspace/demo\ttitle").unwrap());
        snapshot.gits.insert(
            "/workspace/demo".to_owned(),
            GitInfo {
                inside: true,
                insertions: 4,
                deletions: 1,
                ..GitInfo::default()
            },
        );
        attach_git(std::slice::from_mut(&mut agent), &snapshot, GitMode::Status);
        assert_eq!(agent.diff_summary, "+4/-1");
        assert!(agent.diff.is_none());
        attach_git(std::slice::from_mut(&mut agent), &snapshot, GitMode::Off);
        assert_eq!(agent.diff_summary, "");
        assert!(agent.branch.is_empty());
        assert!(agent.diff.is_none());
    }

    #[test]
    fn pane_activity_hash_ignores_history_above_the_window() {
        let mut tail = String::new();
        for index in 0..STRUCT_LINES {
            tail.push_str(&format!("visible {index}\n"));
        }
        tail.push_str("›\n");
        let left = pane_activity_key(&format!("old thinking\n{tail}"), "title");
        let right = pane_activity_key(&format!("different prefix\n{tail}"), "title");
        assert_eq!(content_hash(&left), content_hash(&right));
        let changed = pane_activity_key(&format!("old thinking\n{tail}Working...\n"), "title");
        assert_ne!(content_hash(&left), content_hash(&changed));
    }

    #[test]
    fn agents_from_snapshot_skips_exited_named_windows() {
        let dir = tempfile::tempdir().unwrap();
        let _lock = MEMORY_LOCK.lock();
        unsafe {
            env::set_var("AL_LIVE_STATE_DIR", dir.path());
        }
        let snapshot = parse_snapshot(
            "AL_LIVE_1 tok\n\
             PANES\n\
             %3\ts\tomlo-demo\t0\t0\t9\t/workspace/demo\ttitle\n\
             %4\ts\tnotes\t0\t1\t10\t/tmp\tshell\n\
             PS\n\
                 9     1     9     9 fish fish\n\
                10     1    10    10 fish fish\n\
             CAPTURE tok %3\n\
             previous discussion\n\
             ›\n\
             ENDCAPTURE tok %3\n",
        )
        .unwrap();
        let agents = agents_from_snapshot("local", &snapshot);
        unsafe {
            env::remove_var("AL_LIVE_STATE_DIR");
        }
        assert!(agents.is_empty(), "{agents:?}");
    }

    #[test]
    fn agents_from_snapshot_keeps_live_processes() {
        let dir = tempfile::tempdir().unwrap();
        let _lock = MEMORY_LOCK.lock();
        unsafe {
            env::set_var("AL_LIVE_STATE_DIR", dir.path());
        }
        let snapshot = parse_snapshot(
            "AL_LIVE_1 tok\n\
             PANES\n\
             %3\ts\tomlo-demo\t0\t0\t9\t/workspace/demo\ttitle\n\
             %4\ts\tnotes\t0\t1\t10\t/tmp\tshell\n\
             PS\n\
                 9     1     9     9 omp omp --yolo\n\
                10     1    10    10 fish fish\n\
             CAPTURE tok %3\n\
             previous discussion\n\
             ›\n\
             ENDCAPTURE tok %3\n",
        )
        .unwrap();
        let agents = agents_from_snapshot("local", &snapshot);
        unsafe {
            env::remove_var("AL_LIVE_STATE_DIR");
        }
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].agent, "omp");
        assert_eq!(agents[0].cwd, "/workspace/demo");
        assert_eq!(agents[0].state, AgentState::Idle);
    }

    #[test]
    fn attach_all_plan_groups_sessions_by_host() {
        let mut local_a = live("omp", AgentState::Asking, "/workspace/a");
        local_a.session = "omlo-a".into();
        let mut local_b = live("pi", AgentState::Working, "/workspace/b");
        local_b.session = "pilo-b".into();
        let mut remote = live("claude", AgentState::Idle, "/workspace/c");
        remote.host = "host-b".into();
        remote.session = "cclo-c".into();
        let mut remote_dup = remote.clone();
        remote_dup.pane = "%9".into();
        let plan = attach_all_plan(&[local_b, remote, local_a, remote_dup]);
        assert_eq!(
            plan,
            [
                (
                    "local".to_owned(),
                    vec!["omlo-a".to_owned(), "pilo-b".to_owned()]
                ),
                ("host-b".to_owned(), vec!["cclo-c".to_owned()])
            ]
        );
        assert_eq!(
            session_attach_command("local", "omlo-a"),
            [
                "env",
                "-u",
                "TMUX",
                "tmux",
                "attach-session",
                "-t",
                "=omlo-a"
            ]
        );
        let remote = session_attach_command("host-b", "cclo-c");
        assert!(remote[0] == "mosh" || remote[0] == "ssh", "{remote:?}");
        assert!(remote.contains(&"host-b".to_owned()), "{remote:?}");
        assert!(remote.contains(&"=cclo-c".to_owned()), "{remote:?}");
        let spaced = session_attach_command("host-b", "my sess");
        assert!(
            spaced.contains(&"'=my sess'".to_owned()) || spaced.contains(&"=my sess".to_owned()),
            "{spaced:?}"
        );
    }

    #[test]
    fn escape_tmux_session_name_is_injective_and_tmux_safe() {
        assert_eq!(escape_tmux_session_name("x1"), "x1");
        assert_eq!(escape_tmux_session_name("foo.bar"), "foo_2ebar");
        assert_eq!(escape_tmux_session_name("foo_bar"), "foo_5fbar");
        assert_eq!(escape_tmux_session_name("a:b"), "a_3ab");
        assert_eq!(escape_tmux_session_name(""), "host");
        assert_ne!(
            escape_tmux_session_name("foo.bar"),
            escape_tmux_session_name("foo_bar")
        );
        for host in ["foo.bar", "foo_bar", "my.host.example", "a:b", "mühost"] {
            let escaped = escape_tmux_session_name(host);
            assert!(
                escaped
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'),
                "{host} -> {escaped}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn attach_all_creates_one_window_per_host_session() {
        if Command::new("tmux").arg("-V").output().is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let tmux_dir = dir.path().join("tmux");
        fs::create_dir_all(&tmux_dir).unwrap();
        let _lock = super::TMUX_TEST_LOCK.lock();
        struct IsolatedTmux {
            tmux_tmpdir: Option<std::ffi::OsString>,
            tmux: Option<std::ffi::OsString>,
            tmux_dir: std::path::PathBuf,
            root: std::path::PathBuf,
        }
        impl Drop for IsolatedTmux {
            fn drop(&mut self) {
                // Cleanup kills only the private -S socket inside this test tempdir; $TMUX stripped.
                let socket_dir = self
                    .tmux_dir
                    .join(format!("tmux-{}", unsafe { libc::geteuid() }));
                let socket = socket_dir.join("default");
                let may_stop = Command::new("tmux")
                    .env_remove("TMUX")
                    .arg("-S").arg(&socket)
                    .args(["list-sessions", "-F", "#{session_name}"])
                    .output()
                    .is_ok_and(|output| output.status.success()
                        && !String::from_utf8_lossy(&output.stdout).contains("omlo-agent-loader"));
                if socket_dir.starts_with(&self.root) && may_stop {
                    let _ = Command::new("tmux")
                        .env_remove("TMUX")
                        .arg("-S")
                        .arg(&socket)
                        .arg("kill-server")
                        .output();
                }
                unsafe {
                    match &self.tmux_tmpdir {
                        Some(value) => env::set_var("TMUX_TMPDIR", value),
                        None => env::remove_var("TMUX_TMPDIR"),
                    }
                    match &self.tmux {
                        Some(value) => env::set_var("TMUX", value),
                        None => env::remove_var("TMUX"),
                    }
                }
            }
        }
        let isolated = IsolatedTmux {
            tmux_tmpdir: env::var_os("TMUX_TMPDIR"),
            tmux: env::var_os("TMUX"),
            tmux_dir: tmux_dir.clone(),
            root: dir.path().to_path_buf(),
        };
        unsafe {
            env::set_var("TMUX_TMPDIR", &tmux_dir);
            env::remove_var("TMUX");
        }
        let socket = tmux_dir.join(format!("tmux-{}/default", unsafe { libc::geteuid() }));
        fs::create_dir_all(socket.parent().unwrap()).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(socket.parent().unwrap(), fs::Permissions::from_mode(0o700)).unwrap();
        }
        let tmux = |args: &[&str]| {
            Command::new("tmux")
                .env("TMUX_TMPDIR", &tmux_dir)
                .env_remove("TMUX")
                .args(["-f", "/dev/null"])
                .arg("-S")
                .arg(&socket)
                .args(args)
                .output()
                .unwrap()
        };
        let window_names = |target: &str| {
            String::from_utf8_lossy(&tmux(&["list-windows", "-t", target, "-F", "#W"]).stdout)
                .lines()
                .map(str::to_owned)
                .collect::<Vec<String>>()
        };
        // A user session colliding with the host name must survive untouched.
        assert!(tmux(&["new-session", "-d", "-s", "local", "-n", "user"])
            .status
            .success());
        assert!(tmux(&["new-session", "-d", "-s", "omlo-a", "-n", "w"])
            .status
            .success());
        assert!(tmux(&["new-session", "-d", "-s", "pilo-b", "-n", "w"])
            .status
            .success());
        let aggregate =
            create_host_aggregator("local", &["omlo-a".into(), "pilo-b".into()]).unwrap();
        assert_eq!(aggregate, "local-2");
        let names = window_names("=local-2");
        assert!(names.iter().any(|name| name == "omlo-a"), "{names:?}");
        assert!(names.iter().any(|name| name == "pilo-b"), "{names:?}");
        assert_eq!(
            String::from_utf8_lossy(
                &tmux(&[
                    "show-options",
                    "-v",
                    "-t",
                    "local-2",
                    "@al-aggregator"
                ])
                .stdout
            )
            .trim(),
            "1"
        );
        assert_eq!(
            String::from_utf8_lossy(
                &tmux(&["show-options", "-v", "-t", "local-2", "@al-host"]).stdout
            )
            .trim(),
            "local"
        );
        assert_eq!(
            String::from_utf8_lossy(
                &tmux(&[
                    "show-options",
                    "-w",
                    "-v",
                    "-t",
                    "local-2:omlo-a",
                    "@al-session"
                ])
                .stdout
            )
            .trim(),
            "omlo-a"
        );
        // A user window added inside the aggregate survives re-runs.
        assert!(tmux(&["new-window", "-d", "-t", "=local-2", "-n", "usershell"])
            .status
            .success());
        let again =
            create_host_aggregator("local", &["omlo-a".into(), "pilo-b".into()]).unwrap();
        assert_eq!(again, "local-2");
        let names = window_names("=local-2");
        assert_eq!(
            names.iter().filter(|name| *name == "omlo-a").count(),
            1,
            "{names:?}"
        );
        assert!(names.iter().any(|name| name == "usershell"), "{names:?}");
        assert_eq!(names.len(), 3, "{names:?}");
        assert_eq!(window_names("=local"), vec!["user".to_owned()]);
        // A newly live session is appended without touching existing windows.
        assert!(tmux(&["new-session", "-d", "-s", "cclo-c", "-n", "w"])
            .status
            .success());
        let third = create_host_aggregator(
            "local",
            &[
                "omlo-a".into(),
                "pilo-b".into(),
                "cclo-c".into(),
            ],
        )
        .unwrap();
        assert_eq!(third, "local-2");
        let names = window_names("=local-2");
        assert_eq!(names.len(), 4, "{names:?}");
        assert!(names.iter().any(|name| name == "cclo-c"), "{names:?}");
        assert!(names.iter().any(|name| name == "usershell"), "{names:?}");
        assert!(tmux(&["new-session", "-d", "-s", "hook-target"]).status.success());
        assert!(tmux(&["set-hook", "-g", "after-new-window", "run-shell 'exit 2'"]).status.success());
        let failed = create_host_aggregator("local", &["hook-target".into()]);
        assert!(failed.is_err());
        let names = window_names("=local-2");
        let marker = tmux(&["show-options", "-w", "-v", "-t", "local-2:hook-target", "@al-session"]);
        assert!(marker.status.success());
        assert_eq!(String::from_utf8_lossy(&marker.stdout).trim(), "hook-target");
        assert_eq!(names.iter().filter(|name| *name == "hook-target").count(), 1);
        assert!(tmux(&["set-hook", "-gu", "after-new-window"]).status.success());
        assert_eq!(create_host_aggregator("local", &["hook-target".into()]).unwrap(), "local-2");
        assert_eq!(window_names("=local-2"), names);
        drop(isolated);
    }

    #[test]
    fn switch_model_plans_translate_per_agent_and_reject_invalid_inputs() {
        let omp = plan_switch_model("omp", Some("cliproxy/grok-4"), Some("high")).unwrap();
        assert_eq!(omp.method, "slash_arg");
        assert_eq!(omp.steps.len(), 2);
        assert_eq!(
            omp.steps[0].kind,
            SwitchModelStepKind::Command("/model cliproxy/grok-4".to_owned())
        );
        assert_eq!(
            omp.steps[1].kind,
            SwitchModelStepKind::CycleOmpThinking("high".to_owned())
        );

        let claude = plan_switch_model("claude", Some("opus"), Some("high")).unwrap();
        assert_eq!(claude.method, "slash_arg");
        assert_eq!(
            claude.steps[0].kind,
            SwitchModelStepKind::Command("/model opus".to_owned())
        );
        assert_eq!(
            claude.steps[1].kind,
            SwitchModelStepKind::Command("/effort high".to_owned())
        );

        let agy = plan_switch_model("antigravity", Some("gemini-4-neon-medium"), Some("low")).unwrap();
        assert_eq!(agy.method, "slash_arg");
        assert_eq!(
            agy.steps[0].kind,
            SwitchModelStepKind::Command("/model gemini-4-neon-medium".to_owned())
        );
        assert_eq!(
            agy.steps[1].kind,
            SwitchModelStepKind::Command("/effort low".to_owned())
        );

        let codex = plan_switch_model("codex", Some("astra"), Some("high")).unwrap();
        assert_eq!(codex.method, "slash_arg");
        assert_eq!(codex.steps.len(), 1);
        assert_eq!(
            codex.steps[0].kind,
            SwitchModelStepKind::Command("/model astra --reasoning=high".to_owned())
        );

        let codex_effort_only = plan_switch_model("codex", None, Some("low")).unwrap();
        assert_eq!(codex_effort_only.method, "slash_arg");
        assert_eq!(codex_effort_only.steps.len(), 1);
        assert_eq!(
            codex_effort_only.steps[0].kind,
            SwitchModelStepKind::Command("/model --reasoning=low".to_owned())
        );

        let cursor = plan_switch_model("agent", Some("auto"), None).unwrap();
        assert_eq!(cursor.method, "slash_arg");
        assert_eq!(cursor.steps.len(), 2);
        assert_eq!(
            cursor.steps[0].kind,
            SwitchModelStepKind::Command("/model auto".to_owned())
        );
        assert_eq!(
            cursor.steps[1].kind,
            SwitchModelStepKind::ConfirmIfPicker { required: false }
        );

        let pi_plan = plan_switch_model("pi", Some("openai/gpt-5"), Some("high")).unwrap();
        assert_eq!(pi_plan.method, "slash_arg");
        assert_eq!(pi_plan.steps.len(), 3);
        assert_eq!(
            pi_plan.steps[1].kind,
            SwitchModelStepKind::ConfirmIfPicker { required: false }
        );
        assert_eq!(
            pi_plan.steps[2].kind,
            SwitchModelStepKind::Command("/thinking high".to_owned())
        );

        let omp_effort_only = plan_switch_model("omp", None, Some("medium")).unwrap();
        assert_eq!(omp_effort_only.method, "key_cycle");
        assert_eq!(
            omp_effort_only.steps[0].kind,
            SwitchModelStepKind::CycleOmpThinking("medium".to_owned())
        );

        assert!(plan_switch_model("opencode", None, Some("high")).is_err());

        let effort_only = plan_switch_model("grok", None, Some("medium")).unwrap();
        assert_eq!(effort_only.method, "effort_command");
        assert_eq!(effort_only.steps.len(), 1);
        assert_eq!(
            effort_only.steps[0].kind,
            SwitchModelStepKind::Command("/effort medium".to_owned())
        );

        let opencode_picker = plan_switch_model("opencode", None, None).unwrap();
        assert_eq!(opencode_picker.method, "slash_picker");
        assert_eq!(
            opencode_picker.steps[0].kind,
            SwitchModelStepKind::Command("/models".to_owned())
        );

        let opencode_filter =
            plan_switch_model("opencode", Some("opencode/claude-opus-5"), Some("high")).unwrap();
        assert_eq!(opencode_filter.method, "slash_picker_filter");
        assert_eq!(opencode_filter.steps.len(), 3);
        assert_eq!(
            opencode_filter.steps[0].kind,
            SwitchModelStepKind::Command("/models".to_owned())
        );
        assert_eq!(
            opencode_filter.steps[1].kind,
            SwitchModelStepKind::FilterPicker {
                requested: "opencode/claude-opus-5".to_owned(),
                filter: "opencode/claude-opus-5".to_owned(),
                provider: Some("opencode".to_owned()),
            }
        );
        assert_eq!(
            opencode_filter.steps[2].kind,
            SwitchModelStepKind::OpenCodeEffortPicker(Some("high".to_owned()))
        );

        let droid_filter = plan_switch_model("droid", Some("opus"), None).unwrap();
        assert_eq!(droid_filter.method, "slash_picker_filter");
        assert_eq!(
            droid_filter.steps[0].kind,
            SwitchModelStepKind::Command("/model".to_owned())
        );
        assert_eq!(
            droid_filter.steps[1].kind,
            SwitchModelStepKind::FilterPicker {
                requested: "opus".to_owned(),
                filter: "opus".to_owned(),
                provider: None,
            }
        );

        assert!(plan_switch_model("dsh", Some("deepseek"), None).is_err());
        assert!(plan_switch_model("droid", Some("opus"), Some("high")).is_err());
        assert!(plan_switch_model("omp", Some("bad\nline"), None).is_err());
        assert!(plan_switch_model("omp", Some("   "), None).is_err());
        assert!(plan_switch_model("omp", Some("opus /compact"), None).is_err());
        assert!(plan_switch_model("omp", Some("-flag"), None).is_err());
        assert!(plan_switch_model("omp", Some("opus\\"), None).is_err());
        assert!(plan_switch_model("omp", Some("opus\u{2028}next"), None).is_err());
        assert!(plan_switch_model("omp", None, Some("bogus")).is_err());
    }

    #[test]
    fn execute_switch_model_enforces_capture_picker_and_web_guards() {
        let mut agent = LiveAgent {
            host: "local".to_owned(),
            session: "oclo-demo".to_owned(),
            window: "opencode".to_owned(),
            pane: "%12".to_owned(),
            target: "oclo-demo:0.0".to_owned(),
            cwd: "/workspace/demo".to_owned(),
            agent: "opencode".to_owned(),
            branch: String::new(),
            diff_summary: String::new(),
            diff: None,
            state: AgentState::Idle,
            idle_secs: 0,
            snippet: String::new(),
        };
        let plan = plan_switch_model("opencode", Some("opencode/claude-opus-5"), Some("high")).unwrap();

        // Capture error fails closed without delivering.
        let mut delivered = Vec::new();
        let err = execute_switch_model_plan(
            &agent,
            &plan,
            || bail!("pane vanished"),
            |cmd| {
                delivered.push(cmd.to_owned());
                Ok(())
            },
            |_| Ok(()),
            |_| Ok(()),
            |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("capturing pane"));
        assert!(delivered.is_empty());

        // Picker already open fails closed.
        let err = execute_switch_model_plan(
            &agent,
            &plan,
            || Ok("Select model\n↑↓ to navigate · enter to select · esc to cancel".to_owned()),
            |cmd| {
                delivered.push(cmd.to_owned());
                Ok(())
            },
            |_| Ok(()),
            |_| Ok(()),
            |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("interactive picker open"));
        assert!(delivered.is_empty());

        // Step 2 refuses to type filter if picker never opens, and reports step 1 was sent.
        let mut delivered = Vec::new();
        let err = execute_switch_model_plan(
            &agent,
            &plan,
            || Ok("opencode prompt >".to_owned()),
            |cmd| {
                delivered.push(cmd.to_owned());
                Ok(())
            },
            |_| Ok(()),
            |_| Ok(()),
            |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("model picker did not appear"));
        assert!(err.to_string().contains("/models"));
        assert_eq!(delivered, vec!["/models"]);

        // Step 2 + Step 3 succeed once capture confirms model picker, candidate match, and effort sub-picker.
        let mut delivered = Vec::new();
        let mut typed = Vec::new();
        let mut calls = 0usize;
        let sent = execute_switch_model_plan(
            &agent,
            &plan,
            || {
                calls += 1;
                match calls {
                    1 => Ok("opencode prompt >".to_owned()),
                    2 => Ok("Models\nConnect provider ctrl+a  Favorite ctrl+f".to_owned()),
                    3 => Ok("Select model   esc\nopencode/claude-opus-5\n● opencode/claude-opus-5\nConnect provider ctrl+a  Favorite ctrl+f".to_owned()),
                    4 | 5 => Ok("Search\nDefault\nlow\nmedium\nhigh\nxhigh".to_owned()),
                    _ => Ok("Build · Claude Opus 5 · high\nopencode prompt >".to_owned()),
                }
            },
            |cmd| {
                delivered.push(cmd.to_owned());
                Ok(())
            },
            |text| {
                typed.push(text.to_owned());
                Ok(())
            },
            |_| Ok(()),
            |_| {},
        )
        .unwrap();
        assert_eq!(sent, vec!["/models", "opencode/claude-opus-5", "C-m", "high"]);
        assert_eq!(delivered, vec!["/models", "high"]);
        assert_eq!(typed, vec!["opencode/claude-opus-5"]);

        // OMP thinking cycle presses BTab until target glyph appears.
        let omp_agent = LiveAgent {
            agent: "omp".to_owned(),
            session: "omlo-demo".to_owned(),
            window: "omp".to_owned(),
            ..agent.clone()
        };
        let omp_plan = plan_switch_model("omp", None, Some("medium")).unwrap();
        let mut keys = Vec::new();
        let mut omp_calls = 0usize;
        let omp_sent = execute_switch_model_plan(
            &omp_agent,
            &omp_plan,
            || {
                omp_calls += 1;
                if omp_calls <= 2 {
                    Ok("π > ◑ grok-4 > 📁 demo".to_owned())
                } else {
                    Ok("π > ◒ grok-4 > 📁 demo".to_owned())
                }
            },
            |_| Ok(()),
            |_| Ok(()),
            |k| {
                keys.push(k.to_owned());
                Ok(())
            },
            |_| {},
        )
        .unwrap();
        assert_eq!(omp_sent, vec!["BTab"]);
        assert_eq!(keys, vec!["BTab"]);

        // Effort picker detector rejects model picker and ordinary prose, accepts effort rows.
        assert!(!is_opencode_effort_picker_open(
            "Models\nConnect provider ctrl+a  Favorite ctrl+f\nDefault\nlow\nhigh"
        ));
        assert!(!is_opencode_effort_picker_open(
            "The default setting is high accuracy."
        ));
        assert!(is_opencode_effort_picker_open(
            "Select effort\n> Default\n  low\n  medium\n  high"
        ));
        assert!(is_opencode_effort_picker_open(
            "              Select variant                                   esc\n              Search\n   ┃          Default\n   ┃  Ask     low\n   ┃  Buil    high"
        ));
        assert_eq!(parse_omp_status_line_effort("The glyph ◒ appeared in prose"), None);
        assert_eq!(parse_omp_status_line_effort("π > ◒ grok-4 > 📁 demo"), Some('◒'));
        assert_eq!(canonical_agent("cursor-agent"), Some("agent"));

        // Web-only launcher pane is rejected.
        agent.session = "ocwo-demo".to_owned();
        let err = execute_switch_model_plan(
            &agent,
            &plan,
            || Ok("listening on http://0.0.0.0:4096".to_owned()),
            |_| Ok(()),
            |_| Ok(()),
            |_| Ok(()),
            |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("web-only"));
    }

    #[test]
    fn omp_status_line_effort_ignores_transcript_quotes_and_missing_footer() {
        let screen = "> ● done\n╰─ \nπ > ◔ grok-4 > 📁 pi-rs > 38%";
        assert_eq!(parse_omp_status_line_effort(screen), Some('◔'));
        assert_eq!(parse_omp_status_line_effort("> ● done"), None);
        assert_eq!(parse_omp_status_line_effort("> π > ● done\n╰─ "), None);
        assert_eq!(parse_omp_status_line_effort("π > ●"), None);
        assert_eq!(parse_omp_status_line_effort("π > ● done"), None);
        assert_eq!(parse_omp_status_line_effort("π ● done > note"), None);
        assert_eq!(parse_omp_status_line_effort("π ● reached 100%"), None);
        assert_eq!(parse_omp_status_line_effort("π > ● reached 100%"), None);
        assert_eq!(parse_omp_status_line_effort("π wrote > ● done"), None);
        assert_eq!(parse_omp_status_line_effort("π > ● done\n╰─ "), None);
        assert_eq!(
            parse_omp_status_line_effort(
                "π > ● old > 📁 demo\n╰─ \n⠹ 10m > ◕ GPT-5.6-Sol > Goal 0 > 📁 demo"
            ),
            None
        );
        assert_eq!(
            parse_omp_status_line_effort("π > ◔ grok-4 > 38%"),
            Some('◔')
        );
        assert_eq!(
            parse_omp_status_line_effort("π > ◔ grok-4 > 📁 pi-rs > ●-branch > 38%"),
            Some('◔')
        );
        assert_eq!(
            parse_omp_status_line_effort("π 10m > ◕ GPT-5.6-Sol > Goal 0 > 📁 demo > mast..."),
            Some('◕')
        );
        assert_eq!(
            parse_omp_status_line_effort("π ◔ grok-4 > 📁 pi-rs > 38%"),
            Some('◔')
        );
        assert_eq!(
            parse_omp_status_line_effort("π > ◔ grok-4 📁 pi-rs"),
            Some('◔')
        );
        assert_eq!(
            parse_omp_status_line_effort("π > ● old > 📁 old\n╰─ \nπ > ◔ grok-4 > 📁 pi-rs > 38%"),
            Some('◔')
        );

        let omp_agent = LiveAgent {
            host: "local".to_owned(),
            session: "omlo-demo".to_owned(),
            window: "omp".to_owned(),
            pane: "%12".to_owned(),
            target: "omlo-demo:0.0".to_owned(),
            cwd: "/workspace/demo".to_owned(),
            agent: "omp".to_owned(),
            branch: String::new(),
            diff_summary: String::new(),
            diff: None,
            state: AgentState::Idle,
            idle_secs: 0,
            snippet: String::new(),
        };
        let max_plan = plan_switch_model("omp", None, Some("max")).unwrap();

        let mut keys = Vec::new();
        let err = execute_switch_model_plan(
            &omp_agent,
            &max_plan,
            || Ok("> ● done\n╰─ \nπ > ◔ grok-4 > 📁 pi-rs > 38%".to_owned()),
            |_| Ok(()),
            |_| Ok(()),
            |k| {
                keys.push(k.to_owned());
                Ok(())
            },
            |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("not available"));
        assert_eq!(keys.len(), OMP_MAX_CYCLE_PRESSES);

        let mut keys = Vec::new();
        let err = execute_switch_model_plan(
            &omp_agent,
            &max_plan,
            || Ok("> ● done".to_owned()),
            |_| Ok(()),
            |_| Ok(()),
            |k| {
                keys.push(k.to_owned());
                Ok(())
            },
            |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("could not identify omp status bar effort"));
        assert!(keys.is_empty());

        let mut calls = 0usize;
        let err = execute_switch_model_plan(
            &omp_agent,
            &max_plan,
            || {
                calls += 1;
                if calls <= 2 {
                    Ok("π > ◔ grok-4 > 📁 pi-rs > 38%".to_owned())
                } else {
                    Ok("status vanished".to_owned())
                }
            },
            |_| Ok(()),
            |_| Ok(()),
            |_| Ok(()),
            |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("lost omp status bar effort"));
    }

    #[test]
    fn prompt_draft_guard_blocks_unsent_drafts_and_allows_empty_or_placeholder() {
        assert_eq!(
            detect_populated_prompt_draft("omp", "done\n╰─ fix this bug please\nπ > ◔ grok-4 > 📁 pi-rs > 38%"),
            Some("fix this bug please".to_owned())
        );
        assert_eq!(
            detect_populated_prompt_draft("pi", "╰─ draft\n╰──────╯\nπ > ◔ grok-4 > 📁 pi-rs > 38%"),
            Some("draft".to_owned())
        );
        assert_eq!(
            detect_populated_prompt_draft(
                "rpi",
                "│ stale text above box │\n╰─  ───────────╯\nπ > ◔ grok-4 > 📁 pi-rs > 38%"
            ),
            None
        );
        assert_eq!(
            detect_populated_prompt_draft(
                "rpi",
                "│ stale text above box │\n╭──────────────╮\n│              │\n╰──────────────╯"
            ),
            None
        );
        assert_eq!(
            detect_populated_prompt_draft(
                "rpi",
                "╭──────────────╮\n│ fix rpi box  │\n╰──────────────╯\nπ > ◔ grok-4 > 📁 pi-rs > 38%"
            ),
            Some("fix rpi box".to_owned())
        );
        assert_eq!(
            detect_populated_prompt_draft("omp", "╰─ line 1\n   line 2\n╰──────╯"),
            Some("line 1\nline 2".to_owned())
        );
        assert_eq!(
            detect_populated_prompt_draft("codex", "› line 1\n  line 2"),
            Some("line 1\nline 2".to_owned())
        );
        assert_eq!(
            detect_populated_prompt_draft("grok", "> line 1\n  line 2"),
            Some("line 1\nline 2".to_owned())
        );
        assert_eq!(
            detect_populated_prompt_draft("codex", "› fix build\ngpt-5 · 82% left"),
            Some("fix build".to_owned())
        );
        assert_eq!(
            detect_populated_prompt_draft("claude", "❯ fix build\nclaude · 38% context"),
            Some("fix build".to_owned())
        );
        assert_eq!(
            detect_populated_prompt_draft("opencode", "> fix build\nctrl+p commands"),
            Some("fix build".to_owned())
        );
        assert_eq!(
            detect_populated_prompt_draft("codex", "› old prompt\nAssistant answer line"),
            None
        );
        assert_eq!(
            detect_populated_prompt_draft("rpi", "╰─ "),
            None
        );
        assert_eq!(
            detect_populated_prompt_draft("omp", "> ● done\n╰─ \nπ > ◔ grok-4 > 📁 pi-rs > 38%"),
            None
        );
        assert_eq!(
            detect_populated_prompt_draft("claude", "ok\n────────\n❯ hello world\n────────\n  ? for shortcuts"),
            Some("hello world".to_owned())
        );
        assert_eq!(
            detect_populated_prompt_draft("claude", "❯ "),
            None
        );
        assert_eq!(
            detect_populated_prompt_draft("codex", "› "),
            None
        );
        assert_eq!(
            detect_populated_prompt_draft("codex", "› Ask anything..."),
            None
        );
        assert_eq!(
            detect_populated_prompt_draft("grok", "> Type a message..."),
            None
        );
        assert_eq!(
            detect_populated_prompt_draft("opencode", "> Message..."),
            None
        );
        assert_eq!(
            detect_populated_prompt_draft("opencode", "> "),
            None
        );
        assert_eq!(
            detect_populated_prompt_draft("droid", "> fix tests"),
            Some("fix tests".to_owned())
        );
        assert_eq!(
            detect_populated_prompt_draft("antigravity", "› check build"),
            Some("check build".to_owned())
        );
        assert_eq!(
            detect_populated_prompt_draft("agent", "→ Add a follow-up   ctrl+c to stop"),
            None
        );
        assert_eq!(
            detect_populated_prompt_draft("agent", "→ fix tests"),
            Some("fix tests".to_owned())
        );

        let omp_agent = LiveAgent {
            host: "local".to_owned(),
            session: "omlo-demo".to_owned(),
            window: "omp".to_owned(),
            pane: "%12".to_owned(),
            target: "omlo-demo:0.0".to_owned(),
            cwd: "/workspace/demo".to_owned(),
            agent: "omp".to_owned(),
            branch: String::new(),
            diff_summary: String::new(),
            diff: None,
            state: AgentState::Idle,
            idle_secs: 0,
            snippet: String::new(),
        };
        let omp_plan = plan_switch_model("omp", Some("cliproxy/grok-4"), None).unwrap();
        let mut delivered = Vec::new();
        let mut keys = Vec::new();
        let err = execute_switch_model_plan(
            &omp_agent,
            &omp_plan,
            || Ok("╰─ fix this bug please\nπ > ◔ grok-4 > 📁 pi-rs > 38%".to_owned()),
            |cmd| {
                delivered.push(cmd.to_owned());
                Ok(())
            },
            |_| Ok(()),
            |k| {
                keys.push(k.to_owned());
                Ok(())
            },
            |_| {},
        )
        .unwrap_err();
        assert!(err
            .to_string()
            .contains("pane prompt already contains an unsent draft; clear or submit it before switching model"));
        assert!(delivered.is_empty());
        assert!(keys.is_empty());

        let claude_agent = LiveAgent {
            agent: "claude".to_owned(),
            session: "cclo-demo".to_owned(),
            window: "claude".to_owned(),
            ..omp_agent.clone()
        };
        let claude_plan = plan_switch_model("claude", Some("opus"), None).unwrap();
        let mut delivered = Vec::new();
        let err = execute_switch_model_plan(
            &claude_agent,
            &claude_plan,
            || Ok("1. Run tests\n2. Check logs\n──────\n❯ hello world\n──────\n  ? for shortcuts".to_owned()),
            |cmd| {
                delivered.push(cmd.to_owned());
                Ok(())
            },
            |_| Ok(()),
            |_| Ok(()),
            |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("unsent draft"));
        assert!(delivered.is_empty());

        let err = execute_switch_model_plan(
            &claude_agent,
            &claude_plan,
            || Ok("done\n──────\n❯ \n──────\n  ? for shortcuts".to_owned()),
            |_| Ok(()),
            |_| Ok(()),
            |_| Ok(()),
            |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("unconfirmed"));

        let mut claude_calls = 0usize;
        let sent = execute_switch_model_plan(
            &claude_agent,
            &claude_plan,
            || {
                claude_calls += 1;
                if claude_calls == 1 {
                    Ok("done\n──────\n❯ \n──────\n  ? for shortcuts".to_owned())
                } else {
                    Ok("done\n  ⎿ \u{00a0}Set model to Opus 5 and saved as your default\n──────\n❯ \n──────\n  ? for shortcuts".to_owned())
                }
            },
            |_| Ok(()),
            |_| Ok(()),
            |_| Ok(()),
            |_| {},
        )
        .unwrap();
        assert_eq!(sent, vec!["/model opus"]);

        let err = execute_switch_model_plan(
            &claude_agent,
            &claude_plan,
            || Ok("❯ accept\n❯ reject".to_owned()),
            |_| Ok(()),
            |_| Ok(()),
            |_| Ok(()),
            |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("interactive picker open"));
    }

    #[test]
    fn pane_switch_lock_rejects_overlap_and_serializes_same_pane() {
        let dir = tempfile::tempdir().unwrap();
        let locks_dir = dir.path().join("locks");
        let short = std::time::Duration::from_millis(80);
        let guard = acquire_pane_switch_lock_in(&locks_dir, "local", "%12", short).unwrap();

        let err = match acquire_pane_switch_lock_in(&locks_dir, "local", "%12", short) {
            Ok(_) => panic!("second lock on same (host, pane) must fail while held"),
            Err(err) => err,
        };
        assert!(err.to_string().contains("busy with another model switch"));

        let _other_pane = acquire_pane_switch_lock_in(&locks_dir, "local", "%13", short).unwrap();
        let _other_host = acquire_pane_switch_lock_in(&locks_dir, "remote", "%12", short).unwrap();
        drop(guard);

        let _reacquired = acquire_pane_switch_lock_in(&locks_dir, "local", "%12", short).unwrap();
        drop(_reacquired);

        let active = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let max_active = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let wait = std::time::Duration::from_secs(2);
        let mut handles = Vec::new();
        for _ in 0..2 {
            let lock_dir = locks_dir.clone();
            let active = active.clone();
            let max_active = max_active.clone();
            handles.push(std::thread::spawn(move || {
                let _lock = acquire_pane_switch_lock_in(&lock_dir, "local", "%12", wait).unwrap();
                let current = active.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                max_active.fetch_max(current, std::sync::atomic::Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(120));
                active.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(max_active.load(std::sync::atomic::Ordering::SeqCst), 1);

        assert_eq!(parse_pane_status_line("%12 0 4242\n", "%12").unwrap(), 4242);
        assert!(parse_pane_status_line("%12 0 4242 extra\n", "%12").is_err());
        assert!(parse_pane_status_line("%12 0 0\n", "%12").is_err());
        assert!(parse_pane_status_line("%12 0 -1\n", "%12").is_err());
        assert!(parse_pane_status_line("%12 1 4242\n", "%12").is_err());
        assert!(parse_pane_status_line("%99 0 4242\n", "%12").is_err());
        assert!(parse_pane_status_line("bad output", "%12").is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let expected_suffix = format!("agent-loader-locks-{}", unsafe { libc::geteuid() });
            assert_eq!(
                default_switch_lock_dir().file_name().and_then(|n| n.to_str()),
                Some(expected_suffix.as_str())
            );

            let loose_dir = tempfile::tempdir().unwrap();
            fs::set_permissions(loose_dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
            let err = match acquire_pane_switch_lock_in(loose_dir.path(), "local", "%12", short) {
                Ok(_) => panic!("loose lock directory must fail closed"),
                Err(err) => err,
            };
            assert!(err.to_string().contains("insecure permissions"));

            let file_dir = tempfile::tempdir().unwrap();
            let file_locks_dir = file_dir.path().join("locks");
            ensure_lock_dir(&file_locks_dir).unwrap();
            let lock_path = pane_switch_lock_path(&file_locks_dir, "local", "%12");
            fs::write(&lock_path, "").unwrap();
            fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o644)).unwrap();
            let err = match acquire_pane_switch_lock_in(&file_locks_dir, "local", "%12", short) {
                Ok(_) => panic!("loose lock file must fail closed"),
                Err(err) => err,
            };
            assert!(err.to_string().contains("insecure permissions"));
        }
    }

    #[test]
    fn live_sidecar_regressions_claude_pi_opencode_errors_and_ansi_ghost() {
        let base_agent = LiveAgent {
            host: "local".to_owned(),
            session: "cclo-demo".to_owned(),
            window: "claude".to_owned(),
            pane: "%5".to_owned(),
            target: "cclo-demo:0.0".to_owned(),
            cwd: "/workspace/demo".to_owned(),
            agent: "claude".to_owned(),
            branch: String::new(),
            diff_summary: String::new(),
            diff: None,
            state: AgentState::Idle,
            idle_secs: 0,
            snippet: String::new(),
        };

        let claude_idle = concat!(
            "❯ /model sonnet\n",
            "  ⎿ \u{00a0}Set model to Sonnet 5.6 and saved as your default\n",
            "❯ /compact\n",
            "  ⎿ \u{00a0}Not enough messages to compact.\n",
            "────────────────────────────────────────\n",
            "❯\u{00a0}\n",
            "────────────────────────────────────────\n",
            "  ⏵⏵ bypass permissions on (shift+tab to cycle)\n",
        );
        let claude_effort = plan_switch_model("claude", None, Some("low")).unwrap();
        let mut delivered = Vec::new();
        let err = execute_switch_model_plan(
            &base_agent,
            &claude_effort,
            || Ok(claude_idle.to_owned()),
            |cmd| {
                delivered.push(cmd.to_owned());
                Ok(())
            },
            |_| Ok(()),
            |_| Ok(()),
            |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("unconfirmed"));
        assert_eq!(delivered, vec!["/effort low"]);

        let mut delivered = Vec::new();
        let mut effort_calls = 0usize;
        let sent = execute_switch_model_plan(
            &base_agent,
            &claude_effort,
            || {
                effort_calls += 1;
                if effort_calls == 1 {
                    Ok(claude_idle.to_owned())
                } else {
                    Ok(format!("{claude_idle}  ● low · /effort\n"))
                }
            },
            |cmd| {
                delivered.push(cmd.to_owned());
                Ok(())
            },
            |_| Ok(()),
            |_| Ok(()),
            |_| {},
        )
        .unwrap();
        assert_eq!(sent, vec!["/effort low"]);
        assert_eq!(delivered, vec!["/effort low"]);

        let codex_idle = "› Ask Codex to do anything\n  astra medium · /workspace/demo\n  ? for shortcuts";
        assert_eq!(detect_populated_prompt_draft("codex", codex_idle), None);

        let ghost_line = "\x1b[38;5;216m╰─ \x1b[38;5;102m请把这 5 个 P1 按优先级排成修复清单，并给出每个的最小\x1b[39m";
        assert_eq!(detect_populated_prompt_draft("omp", ghost_line), None);
        assert_eq!(
            detect_populated_prompt_draft("omp", "\x1b[38;5;216m╰─ \x1b[39mfix this bug"),
            Some("fix this bug".to_owned())
        );
        assert_eq!(
            detect_populated_prompt_draft("claude", "\x1b[90m❯ ghost suggestion\x1b[0m"),
            None
        );
        assert_eq!(
            detect_populated_prompt_draft("claude", "\x1b[90m❯ \x1b[0mreal draft"),
            Some("real draft".to_owned())
        );
        assert_eq!(
            detect_populated_prompt_draft("omp", "\x1b[2m╰─ faint suggestion\x1b[22m"),
            None
        );
        assert_eq!(
            detect_populated_prompt_draft("omp", "\x1b[38;2;120;122;124m╰─ rgb gray\x1b[39m"),
            None
        );
        assert_eq!(
            detect_populated_prompt_draft("omp", "\x1b[38;2;200;200;200m╰─ bright typed\x1b[39m"),
            Some("bright typed".to_owned())
        );

        let omp_agent = LiveAgent {
            agent: "omp".to_owned(),
            session: "omlo-demo".to_owned(),
            window: "omp".to_owned(),
            pane: "%45".to_owned(),
            ..base_agent.clone()
        };
        let omp_real_footer = " π > ◔ opus-5 > 🗑 sidecar-audit/ws > ⑂ master ▶───12%───\n╰─";
        assert_eq!(parse_omp_status_line_effort(omp_real_footer), Some('◔'));
        let omp_cycle = plan_switch_model("omp", None, Some("low")).unwrap();
        let cycle_sent = execute_switch_model_plan(
            &omp_agent,
            &omp_cycle,
            || Ok(format!(" π > ◔ opus-5 > 🗑 ws > ⑂ master ▶───12%───\n\x1b[38;5;216m╰─ \x1b[39mkeep draft")),
            |_| panic!("cycle-only must not deliver commands"),
            |_| panic!("cycle-only must not type text"),
            |_| panic!("already at low"),
            |_| {},
        )
        .unwrap();
        assert!(cycle_sent.is_empty());

        let pi_agent = LiveAgent {
            agent: "pi".to_owned(),
            session: "pilo-demo".to_owned(),
            window: "pi".to_owned(),
            pane: "%1".to_owned(),
            ..base_agent.clone()
        };
        let pi_plan = plan_switch_model("pi", Some("cliproxy/glm-5-flash"), None).unwrap();
        let mut pi_calls = 0usize;
        let mut pi_keys = Vec::new();
        let pi_sent = execute_switch_model_plan(
            &pi_agent,
            &pi_plan,
            || {
                pi_calls += 1;
                match pi_calls {
                    1 => Ok("────────\n────────\n/workspace/demo\n0.0%/1.0M (cliproxy) astra • high".to_owned()),
                    2 => Ok("────────\n/model cliproxy/glm-5-flash\n────────\n/workspace/demo\n0.0%/1.0M (cliproxy) astra • high".to_owned()),
                    _ => Ok("────────\n────────\n/workspace/demo\n0.0%/1.0M (cliproxy) glm-5-flash • high".to_owned()),
                }
            },
            |_| Ok(()),
            |_| Ok(()),
            |k| {
                pi_keys.push(k.to_owned());
                Ok(())
            },
            |_| {},
        )
        .unwrap();
        assert_eq!(pi_keys, vec!["C-m"]);
        assert_eq!(pi_sent, vec!["/model cliproxy/glm-5-flash", "C-m"]);

        let oclo_agent = LiveAgent {
            agent: "opencode".to_owned(),
            session: "oclo-demo".to_owned(),
            window: "opencode".to_owned(),
            pane: "%9".to_owned(),
            ..base_agent.clone()
        };
        let oclo_bogus = plan_switch_model("opencode", Some("bad-model-xyz"), None).unwrap();
        let mut oclo_calls = 0usize;
        let mut oclo_keys = Vec::new();
        let err = execute_switch_model_plan(
            &oclo_agent,
            &oclo_bogus,
            || {
                oclo_calls += 1;
                match oclo_calls {
                    1 => Ok("opencode prompt >".to_owned()),
                    2 => Ok("Select model   esc\nConnect provider ctrl+a  Favorite ctrl+f".to_owned()),
                    3 => Ok("Select model   esc\nbad-model-xyz\nConnect provider ctrl+a  Favorite ctrl+f".to_owned()),
                    _ => Ok("opencode prompt >".to_owned()),
                }
            },
            |_| Ok(()),
            |_| Ok(()),
            |k| {
                oclo_keys.push(k.to_owned());
                Ok(())
            },
            |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("dismissed open picker"));
        assert_eq!(oclo_keys, vec!["Escape"]);

        let oclo_entry = crate::capabilities::ModelEntry {
            id: "cliproxy/grok-4".to_owned(),
            label: Some("Grok 4 (cliproxy)".to_owned()),
            provider: Some("cliproxy".to_owned()),
            is_default: false,
        };
        let oclo_resolved = resolve_switch_plan_with_entry(
            "opencode",
            Some("cliproxy/grok-4"),
            None,
            Some(&oclo_entry),
        )
        .unwrap();
        let mut oclo_calls = 0usize;
        let mut oclo_typed = Vec::new();
        let mut oclo_keys = Vec::new();
        let oclo_sent = execute_switch_model_plan(
            &oclo_agent,
            &oclo_resolved,
            || {
                oclo_calls += 1;
                match oclo_calls {
                    1 => Ok("opencode prompt >".to_owned()),
                    2 => Ok("Select model   esc\nConnect provider ctrl+a  Favorite ctrl+f".to_owned()),
                    3 => Ok("Select model   esc\nGrok 4 (cliproxy)\n● Grok 4 (cliproxy) CLIProxyAPI\nConnect provider ctrl+a  Favorite ctrl+f".to_owned()),
                    _ => Ok("Build · Grok 4 (cliproxy)\nopencode prompt >".to_owned()),
                }
            },
            |_| Ok(()),
            |text| {
                oclo_typed.push(text.to_owned());
                Ok(())
            },
            |k| {
                oclo_keys.push(k.to_owned());
                Ok(())
            },
            |_| {},
        )
        .unwrap();
        assert_eq!(oclo_typed, vec!["Grok 4 (cliproxy)"]);
        assert_eq!(oclo_keys, vec!["C-m"]);
        assert_eq!(oclo_sent, vec!["/models", "Grok 4 (cliproxy)", "C-m"]);

        let mut wrong_prov_calls = 0usize;
        let mut wrong_prov_keys = Vec::new();
        let err = execute_switch_model_plan(
            &oclo_agent,
            &oclo_resolved,
            || {
                wrong_prov_calls += 1;
                match wrong_prov_calls {
                    1 => Ok("opencode prompt >".to_owned()),
                    2 => Ok("Select model   esc\nConnect provider ctrl+a  Favorite ctrl+f".to_owned()),
                    3 => Ok("Select model   esc\nGrok 4 (cliproxy)\n● Grok 4 (cliproxy) OpenRouter\nConnect provider ctrl+a  Favorite ctrl+f".to_owned()),
                    _ => Ok("opencode prompt >".to_owned()),
                }
            },
            |_| Ok(()),
            |_| Ok(()),
            |k| {
                wrong_prov_keys.push(k.to_owned());
                Ok(())
            },
            |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("no matching entry"));
        assert_eq!(wrong_prov_keys, vec!["Escape"]);

        let err_cases = [
            "Error: Unknown model: definitely-not-a-real-model-xyz",
            "Error: Cannot switch model: Model \"definitely-not-a-real-model-xyz\" not found.",
            "Invalid model \"definitely-not-a-real-model-xyz\" (available:",
            "Unknown model: definitely-not-a-real-model-xyz",
            "■ Model 'glm-5-flash' is unavailable. Use /model to see available models.",
        ];
        for err_line in err_cases {
            assert_eq!(
                detect_new_switch_error("ready", err_line).as_deref(),
                Some(err_line)
            );
            assert_eq!(detect_new_switch_error(err_line, err_line), None);
        }
        assert_eq!(
            detect_new_switch_error(
                "ready",
                "> /model foo-not-found"
            ),
            None
        );

        let err = execute_switch_model_plan(
            &omp_agent,
            &plan_switch_model("omp", Some("bogus"), None).unwrap(),
            {
                let mut n = 0usize;
                move || {
                    n += 1;
                    if n == 1 {
                        Ok(" π > ◔ opus-5 > 🗑 ws > ⑂ master\n╰─".to_owned())
                    } else {
                        Ok(" Error: Unknown model: bogus\n π > ◔ opus-5 > 🗑 ws > ⑂ master\n╰─".to_owned())
                    }
                }
            },
            |_| Ok(()),
            |_| Ok(()),
            |_| Ok(()),
            |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("Unknown model: bogus"));
    }

    #[test]
    fn round2_sgr_colon_placeholders_rpi_banner_droid_agent_and_pi_footer() {
        assert_eq!(
            detect_populated_prompt_draft("omp", "\x1b[38:2::120:122:124m╰─ colon rgb ghost\x1b[39m"),
            None
        );
        assert_eq!(
            detect_populated_prompt_draft("omp", "\x1b[38:2:0:120:122:124m╰─ cs rgb ghost\x1b[39m"),
            None
        );
        assert_eq!(
            detect_populated_prompt_draft("omp", "\x1b[38:5:8m╰─ bright black 256\x1b[39m"),
            None
        );
        assert_eq!(
            detect_populated_prompt_draft("omp", "\x1b[;2m╰─ empty reset then dim\x1b[22m"),
            None
        );
        assert_eq!(
            detect_populated_prompt_draft("omp", "\x1b[38:2::120:122:124;1m╰─ ghost bold\x1b[0m"),
            None
        );
        assert_eq!(
            detect_populated_prompt_draft("omp", "\x1b[38:2::200:200:200m╰─ typed colon rgb\x1b[39m"),
            Some("typed colon rgb".to_owned())
        );

        assert_eq!(
            detect_populated_prompt_draft("claude", "❯\u{00a0}Try \"write a test for <filepath>\""),
            None
        );
        assert_eq!(
            detect_populated_prompt_draft("droid", "│ > Try \"Write unit tests for this file\""),
            None
        );
        assert_eq!(
            detect_populated_prompt_draft("droid", "│ > fix this real draft"),
            Some("fix this real draft".to_owned())
        );
        assert_eq!(
            detect_populated_prompt_draft(
                "agent",
                "\x1b[2m→ \x1b[0;7m\x1b[48;2;21;21;21mP\x1b[0;2m\x1b[48;2;21;21;21mlan, search, build anything\x1b[0m"
            ),
            None
        );
        let agentlo_idle = concat!(
            "→ Plan, search, build anything\n",
            "  Grok 4.7 256K High Fast                     Run Everything\n",
            "  /tmp/al-v0145-fresh-e2e · master\n",
        );
        assert_eq!(detect_populated_prompt_draft("agent", agentlo_idle), None);
        let agentlo_draft = concat!(
            "→ fix this bug\n",
            "  Grok 4.7 256K High Fast                     Run Everything\n",
            "  /tmp/al-v0145-fresh-e2e · master\n",
        );
        assert_eq!(
            detect_populated_prompt_draft("agent", agentlo_draft),
            Some("fix this bug".to_owned())
        );

        let claude_bogus = "⎿  API error: 400 unknown provider for model nonexistent-model-xyz-999 · model not changed";
        assert_eq!(
            detect_new_switch_error("ready", claude_bogus).as_deref(),
            Some(claude_bogus)
        );
        let claude_agent = LiveAgent {
            host: "local".to_owned(),
            session: "cclo-demo".to_owned(),
            window: "claude".to_owned(),
            pane: "%5".to_owned(),
            target: "cclo-demo:0.0".to_owned(),
            cwd: "/workspace/demo".to_owned(),
            agent: "claude".to_owned(),
            branch: String::new(),
            diff_summary: String::new(),
            diff: None,
            state: AgentState::Idle,
            idle_secs: 0,
            snippet: String::new(),
        };
        let mut cclo_calls = 0usize;
        let err = execute_switch_model_plan(
            &claude_agent,
            &plan_switch_model("claude", Some("nonexistent-model-xyz-999"), None).unwrap(),
            || {
                cclo_calls += 1;
                if cclo_calls < 4 {
                    Ok("❯\u{00a0}".to_owned())
                } else {
                    Ok(format!("{claude_bogus}\n❯\u{00a0}"))
                }
            },
            |_| Ok(()),
            |_| Ok(()),
            |_| Ok(()),
            |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("model not changed"));
        assert_eq!(cclo_calls, 4);

        let rpi_banner = concat!(
            "Warning: agent `technical-writer` declares unknown tools: yield; ⎋ Esc to dismiss\n",
            "╭── π  > ⬢ cliproxy/glm-5-flash · ◑ low > 📁 /workspace/demo───╮\n",
            "╰─  ───────────────────────────────────────────────────────────╯\n",
        );
        assert!(!is_explicit_picker_screen(rpi_banner));
        assert!(!is_model_picker_open(rpi_banner));
        assert!(!has_non_prompt_picker_indicator("rpi", rpi_banner));

        let droid_agent = LiveAgent {
            host: "local".to_owned(),
            session: "dolo-demo".to_owned(),
            window: "droid".to_owned(),
            pane: "%30".to_owned(),
            target: "dolo-demo:0.0".to_owned(),
            cwd: "/workspace/demo".to_owned(),
            agent: "droid".to_owned(),
            branch: String::new(),
            diff_summary: String::new(),
            diff: None,
            state: AgentState::Idle,
            idle_secs: 0,
            snippet: String::new(),
        };
        let droid_entry = crate::capabilities::ModelEntry {
            id: "grok-4".to_owned(),
            label: Some("Grok-4 (cliproxy)".to_owned()),
            provider: Some("openai".to_owned()),
            is_default: false,
        };
        let droid_plan =
            resolve_switch_plan_with_entry("droid", Some("grok-4"), None, Some(&droid_entry))
                .unwrap();
        let mut droid_calls = 0usize;
        let mut droid_typed = Vec::new();
        let mut droid_keys = Vec::new();
        let droid_sent = execute_switch_model_plan(
            &droid_agent,
            &droid_plan,
            || {
                droid_calls += 1;
                match droid_calls {
                    1 => Ok("│ > Try \"Write unit tests for this file\"".to_owned()),
                    2 => Ok("Type search   ↑↓ focus list   Enter select   Tab switch   Esc cancel".to_owned()),
                    3 => Ok("Type search   ↑↓ focus list   Enter select   Tab switch   Esc cancel\nGrok-4 (cliproxy)\n> Grok-4 (cliproxy) openai".to_owned()),
                    4 => Ok("Use ↑↓ to navigate, Enter to select, Esc or Q to go back\n> medium (default)\n  high".to_owned()),
                    _ => Ok("│ > \n  Grok-4 (cliproxy) · Auto".to_owned()),
                }
            },
            |_| Ok(()),
            |text| {
                droid_typed.push(text.to_owned());
                Ok(())
            },
            |k| {
                droid_keys.push(k.to_owned());
                Ok(())
            },
            |_| {},
        )
        .unwrap();
        assert_eq!(droid_typed, vec!["Grok-4 (cliproxy)"]);
        assert_eq!(droid_keys, vec!["Down", "C-m", "C-m"]);
        assert_eq!(
            droid_sent,
            vec!["/model", "Grok-4 (cliproxy)", "Down", "C-m", "C-m"]
        );

        let mut droid_miss_calls = 0usize;
        let mut droid_miss_keys = Vec::new();
        let err = execute_switch_model_plan(
            &droid_agent,
            &droid_plan,
            || {
                droid_miss_calls += 1;
                match droid_miss_calls {
                    1 => Ok("│ > ".to_owned()),
                    2 => Ok("Type search   ↑↓ focus list   Enter select   Tab switch   Esc cancel".to_owned()),
                    3 => Ok("Type search   ↑↓ focus list   Enter select   Tab switch   Esc cancel\nGrok-4 (cliproxy)\nNo matching models".to_owned()),
                    4 => Ok("Type search   ↑↓ focus list   Enter select   Tab switch   Esc cancel".to_owned()),
                    _ => Ok("│ > ".to_owned()),
                }
            },
            |_| Ok(()),
            |_| Ok(()),
            |k| {
                droid_miss_keys.push(k.to_owned());
                Ok(())
            },
            |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("no matching entry"));
        assert_eq!(droid_miss_keys, vec!["Escape", "Escape"]);

        assert_eq!(cursor_picker_query("Grok 4.7 High Fast\u{200b}\u{200b}"), "Grok 4.7");
        assert_eq!(cursor_picker_query("Claude Opus 5 1M Thinking"), "Claude Opus 5");
        let cursor_agent = LiveAgent {
            agent: "agent".to_owned(),
            session: "agentlo-demo".to_owned(),
            window: "agent".to_owned(),
            pane: "%31".to_owned(),
            ..droid_agent.clone()
        };
        let cursor_entry = crate::capabilities::ModelEntry {
            id: "grok-4.7-high".to_owned(),
            label: Some("Grok 4.7 High".to_owned()),
            provider: None,
            is_default: false,
        };
        let cursor_plan = resolve_switch_plan_with_entry(
            "agent",
            Some("grok-4.7-high"),
            None,
            Some(&cursor_entry),
        )
        .unwrap();
        assert_eq!(
            cursor_plan.steps[0].kind,
            SwitchModelStepKind::Command("/model Grok 4.7".to_owned())
        );

        let mut cursor_calls = 0usize;
        let mut cursor_keys = Vec::new();
        let err = execute_switch_model_plan(
            &cursor_agent,
            &cursor_plan,
            || {
                cursor_calls += 1;
                match cursor_calls {
                    1 => Ok("→ Plan, search, build anything".to_owned()),
                    2 => Ok("Models matching \"Grok 4.7\" (no matches)\nType to filter • Enter to select".to_owned()),
                    _ => Ok("→ Plan, search, build anything".to_owned()),
                }
            },
            |_| Ok(()),
            |_| Ok(()),
            |k| {
                cursor_keys.push(k.to_owned());
                Ok(())
            },
            |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("no matches"));
        assert_eq!(cursor_keys, vec!["Escape"]);

        let pi_agent = LiveAgent {
            agent: "pi".to_owned(),
            session: "pilo-demo".to_owned(),
            window: "pi".to_owned(),
            pane: "%1".to_owned(),
            ..droid_agent.clone()
        };
        assert_eq!(
            parse_pi_footer("0.0%/1.0M (auto)  (cliproxy) deepseek-v4-flash • high"),
            Some(PiFooter {
                provider: Some("cliproxy".to_owned()),
                model: "deepseek-v4-flash".to_owned(),
                effort: Some("high".to_owned()),
            })
        );
        let pi_bad = plan_switch_model("pi", Some("nonexistent-model-xyz-999"), None).unwrap();
        let err = execute_switch_model_plan(
            &pi_agent,
            &pi_bad,
            || Ok("────────\n────────\n/workspace/demo\n0.0%/1.0M (auto)  (cliproxy) deepseek-v4-flash • high".to_owned()),
            |_| Ok(()),
            |_| Ok(()),
            |_| Ok(()),
            |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("unconfirmed"));
        assert!(err.to_string().contains("cliproxy/deepseek-v4-flash"));
    }

    #[test]
    fn parse_lsof_cwd_output_handles_valid_empty_multiline_and_spaces() {
        assert_eq!(
            parse_lsof_cwd_output("p1234\nfcwd\nn/Users/demo/project\n"),
            Some("/Users/demo/project".to_owned())
        );
        assert_eq!(parse_lsof_cwd_output(""), None);
        assert_eq!(parse_lsof_cwd_output("p1234\nfcwd\n"), None);
        assert_eq!(parse_lsof_cwd_output("p1234\nfcwd\nn\n"), None);
        assert_eq!(
            parse_lsof_cwd_output("p1234\nfcwd\nn\np5678\nfcwd\nn/first/dir\nn/second/dir\n"),
            Some("/first/dir".to_owned())
        );
        assert_eq!(
            parse_lsof_cwd_output("p42\nfcwd\nn/Users/demo/My Project Dir/sub folder\n"),
            Some("/Users/demo/My Project Dir/sub folder".to_owned())
        );
    }

    #[test]
    fn tokens_match_model_normalizes_punctuation_and_rejects_mismatches() {
        assert!(tokens_match_model("GPT-6.2-Sol", "gpt-6.2-sol", None));
        assert!(tokens_match_model("Grok 4.6", "grok-4.6", None));
        assert!(tokens_match_model(
            "Gemini Neon (High)",
            "gemini-4-neon-high",
            Some("Gemini Neon (High)")
        ));
        assert!(tokens_match_model("opus-5", "cliproxy/opus-5", None));
        assert!(tokens_match_model("cliproxy/gpt-5.4", "gpt-5.4", None));
        assert!(tokens_match_model("Sonnet 5.6", "sonnet", None));
        assert!(tokens_match_model("Claude Opus 5", "opus", None));
        assert!(tokens_match_model("Default", "default", None));
        assert!(tokens_match_model("Grok-4 (cliproxy)", "grok-4", None));
        assert!(tokens_match_model("GPT-6 (cliproxy)", "gpt-6", None));
        assert!(tokens_match_model("Grok-4 (cliproxy)", "cliproxy/grok-4", None));
        assert!(tokens_match_model(
            "Grok-4 (cliproxy)",
            "grok-4",
            Some("Grok-4 (cliproxy)")
        ));
        assert!(tokens_match_model(
            "glm 5-flash",
            "cliproxy-glm-5-flash",
            Some("glm 5-flash")
        ));

        assert!(!tokens_match_model("grok-4", "opus-5", None));
        assert!(!tokens_match_model("astra", "opus-5", None));
        assert!(!tokens_match_model("Grok 4.6", "grok-4.7", None));
        assert!(!tokens_match_model("Grok 4.6", "grok-4", None));
        assert!(!tokens_match_model("Gemini Neon (High)", "gemini-3-neon-high", None));
        assert!(!tokens_match_model("Gemini Neon (Low)", "gemini-4-neon-high", None));
        assert!(!tokens_match_model("Claude Opus", "claude-opus-4-6", None));
        assert!(!tokens_match_model("openrouter/opus-5", "cliproxy/opus-5", None));
        assert!(!tokens_match_model("Grok-4 (cliproxy)", "openrouter/grok-4", None));
        assert!(!tokens_match_model("Grok-4 (openai-codex)", "openai/grok-4", None));
        assert!(!tokens_match_model(
            "Grok-4 (openrouter)",
            "grok-4",
            Some("Grok-4 (cliproxy)")
        ));
        assert!(!tokens_match_model("glm 5-flash", "openrouter-glm-5-flash", None));
        assert!(!tokens_match_model("opus-5", "azure-opus-5", None));
        assert!(!tokens_match_model("glm 5-flash", "cliproxy-glm-5-flash", None));
        assert!(!tokens_match_model("Not Opus 5", "opus", None));
        assert!(!tokens_match_model("GPT-5 Pro", "pro", None));
        assert!(!tokens_match_model("Sonnet 5.6", "opus", None));
    }

    #[test]
    fn positive_post_switch_confirmation_all_ten_agents() {
        let make_agent = |agent: &str, session: &str, pane: &str| LiveAgent {
            host: "local".to_owned(),
            session: session.to_owned(),
            window: agent.to_owned(),
            pane: pane.to_owned(),
            target: format!("{session}:0.0"),
            cwd: "/workspace/demo".to_owned(),
            agent: agent.to_owned(),
            branch: String::new(),
            diff_summary: String::new(),
            diff: None,
            state: AgentState::Idle,
            idle_secs: 0,
            snippet: String::new(),
        };

        let assert_unconfirmed = |agent: &LiveAgent, plan: &SwitchModelPlan, screen: &str| {
            let err = execute_switch_model_plan(
                agent,
                plan,
                || Ok(screen.to_owned()),
                |_| Ok(()),
                |_| Ok(()),
                |_| Ok(()),
                |_| {},
            )
            .unwrap_err();
            assert!(
                err.to_string().contains("unconfirmed"),
                "expected unconfirmed error for {} got: {err}",
                agent.agent
            );
        };

        let assert_confirmed =
            |agent: &LiveAgent, plan: &SwitchModelPlan, before: &str, after: &str| {
                let mut calls = 0usize;
                let sent = execute_switch_model_plan(
                    agent,
                    plan,
                    || {
                        calls += 1;
                        if calls == 1 {
                            Ok(before.to_owned())
                        } else {
                            Ok(after.to_owned())
                        }
                    },
                    |_| Ok(()),
                    |_| Ok(()),
                    |_| Ok(()),
                    |_| {},
                )
                .unwrap_or_else(|err| panic!("expected ok for {} got: {err}", agent.agent));
                assert!(!sent.is_empty());
            };

        let omp = make_agent("omp", "omlo-demo", "%1");
        let omp_model = plan_switch_model("omp", Some("cliproxy/glm-5-flash"), None).unwrap();
        assert_unconfirmed(&omp, &omp_model, "π > ◔ grok-4 > 📁 demo\n╰─");
        assert_confirmed(
            &omp,
            &omp_model,
            "π > ◔ grok-4 > 📁 demo\n╰─",
            "Session-only model: cliproxy/glm-5-flash\nπ > ◔ grok-4 > 📁 demo\n╰─",
        );
        assert_confirmed(
            &omp,
            &omp_model,
            "π > ◔ grok-4 > 📁 demo\n╰─",
            "π > ◔ glm-5-flash > 📁 demo\n╰─",
        );

        let pi = make_agent("pi", "pilo-demo", "%2");
        let pi_model = plan_switch_model("pi", Some("cliproxy/glm-5-flash"), None).unwrap();
        assert_unconfirmed(&pi, &pi_model, "────────\n────────\n/workspace/demo");
        let pi_effort = plan_switch_model("pi", None, Some("medium")).unwrap();
        assert_unconfirmed(
            &pi,
            &pi_effort,
            "────────\n/workspace/demo\n0.0%/1.0M (cliproxy) glm-5-flash • high",
        );
        assert_confirmed(
            &pi,
            &pi_effort,
            "────────\n/workspace/demo\n0.0%/1.0M (cliproxy) glm-5-flash • high",
            "────────\n/workspace/demo\n0.0%/1.0M (cliproxy) glm-5-flash • med",
        );

        let rpi = make_agent("rpi", "rpilo-demo", "%3");
        let rpi_both = plan_switch_model("rpi", Some("cliproxy/gpt-6.2-sol"), Some("medium")).unwrap();
        assert_unconfirmed(
            &rpi,
            &rpi_both,
            "╭── π  > ⬢ cliproxy/glm-5-flash · ◑ high > 📁 /workspace/demo───╮\n╰─  ───╯",
        );
        assert_unconfirmed(
            &rpi,
            &rpi_both,
            "╭── π  > ⬢ openrouter/gpt-6.2-sol · ◒ med > 📁 /workspace/demo───╮\n╰─  ───╯",
        );
        assert_confirmed(
            &rpi,
            &rpi_both,
            "╭── π  > ⬢ cliproxy/glm-5-flash · ◑ high > 📁 /workspace/demo───╮\n╰─  ───╯",
            "╭── π  > ⬢ cliproxy/gpt-6.2-sol · ◒ med > 📁 /workspace/demo───╮\n╰─  ───╯",
        );

        let agy = make_agent("antigravity", "agyo-demo", "%4");
        let agy_entry = crate::capabilities::ModelEntry {
            id: "gemini-4-neon-high".to_owned(),
            label: Some("Gemini Neon (High)".to_owned()),
            provider: None,
            is_default: false,
        };
        let agy_model = resolve_switch_plan_with_entry(
            "antigravity",
            Some("gemini-4-neon-high"),
            None,
            Some(&agy_entry),
        )
        .unwrap();
        assert_unconfirmed(&agy, &agy_model, "› \n· Grok 4.6 · high");
        assert_confirmed(
            &agy,
            &agy_model,
            "› \n· Grok 4.6 · high",
            "Model set to Gemini Neon (High)\n› \n· Grok 4.6 · high",
        );
        assert_confirmed(
            &agy,
            &agy_model,
            "› \n· Grok 4.6 · high",
            "› \n· Gemini Neon (High) · high",
        );
        let agy_effort = plan_switch_model("antigravity", None, Some("low")).unwrap();
        assert_unconfirmed(&agy, &agy_effort, "› \n· Gemini Neon (High) · high");
        assert_confirmed(
            &agy,
            &agy_effort,
            "› \n· Gemini Neon (High) · high",
            "Effort set to low\n› \n· Gemini Neon (High) · high",
        );
        assert_confirmed(
            &agy,
            &agy_effort,
            "› \n· Gemini Neon (High) · high",
            "› \n· Gemini Neon (High) · low",
        );

        let grok = make_agent("grok", "grolo-demo", "%5");
        let grok_model = plan_switch_model("grok", Some("cliproxy-glm-5-flash"), None).unwrap();
        assert_unconfirmed(&grok, &grok_model, "│ > \n╰─ Grok 4.6 (high) · 5% ctx ─╯");
        assert_confirmed(
            &grok,
            &grok_model,
            "│ > \n╰─ Grok 4.6 (high) · 5% ctx ─╯",
            "│ > \n╰─ glm 5-flash (high) · 5% ctx ─╯",
        );
        let grok_effort = plan_switch_model("grok", None, Some("low")).unwrap();
        assert_unconfirmed(&grok, &grok_effort, "│ > \n╰─ glm 5-flash (high) · 5% ctx ─╯");
        assert_confirmed(
            &grok,
            &grok_effort,
            "│ > \n╰─ glm 5-flash (high) · 5% ctx ─╯",
            "│ > \n╰─ glm 5-flash (low) · 5% ctx ─╯",
        );

        let claude = make_agent("claude", "cclo-demo", "%6");
        let claude_model = plan_switch_model("claude", Some("sonnet"), None).unwrap();
        let stale_claude = "  ⎿ \u{00a0}Set model to Sonnet 5.6 and saved as your default\n❯ \n";
        assert_unconfirmed(&claude, &claude_model, stale_claude);
        assert_unconfirmed(
            &claude,
            &claude_model,
            "  ⎿ \u{00a0}Set model to Opus 5 and saved as your default\n❯ \n",
        );
        let claude_effort = plan_switch_model("claude", None, Some("medium")).unwrap();
        assert_unconfirmed(&claude, &claude_effort, "  ● high · /effort\n❯ \n");
        assert_confirmed(
            &claude,
            &claude_effort,
            "  ● high · /effort\n❯ \n",
            "  ⎿ \u{00a0}Set effort level to medium\n❯ \n",
        );
        assert_confirmed(
            &claude,
            &claude_effort,
            "  ● high · /effort\n❯ \n",
            "  ● medium · /effort\n❯ \n",
        );

        let codex = make_agent("codex", "colo-demo", "%7");
        let codex_both = plan_switch_model("codex", Some("gpt-6.2-sol"), Some("high")).unwrap();
        assert_unconfirmed(&codex, &codex_both, "› \n  astra medium · /workspace/demo");
        assert_unconfirmed(&codex, &codex_both, "› \n  GPT-6.2-Sol medium · /workspace/demo");
        assert_confirmed(
            &codex,
            &codex_both,
            "› \n  astra medium · /workspace/demo",
            "Model changed to gpt-6.2-sol high\n› \n  astra medium · /workspace/demo",
        );
        assert_confirmed(
            &codex,
            &codex_both,
            "› \n  astra medium · /workspace/demo",
            "› \n  GPT-6.2-Sol high · /workspace/demo",
        );

        let droid = make_agent("droid", "dolo-demo", "%8");
        let droid_entry = crate::capabilities::ModelEntry {
            id: "grok-4".to_owned(),
            label: Some("Grok-4 (cliproxy)".to_owned()),
            provider: Some("openai".to_owned()),
            is_default: false,
        };
        let droid_plan =
            resolve_switch_plan_with_entry("droid", Some("grok-4"), None, Some(&droid_entry))
                .unwrap();
        let mut droid_calls = 0usize;
        let err = execute_switch_model_plan(
            &droid,
            &droid_plan,
            || {
                droid_calls += 1;
                match droid_calls {
                    1 => Ok("│ > \n  GPT-6 (cliproxy) · Auto".to_owned()),
                    2 => Ok("Type search   ↑↓ focus list   Enter select   Tab switch   Esc cancel".to_owned()),
                    3 => Ok("Type search   ↑↓ focus list   Enter select   Tab switch   Esc cancel\nGrok-4 (cliproxy)\n> Grok-4 (cliproxy) openai".to_owned()),
                    _ => Ok("│ > \n  GPT-6 (cliproxy) · Auto".to_owned()),
                }
            },
            |_| Ok(()),
            |_| Ok(()),
            |_| Ok(()),
            |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("unconfirmed"));

        let agent = make_agent("agent", "agentlo-demo", "%9");
        let agent_entry = crate::capabilities::ModelEntry {
            id: "grok-4.7-high".to_owned(),
            label: Some("Grok 4.7 High".to_owned()),
            provider: None,
            is_default: false,
        };
        let agent_plan = resolve_switch_plan_with_entry(
            "agent",
            Some("grok-4.7-high"),
            None,
            Some(&agent_entry),
        )
        .unwrap();
        assert_unconfirmed(
            &agent,
            &agent_plan,
            "→ Plan, search, build anything\n  Grok 4.6 256K High Fast                     Run Everything\n  /workspace/demo · master",
        );
        assert_confirmed(
            &agent,
            &agent_plan,
            "→ Plan, search, build anything\n  Grok 4.6 256K High Fast                     Run Everything\n  /workspace/demo · master",
            "→ Plan, search, build anything\n  Grok 4.7 256K High Fast                     Run Everything\n  /workspace/demo · master",
        );

        let oclo = make_agent("opencode", "oclo-demo", "%10");
        let oclo_entry = crate::capabilities::ModelEntry {
            id: "cliproxy/grok-4".to_owned(),
            label: Some("Grok 4 (cliproxy)".to_owned()),
            provider: Some("cliproxy".to_owned()),
            is_default: false,
        };
        let oclo_plan = resolve_switch_plan_with_entry(
            "opencode",
            Some("cliproxy/grok-4"),
            None,
            Some(&oclo_entry),
        )
        .unwrap();
        let mut oclo_calls = 0usize;
        let err = execute_switch_model_plan(
            &oclo,
            &oclo_plan,
            || {
                oclo_calls += 1;
                match oclo_calls {
                    1 => Ok("opencode prompt >".to_owned()),
                    2 => Ok("Select model   esc\nConnect provider ctrl+a  Favorite ctrl+f".to_owned()),
                    3 => Ok("Select model   esc\nGrok 4 (cliproxy)\n● Grok 4 (cliproxy) CLIProxyAPI\nConnect provider ctrl+a  Favorite ctrl+f".to_owned()),
                    _ => Ok("Build · GPT-6 (cliproxy)\nopencode prompt >".to_owned()),
                }
            },
            |_| Ok(()),
            |_| Ok(()),
            |_| Ok(()),
            |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("unconfirmed"));

        let oclo_effort =
            plan_switch_model("opencode", Some("opencode/claude-opus-5"), Some("high")).unwrap();
        let mut oe_calls = 0usize;
        let err = execute_switch_model_plan(
            &oclo,
            &oclo_effort,
            || {
                oe_calls += 1;
                match oe_calls {
                    1 => Ok("opencode prompt >".to_owned()),
                    2 => Ok("Models\nConnect provider ctrl+a  Favorite ctrl+f".to_owned()),
                    3 => Ok("Select model   esc\nopencode/claude-opus-5\n● opencode/claude-opus-5\nConnect provider ctrl+a  Favorite ctrl+f".to_owned()),
                    4 | 5 => Ok("Search\nDefault\nlow\nmedium\nhigh\nxhigh".to_owned()),
                    _ => Ok("Build · Claude Opus 5 · low\nopencode prompt >".to_owned()),
                }
            },
            |_| Ok(()),
            |_| Ok(()),
            |_| Ok(()),
            |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("unconfirmed"));
    }

    #[test]
    fn neon_review_regressions_effort_acks_footers_and_draft_guard() {
        let make_agent = |agent: &str, session: &str, pane: &str| LiveAgent {
            host: "local".to_owned(),
            session: session.to_owned(),
            window: agent.to_owned(),
            pane: pane.to_owned(),
            target: format!("{session}:0.0"),
            cwd: "/workspace/demo".to_owned(),
            agent: agent.to_owned(),
            branch: String::new(),
            diff_summary: String::new(),
            diff: None,
            state: AgentState::Idle,
            idle_secs: 0,
            snippet: String::new(),
        };

        let oclo = make_agent("opencode", "oclo-demo", "%11");
        let oclo_effort =
            plan_switch_model("opencode", Some("opencode/claude-opus-5"), Some("high")).unwrap();
        let mut oe_calls = 0usize;
        let err = execute_switch_model_plan(
            &oclo,
            &oclo_effort,
            || {
                oe_calls += 1;
                match oe_calls {
                    1 => Ok("opencode prompt >".to_owned()),
                    2 => Ok("Models\nConnect provider ctrl+a  Favorite ctrl+f".to_owned()),
                    3 => Ok("Select model   esc\nopencode/claude-opus-5\n● opencode/claude-opus-5\nConnect provider ctrl+a  Favorite ctrl+f".to_owned()),
                    4 | 5 => Ok("Search\nDefault\nlow\nmedium\nhigh\nxhigh".to_owned()),
                    _ => Ok("Build · Claude Opus 5\nopencode prompt >".to_owned()),
                }
            },
            |_| Ok(()),
            |_| Ok(()),
            |_| Ok(()),
            |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("unconfirmed"), "got: {err}");

        let mut oe_plan_calls = 0usize;
        let err = execute_switch_model_plan(
            &oclo,
            &oclo_effort,
            || {
                oe_plan_calls += 1;
                match oe_plan_calls {
                    1 => Ok("opencode prompt >".to_owned()),
                    2 => Ok("Models\nConnect provider ctrl+a  Favorite ctrl+f".to_owned()),
                    3 => Ok("Select model   esc\nopencode/claude-opus-5\n● opencode/claude-opus-5\nConnect provider ctrl+a  Favorite ctrl+f".to_owned()),
                    4 | 5 => Ok("Search\nDefault\nlow\nmedium\nhigh\nxhigh".to_owned()),
                    _ => Ok("Plan · Claude Opus 5 · low\nopencode prompt >".to_owned()),
                }
            },
            |_| Ok(()),
            |_| Ok(()),
            |_| Ok(()),
            |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("Plan · Claude Opus 5 · low"), "got: {err}");

        let claude = make_agent("claude", "cclo-demo", "%12");
        let claude_model = plan_switch_model("claude", Some("opus"), None).unwrap();
        let mut calls = 0usize;
        let err = execute_switch_model_plan(
            &claude,
            &claude_model,
            || {
                calls += 1;
                if calls == 1 {
                    Ok("❯ \n".to_owned())
                } else {
                    Ok("Failed to set model to Opus 5\n❯ \n".to_owned())
                }
            },
            |_| Ok(()),
            |_| Ok(()),
            |_| Ok(()),
            |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("rejected"), "got: {err}");

        let claude_effort = plan_switch_model("claude", None, Some("medium")).unwrap();
        let mut calls = 0usize;
        let err = execute_switch_model_plan(
            &claude,
            &claude_effort,
            || {
                calls += 1;
                if calls == 1 {
                    Ok("  ● high · /effort\n❯ \n".to_owned())
                } else {
                    Ok("Failed to set effort level to medium.\n  ● high · /effort\n❯ \n".to_owned())
                }
            },
            |_| Ok(()),
            |_| Ok(()),
            |_| Ok(()),
            |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("rejected"), "got: {err}");

        assert_eq!(strip_anchored_ack("The assistant wrote: set model to Opus 5", "set model to "), None);
        assert_eq!(strip_anchored_ack("Failed to set model to Opus 5", "set model to "), None);
        assert_eq!(
            strip_anchored_ack("  ⎿ \u{00a0}Set model to Opus 5 and saved as your default", "set model to "),
            Some("Opus 5 and saved as your default")
        );

        let codex = make_agent("codex", "colo-demo", "%13");
        let codex_both = plan_switch_model("codex", Some("gpt-6.2-sol"), Some("xhigh")).unwrap();
        let mut calls = 0usize;
        let err = execute_switch_model_plan(
            &codex,
            &codex_both,
            || {
                calls += 1;
                if calls == 1 {
                    Ok("› \n  GPT-6.2-Sol xhigh · /workspace/demo".to_owned())
                } else {
                    Ok("Model changed to astra medium\n› \n  GPT-6.2-Sol xhigh · /workspace/demo".to_owned())
                }
            },
            |_| Ok(()),
            |_| Ok(()),
            |_| Ok(()),
            |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("unconfirmed"), "got: {err}");

        assert_eq!(
            extract_codex_model_change("gpt-6.2-sol with extra high reasoning effort."),
            ("gpt-6.2-sol", Some("extra high"))
        );
        assert_eq!(
            parse_codex_footer("  GPT-6.2-Sol extra high · /workspace/demo"),
            Some(("GPT-6.2-Sol".to_owned(), "extra high".to_owned()))
        );
        assert_eq!(
            parse_rpi_status_header("Transcript quoted ⬢ cliproxy/gpt-6.2-sol · ◒ med"),
            None
        );
        assert_eq!(
            droid_status_matches_model("Grok-4 (cliproxy)", "grok-4", Some("Grok-4 (cliproxy)")),
            (false, "no droid status bar".to_owned())
        );

        let cursor_screen = concat!(
            "  → Add a follow-up\n",
            "  Cursor Grok 4.6 High · 24.3% · 8 files edited                                                          Run Everything\n",
            "  ~/Projects/pi-rs · master\n",
        );
        assert_eq!(
            agent_footer_matches_model(cursor_screen, "grok-4.6-high", Some("Grok 4.6 High")),
            (true, "Grok 4.6 High".to_owned())
        );
        assert_eq!(
            agent_footer_matches_model(cursor_screen, "grok-4.6", None),
            (true, "Grok 4.6 High".to_owned())
        );
        assert!(
            !agent_footer_matches_model(cursor_screen, "grok-4.7", None).0
        );

        assert_eq!(
            detect_populated_prompt_draft("droid", "│ > \n  fix a · b"),
            Some("fix a · b".to_owned())
        );
        assert_eq!(
            detect_populated_prompt_draft("droid", "│ > \n  GPT-6 (cliproxy) · Auto"),
            None
        );
        assert_eq!(
            detect_populated_prompt_draft("antigravity", "› \n  priority · high"),
            Some("priority · high".to_owned())
        );
        assert_eq!(
            detect_populated_prompt_draft("codex", "› \n  set limit max · urgent"),
            Some("set limit max · urgent".to_owned())
        );

        let echoed = new_non_prompt_lines("ready", "│ /model opus\n┃ /effort high\n→ /compact\nreal line");
        assert_eq!(echoed, vec!["real line"]);
    }

    #[test]
    fn live_v0146_e2e_regressions_all_six_agents() {
        let make_agent = |agent: &str, session: &str, pane: &str| LiveAgent {
            host: "local".to_owned(),
            session: session.to_owned(),
            window: agent.to_owned(),
            pane: pane.to_owned(),
            target: format!("{session}:0.0"),
            cwd: "/workspace/demo".to_owned(),
            agent: agent.to_owned(),
            branch: String::new(),
            diff_summary: String::new(),
            diff: None,
            state: AgentState::Idle,
            idle_secs: 0,
            snippet: String::new(),
        };

        let omp = make_agent("omp", "omlo-demo", "%21");
        let omp_plan = plan_switch_model("omp", Some("cliproxy/opus-5"), None).unwrap();
        let mut calls = 0usize;
        let sent = execute_switch_model_plan(
            &omp,
            &omp_plan,
            || {
                calls += 1;
                if calls == 1 {
                    Ok("π > ◔ grok-4 > 📁 demo\n╰─".to_owned())
                } else {
                    Ok(" Session-only model: cliproxy/opus-5. Use Alt+M or /model for roles.\nπ > ◔ grok-4 > 📁 demo\n╰─".to_owned())
                }
            },
            |_| Ok(()),
            |_| Ok(()),
            |_| Ok(()),
            |_| {},
        )
        .unwrap();
        assert_eq!(sent, vec!["/model cliproxy/opus-5"]);
        assert_eq!(trim_ack_model_value("cliproxy/gpt-5.4. Use Alt+M."), "cliproxy/gpt-5.4");

        let grok_idle = concat!(
            "╭────────────────────────────────────────────────────────────────────────────╮\n",
            "│ ❯                                                                          │\n",
            "╰───────────────────────────────────────── Grok 4.6 (high) · always-approve ─╯\n",
            "\n",
            "                                Signed in with API key  │  Grok Build  1.0.116\n",
        );
        assert_eq!(detect_populated_prompt_draft("grok", grok_idle), None);
        let grok_unknown_footer = concat!(
            "╭────────────────────────────────────────────────────────────────────────────╮\n",
            "│ ❯                                                                          │\n",
            "╰───────────────────────────────────────── Grok 4.6 (high) · always-approve ─╯\n",
            "  unrelated footer line\n",
        );
        assert_eq!(detect_populated_prompt_draft("grok", grok_unknown_footer), None);
        let grok_draft = concat!(
            "╭────────────────────────────────────────────────────────────────────────────╮\n",
            "│ ❯ fix this bug                                                             │\n",
            "│   second line                                                              │\n",
            "╰───────────────────────────────────────── Grok 4.6 (high) · always-approve ─╯\n",
            "                                Signed in with API key  │  Grok Build  1.0.116\n",
        );
        assert_eq!(
            detect_populated_prompt_draft("grok", grok_draft),
            Some("fix this bug\nsecond line".to_owned())
        );

        let droid_live = concat!(
            " Auto (High) · allow all commands                              GPT-6 (cliproxy)\n",
            "╭──────────────────────────────────────────────────────────────────────────────╮\n",
            "│ > Try \"Add proper error handling to API calls\"                               │\n",
            "╰──────────────────────────────────────────────────────────────────────────────╯\n",
            "? for help                                                                TMUX ⧉\n",
        );
        assert_eq!(
            droid_status_matches_model(droid_live, "astra", Some("GPT-6 (cliproxy)")),
            (true, "GPT-6 (cliproxy)".to_owned())
        );
        assert!(
            !droid_status_matches_model(droid_live, "grok-4", Some("Grok-4 (cliproxy)")).0
        );
        assert!(!is_droid_footer_line("  override setting · demo"));
        assert!(is_droid_footer_line("  GPT-6 (cliproxy) · IDE"));

        assert!(opencode_model_matches(
            "Claude Opus 4.5 OpenCode",
            "opencode/claude-opus-4-5",
            Some("Claude Opus 4.5")
        ));
        assert!(!opencode_model_matches(
            "Claude Opus 4.5 Anthropic",
            "opencode/claude-opus-4-5",
            Some("Claude Opus 4.5")
        ));
        let oclo = make_agent("opencode", "oclo-demo", "%22");
        let oclo_entry = crate::capabilities::ModelEntry {
            id: "opencode/claude-opus-4-5".to_owned(),
            label: Some("Claude Opus 4.5".to_owned()),
            provider: Some("opencode".to_owned()),
            is_default: false,
        };
        let oclo_plan = resolve_switch_plan_with_entry(
            "opencode",
            Some("opencode/claude-opus-4-5"),
            Some("high"),
            Some(&oclo_entry),
        )
        .unwrap();
        let mut oclo_calls = 0usize;
        let oclo_sent = execute_switch_model_plan(
            &oclo,
            &oclo_plan,
            || {
                oclo_calls += 1;
                match oclo_calls {
                    1 => Ok("opencode prompt >".to_owned()),
                    2 => Ok("Models\nConnect provider ctrl+a  Favorite ctrl+f".to_owned()),
                    3 => Ok("Select model   esc\nClaude Opus 4.5\n● Claude Opus 4.5 OpenCode\nConnect provider ctrl+a  Favorite ctrl+f".to_owned()),
                    4 | 5 => Ok("Search\nDefault\nlow\nmedium\nhigh\nxhigh".to_owned()),
                    _ => Ok("   ┃  Build · Claude Opus 4.5 OpenCode · high\nopencode prompt >".to_owned()),
                }
            },
            |_| Ok(()),
            |_| Ok(()),
            |_| Ok(()),
            |_| {},
        )
        .unwrap();
        assert_eq!(oclo_sent, vec!["/models", "Claude Opus 4.5", "C-m", "high"]);

        let codex = make_agent("codex", "colo-demo", "%23");
        let codex_plan = plan_switch_model("codex", Some("gpt-6.2-sol"), Some("low")).unwrap();
        let mut codex_calls = 0usize;
        let mut codex_keys = Vec::new();
        let codex_sent = execute_switch_model_plan(
            &codex,
            &codex_plan,
            || {
                codex_calls += 1;
                match codex_calls {
                    1 => Ok("› Ask Codex to do anything\n  astra medium · /workspace/demo".to_owned()),
                    2..=5 => Ok("Waiting for startup  · esc cancel\n› /model gpt-6.2-sol --reasoning=low".to_owned()),
                    _ => Ok("› Ask Codex to do anything\n  GPT-6.2-Sol low · /workspace/demo".to_owned()),
                }
            },
            |_| Ok(()),
            |_| Ok(()),
            |k| {
                codex_keys.push(k.to_owned());
                Ok(())
            },
            |_| {},
        )
        .unwrap();
        assert_eq!(codex_sent, vec!["/model gpt-6.2-sol --reasoning=low"]);
        assert!(codex_keys.is_empty());

        let cursor_codex = concat!(
            "  → Plan, search, build anything\n",
            "  Codex 5.3 Medium                     Run Everything\n",
            "  /workspace/demo · master\n",
        );
        assert_eq!(
            agent_footer_matches_model(cursor_codex, "gpt-5.3-codex-low", Some("Codex 5.3 Low")),
            (true, "Codex 5.3 Medium".to_owned())
        );
        assert!(
            !agent_footer_matches_model(
                "  → Plan, search, build anything\n  Codex 5.2 Medium   Run Everything\n",
                "gpt-5.3-codex-low",
                Some("Codex 5.3 Low")
            )
            .0
        );
        assert!(
            !agent_footer_matches_model(
                "  → Plan, search, build anything\n  Grok 4.6 High   Run Everything\n",
                "gpt-5.3-codex-low",
                Some("Codex 5.3 Low")
            )
            .0
        );

        assert_eq!(
            extract_codex_model_change("gpt-6.2-sol low for this session only."),
            ("gpt-6.2-sol", Some("low"))
        );
        let codex_low = plan_switch_model("codex", Some("gpt-6.2-sol"), Some("low")).unwrap();
        let mut codex_session_calls = 0usize;
        let sent = execute_switch_model_plan(
            &codex,
            &codex_low,
            || {
                codex_session_calls += 1;
                if codex_session_calls == 1 {
                    Ok("› Ask Codex to do anything\n  astra medium · /workspace/demo".to_owned())
                } else {
                    Ok("Model changed to gpt-6.2-sol low for this session only.\n› \n  astra medium · /workspace/demo".to_owned())
                }
            },
            |_| Ok(()),
            |_| Ok(()),
            |_| Ok(()),
            |_| {},
        )
        .unwrap();
        assert_eq!(sent, vec!["/model gpt-6.2-sol --reasoning=low"]);
        let codex_high = plan_switch_model("codex", Some("gpt-6.2-sol"), Some("high")).unwrap();
        let mut codex_mismatch_calls = 0usize;
        let err = execute_switch_model_plan(
            &codex,
            &codex_high,
            || {
                codex_mismatch_calls += 1;
                if codex_mismatch_calls == 1 {
                    Ok("› Ask Codex to do anything\n  astra medium · /workspace/demo".to_owned())
                } else {
                    Ok("Model changed to gpt-6.2-sol low for this session only.\n› \n  astra medium · /workspace/demo".to_owned())
                }
            },
            |_| Ok(()),
            |_| Ok(()),
            |_| Ok(()),
            |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("unconfirmed"), "got: {err}");

        for (post_screen, expect_ok) in [
            ("   ┃  Build · Claude Opus 4.5 OpenCode · high\nopencode prompt >", true),
            ("   ┃  Build · Claude Opus 4.5 OpenCode · low\nopencode prompt >", false),
            ("   ┃  Build · Claude Opus 4.5 OpenCode\nopencode prompt >", false),
        ] {
            let mut oc_calls = 0usize;
            let result = execute_switch_model_plan(
                &oclo,
                &oclo_plan,
                || {
                    oc_calls += 1;
                    match oc_calls {
                        1 => Ok("opencode prompt >".to_owned()),
                        2 => Ok("Models\nConnect provider ctrl+a  Favorite ctrl+f".to_owned()),
                        3 => Ok("Select model   esc\nClaude Opus 4.5\n● Claude Opus 4.5 OpenCode\nConnect provider ctrl+a  Favorite ctrl+f".to_owned()),
                        _ => Ok(post_screen.to_owned()),
                    }
                },
                |_| Ok(()),
                |_| Ok(()),
                |_| Ok(()),
                |_| {},
            );
            if expect_ok {
                assert_eq!(result.unwrap(), vec!["/models", "Claude Opus 4.5", "C-m"]);
            } else {
                let err = result.unwrap_err();
                assert!(
                    err.to_string().contains("effort sub-picker did not appear"),
                    "screen={post_screen:?} got: {err}"
                );
            }
        }

        let oclo_no_effort = resolve_switch_plan_with_entry(
            "opencode",
            Some("opencode/claude-opus-4-5"),
            None,
            Some(&oclo_entry),
        )
        .unwrap();
        for (post_screen, expect_ok) in [
            ("   ┃  Build · GLM-5-Flash CLIProxyAPI\nopencode prompt >", false),
            ("   ┃  Build · Claude Opus 4.5 OpenCode\nopencode prompt >", true),
        ] {
            let mut oc_calls = 0usize;
            let result = execute_switch_model_plan(
                &oclo,
                &oclo_no_effort,
                || {
                    oc_calls += 1;
                    match oc_calls {
                        1 => Ok("   ┃  Build · Claude Opus 4.5 OpenCode\nopencode prompt >".to_owned()),
                        2 => Ok("Models\nConnect provider ctrl+a  Favorite ctrl+f".to_owned()),
                        3 => Ok("Select model   esc\nClaude Opus 4.5\n● Claude Opus 4.5 OpenCode\nConnect provider ctrl+a  Favorite ctrl+f".to_owned()),
                        _ => Ok(post_screen.to_owned()),
                    }
                },
                |_| Ok(()),
                |_| Ok(()),
                |_| Ok(()),
                |_| {},
            );
            if expect_ok {
                assert_eq!(result.unwrap(), vec!["/models", "Claude Opus 4.5", "C-m"]);
            } else {
                let err = result.unwrap_err();
                assert!(
                    err.to_string().contains("unconfirmed"),
                    "screen={post_screen:?} got: {err}"
                );
            }
        }
    }

    #[test]
    fn horizontal_rule_clears_footer_banner_below_prompt() {
        let agyo_idle = concat!(
            "─────────────────────────────────────────────────────────\n",
            ">\n",
            "─────────────────────────────────────────────────────────\n",
            "  ● Swarm(A…)  home-p0-hardeni… · 552 posts · alt+s board\n",
            "─────────────────────────────────────────────────────────\n",
            "esc to cancel                   auto · Gemini Neon · high\n",
        );
        assert_eq!(detect_populated_prompt_draft("antigravity", agyo_idle), None);

        let agyo_draft = concat!(
            "─────────────────────────────────────────────────────────\n",
            "> hello\n",
            "─────────────────────────────────────────────────────────\n",
            "  ● Swarm(A…)  home-p0-hardeni… · 552 posts · alt+s board\n",
            "─────────────────────────────────────────────────────────\n",
            "esc to cancel                   auto · Gemini Neon · high\n",
        );
        assert_eq!(
            detect_populated_prompt_draft("antigravity", agyo_draft),
            Some("hello".to_owned())
        );

        let agyo_multiline_draft = concat!(
            "─────────────────────────────────────────────────────────\n",
            ">\n",
            "  second draft line\n",
            "─────────────────────────────────────────────────────────\n",
            "  ● Swarm(A…)  home-p0-hardeni… · 552 posts · alt+s board\n",
            "─────────────────────────────────────────────────────────\n",
            "esc to cancel                   auto · Gemini Neon · high\n",
        );
        assert_eq!(
            detect_populated_prompt_draft("antigravity", agyo_multiline_draft),
            Some("second draft line".to_owned())
        );

        for (agent, prompt, draft_line) in [
            ("claude", "❯", "❯ real claude draft"),
            ("codex", "›", "› real codex draft"),
        ] {
            let idle = format!(
                "────────────────────────────────────────\n{prompt}\n────────────────────────────────────────\n  status banner line\n────────────────────────────────────────\n"
            );
            assert_eq!(detect_populated_prompt_draft(agent, &idle), None);
            let with_draft = format!(
                "────────────────────────────────────────\n{draft_line}\n────────────────────────────────────────\n  status banner line\n────────────────────────────────────────\n"
            );
            assert_eq!(
                detect_populated_prompt_draft(agent, &with_draft),
                Some(draft_line[prompt.len()..].trim().to_owned())
            );
        }
    }

    static MEMORY_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
}

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::SystemTime;

use chrono::{DateTime, FixedOffset};
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use serde_json::Value;
use thiserror::Error;
use walkdir::WalkDir;

use crate::domain::TargetTool;

const REMOTE_PATH_MAPS_ENV: &str = "AL_REMOTE_PATH_MAPS";
const URL_PATH_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'!')
    .add(b'"')
    .add(b'#')
    .add(b'$')
    .add(b'%')
    .add(b'&')
    .add(b'\'')
    .add(b'(')
    .add(b')')
    .add(b'*')
    .add(b'+')
    .add(b',')
    .add(b'/')
    .add(b':')
    .add(b';')
    .add(b'<')
    .add(b'=')
    .add(b'>')
    .add(b'?')
    .add(b'@')
    .add(b'[')
    .add(b'\\')
    .add(b']')
    .add(b'^')
    .add(b'`')
    .add(b'{')
    .add(b'|')
    .add(b'}');

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    pub program: OsString,
    pub args: Vec<OsString>,
    pub cwd: Option<PathBuf>,
    pub env_remove: Vec<OsString>,
    pub env_set: Vec<(OsString, OsString)>,
}

impl CommandSpec {
    pub fn new(program: impl Into<OsString>, args: Vec<OsString>) -> Self {
        Self {
            program: program.into(),
            args,
            cwd: None,
            env_remove: Vec::new(),
            env_set: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LauncherKind {
    Omp,
    Pi,
    Rpi,
    Grok,
    Droid,
    Codex,
    Claude,
    Agent,
    Antigravity,
    OpenCode,
    OpenCodeWeb,
    Dsh,
    DshTui,
    DshWeb,
}

impl LauncherKind {
    pub const ALL: [Self; 14] = [
        Self::Omp,
        Self::Pi,
        Self::Rpi,
        Self::Antigravity,
        Self::Grok,
        Self::Claude,
        Self::Codex,
        Self::Droid,
        Self::Agent,
        Self::OpenCode,
        Self::OpenCodeWeb,
        Self::Dsh,
        Self::DshTui,
        Self::DshWeb,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Omp => "omlo",
            Self::Pi => "pilo",
            Self::Rpi => "rpilo",
            Self::Grok => "grolo",
            Self::Droid => "dolo",
            Self::Codex => "colo",
            Self::Claude => "cclo",
            Self::Agent => "agentlo",
            Self::Antigravity => "agyo",
            Self::OpenCode => "oclo",
            Self::OpenCodeWeb => "ocwo",
            Self::Dsh => "dshlo",
            Self::DshTui => "dshto",
            Self::DshWeb => "dshwo",
        }
    }

    const fn argument_error_code(self) -> i32 {
        match self {
            Self::Grok | Self::Claude => 2,
            Self::Omp
            | Self::Pi
            | Self::Rpi
            | Self::Droid
            | Self::Codex
            | Self::Agent
            | Self::Antigravity
            | Self::OpenCode
            | Self::OpenCodeWeb
            | Self::Dsh
            | Self::DshTui
            | Self::DshWeb => 1,
        }
    }

    const fn common_option_error_code(self) -> i32 {
        2
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchPlan {
    Command(CommandSpec),
    Fallback {
        primary: CommandSpec,
        fallback: CommandSpec,
    },
    Tmux {
        session: String,
        window: String,
        unique_session: bool,
        no_attach: bool,
        force_run: bool,
        command: CommandSpec,
        fallback: Option<CommandSpec>,
    },
    Remote {
        host: OsString,
        repo_root: PathBuf,
        workdir: PathBuf,
        worktree: Option<OsString>,
        launcher: LauncherKind,
        argv: Vec<OsString>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorktreeNameError {
    Empty,
    LeadingHyphen,
    Dot,
    DotDot,
    ContainsSlash,
}

impl std::fmt::Display for WorktreeNameError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Empty => "must not be empty",
            Self::LeadingHyphen => "must not start with '-'",
            Self::Dot => "must not be '.'",
            Self::DotDot => "must not be '..'",
            Self::ContainsSlash => "must not contain '/'",
        })
    }
}

#[derive(Debug, Error)]
pub enum LauncherError {
    #[error("{launcher}: {option} requires a value")]
    MissingValue {
        launcher: &'static str,
        option: &'static str,
        code: i32,
    },
    #[error("{launcher}: {option} requires a non-option value")]
    OptionValue {
        launcher: &'static str,
        option: &'static str,
        code: i32,
    },
    #[error("{launcher}: --wt requires --host")]
    WorktreeRequiresHost { launcher: &'static str, code: i32 },
    #[error("{launcher}: --no-attach requires --tmux")]
    NoAttachRequiresTmux { launcher: &'static str, code: i32 },
    #[error("invalid worktree name {name:?}: {reason}")]
    InvalidWorktreeName {
        name: OsString,
        reason: WorktreeNameError,
        code: i32,
    },
    #[error("{launcher}: not inside a git repository: {cwd}")]
    NotGitRepository {
        launcher: &'static str,
        cwd: PathBuf,
        code: i32,
    },
    #[error("{launcher}: no resumable session found under {root}")]
    NoSession {
        launcher: &'static str,
        root: PathBuf,
        code: i32,
    },
    #[error("{launcher}: could not read a session ID from {path}")]
    SessionId {
        launcher: &'static str,
        path: PathBuf,
        code: i32,
    },
    #[error("target executable not found: {executable:?}")]
    MissingExecutable { executable: OsString },
    #[error("{launcher}: path is not valid UTF-8: {path:?}")]
    NonUtf8Path {
        launcher: &'static str,
        path: PathBuf,
        code: i32,
    },
    #[error("AL_REMOTE_PATH_MAPS is not valid UTF-8")]
    NonUtf8RemotePathMaps { code: i32 },
    #[error("invalid AL_REMOTE_PATH_MAPS JSON: {source}")]
    InvalidRemotePathMapsJson {
        #[source]
        source: serde_json::Error,
        code: i32,
    },
    #[error("invalid AL_REMOTE_PATH_MAPS entry {index}: {side} path must be absolute: {path:?}")]
    InvalidRemotePathMapPath {
        index: usize,
        side: &'static str,
        path: PathBuf,
        code: i32,
    },
    #[error("agentlo: Agent sessions are read-only and cannot be forked")]
    AgentForkRejected,
    #[error("{launcher}: {message}")]
    Failed {
        launcher: &'static str,
        message: String,
        code: i32,
    },
    #[error("failed to execute {program:?}: {source}")]
    Execute {
        program: OsString,
        #[source]
        source: io::Error,
    },
}

impl LauncherError {
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::MissingValue { code, .. }
            | Self::OptionValue { code, .. }
            | Self::WorktreeRequiresHost { code, .. }
            | Self::NoAttachRequiresTmux { code, .. }
            | Self::InvalidWorktreeName { code, .. }
            | Self::NotGitRepository { code, .. }
            | Self::NoSession { code, .. }
            | Self::SessionId { code, .. }
            | Self::NonUtf8Path { code, .. }
            | Self::NonUtf8RemotePathMaps { code }
            | Self::InvalidRemotePathMapsJson { code, .. }
            | Self::InvalidRemotePathMapPath { code, .. } => *code,
            Self::MissingExecutable { .. } => 127,
            Self::AgentForkRejected => 2,
            Self::Failed { code, .. } => *code,
            Self::Execute { source, .. } => match source.kind() {
                io::ErrorKind::NotFound => 127,
                io::ErrorKind::PermissionDenied => 126,
                _ => 1,
            },
        }
    }
}

pub type Result<T, E = LauncherError> = std::result::Result<T, E>;

/// Build the raw, native argv for resuming an exact session.
///
/// `session_path` is authoritative for Pi, Rpi, and OMP. The remaining tools
/// resume by `session_id`. `home` is used to prefer Rpi's managed executable
/// at `~/.rpi/bin/rpi` without consulting a shell.
pub fn native_resume(
    target: TargetTool,
    session_path: &Path,
    session_id: &str,
    home: &Path,
) -> CommandSpec {
    match target {
        TargetTool::Pi => command("pi", [os("--session"), session_path.as_os_str().to_owned()]),
        TargetTool::Rpi => command(
            preferred_rpi_executable(home),
            [os("--session"), session_path.as_os_str().to_owned()],
        ),
        TargetTool::Omp => command("omp", [os("--resume"), session_path.as_os_str().to_owned()]),
        TargetTool::Droid => command("droid", [os("--resume"), os(session_id)]),
        TargetTool::Codex => command("codex", [os("resume"), os(session_id)]),
        TargetTool::Claude => command("claude", [os("--resume"), os(session_id)]),
        TargetTool::Grok => command("grok", [os("--resume"), os(session_id)]),
        TargetTool::Agent => command(
            "agent",
            [
                os("--force"),
                os("--trust"),
                os("--approve-mcps"),
                os("--resume"),
                os(session_id),
            ],
        ),
        TargetTool::Antigravity => command(
            "agy",
            [
                os("--dangerously-skip-permissions"),
                os("--conversation"),
                os(session_id),
            ],
        ),
        TargetTool::OpenCode => {
            let mut spec =
                command("opencode", [os("--session"), os(session_id)]);
            opencode_database_env(&mut spec, session_path);
            spec
        }
        TargetTool::Dsh => dsh_web_command(&[]),
    }
}

/// Build the raw, native argv for forking an exact session.
pub fn native_fork(
    target: TargetTool,
    session_path: &Path,
    session_id: &str,
    home: &Path,
) -> CommandSpec {
    match target {
        TargetTool::Pi => command("pi", [os("--fork"), session_path.as_os_str().to_owned()]),
        TargetTool::Rpi => command(
            preferred_rpi_executable(home),
            [os("--fork"), session_path.as_os_str().to_owned()],
        ),
        TargetTool::Omp => command("omp", [os("--fork"), session_path.as_os_str().to_owned()]),
        TargetTool::Droid => command("droid", [os("--fork"), os(session_id)]),
        TargetTool::Codex => command("codex", [os("fork"), os(session_id)]),
        TargetTool::Claude => command(
            "claude",
            [os("--fork-session"), os("--resume"), os(session_id)],
        ),
        TargetTool::Grok => command(
            "grok",
            [os("--fork-session"), os("--resume"), os(session_id)],
        ),
        TargetTool::Agent => unreachable!("Agent fork is rejected before launcher dispatch"),
        TargetTool::Antigravity => command(
            "agy",
            [
                os("--dangerously-skip-permissions"),
                os("--conversation"),
                os(session_id),
            ],
        ),
        TargetTool::OpenCode => {
            let mut spec = command(
                "opencode",
                [os("--session"), os(session_id), os("--fork")],
            );
            opencode_database_env(&mut spec, session_path);
            spec
        }
        TargetTool::Dsh => dsh_web_command(&[]),
    }
}

/// Resolve the executable used by a native target without involving a shell.
pub fn resolve_tool_executable(target: TargetTool, home: &Path) -> Result<OsString> {
    let program = match target {
        TargetTool::Pi => OsString::from("pi"),
        TargetTool::Rpi => preferred_rpi_executable(home),
        TargetTool::Omp => OsString::from("omp"),
        TargetTool::Droid => OsString::from("droid"),
        TargetTool::Codex => OsString::from("codex"),
        TargetTool::Claude => OsString::from("claude"),
        TargetTool::Grok => OsString::from("grok"),
        TargetTool::Agent => OsString::from("agent"),
        TargetTool::Antigravity => OsString::from("agy"),
        TargetTool::OpenCode => OsString::from("opencode"),
        TargetTool::Dsh => OsString::from("dsh"),
    };
    resolve_executable(&program)
        .map(PathBuf::into_os_string)
        .ok_or(LauncherError::MissingExecutable {
            executable: program,
        })
}

/// Resolve an executable using the process PATH. Explicit paths are checked
/// directly. The returned path is passed to `Command` as an argv value, never
/// interpolated into a shell string.
pub fn resolve_executable(program: &OsStr) -> Option<PathBuf> {
    let program_path = Path::new(program);
    if program_path.is_absolute()
        || program_path
            .parent()
            .is_some_and(|parent| !parent.as_os_str().is_empty())
    {
        return is_executable_file(program_path).then(|| program_path.to_owned());
    }
    let path = env::var_os("PATH")?;
    resolve_executable_in(program, &path)
}

pub fn resolve_executable_in(program: &OsStr, path: &OsStr) -> Option<PathBuf> {
    for directory in env::split_paths(path) {
        let candidate = directory.join(program);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
        #[cfg(windows)]
        if candidate.extension().is_none() {
            let extensions =
                env::var_os("PATHEXT").unwrap_or_else(|| OsString::from(".COM;.EXE;.BAT;.CMD"));
            for extension in extensions.to_string_lossy().split(';') {
                let extension = extension.trim_start_matches('.');
                let candidate = candidate.with_extension(extension);
                if is_executable_file(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

/// Return the canonical recorded cwd when it still names a directory.
/// Otherwise the caller should inherit its current directory.
pub fn local_recorded_cwd(recorded_cwd: &Path) -> Option<PathBuf> {
    if recorded_cwd.as_os_str().is_empty() || !recorded_cwd.is_dir() {
        return None;
    }
    fs::canonicalize(recorded_cwd).ok()
}

pub fn validate_worktree_name(name: &OsStr) -> Result<()> {
    let reason = if name.is_empty() {
        Some(WorktreeNameError::Empty)
    } else if name.as_encoded_bytes().first() == Some(&b'-') {
        Some(WorktreeNameError::LeadingHyphen)
    } else if name == OsStr::new(".") {
        Some(WorktreeNameError::Dot)
    } else if name == OsStr::new("..") {
        Some(WorktreeNameError::DotDot)
    } else if name.as_encoded_bytes().contains(&b'/') {
        Some(WorktreeNameError::ContainsSlash)
    } else {
        None
    };

    match reason {
        Some(reason) => Err(LauncherError::InvalidWorktreeName {
            name: name.to_owned(),
            reason,
            code: 2,
        }),
        None => Ok(()),
    }
}

fn parse_remote_path_maps(value: Option<OsString>) -> Result<Vec<(PathBuf, PathBuf)>> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let value = value
        .into_string()
        .map_err(|_| LauncherError::NonUtf8RemotePathMaps { code: 2 })?;
    let mappings: Vec<[String; 2]> = serde_json::from_str(&value)
        .map_err(|source| LauncherError::InvalidRemotePathMapsJson { source, code: 2 })?;

    mappings
        .into_iter()
        .enumerate()
        .map(|(index, [source, destination])| {
            let source = PathBuf::from(source);
            if !source.is_absolute() {
                return Err(LauncherError::InvalidRemotePathMapPath {
                    index: index + 1,
                    side: "source",
                    path: source,
                    code: 2,
                });
            }
            let destination = PathBuf::from(destination);
            if !destination.is_absolute() {
                return Err(LauncherError::InvalidRemotePathMapPath {
                    index: index + 1,
                    side: "destination",
                    path: destination,
                    code: 2,
                });
            }
            Ok((source, destination))
        })
        .collect()
}

fn darwin_remote_path_with_mappings(
    path: &Path,
    user: &OsStr,
    mappings: &[(PathBuf, PathBuf)],
) -> PathBuf {
    let root = Path::new("/");
    let user_source = root.join("Users").join(user);
    if let Ok(suffix) = path.strip_prefix(&user_source) {
        return root.join("home").join(user).join(suffix);
    }
    // The generic home mapping has precedence; configured mappings retain their JSON order.
    for (source, destination) in mappings {
        if let Ok(suffix) = path.strip_prefix(source) {
            return destination.join(suffix);
        }
    }
    path.to_owned()
}

/// Apply the generic macOS-to-Linux user-home mapping. Prefixes are matched on
/// path-component boundaries, so a short username never rewrites a longer name
/// that only shares that username as a prefix.
pub fn darwin_remote_path(path: &Path, user: &OsStr) -> PathBuf {
    darwin_remote_path_with_mappings(path, user, &[])
}

pub fn remote_path(path: &Path, user: &OsStr, is_darwin: bool) -> Result<PathBuf> {
    let mappings = parse_remote_path_maps(env::var_os(REMOTE_PATH_MAPS_ENV))?;
    if is_darwin {
        Ok(darwin_remote_path_with_mappings(path, user, &mappings))
    } else {
        Ok(path.to_owned())
    }
}

pub fn tmux_session_name(tool: &str, repo_root: Option<&Path>, cwd: &Path) -> String {
    let project_path = repo_root.unwrap_or(cwd);
    let project = project_path
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_default();
    let mut sanitized = String::with_capacity(project.len());
    for character in project.chars() {
        if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
            sanitized.push(character);
        } else {
            sanitized.push('_');
        }
    }
    let sanitized = sanitized.trim_start_matches(['-', '_']);
    let project = if sanitized.is_empty() {
        "root"
    } else {
        sanitized
    };
    format!("{tool}-{project}")
}

pub fn build_launcher(
    kind: LauncherKind,
    argv: &[OsString],
    home: &Path,
    cwd: &Path,
) -> Result<LaunchPlan> {
    let common = parse_common(kind, argv)?;
    if let Some(name) = common.worktree.as_deref() {
        validate_worktree_name(name)?;
    }
    if common.worktree.is_some() && common.host.is_none() {
        return Err(LauncherError::WorktreeRequiresHost {
            launcher: kind.as_str(),
            code: 2,
        });
    }
    if common.no_attach && !common.tmux {
        return Err(LauncherError::NoAttachRequiresTmux {
            launcher: kind.as_str(),
            code: 2,
        });
    }

    if let Some(host) = common.host {
        return build_remote(
            kind,
            host,
            common.worktree,
            common.tmux,
            common.no_attach,
            common.args,
            common.tail,
            cwd,
        );
    }

    let repo_root = find_repo_root(cwd);
    let is_fork = is_fork_invocation(kind, &common.args);
    let force_run = !common.args.is_empty() || !common.tail.is_empty();
    // Local builds receive the protected tail appended to the tool args without
    // the `--` delimiter, preserving the established local passthrough behavior.
    let mut local_args = common.args;
    local_args.extend(common.tail);
    let mut plan = build_local(kind, &local_args, home, cwd, repo_root.as_deref())?;
    if common.tmux {
        let (mut command, mut fallback) = match plan {
            LaunchPlan::Command(command) => (command, None),
            LaunchPlan::Fallback { primary, fallback } => (primary, Some(fallback)),
            LaunchPlan::Tmux { .. } | LaunchPlan::Remote { .. } => unreachable!(),
        };
        if matches!(kind, LauncherKind::Droid | LauncherKind::Codex) {
            command.env_remove.push(os("NO_COLOR"));
        }
        if let Some(fallback) = &mut fallback {
            if matches!(kind, LauncherKind::Droid | LauncherKind::Codex) {
                fallback.env_remove.push(os("NO_COLOR"));
            }
        }
        let base_session = tmux_session_name(kind.as_str(), repo_root.as_deref(), cwd);
        let (session, unique_session) = if is_fork {
            (format!("{base_session}-fork"), true)
        } else {
            (base_session, false)
        };
        plan = LaunchPlan::Tmux {
            session,
            window: kind.as_str().to_owned(),
            unique_session,
            no_attach: common.no_attach,
            force_run,
            command,
            fallback,
        };
    }
    Ok(plan)
}

fn is_fork_invocation(kind: LauncherKind, args: &[OsString]) -> bool {
    let Some(first) = args.first() else {
        return false;
    };
    if first == "--fork"
        || (first == "fork"
            && matches!(
                kind,
                LauncherKind::Codex
                    | LauncherKind::Dsh
                    | LauncherKind::DshTui
                    | LauncherKind::DshWeb
            ))
    {
        return true;
    }
    let is_selector = first == "--session"
        || (first == "--resume" && matches!(kind, LauncherKind::Droid | LauncherKind::Claude));
    is_selector
        && args
            .get(2)
            .is_some_and(|arg| arg == "--fork" || arg == "fork")
}

#[derive(Debug)]
struct CommonArgs {
    tmux: bool,
    no_attach: bool,
    host: Option<OsString>,
    worktree: Option<OsString>,
    args: Vec<OsString>,
    /// Arguments captured after a literal `--` boundary. Preserved byte-for-byte
    /// (OsString) so non-UTF8 tails round-trip exactly. Local builds receive them
    /// appended to `args` without the delimiter; remote builds reinsert `--`
    /// immediately before this tail so literal controls are not reinterpreted.
    tail: Vec<OsString>,
}

fn parse_common(kind: LauncherKind, argv: &[OsString]) -> Result<CommonArgs> {
    let mut parsed = CommonArgs {
        tmux: false,
        no_attach: false,
        host: None,
        worktree: None,
        args: Vec::new(),
        tail: Vec::new(),
    };
    let mut index = 0;
    while index < argv.len() {
        let arg = &argv[index];
        if arg == "--" {
            for tail in &argv[index + 1..] {
                parsed.tail.push(tail.clone());
            }
            break;
        } else if arg == "--tmux" {
            parsed.tmux = true;
        } else if arg == "--no-attach" {
            parsed.no_attach = true;
        } else if arg == "--host" || arg == "--wt" {
            let option = if arg == "--host" { "--host" } else { "--wt" };
            index += 1;
            let Some(value) = argv.get(index) else {
                return Err(LauncherError::MissingValue {
                    launcher: kind.as_str(),
                    option,
                    code: kind.common_option_error_code(),
                });
            };
            if value.is_empty() || starts_with_hyphen(value) {
                return Err(LauncherError::OptionValue {
                    launcher: kind.as_str(),
                    option,
                    code: kind.common_option_error_code(),
                });
            }
            if option == "--host" {
                parsed.host = Some(value.clone());
            } else {
                parsed.worktree = Some(value.clone());
            }
        } else if let Some(value) = utf8_option_value(arg, "--host=") {
            if value.is_empty() {
                return Err(LauncherError::MissingValue {
                    launcher: kind.as_str(),
                    option: "--host",
                    code: kind.common_option_error_code(),
                });
            }
            parsed.host = Some(OsString::from(value));
        } else if let Some(value) = utf8_option_value(arg, "--wt=") {
            if value.is_empty() || value.starts_with('-') {
                return Err(LauncherError::OptionValue {
                    launcher: kind.as_str(),
                    option: "--wt",
                    code: kind.common_option_error_code(),
                });
            }
            parsed.worktree = Some(OsString::from(value));
        } else if let Some(value) = utf8_option_value(arg, "--session=") {
            if value.is_empty() || value.starts_with('-') {
                return Err(LauncherError::OptionValue {
                    launcher: kind.as_str(),
                    option: "--session",
                    code: kind.argument_error_code(),
                });
            }
            parsed.args.push(os("--session"));
            parsed.args.push(os(value));
        } else {
            parsed.args.push(arg.clone());
        }
        index += 1;
    }
    Ok(parsed)
}

fn build_remote(
    kind: LauncherKind,
    host: OsString,
    worktree: Option<OsString>,
    use_tmux: bool,
    no_attach: bool,
    mut args: Vec<OsString>,
    tail: Vec<OsString>,
    cwd: &Path,
) -> Result<LaunchPlan> {
    let repo_root = find_repo_root(cwd).ok_or_else(|| LauncherError::NotGitRepository {
        launcher: kind.as_str(),
        cwd: cwd.to_owned(),
        code: 1,
    })?;
    let user = env::var_os("USER").unwrap_or_default();
    let remote_repo = remote_path(&repo_root, &user, cfg!(target_os = "macos"))?;
    let workdir = match worktree.as_deref() {
        Some(name) => worktree_path(&remote_repo, name, kind)?,
        None => remote_repo.clone(),
    };

    if no_attach {
        args.insert(0, os("--no-attach"));
    }
    if use_tmux {
        args.insert(0, os("--tmux"));
    }
    let mut remote_argv = Vec::with_capacity(args.len() + tail.len() + 3);
    remote_argv.extend([os("al"), os(kind.as_str())]);
    remote_argv.extend(args);
    // Reinsert the literal `--` boundary immediately before the protected tail
    // so literal controls (e.g. `--tmux`, `--host`) in the tail are passed to
    // the remote launcher as tool args rather than reinterpreted as controls.
    if !tail.is_empty() {
        remote_argv.push(os("--"));
        remote_argv.extend(tail);
    }
    Ok(LaunchPlan::Remote {
        host,
        repo_root: remote_repo,
        workdir,
        worktree,
        launcher: kind,
        argv: remote_argv,
    })
}

fn build_local(
    kind: LauncherKind,
    args: &[OsString],
    home: &Path,
    cwd: &Path,
    repo_root: Option<&Path>,
) -> Result<LaunchPlan> {
    match kind {
        LauncherKind::Omp => build_omp(args, home, cwd),
        LauncherKind::Pi => build_pi(args, home, cwd),
        LauncherKind::Rpi => build_rpi(args, home, cwd),
        LauncherKind::Grok => build_grok(args, home, repo_root),
        LauncherKind::Droid => build_droid(args, home, repo_root),
        LauncherKind::Codex => build_codex(args),
        LauncherKind::Claude => build_claude(args),
        LauncherKind::Agent => build_agent(args),
        LauncherKind::Antigravity => build_antigravity(args, home, cwd),
        LauncherKind::OpenCode => build_opencode(args),
        LauncherKind::OpenCodeWeb => build_opencode_web(args),
        LauncherKind::Dsh => build_dsh_web(LauncherKind::Dsh, args, home, cwd),
        LauncherKind::DshTui => build_dsh_tui(args, home, cwd),
        LauncherKind::DshWeb => build_dsh_web(LauncherKind::DshWeb, args, home, cwd),
    }
    .map(|mut plan| {
        if let LaunchPlan::Command(command) = &mut plan {
            command.cwd = None;
        }
        let _ = cwd;
        plan
    })
}

fn build_omp(args: &[OsString], home: &Path, cwd: &Path) -> Result<LaunchPlan> {
    let command = if args.is_empty() {
        command("omp", [os("--continue")])
    } else if args[0] == "--session" {
        let id = required_selector(LauncherKind::Omp, args, "--session")?;
        let remaining = &args[2..];
        if remaining
            .first()
            .is_some_and(|arg| arg == "--fork" || arg == "fork")
        {
            command_with_tail("omp", [os("--fork"), id.clone()], &remaining[1..])
        } else {
            command_with_tail("omp", [os("--resume"), id.clone()], remaining)
        }
    } else if args[0] == "--fork" {
        let (session, tail) = optional_selector(args, 1);
        let session = match session {
            Some(session) => session.clone(),
            None => {
                let root = home.join(".omp/agent/sessions");
                let dirs = omp_cwd_session_dirs(&root, home, cwd);
                let primary_dir = dirs.first().cloned().unwrap_or(root);
                latest_jsonl_in_dirs(&dirs)
                    .map(PathBuf::into_os_string)
                    .ok_or(LauncherError::NoSession {
                        launcher: LauncherKind::Omp.as_str(),
                        root: primary_dir,
                        code: 1,
                    })?
            }
        };
        command_with_tail("omp", [os("--fork"), session], tail)
    } else if starts_with_hyphen(&args[0]) {
        command("omp", args.iter().cloned())
    } else {
        command_with_tail("omp", [os("--resume"), args[0].clone()], &args[1..])
    };
    Ok(LaunchPlan::Command(command))
}

fn build_pi(args: &[OsString], home: &Path, cwd: &Path) -> Result<LaunchPlan> {
    let pi = resolve_launcher_executable("pi")?;
    Ok(LaunchPlan::Command(build_pi_family(
        LauncherKind::Pi,
        pi,
        args,
        home,
        cwd,
    )?))
}

fn build_rpi(args: &[OsString], home: &Path, cwd: &Path) -> Result<LaunchPlan> {
    let rpi = resolve_rpi_launcher_executable(home)?;
    Ok(LaunchPlan::Command(build_pi_family(
        LauncherKind::Rpi,
        rpi,
        args,
        home,
        cwd,
    )?))
}

fn build_pi_family(
    kind: LauncherKind,
    program: OsString,
    args: &[OsString],
    home: &Path,
    cwd: &Path,
) -> Result<CommandSpec> {
    let command = if args.is_empty() {
        command(program, [os("--continue")])
    } else if args[0] == "--session" {
        let id = required_selector(kind, args, "--session")?;
        let remaining = &args[2..];
        if remaining
            .first()
            .is_some_and(|arg| arg == "--fork" || arg == "fork")
        {
            command_with_tail(program, [os("--fork"), id.clone()], &remaining[1..])
        } else {
            command_with_tail(program, [os("--session"), id.clone()], remaining)
        }
    } else if args[0] == "--fork" {
        let (session, tail) = optional_selector(args, 1);
        let session = match session {
            Some(session) => session.clone(),
            None => {
                let root = match kind {
                    LauncherKind::Rpi => home.join(".rpi/sessions"),
                    _ => pi_session_root(home),
                };
                let dirs = pi_cwd_session_dirs(&root, cwd);
                let primary_dir = dirs.first().cloned().unwrap_or(root);
                let path = latest_jsonl_in_dirs(&dirs).ok_or_else(|| LauncherError::NoSession {
                    launcher: kind.as_str(),
                    root: primary_dir,
                    code: 1,
                })?;
                path.into_os_string()
            }
        };
        command_with_tail(program, [os("--fork"), session], tail)
    } else if starts_with_hyphen(&args[0]) {
        command(program, args.iter().cloned())
    } else {
        command_with_tail(program, [os("--session"), args[0].clone()], &args[1..])
    };
    Ok(command)
}

fn build_grok(args: &[OsString], home: &Path, repo_root: Option<&Path>) -> Result<LaunchPlan> {
    let mut command = if args.is_empty() {
        let has_latest = match repo_root {
            Some(repo) => latest_grok_session(home, repo, LauncherKind::Grok)?.is_some(),
            None => false,
        };
        if has_latest {
            command("grok", [os("--continue")])
        } else {
            command("grok", [])
        }
    } else if args[0] == "--session" {
        let id = required_selector(LauncherKind::Grok, args, "--session")?;
        let remaining = &args[2..];
        if remaining
            .first()
            .is_some_and(|arg| arg == "--fork" || arg == "fork")
        {
            command_with_tail(
                "grok",
                [os("--fork-session"), os("--resume"), id.clone()],
                &remaining[1..],
            )
        } else {
            command_with_tail("grok", [os("--resume"), id.clone()], remaining)
        }
    } else if args[0] == "--fork" {
        let (session, tail) = optional_selector(args, 1);
        let session = match session {
            Some(session) => session.clone(),
            None => latest_required_grok(home, repo_root, LauncherKind::Grok)?,
        };
        command_with_tail(
            "grok",
            [os("--fork-session"), os("--resume"), session],
            tail,
        )
    } else if starts_with_hyphen(&args[0]) {
        command("grok", args.iter().cloned())
    } else if is_uuid(&args[0]) {
        command_with_tail("grok", [os("--resume"), args[0].clone()], &args[1..])
    } else {
        command("grok", args.iter().cloned())
    };
    apply_grok_environment(&mut command);
    Ok(LaunchPlan::Command(command))
}

/// Native `droid` subcommands (per `droid --help`) that must pass through
/// without the launcher's `--resume` injection. `search` and `find` are the
/// same command under two names; `resume` is the native resume command.
const DROID_SUBCOMMANDS: &[&str] = &[
    "resume",
    "exec",
    "daemon",
    "search",
    "find",
    "update",
    "mcp",
    "plugin",
    "computer",
    "doctor",
    "help",
];

fn build_droid(args: &[OsString], home: &Path, repo_root: Option<&Path>) -> Result<LaunchPlan> {
    let base = [
        os("--settings"),
        home.join(".factory/settings.json").into_os_string(),
        os("--auto"),
        os("high"),
    ];
    let command = if args.is_empty() {
        command_with_tail("droid", base, &[os("--resume")])
    } else if args[0] == "--resume" || args[0] == "--session" {
        // `droid` has no `--session` flag: the common selector maps to
        // native `--resume ID` (and `--fork ID` after `--fork`), with the
        // caller's option name preserved in errors.
        let option = if args[0] == "--resume" { "--resume" } else { "--session" };
        let id = required_selector(LauncherKind::Droid, args, option)?;
        let remaining = &args[2..];
        if remaining
            .first()
            .is_some_and(|arg| arg == "--fork" || arg == "fork")
        {
            let mut prefix = base.to_vec();
            prefix.extend([os("--fork"), id.clone()]);
            command_with_tail("droid", prefix, &remaining[1..])
        } else {
            let mut prefix = base.to_vec();
            prefix.extend([os("--resume"), id.clone()]);
            command_with_tail("droid", prefix, remaining)
        }
    } else if args[0] == "--fork" {
        let (session, tail) = optional_selector(args, 1);
        let session = match session {
            Some(session) => session.clone(),
            None => latest_required_droid(home, repo_root)?,
        };
        let mut prefix = base.to_vec();
        prefix.extend([os("--fork"), session]);
        command_with_tail("droid", prefix, tail)
    } else if DROID_SUBCOMMANDS.iter().any(|name| args[0] == OsStr::new(name))
        || starts_with_hyphen(&args[0])
    {
        // Native subcommands (`exec`, `doctor`, `help`, ...) and leading
        // flags (`--help`, `--version`, `-w`, ...) pass through on the
        // launcher base; injecting `--resume` would swallow the subcommand.
        command_with_tail("droid", base, args)
    } else {
        let mut prefix = base.to_vec();
        prefix.push(os("--resume"));
        command_with_tail("droid", prefix, args)
    };
    Ok(LaunchPlan::Command(command))
}

fn build_codex(args: &[OsString]) -> Result<LaunchPlan> {
    let base = [
        os("-c"),
        os("check_for_update_on_startup=false"),
        os("--ask-for-approval"),
        os("never"),
        os("--sandbox"),
        os("danger-full-access"),
    ];
    let command = if args.is_empty() {
        let mut prefix = base.to_vec();
        prefix.extend([os("resume"), os("--last")]);
        command("codex", prefix)
    } else if args[0] == "--session" {
        let id = required_selector(LauncherKind::Codex, args, "--session")?;
        let remaining = &args[2..];
        let mut prefix = base.to_vec();
        if remaining
            .first()
            .is_some_and(|arg| arg == "--fork" || arg == "fork")
        {
            prefix.extend([os("fork"), id.clone()]);
            command_with_tail("codex", prefix, &remaining[1..])
        } else {
            prefix.extend([os("resume"), id.clone()]);
            command_with_tail("codex", prefix, remaining)
        }
    } else if args[0] == "--fork" {
        let (session, tail) = optional_selector(args, 1);
        let mut prefix = base.to_vec();
        prefix.push(os("fork"));
        prefix.push(session.cloned().unwrap_or_else(|| os("--last")));
        command_with_tail("codex", prefix, tail)
    } else if args[0] == "fork" || args[0] == "resume" {
        command_with_tail("codex", base, args)
    } else {
        let mut prefix = base.to_vec();
        prefix.push(os("resume"));
        command_with_tail("codex", prefix, args)
    };
    Ok(LaunchPlan::Command(command))
}

fn build_claude(args: &[OsString]) -> Result<LaunchPlan> {
    let base = [os("--dangerously-skip-permissions")];
    if args.is_empty() {
        let primary = command_with_tail("claude", base.clone(), &[os("-c")]);
        let fallback = command("claude", base);
        return Ok(LaunchPlan::Fallback { primary, fallback });
    }

    let command = if args[0] == "--session" || args[0] == "--resume" {
        let option = if args[0] == "--session" {
            "--session"
        } else {
            "--resume"
        };
        let id = required_selector(LauncherKind::Claude, args, option)?;
        let remaining = &args[2..];
        if remaining
            .first()
            .is_some_and(|arg| arg == "--fork" || arg == "fork")
        {
            let mut prefix = base.to_vec();
            prefix.push(os("--fork-session"));
            prefix.push(os("--resume"));
            prefix.push(id.clone());
            command_with_tail("claude", prefix, &remaining[1..])
        } else {
            command_with_tail(
                "claude",
                [base[0].clone(), os("--resume"), id.clone()],
                remaining,
            )
        }
    } else if args[0] == "--fork" || args[0] == "fork" {
        let (session, tail) = optional_selector(args, 1);
        let continuation = match session {
            Some(session) => vec![os("--resume"), session.clone()],
            None => vec![os("--continue")],
        };
        let mut prefix = base.to_vec();
        prefix.push(os("--fork-session"));
        prefix.extend(continuation);
        command_with_tail("claude", prefix, tail)
    } else {
        let primary = command_with_tail("claude", base.clone(), &[os("-c")]);
        let mut fallback_prefix = base.to_vec();
        fallback_prefix.extend_from_slice(args);
        let fallback = command("claude", fallback_prefix);
        return Ok(LaunchPlan::Fallback { primary, fallback });
    };
    Ok(LaunchPlan::Command(command))
}

/// Build the raw, native argv for Cursor's official `agent` CLI.
///
/// The base approval flags `--force --trust --approve-mcps` always lead. With
/// no tool args the launcher first continues Cursor's latest chat and starts a
/// new chat if Cursor reports that none exists. A `--session ID` selector (or
/// a positional chat id) maps to `--resume ID`; everything else is forwarded
/// verbatim after the base flags. `agent` is resolved through `PATH` at
/// execution time like the other generic CLIs (`omp`, `codex`, `claude`).
fn build_agent(args: &[OsString]) -> Result<LaunchPlan> {
    let base = [os("--force"), os("--trust"), os("--approve-mcps")];
    if args.is_empty() {
        let primary = command_with_tail("agent", base.clone(), &[os("--continue")]);
        let fallback = command("agent", base);
        return Ok(LaunchPlan::Fallback { primary, fallback });
    }
    let command = if args[0] == "--session" {
        let id = required_selector(LauncherKind::Agent, args, "--session")?;
        let remaining = &args[2..];
        if remaining
            .first()
            .is_some_and(|arg| arg == "--fork" || arg == "fork")
        {
            return Err(LauncherError::AgentForkRejected);
        }
        let mut prefix = base.to_vec();
        prefix.extend([os("--resume"), id.clone()]);
        command_with_tail("agent", prefix, remaining)
    } else if args[0] == "--fork" || args[0] == "fork" {
        return Err(LauncherError::AgentForkRejected);
    } else if starts_with_hyphen(&args[0]) {
        command_with_tail("agent", base, args)
    } else {
        let mut prefix = base.to_vec();
        prefix.push(os("--resume"));
        command_with_tail("agent", prefix, args)
    };
    Ok(LaunchPlan::Command(command))
}

/// Build the raw, native argv for Antigravity's `agy` CLI.
///
/// Interactive launches prepend `--dangerously-skip-permissions` (the same
/// base flag `al new` uses) unless the user supplied it before any `--`.
/// With no tool args the launcher runs `agy --continue` to resume the last
/// conversation directly. A `--session ID` selector (normalized by
/// `parse_common` from `--session ID` or `--session=ID`) maps to
/// `--conversation ID`; native options follow the base flag, while a
/// non-option first argument is a maintenance subcommand forwarded verbatim
/// without it. `agy` is resolved through `PATH` at execution time.
///
/// `agy` has no native fork flag, so `--fork` (optionally selecting a
/// conversation ID, or the conversation cached for the current workspace)
/// and `--session ID --fork` clone the native conversation by re-emitting a
/// fresh carrier with a new conversation ID, then resume that ID.
fn build_antigravity(args: &[OsString], home: &Path, cwd: &Path) -> Result<LaunchPlan> {
    // Base auto-approve flag for interactive launches, matching `al new`'s
    // fresh argv. An explicit `--dangerously-skip-permissions` (or the Go
    // `--flag=value` opt-out such as `=false`) in the user's option args is
    // respected, never duplicated. A literal `--` ends the option region, so
    // tail payload occurrences do not count as the user providing the flag.
    const SKIP_PERMISSIONS: &str = "--dangerously-skip-permissions";
    let flag = os(SKIP_PERMISSIONS);
    let option_end = args
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(args.len());
    let provided = args[..option_end].iter().any(|arg| {
        arg == &flag
            || arg
                .to_str()
                .is_some_and(|arg| arg.starts_with("--dangerously-skip-permissions="))
    });
    let mut base = Vec::with_capacity(3);
    if !provided {
        base.push(flag);
    }
    let command = if args.is_empty() {
        base.push(os("--continue"));
        command("agy", base)
    } else if args[0] == "--session" {
        let id = required_selector(LauncherKind::Antigravity, args, "--session")?;
        let remaining = &args[2..];
        if remaining
            .first()
            .is_some_and(|arg| arg == "--fork" || arg == "fork")
        {
            let new_id = fork_antigravity(home, Some(id.as_os_str()), cwd)?;
            base.extend([os("--conversation"), os(&new_id)]);
            command_with_tail("agy", base, &remaining[1..])
        } else {
            base.extend([os("--conversation"), id.clone()]);
            command_with_tail("agy", base, remaining)
        }
    } else if args[0] == "--fork" || args[0] == "fork" {
        let (selector, tail) = optional_selector(args, 1);
        let new_id = fork_antigravity(home, selector.map(OsString::as_os_str), cwd)?;
        base.extend([os("--conversation"), os(&new_id)]);
        command_with_tail("agy", base, tail)
    } else if starts_with_hyphen(&args[0]) {
        command_with_tail("agy", base, args)
    } else {
        // Non-option first argument: a maintenance subcommand (`models`,
        // `mcp`, `update`, ...). Forward verbatim without the base flag.
        command("agy", args.iter().cloned())
    };
    Ok(LaunchPlan::Command(command))
}

/// Build the raw, native argv for OpenCode's `opencode` CLI.
///
/// With no tool args the launcher runs `opencode --continue` to resume the
/// latest session. A `--session ID` selector (normalized by `parse_common` from
/// `--session ID` or `--session=ID`) maps to the native `--session ID` flag;
/// a trailing `--fork`/`fork` adds the native `--fork` flag. `--fork [ID]`
/// without `--session` either continues and forks the latest session (`--fork`)
/// or forks the selected session (`--session ID --fork`). Native options,
/// subcommands, and a positional project path are forwarded verbatim — the
/// positional is never reinterpreted as a session ID.
fn build_opencode(args: &[OsString]) -> Result<LaunchPlan> {
    let command = if args.is_empty() {
        command("opencode", [os("--continue")])
    } else if args[0] == "--session" {
        let id = required_selector(LauncherKind::OpenCode, args, "--session")?;
        let remaining = &args[2..];
        if remaining
            .first()
            .is_some_and(|arg| arg == "--fork" || arg == "fork")
        {
            command_with_tail(
                "opencode",
                [os("--session"), id.clone(), os("--fork")],
                &remaining[1..],
            )
        } else {
            command_with_tail("opencode", [os("--session"), id.clone()], remaining)
        }
    } else if args[0] == "--fork" {
        let (session, tail) = optional_selector(args, 1);
        let prefix = match session {
            Some(session) => vec![os("--session"), session.clone(), os("--fork")],
            None => vec![os("--continue"), os("--fork")],
        };
        command_with_tail("opencode", prefix, tail)
    } else {
        command("opencode", args.iter().cloned())
    };
    Ok(LaunchPlan::Command(command))
}

/// Environment variable that overrides the concrete bind IPv4/IPv6 address
/// used by `al dshwo` / `al dshlo` when launching `dsh web` for LAN access.
pub const DSH_WEB_HOST_ENV: &str = "AL_DSH_WEB_HOST";

/// Resolve the concrete non-loopback local IPv4 address for `dsh web --host`.
///
/// `dsh web` rejects wildcard bind addresses (`0.0.0.0`, `::`) at startup, so
/// LAN exposure requires a concrete local interface IP. Honors
/// `AL_DSH_WEB_HOST` when set and non-blank; otherwise asks the OS routing
/// table via an unconnected UDP socket `connect()` (no packets are sent).
pub(crate) fn local_lan_ipv4() -> Option<String> {
    if let Some(explicit) = env::var_os(DSH_WEB_HOST_ENV) {
        if let Some(value) = explicit.to_str().map(str::trim).filter(|v| !v.is_empty()) {
            return Some(value.to_owned());
        }
    }
    detect_local_lan_ipv4()
}

fn detect_local_lan_ipv4() -> Option<String> {
    use std::net::{IpAddr, UdpSocket};

    for probe in [
        "1.1.1.1:80",
        "8.8.8.8:80",
        "10.255.255.255:1",
        "192.168.0.1:1",
    ] {
        let Ok(socket) = UdpSocket::bind("0.0.0.0:0") else {
            return None;
        };
        if socket.connect(probe).is_ok() {
            if let Ok(addr) = socket.local_addr() {
                if let IpAddr::V4(ip) = addr.ip() {
                    if !ip.is_loopback() && !ip.is_unspecified() {
                        return Some(ip.to_string());
                    }
                }
            }
        }
    }
    None
}

fn has_flag(args: &[OsString], name: &str) -> bool {
    let prefix = format!("{name}=");
    args.iter().any(|arg| {
        arg == name
            || arg
                .to_str()
                .is_some_and(|text| text.starts_with(&prefix))
    })
}

/// Build the raw, native argv for OpenCode's Web UI (`opencode web`).
///
/// Defaults to `--hostname 0.0.0.0` for LAN access unless the caller already
/// supplied `--hostname` / `--hostname=` or `--mdns`.
fn build_opencode_web(args: &[OsString]) -> Result<LaunchPlan> {
    let rest = if args.first().is_some_and(|arg| arg == "web") {
        &args[1..]
    } else {
        args
    };
    let mut prefix = vec![os("web")];
    if !has_flag(rest, "--hostname") && !has_flag(rest, "--mdns") {
        prefix.push(os("--hostname"));
        prefix.push(os("0.0.0.0"));
    }
    Ok(LaunchPlan::Command(command_with_tail(
        "opencode", prefix, rest,
    )))
}

const DSH_PASSTHROUGH_PROFILES: &[&str] = &[
    "headless",
    "acp",
    "sdk",
    "sdk-minimal",
    "plugin",
];

fn is_dsh_passthrough_head(arg: &OsStr) -> bool {
    let Some(text) = arg.to_str() else {
        return false;
    };
    DSH_PASSTHROUGH_PROFILES.contains(&text)
        || matches!(
            text,
            "--profile"
                | "-V"
                | "--version"
                | "--dump-config"
                | "--dump-default-config"
                | "--dump-config-schema"
        )
        || text.starts_with("--profile=")
}

fn dsh_web_command(tail: &[OsString]) -> CommandSpec {
    let mut prefix = vec![os("web")];
    if !has_flag(tail, "--host") {
        if let Some(host) = local_lan_ipv4() {
            prefix.push(os("--host"));
            prefix.push(os(&host));
        }
    }
    command_with_tail("dsh", prefix, tail)
}

/// Build the raw, native argv for DeepSeek Harness Web UI (`dsh web`).
///
/// Automatically binds `--host <LAN IP>` (from `AL_DSH_WEB_HOST` or OS route
/// detection) unless `--host` is already provided, because `dsh web` rejects
/// wildcard `0.0.0.0` binds. Explicit non-web profiles/subcommands
/// (`headless`, `acp`, `sdk`, `sdk-minimal`, `plugin`, `--profile`,
/// `--version`, `--dump-config*`) pass through verbatim to `dsh`.
///
/// Because `dsh web` has no native `--fork` flag, `--fork [ID]` and
/// `--session ID --fork` clone the selected DSH session into a fresh V4 session
/// log under `~/.dsh/sessions`, then boot `dsh web`.
fn build_dsh_web(
    kind: LauncherKind,
    args: &[OsString],
    home: &Path,
    cwd: &Path,
) -> Result<LaunchPlan> {
    let command = if args.is_empty() {
        dsh_web_command(&[])
    } else if args[0] == "web" {
        dsh_web_command(&args[1..])
    } else if args[0] == "--session" {
        let id = required_selector(kind, args, "--session")?;
        let remaining = &args[2..];
        if remaining
            .first()
            .is_some_and(|arg| arg == "--fork" || arg == "fork")
        {
            fork_dsh(home, Some(id.as_os_str()), cwd)?;
            dsh_web_command(&remaining[1..])
        } else {
            dsh_web_command(remaining)
        }
    } else if args[0] == "--fork" || args[0] == "fork" {
        let (selector, tail) = optional_selector(args, 1);
        fork_dsh(home, selector.map(OsString::as_os_str), cwd)?;
        dsh_web_command(tail)
    } else if is_dsh_passthrough_head(&args[0]) {
        command("dsh", args.iter().cloned())
    } else {
        dsh_web_command(args)
    };
    Ok(LaunchPlan::Command(command))
}

/// Build the raw, native argv for DeepSeek Harness TUI (`dsh --profile tui`).
///
/// Bare `dshto` tries `dsh --profile tui --continue` and falls back to a fresh
/// `dsh --profile tui` when no previous session exists. `--session ID` /
/// `--resume ID` maps to `--resume ID`, and `--fork [ID]` clones a native DSH
/// session and resumes the fresh copy in the TUI.
fn build_dsh_tui(args: &[OsString], home: &Path, cwd: &Path) -> Result<LaunchPlan> {
    let base = [os("--profile"), os("tui")];
    if args.is_empty() {
        let primary = command_with_tail("dsh", base.clone(), &[os("--continue")]);
        let fallback = command("dsh", base);
        return Ok(LaunchPlan::Fallback { primary, fallback });
    }
    let command = if args[0] == "--session" || args[0] == "--resume" {
        let option = if args[0] == "--session" {
            "--session"
        } else {
            "--resume"
        };
        let id = required_selector(LauncherKind::DshTui, args, option)?;
        let remaining = &args[2..];
        if remaining
            .first()
            .is_some_and(|arg| arg == "--fork" || arg == "fork")
        {
            let new_id = fork_dsh(home, Some(id.as_os_str()), cwd)?;
            let mut prefix = base.to_vec();
            prefix.extend([os("--resume"), os(&new_id)]);
            command_with_tail("dsh", prefix, &remaining[1..])
        } else {
            let mut prefix = base.to_vec();
            prefix.extend([os("--resume"), id.clone()]);
            command_with_tail("dsh", prefix, remaining)
        }
    } else if args[0] == "--fork" || args[0] == "fork" {
        let (selector, tail) = optional_selector(args, 1);
        let new_id = fork_dsh(home, selector.map(OsString::as_os_str), cwd)?;
        let mut prefix = base.to_vec();
        prefix.extend([os("--resume"), os(&new_id)]);
        command_with_tail("dsh", prefix, tail)
    } else {
        command_with_tail("dsh", base, args)
    };
    Ok(LaunchPlan::Command(command))
}

fn fork_dsh(home: &Path, selector: Option<&OsStr>, cwd: &Path) -> Result<String> {
    let catalog = crate::sessions::Catalog::new(home);
    let root = catalog.root_for_tool(crate::domain::SourceTool::Dsh).path;
    let session = match selector {
        Some(selector) => catalog
            .resolve_for_tool(crate::domain::SourceTool::Dsh, selector)
            .map_err(|error| LauncherError::Failed {
                launcher: LauncherKind::Dsh.as_str(),
                message: format!("cannot resolve DSH session: {error}"),
                code: 1,
            })?,
        None => {
            let rows = catalog.scan(&[crate::domain::SourceTool::Dsh]);
            let canonical_cwd = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
            let selected = rows
                .iter()
                .find(|row| {
                    !row.cwd.as_os_str().is_empty()
                        && (row.cwd == cwd
                            || fs::canonicalize(&row.cwd).ok().as_deref()
                                == Some(canonical_cwd.as_path()))
                })
                .ok_or_else(|| LauncherError::NoSession {
                    launcher: LauncherKind::Dsh.as_str(),
                    root,
                    code: 1,
                })?;
            catalog
                .parse(crate::domain::SourceTool::Dsh, &selected.path)
                .map_err(|error| LauncherError::Failed {
                    launcher: LauncherKind::Dsh.as_str(),
                    message: format!(
                        "cannot read DSH session {}: {error}",
                        selected.path.display()
                    ),
                    code: 1,
                })?
        }
    };
    let emitted = crate::emit::emit_default(&session, TargetTool::Dsh, home).map_err(|error| {
        LauncherError::Failed {
            launcher: LauncherKind::Dsh.as_str(),
            message: format!("cannot emit the DSH session fork: {error}"),
            code: 1,
        }
    })?;
    Ok(emitted.session_id)
}

/// Pin `OPENCODE_DB` to the physical store of a native virtual ref
/// (`<db>/<ses_id>`) so the resumed/forked session lands in the same database
/// regardless of the caller's ambient environment. Non-virtual paths leave the
/// command untouched.
fn opencode_database_env(spec: &mut CommandSpec, session_path: &Path) {
    if let Some(database) = session_path.parent() {
        spec.env_set
            .push((os("OPENCODE_DB"), database.as_os_str().to_owned()));
    }
}

/// Clone a native Antigravity conversation into a fresh carrier and return the
/// new conversation ID. `selector` is a conversation ID; without one the
/// conversation cached for `cwd` in `cache/last_conversations.json` is used.
/// Emission writes a new UUID `.db` under `conversations/` with its sibling
/// `brain/<uuid>/` so native resume finds a real conversation.
fn fork_antigravity(home: &Path, selector: Option<&OsStr>, cwd: &Path) -> Result<String> {
    let root = home.join(".gemini/antigravity-cli");
    let conversations = root.join("conversations");
    let source = match selector {
        Some(selector) => {
            let id = selector.to_str().ok_or_else(|| LauncherError::NonUtf8Path {
                launcher: LauncherKind::Antigravity.as_str(),
                path: PathBuf::from(selector),
                code: 1,
            })?;
            if !crate::domain::is_canonical_uuid(id) {
                return Err(LauncherError::OptionValue {
                    launcher: LauncherKind::Antigravity.as_str(),
                    option: "--fork",
                    code: LauncherKind::Antigravity.argument_error_code(),
                });
            }
            conversations.join(format!("{id}.db"))
        }
        None => antigravity_cached_conversation(&root, cwd).map(|id| {
            conversations.join(format!("{id}.db"))
        })?,
    };
    if !source.is_file() {
        return Err(LauncherError::NoSession {
            launcher: LauncherKind::Antigravity.as_str(),
            root: conversations,
            code: 1,
        });
    }
    let session = crate::formats::antigravity::parse(&source).map_err(|error| {
        LauncherError::Failed {
            launcher: LauncherKind::Antigravity.as_str(),
            message: format!("cannot read Antigravity conversation {}: {error}", source.display()),
            code: 1,
        }
    })?;
    let emitted = crate::emit::emit_default(&session, TargetTool::Antigravity, home).map_err(
        |error| LauncherError::Failed {
            launcher: LauncherKind::Antigravity.as_str(),
            message: format!("cannot emit the Antigravity conversation fork: {error}"),
            code: 1,
        },
    )?;
    Ok(emitted.session_id)
}

/// Read `cache/last_conversations.json` for the conversation `agy --continue`
/// would pick for `cwd`. The cache maps absolute workspace paths to
/// conversation UUIDs; cached IDs are validated like explicit selectors so a
/// corrupted or hostile cache cannot escape the conversations root.
fn antigravity_cached_conversation(root: &Path, cwd: &Path) -> Result<String> {
    let cache_path = root.join("cache/last_conversations.json");
    let bytes = match fs::read(&cache_path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(LauncherError::NoSession {
                launcher: LauncherKind::Antigravity.as_str(),
                root: cache_path,
                code: 1,
            });
        }
        Err(error) => {
            return Err(LauncherError::Failed {
                launcher: LauncherKind::Antigravity.as_str(),
                message: format!(
                    "cannot read Antigravity conversation cache {}: {error}",
                    cache_path.display()
                ),
                code: 1,
            });
        }
    };
    let payload: Value = serde_json::from_slice(&bytes).map_err(|error| {
        LauncherError::Failed {
            launcher: LauncherKind::Antigravity.as_str(),
            message: format!(
                "cannot parse Antigravity conversation cache {}: {error}",
                cache_path.display()
            ),
            code: 1,
        }
    })?;
    let key = fs::canonicalize(cwd)
        .unwrap_or_else(|_| cwd.to_path_buf())
        .to_string_lossy()
        .into_owned();
    let Some(id) = payload
        .get(&key)
        .or_else(|| payload.get(cwd.to_string_lossy().as_ref()))
        .and_then(|value| value.as_str())
        .filter(|id| !id.is_empty())
    else {
        return Err(LauncherError::NoSession {
            launcher: LauncherKind::Antigravity.as_str(),
            root: cache_path,
            code: 1,
        });
    };
    if !crate::domain::is_canonical_uuid(id) {
        return Err(LauncherError::Failed {
            launcher: LauncherKind::Antigravity.as_str(),
            message: format!(
                "invalid Antigravity conversation id {id:?} in {}",
                cache_path.display()
            ),
            code: 1,
        });
    }
    Ok(id.to_owned())
}

fn required_selector<'a>(
    kind: LauncherKind,
    args: &'a [OsString],
    option: &'static str,
) -> Result<&'a OsString> {
    let Some(value) = args.get(1) else {
        return Err(LauncherError::MissingValue {
            launcher: kind.as_str(),
            option,
            code: kind.argument_error_code(),
        });
    };
    if value.is_empty() || starts_with_hyphen(value) {
        return Err(LauncherError::OptionValue {
            launcher: kind.as_str(),
            option,
            code: kind.argument_error_code(),
        });
    }
    Ok(value)
}

fn optional_selector(args: &[OsString], index: usize) -> (Option<&OsString>, &[OsString]) {
    match args.get(index) {
        Some(value) if !value.is_empty() && !starts_with_hyphen(value) => {
            (Some(value), &args[index + 1..])
        }
        _ => (None, &args[index..]),
    }
}

fn apply_grok_environment(command: &mut CommandSpec) {
    command.env_remove.push(os("NO_COLOR"));
    command.env_set.extend([
        (os("TERM"), os("tmux-256color")),
        (os("COLORTERM"), os("truecolor")),
    ]);
}

fn latest_required_grok(
    home: &Path,
    repo_root: Option<&Path>,
    kind: LauncherKind,
) -> Result<OsString> {
    let repo_root = repo_root.ok_or_else(|| LauncherError::NotGitRepository {
        launcher: kind.as_str(),
        cwd: PathBuf::from("."),
        code: 1,
    })?;
    let session_root = grok_session_root(home, repo_root, kind)?;
    latest_grok_session(home, repo_root, kind)?.ok_or(LauncherError::NoSession {
        launcher: kind.as_str(),
        root: session_root,
        code: 1,
    })
}

fn latest_grok_session(
    home: &Path,
    repo_root: &Path,
    kind: LauncherKind,
) -> Result<Option<OsString>> {
    let root = grok_session_root(home, repo_root, kind)?;
    let mut latest: Option<(DateTime<FixedOffset>, OsString)> = None;
    let Ok(entries) = fs::read_dir(root) else {
        return Ok(None);
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() || file_type.is_symlink() || !is_uuid(entry.file_name().as_os_str())
        {
            continue;
        }
        let summary = path.join("summary.json");
        let Ok(metadata) = fs::symlink_metadata(&summary) else {
            continue;
        };
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            continue;
        }
        let Ok(mut file) = File::open(&summary) else {
            continue;
        };
        let mut contents = String::new();
        if file.read_to_string(&mut contents).is_err() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(&contents) else {
            continue;
        };
        if value.get("hidden").and_then(Value::as_bool) == Some(true)
            || value
                .get("session_kind")
                .and_then(Value::as_str)
                .is_some_and(|session_kind| session_kind.starts_with("subagent"))
        {
            continue;
        }
        let Some(timestamp) = value
            .get("last_active_at")
            .and_then(Value::as_str)
            .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
            .or_else(|| {
                value
                    .get("updated_at")
                    .and_then(Value::as_str)
                    .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
            })
        else {
            continue;
        };
        if latest.as_ref().is_none_or(|(current, id)| {
            timestamp > *current
                || (timestamp == *current
                    && entry.file_name().to_string_lossy() < id.to_string_lossy())
        }) {
            latest = Some((timestamp, entry.file_name()));
        }
    }
    Ok(latest.map(|(_, id)| id))
}

fn grok_session_root(home: &Path, repo_root: &Path, kind: LauncherKind) -> Result<PathBuf> {
    let text = repo_root
        .to_str()
        .ok_or_else(|| LauncherError::NonUtf8Path {
            launcher: kind.as_str(),
            path: repo_root.to_owned(),
            code: 1,
        })?;
    Ok(home
        .join(".grok")
        .join("sessions")
        .join(utf8_percent_encode(text, URL_PATH_ENCODE_SET).to_string()))
}

fn latest_required_droid(home: &Path, repo_root: Option<&Path>) -> Result<OsString> {
    let repo_root = repo_root.ok_or_else(|| LauncherError::NotGitRepository {
        launcher: LauncherKind::Droid.as_str(),
        cwd: PathBuf::from("."),
        code: 1,
    })?;
    let text = repo_root
        .to_str()
        .ok_or_else(|| LauncherError::NonUtf8Path {
            launcher: LauncherKind::Droid.as_str(),
            path: repo_root.to_owned(),
            code: 1,
        })?;
    let root = home.join(".factory/sessions").join(text.replace('/', "-"));
    let mut latest: Option<(SystemTime, OsString)> = None;
    let Ok(entries) = fs::read_dir(&root) else {
        return Err(LauncherError::NoSession {
            launcher: LauncherKind::Droid.as_str(),
            root,
            code: 1,
        });
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension() != Some(OsStr::new("jsonl")) {
            continue;
        }
        let Some(stem) = path.file_stem() else {
            continue;
        };
        if !is_uuid(stem) {
            continue;
        }
        let Ok(modified) = entry.metadata().and_then(|metadata| metadata.modified()) else {
            continue;
        };
        if latest.as_ref().is_none_or(|(time, _)| modified > *time) {
            latest = Some((modified, stem.to_owned()));
        }
    }
    latest.map(|(_, id)| id).ok_or(LauncherError::NoSession {
        launcher: LauncherKind::Droid.as_str(),
        root,
        code: 1,
    })
}

fn push_unique_path(dirs: &mut Vec<PathBuf>, candidate: PathBuf) {
    if !dirs.contains(&candidate) {
        dirs.push(candidate);
    }
}

fn omp_cwd_session_dirs(root: &Path, home: &Path, cwd: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let tmp = env::temp_dir();
    push_unique_path(
        &mut dirs,
        root.join(crate::formats::omp::encode_omp_cwd_with(cwd, home, &tmp)),
    );
    if let Ok(canonical) = fs::canonicalize(cwd) {
        push_unique_path(
            &mut dirs,
            root.join(crate::formats::omp::encode_omp_cwd_with(
                &canonical, home, &tmp,
            )),
        );
    }
    for legacy in pi_cwd_session_dirs(root, cwd) {
        push_unique_path(&mut dirs, legacy);
    }
    dirs
}

fn pi_cwd_session_dirs(root: &Path, cwd: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(encoded) = crate::formats::pi::encode_cwd(cwd) {
        push_unique_path(&mut dirs, root.join(encoded));
    }
    if let Ok(canonical) = fs::canonicalize(cwd) {
        if let Ok(encoded) = crate::formats::pi::encode_cwd(&canonical) {
            push_unique_path(&mut dirs, root.join(encoded));
        }
    }
    dirs
}

fn latest_jsonl_in_dirs(dirs: &[PathBuf]) -> Option<PathBuf> {
    let mut latest: Option<(SystemTime, PathBuf)> = None;
    for dir in dirs {
        if !dir.is_dir() {
            continue;
        }
        for entry in WalkDir::new(dir)
            .max_depth(1)
            .into_iter()
            .filter_map(std::result::Result::ok)
        {
            if !entry.file_type().is_file()
                || entry.path().extension() != Some(OsStr::new("jsonl"))
            {
                continue;
            }
            let Some(modified) = entry
                .metadata()
                .ok()
                .and_then(|metadata| metadata.modified().ok())
            else {
                continue;
            };
            if latest.as_ref().is_none_or(|(time, _)| modified > *time) {
                latest = Some((modified, entry.into_path()));
            }
        }
    }
    latest.map(|(_, path)| path)
}

fn find_repo_root(cwd: &Path) -> Option<PathBuf> {
    let start = fs::canonicalize(cwd).ok()?;
    for ancestor in start.ancestors() {
        if fs::symlink_metadata(ancestor.join(".git")).is_ok() {
            return Some(ancestor.to_owned());
        }
    }
    None
}

fn worktree_path(repo: &Path, name: &OsStr, kind: LauncherKind) -> Result<PathBuf> {
    let parent = repo
        .parent()
        .ok_or_else(|| LauncherError::NotGitRepository {
            launcher: kind.as_str(),
            cwd: repo.to_owned(),
            code: 1,
        })?;
    let repo_name = repo
        .file_name()
        .ok_or_else(|| LauncherError::NotGitRepository {
            launcher: kind.as_str(),
            cwd: repo.to_owned(),
            code: 1,
        })?;
    let mut worktree_name = repo_name.to_owned();
    worktree_name.push("-");
    worktree_name.push(name);
    Ok(parent.join(worktree_name))
}

fn pi_session_root(home: &Path) -> PathBuf {
    pi_session_root_in(home, env::var_os("PI_CODING_AGENT_DIR").as_deref())
}

fn pi_session_root_in(home: &Path, agent_dir: Option<&OsStr>) -> PathBuf {
    agent_dir
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".pi/agent"))
        .join("sessions")
}

pub(crate) fn preferred_rpi_executable(home: &Path) -> OsString {
    preferred_rpi_executable_in(home, env::var_os("PI_HOME").as_deref())
}

fn preferred_rpi_executable_in(home: &Path, pi_home: Option<&OsStr>) -> OsString {
    let pi_home = pi_home
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".rpi"));
    let managed = pi_home.join("bin/rpi");
    if managed.is_file() {
        managed.into_os_string()
    } else {
        os("rpi")
    }
}

fn resolve_rpi_launcher_executable(home: &Path) -> Result<OsString> {
    let preferred = preferred_rpi_executable(home);
    resolve_executable(&preferred)
        .map(PathBuf::into_os_string)
        .ok_or(LauncherError::MissingExecutable {
            executable: preferred,
        })
}

fn resolve_launcher_executable(program: &str) -> Result<OsString> {
    resolve_executable(OsStr::new(program))
        .map(PathBuf::into_os_string)
        .ok_or_else(|| LauncherError::MissingExecutable {
            executable: os(program),
        })
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = path.metadata() else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn is_uuid(value: &OsStr) -> bool {
    let Some(value) = value.to_str() else {
        return false;
    };
    if value.len() != 36 {
        return false;
    }
    value.bytes().enumerate().all(|(index, byte)| {
        if matches!(index, 8 | 13 | 18 | 23) {
            byte == b'-'
        } else {
            byte.is_ascii_hexdigit()
        }
    })
}

fn starts_with_hyphen(value: &OsStr) -> bool {
    value.as_encoded_bytes().first() == Some(&b'-')
}

fn utf8_option_value<'a>(value: &'a OsStr, prefix: &str) -> Option<&'a str> {
    value.to_str()?.strip_prefix(prefix)
}

/// Execute one structured local command without involving a shell.
pub fn execute(spec: &CommandSpec) -> io::Result<ExitStatus> {
    let mut command = Command::new(&spec.program);
    command.args(&spec.args);
    if let Some(cwd) = &spec.cwd {
        command.current_dir(cwd);
    }
    for name in &spec.env_remove {
        command.env_remove(name);
    }
    for (name, value) in &spec.env_set {
        command.env(name, value);
    }
    command.status()
}

/// Render a command for display only. Execution always uses `CommandSpec`
/// directly, so these quotes are never parsed on the local launch path.
pub fn render_command(spec: &CommandSpec) -> Result<String> {
    let display_path = spec.cwd.as_deref().unwrap_or_else(|| Path::new("."));
    let mut values = Vec::new();
    if !spec.env_remove.is_empty() || !spec.env_set.is_empty() {
        values.push(os("env"));
        for name in &spec.env_remove {
            values.extend([os("-u"), name.clone()]);
        }
        for (name, value) in &spec.env_set {
            let mut assignment = name.clone();
            assignment.push("=");
            assignment.push(value);
            values.push(assignment);
        }
    }
    values.push(spec.program.clone());
    values.extend_from_slice(&spec.args);
    values
        .iter()
        .map(|value| posix_quote(value, "command", display_path))
        .collect::<Result<Vec<_>>>()
        .map(|parts| parts.join(" "))
}

/// Execute a constructed plan and return the exact child exit code. A child
/// exiting unsuccessfully is normal process status, not an execution error.
pub fn execute_plan(plan: &LaunchPlan) -> Result<i32> {
    match plan {
        LaunchPlan::Command(spec) => execute_code(spec),
        LaunchPlan::Fallback { primary, fallback } => {
            let status = execute_code_with_stderr(primary, Stdio::null())?;
            if status == 0 {
                Ok(0)
            } else {
                execute_code(fallback)
            }
        }
        LaunchPlan::Tmux {
            session,
            window,
            unique_session,
            no_attach,
            force_run,
            command,
            fallback,
        } => execute_tmux(
            session,
            window,
            *unique_session,
            *no_attach,
            *force_run,
            command,
            fallback.as_ref(),
        ),
        LaunchPlan::Remote {
            host,
            repo_root,
            workdir,
            worktree,
            launcher,
            argv,
        } => execute_remote(
            host,
            repo_root,
            workdir,
            worktree.as_deref(),
            *launcher,
            argv,
        ),
    }
}

fn execute_code(spec: &CommandSpec) -> Result<i32> {
    let status = execute(spec).map_err(|source| LauncherError::Execute {
        program: spec.program.clone(),
        source,
    })?;
    Ok(exit_status_code(status))
}

fn execute_code_with_stderr(spec: &CommandSpec, stderr: Stdio) -> Result<i32> {
    let mut command = Command::new(&spec.program);
    command.args(&spec.args).stderr(stderr);
    if let Some(cwd) = &spec.cwd {
        command.current_dir(cwd);
    }
    for name in &spec.env_remove {
        command.env_remove(name);
    }
    for (name, value) in &spec.env_set {
        command.env(name, value);
    }
    let status = command.status().map_err(|source| LauncherError::Execute {
        program: spec.program.clone(),
        source,
    })?;
    Ok(exit_status_code(status))
}

fn execute_tmux(
    session: &str,
    window: &str,
    unique_session: bool,
    no_attach: bool,
    force_run: bool,
    spec: &CommandSpec,
    fallback: Option<&CommandSpec>,
) -> Result<i32> {
    let result = if unique_session {
        crate::tmux::run_exact_unique_fallback(session, Some(window), no_attach, spec, fallback)
    } else {
        crate::tmux::run_exact_reuse_fallback(
            session,
            Some(window),
            no_attach,
            force_run,
            spec,
            fallback,
        )
    };
    result.map_err(|error| LauncherError::Execute {
        program: os("tmux"),
        source: io::Error::other(error),
    })
}

fn execute_remote(
    host: &OsStr,
    repo_root: &Path,
    workdir: &Path,
    worktree: Option<&OsStr>,
    launcher: LauncherKind,
    argv: &[OsString],
) -> Result<i32> {
    if let Some(worktree) = worktree {
        execute_remote_worktree(host, repo_root, workdir, worktree, launcher)?;
    }

    let remote = remote_command_string(workdir, argv, true)?;
    let (program, args) = crate::remote::argv_os(host, os(remote), true);
    execute_code(&CommandSpec::new(program, args))
}

fn execute_remote_worktree(
    host: &OsStr,
    repo_root: &Path,
    workdir: &Path,
    worktree: &OsStr,
    launcher: LauncherKind,
) -> Result<()> {
    validate_worktree_name(worktree)?;
    let repo = posix_quote(repo_root.as_os_str(), launcher.as_str(), repo_root)?;
    let path = posix_quote(workdir.as_os_str(), launcher.as_str(), workdir)?;
    let workdir_text = workdir.to_str().ok_or_else(|| LauncherError::NonUtf8Path {
        launcher: launcher.as_str(),
        path: workdir.to_owned(),
        code: 1,
    })?;
    let listing_value = OsString::from(format!("worktree {workdir_text}"));
    let listing = posix_quote(&listing_value, launcher.as_str(), workdir)?;
    let command = format!(
        "cd {repo}; and begin; contains -- {listing} (git worktree list --porcelain 2>/dev/null); or git worktree add --detach -- {path}; end; and contains -- {listing} (git worktree list --porcelain 2>/dev/null)"
    );
    let remote = format!(
        "fish -c {}",
        posix_quote(OsStr::new(&command), launcher.as_str(), repo_root)?
    );
    let (program, args) = crate::remote::argv_os(host, os(remote), false);
    let status = execute_code(&CommandSpec::new(program, args))?;
    if status == 0 {
        Ok(())
    } else {
        Err(LauncherError::Execute {
            program: os(crate::remote::preferred_for(&host.to_string_lossy()).as_str()),
            source: io::Error::other(format!(
                "{}: failed to create or verify worktree on remote host (exit {status})",
                launcher.as_str()
            )),
        })
    }
}

fn remote_command_string(
    workdir: &Path,
    argv: &[OsString],
    interactive_fish: bool,
) -> Result<String> {
    let mut agent = String::from("cd ");
    agent.push_str(&posix_quote(workdir.as_os_str(), "remote", workdir)?);
    agent.push_str("; and");
    for arg in argv {
        agent.push(' ');
        agent.push_str(&posix_quote(arg, "remote", workdir)?);
    }
    if interactive_fish {
        agent.push_str("; set -l __al_status $status; if test $__al_status -eq 0; exec fish -li; else exit $__al_status; end");
    }
    Ok(format!(
        "fish -lic {}",
        posix_quote(OsStr::new(&agent), "remote", workdir)?
    ))
}

fn posix_quote(value: &OsStr, launcher: &'static str, path: &Path) -> Result<String> {
    let value = value.to_str().ok_or_else(|| LauncherError::NonUtf8Path {
        launcher,
        path: path.to_owned(),
        code: 1,
    })?;
    if value.is_empty() {
        return Ok("''".to_owned());
    }
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('\'');
    for character in value.chars() {
        if character == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(character);
        }
    }
    quoted.push('\'');
    Ok(quoted)
}

fn exit_status_code(status: ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        128 + status.signal().unwrap_or(1)
    }
    #[cfg(not(unix))]
    {
        1
    }
}

fn command(program: impl Into<OsString>, args: impl IntoIterator<Item = OsString>) -> CommandSpec {
    CommandSpec::new(program, args.into_iter().collect())
}

fn command_with_tail(
    program: impl Into<OsString>,
    prefix: impl IntoIterator<Item = OsString>,
    tail: &[OsString],
) -> CommandSpec {
    let mut args: Vec<OsString> = prefix.into_iter().collect();
    args.extend_from_slice(tail);
    CommandSpec::new(program, args)
}

fn os(value: impl AsRef<OsStr>) -> OsString {
    value.as_ref().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn strings(values: &[&str]) -> Vec<OsString> {
        values.iter().map(os).collect()
    }

    fn assert_command(plan: LaunchPlan) -> CommandSpec {
        match plan {
            LaunchPlan::Command(command) => command,
            other => panic!("expected command, got {other:?}"),
        }
    }

    fn test_home() -> PathBuf {
        Path::new("/").join("workspace").join("user")
    }
    #[test]
    fn native_resume_uses_paths_only_for_pi_and_omp() {
        let home = test_home();
        let home = home.as_path();
        let path = Path::new("/tmp/a session.jsonl");
        assert_eq!(
            native_resume(TargetTool::Pi, path, "sid", home),
            command("pi", strings(&["--session", "/tmp/a session.jsonl"]))
        );
        assert_eq!(
            native_resume(TargetTool::Rpi, path, "sid", home),
            command("rpi", strings(&["--session", "/tmp/a session.jsonl"]))
        );
        assert_eq!(
            native_resume(TargetTool::Omp, path, "sid", home),
            command("omp", strings(&["--resume", "/tmp/a session.jsonl"]))
        );
        assert_eq!(
            native_resume(TargetTool::Codex, path, "sid", home),
            command("codex", strings(&["resume", "sid"]))
        );
        assert_eq!(
            native_resume(TargetTool::Claude, path, "sid", home),
            command("claude", strings(&["--resume", "sid"]))
        );
        assert_eq!(
            native_resume(TargetTool::Agent, path, "agent-id", home),
            command(
                "agent",
                strings(&[
                    "--force",
                    "--trust",
                    "--approve-mcps",
                    "--resume",
                    "agent-id"
                ]),
            )
        );
        assert_eq!(
            native_resume(TargetTool::Antigravity, path, "conv-id", home),
            command(
                "agy",
                strings(&["--dangerously-skip-permissions", "--conversation", "conv-id"])
            )
        );
        let resume = native_resume(TargetTool::OpenCode, path, "ses_1", home);
        assert_eq!(resume.program, "opencode");
        assert_eq!(resume.args, strings(&["--session", "ses_1"]));
        assert_eq!(
            resume.env_set,
            [(os("OPENCODE_DB"), os("/tmp"))],
            "virtual ref parent pins OPENCODE_DB"
        );
    }

    #[test]
    fn native_fork_has_exact_multi_flag_order() {
        let home = test_home();
        let home = home.as_path();
        let path = Path::new("/tmp/session.jsonl");
        for target in [TargetTool::Claude, TargetTool::Grok] {
            let executable = target.as_str();
            assert_eq!(
                native_fork(target, path, "sid", home),
                command(executable, strings(&["--fork-session", "--resume", "sid"]),)
            );
        }
        assert_eq!(
            native_fork(TargetTool::Pi, path, "ignored", home),
            command("pi", strings(&["--fork", "/tmp/session.jsonl"]))
        );
        assert_eq!(
            native_fork(TargetTool::Rpi, path, "ignored", home),
            command("rpi", strings(&["--fork", "/tmp/session.jsonl"]))
        );
        assert_eq!(
            native_fork(TargetTool::Antigravity, path, "conv-id", home),
            command(
                "agy",
                strings(&["--dangerously-skip-permissions", "--conversation", "conv-id"])
            )
        );
        let fork = native_fork(TargetTool::OpenCode, path, "ses_1", home);
        assert_eq!(fork.program, "opencode");
        assert_eq!(fork.args, strings(&["--session", "ses_1", "--fork"]));
        assert_eq!(fork.env_set, [(os("OPENCODE_DB"), os("/tmp"))]);
    }

    #[test]
    fn native_rpi_prefers_managed_binary() {
        let temp = TempDir::new().unwrap();
        let binary = temp.path().join(".rpi/bin/rpi");
        fs::create_dir_all(binary.parent().unwrap()).unwrap();
        fs::write(&binary, "").unwrap();
        assert_eq!(
            preferred_rpi_executable_in(temp.path(), None),
            binary.into_os_string()
        );
    }

    #[test]
    fn rpi_session_root_honors_configured_agent_dir() {
        let home = Path::new("/").join("workspace").join("user");
        let configured = Path::new("/").join("workspace").join("agent-root");
        assert_eq!(
            pi_session_root_in(&home, Some(configured.as_os_str())),
            configured.join("sessions")
        );
        assert_eq!(
            pi_session_root_in(&home, None),
            home.join(".pi/agent/sessions")
        );
    }

    #[test]
    fn native_rpi_falls_back_to_path_name() {
        let temp = TempDir::new().unwrap();
        assert_eq!(
            preferred_rpi_executable_in(temp.path(), None),
            OsString::from("rpi")
        );
    }

    #[cfg(unix)]
    #[test]
    fn rpilo_session_and_fork_use_rpi_executable() {
        use std::os::unix::fs::PermissionsExt;

        let temp = TempDir::new().unwrap();
        let rpi_home = temp.path().join("managed-rpi");
        let rpi = rpi_home.join("bin/rpi");
        fs::create_dir_all(rpi.parent().unwrap()).unwrap();
        fs::write(&rpi, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&rpi, fs::Permissions::from_mode(0o755)).unwrap();

        let program = preferred_rpi_executable_in(temp.path(), Some(rpi_home.as_os_str()));
        let resume = build_pi_family(
            LauncherKind::Rpi,
            program.clone(),
            &strings(&["--session", "/tmp/session.jsonl", "prompt"]),
            temp.path(),
            Path::new("/tmp"),
        )
        .unwrap();
        assert_eq!(resume.program, rpi.as_os_str());
        assert_eq!(
            resume.args,
            strings(&["--session", "/tmp/session.jsonl", "prompt"])
        );

        let fork = build_pi_family(
            LauncherKind::Rpi,
            program.clone(),
            &strings(&["--fork", "session-id"]),
            temp.path(),
            Path::new("/tmp"),
        )
        .unwrap();
        assert_eq!(fork.program, rpi.as_os_str());
        assert_eq!(fork.args, strings(&["--fork", "session-id"]));

        let empty =
            build_pi_family(LauncherKind::Rpi, program, &[], temp.path(), Path::new("/tmp"))
                .unwrap();
        assert_eq!(empty.program, rpi.as_os_str());
        assert_eq!(empty.args, strings(&["--continue"]));
    }

    #[cfg(unix)]
    #[test]
    fn rpilo_implicit_fork_uses_latest_session_path() {
        let temp = TempDir::new().unwrap();
        let rpi = temp.path().join("managed-rpi/bin/rpi");
        let cwd = temp.path().join("workspace/project");
        fs::create_dir_all(&cwd).unwrap();
        let encoded = crate::formats::pi::encode_cwd(&cwd).unwrap();
        let session = temp
            .path()
            .join(".rpi/sessions")
            .join(encoded)
            .join("session.jsonl");
        fs::create_dir_all(session.parent().unwrap()).unwrap();
        fs::write(&session, "{}\n").unwrap();

        let fork = build_pi_family(
            LauncherKind::Rpi,
            rpi.clone().into_os_string(),
            &[os("--fork")],
            temp.path(),
            &cwd,
        )
        .unwrap();
        assert_eq!(fork.program, rpi.as_os_str());
        assert_eq!(fork.args, vec![os("--fork"), session.into_os_string()]);
    }

    #[test]
    fn local_omp_arguments_are_not_shell_quoted_or_reparsed() {
        let argument = OsString::from("id with spaces; $(not-a-command) 'quoted'");
        let plan = build_launcher(
            LauncherKind::Omp,
            &[os("--session"), argument.clone(), os("prompt with spaces")],
            &test_home(),
            Path::new("/tmp"),
        )
        .unwrap();
        let command = assert_command(plan);
        assert_eq!(command.program, "omp");
        assert_eq!(
            command.args,
            vec![os("--resume"), argument, os("prompt with spaces")]
        );
    }

    #[test]
    fn grok_environment_prefix_is_structured() {
        let command = assert_command(
            build_launcher(
                LauncherKind::Grok,
                &[os("hello")],
                &test_home(),
                Path::new("/tmp"),
            )
            .unwrap(),
        );
        assert_eq!(command.program, "grok");
        assert_eq!(command.args, strings(&["hello"]));
        assert_eq!(command.env_remove, strings(&["NO_COLOR"]));
        assert_eq!(
            command.env_set,
            vec![
                (os("TERM"), os("tmux-256color")),
                (os("COLORTERM"), os("truecolor")),
            ]
        );
    }

    #[test]
    fn latest_grok_session_uses_native_summary_time() {
        let home = TempDir::new().unwrap();
        let repo = home.path().join("repo");
        fs::create_dir(&repo).unwrap();
        let root = grok_session_root(home.path(), &repo, LauncherKind::Grok).unwrap();
        let older_id = "11111111-1111-4111-8111-111111111111";
        let newer_id = "22222222-2222-4222-8222-222222222222";
        for (id, updated, active) in [
            (older_id, "2026-01-02T00:00:00Z", "2026-01-03T00:00:00Z"),
            (newer_id, "2026-01-04T00:00:00Z", "2026-01-01T00:00:00Z"),
        ] {
            let directory = root.join(id);
            fs::create_dir_all(&directory).unwrap();
            fs::write(
                directory.join("summary.json"),
                serde_json::json!({
                    "info": {"id": id, "cwd": repo.to_string_lossy()},
                    "updated_at": updated,
                    "last_active_at": active,
                })
                .to_string(),
            )
            .unwrap();
        }
        assert_eq!(
            latest_grok_session(home.path(), &repo, LauncherKind::Grok).unwrap(),
            Some(os(older_id))
        );
    }

    #[test]
    fn codex_has_exact_default_flags() {
        let command = assert_command(
            build_launcher(LauncherKind::Codex, &[], &test_home(), Path::new("/tmp")).unwrap(),
        );
        assert_eq!(
            command.args,
            strings(&[
                "-c",
                "check_for_update_on_startup=false",
                "--ask-for-approval",
                "never",
                "--sandbox",
                "danger-full-access",
                "resume",
                "--last",
            ])
        );
    }

    #[test]
    fn droid_expands_settings_under_supplied_home() {
        let home = test_home();
        let settings = home.join(".factory").join("settings.json");
        let command = assert_command(
            build_launcher(LauncherKind::Droid, &[], &home, Path::new("/tmp")).unwrap(),
        );
        assert_eq!(
            command.args,
            vec![
                os("--settings"),
                settings.into_os_string(),
                os("--auto"),
                os("high"),
                os("--resume"),
            ]
        );
    }
    #[test]
    fn droid_native_subcommands_pass_through_without_resume() {
        let home = test_home();
        let settings = home.join(".factory").join("settings.json").into_os_string();
        let base = [os("--settings"), settings, os("--auto"), os("high")];
        for subcommand in [
            "resume", "exec", "daemon", "search", "find", "update", "mcp", "plugin", "computer",
            "doctor", "help",
        ] {
            let command = assert_command(
                build_launcher(
                    LauncherKind::Droid,
                    &[os(subcommand), os("extra")],
                    &home,
                    Path::new("/tmp"),
                )
                .unwrap(),
            );
            let mut expected = base.to_vec();
            expected.extend([os(subcommand), os("extra")]);
            assert_eq!(command.args, expected, "subcommand {subcommand}");
        }
    }

    #[test]
    fn droid_leading_flag_passes_through_without_resume() {
        let home = test_home();
        let command = assert_command(
            build_launcher(LauncherKind::Droid, &strings(&["--help"]), &home, Path::new("/tmp"))
                .unwrap(),
        );
        let settings = home.join(".factory").join("settings.json").into_os_string();
        assert_eq!(
            command.args,
            vec![os("--settings"), settings, os("--auto"), os("high"), os("--help")]
        );
    }

    #[test]
    fn droid_session_selectors_keep_resume_and_fork() {
        let home = test_home();
        let settings = home.join(".factory").join("settings.json").into_os_string();
        let base = vec![os("--settings"), settings, os("--auto"), os("high")];

        let resume = assert_command(
            build_launcher(
                LauncherKind::Droid,
                &strings(&["--session", "abc-123"]),
                &home,
                Path::new("/tmp"),
            )
            .unwrap(),
        );
        let mut expected = base.clone();
        expected.extend(strings(&["--resume", "abc-123"]));
        assert_eq!(resume.args, expected);

        let fork = assert_command(
            build_launcher(
                LauncherKind::Droid,
                &strings(&["--resume", "abc-123", "--fork"]),
                &home,
                Path::new("/tmp"),
            )
            .unwrap(),
        );
        let mut expected = base.clone();
        expected.extend(strings(&["--fork", "abc-123"]));
        assert_eq!(fork.args, expected);

        let positional = assert_command(
            build_launcher(LauncherKind::Droid, &strings(&["abc-123"]), &home, Path::new("/tmp"))
                .unwrap(),
        );
        let mut expected = base;
        expected.extend(strings(&["--resume", "abc-123"]));
        assert_eq!(positional.args, expected);
    }


    #[test]
    fn cclo_default_is_continue_then_permission_default_fallback() {
        let plan =
            build_launcher(LauncherKind::Claude, &[], &test_home(), Path::new("/tmp")).unwrap();
        let LaunchPlan::Fallback { primary, fallback } = plan else {
            panic!("expected fallback plan");
        };
        assert_eq!(
            primary.args,
            strings(&["--dangerously-skip-permissions", "-c"])
        );
        assert_eq!(fallback.args, strings(&["--dangerously-skip-permissions"]));
    }

    #[test]
    fn cclo_resume_and_fork_are_native_and_dangerous() {
        let resume = assert_command(
            build_launcher(
                LauncherKind::Claude,
                &strings(&["--session", "sid with spaces"]),
                &test_home(),
                Path::new("/tmp"),
            )
            .unwrap(),
        );
        assert_eq!(
            resume.args,
            strings(&[
                "--dangerously-skip-permissions",
                "--resume",
                "sid with spaces",
            ])
        );
        let fork = assert_command(
            build_launcher(
                LauncherKind::Claude,
                &strings(&["--fork", "sid"]),
                &test_home(),
                Path::new("/tmp"),
            )
            .unwrap(),
        );
        assert_eq!(
            fork.args,
            strings(&[
                "--dangerously-skip-permissions",
                "--fork-session",
                "--resume",
                "sid",
            ])
        );
    }

    #[test]
    fn cclo_generic_args_are_continue_fallback_with_args() {
        let plan = build_launcher(
            LauncherKind::Claude,
            &strings(&["--verbose", "fix the bug"]),
            &test_home(),
            Path::new("/tmp"),
        )
        .unwrap();
        let LaunchPlan::Fallback { primary, fallback } = plan else {
            panic!("expected fallback plan");
        };
        assert_eq!(
            primary.args,
            strings(&["--dangerously-skip-permissions", "-c"])
        );
        assert_eq!(
            fallback.args,
            strings(&["--dangerously-skip-permissions", "--verbose", "fix the bug"])
        );
    }

    #[test]
    fn cclo_tmux_preserves_both_primary_and_fallback() {
        let plan = build_launcher(
            LauncherKind::Claude,
            &strings(&["--tmux", "fix the bug"]),
            &test_home(),
            Path::new("/tmp"),
        )
        .unwrap();
        let LaunchPlan::Tmux {
            command, fallback, ..
        } = plan
        else {
            panic!("expected tmux plan");
        };
        assert_eq!(
            command.args,
            strings(&["--dangerously-skip-permissions", "-c"])
        );
        let fallback = fallback.expect("fallback preserved under tmux");
        assert_eq!(
            fallback.args,
            strings(&["--dangerously-skip-permissions", "fix the bug"])
        );
    }

    #[test]
    fn agentlo_default_continues_then_falls_back_to_new_chat() {
        let plan =
            build_launcher(LauncherKind::Agent, &[], &test_home(), Path::new("/tmp")).unwrap();
        let LaunchPlan::Fallback { primary, fallback } = plan else {
            panic!("expected fallback plan")
        };
        assert_eq!(primary.program, "agent");
        assert_eq!(
            primary.args,
            strings(&["--force", "--trust", "--approve-mcps", "--continue"])
        );
        assert_eq!(fallback.program, "agent");
        assert_eq!(
            fallback.args,
            strings(&["--force", "--trust", "--approve-mcps"])
        );
    }
    #[test]
    fn agentlo_tmux_preserves_new_chat_fallback() {
        let plan = build_launcher(
            LauncherKind::Agent,
            &strings(&["--tmux"]),
            &test_home(),
            Path::new("/tmp/project"),
        )
        .unwrap();
        let LaunchPlan::Tmux {
            session,
            command,
            fallback,
            ..
        } = plan
        else {
            panic!("expected tmux plan")
        };
        assert_eq!(session, "agentlo-project");
        assert_eq!(
            command.args,
            strings(&["--force", "--trust", "--approve-mcps", "--continue"])
        );
        assert_eq!(
            fallback.unwrap().args,
            strings(&["--force", "--trust", "--approve-mcps"])
        );
    }

    #[test]
    fn agentlo_session_maps_to_resume_with_remaining_tail() {
        let command = assert_command(
            build_launcher(
                LauncherKind::Agent,
                &strings(&["--session", "chat-123", "fix the parser"]),
                &test_home(),
                Path::new("/tmp"),
            )
            .unwrap(),
        );
        assert_eq!(command.program, "agent");
        assert_eq!(
            command.args,
            strings(&[
                "--force",
                "--trust",
                "--approve-mcps",
                "--resume",
                "chat-123",
                "fix the parser",
            ]),
        );
    }

    #[test]
    fn agentlo_leading_options_forwarded_verbatim_after_base() {
        for args in [
            strings(&["--continue"]),
            strings(&["--resume", "chat-9"]),
            strings(&["--model", "gpt-5", "prompt"]),
        ] {
            let command = assert_command(
                build_launcher(LauncherKind::Agent, &args, &test_home(), Path::new("/tmp"))
                    .unwrap(),
            );
            assert_eq!(command.program, "agent");
            let mut expected = strings(&["--force", "--trust", "--approve-mcps"]);
            expected.extend(args.iter().cloned());
            assert_eq!(command.args, expected, "verbatim forwarding for {args:?}");
        }
    }

    #[test]
    fn agentlo_positional_chat_id_maps_to_resume() {
        let command = assert_command(
            build_launcher(
                LauncherKind::Agent,
                &strings(&["chat-42", "do the thing"]),
                &test_home(),
                Path::new("/tmp"),
            )
            .unwrap(),
        );
        assert_eq!(command.program, "agent");
        assert_eq!(
            command.args,
            strings(&[
                "--force",
                "--trust",
                "--approve-mcps",
                "--resume",
                "chat-42",
                "do the thing",
            ]),
        );
    }

    #[test]
    fn agentlo_session_without_id_errors_with_normal_exit_code() {
        let error = build_launcher(
            LauncherKind::Agent,
            &[os("--session")],
            &test_home(),
            Path::new("/tmp"),
        )
        .unwrap_err();
        assert_eq!(error.exit_code(), 1);
    }

    #[test]
    fn agentlo_remote_argv_retains_agentlo_subcommand() {
        let temp = TempDir::new().unwrap();
        fs::create_dir(temp.path().join(".git")).unwrap();
        let plan = build_launcher(
            LauncherKind::Agent,
            &strings(&["--host", "host-a", "--session", "chat-7", "prompt"]),
            &test_home(),
            temp.path(),
        )
        .unwrap();
        let LaunchPlan::Remote { host, argv, .. } = plan else {
            panic!("expected remote plan, got {plan:?}");
        };
        assert_eq!(host, "host-a");
        assert_eq!(
            argv,
            strings(&["al", "agentlo", "--session", "chat-7", "prompt"]),
        );
    }
    #[test]
    fn agyo_bare_continues_last_conversation() {
        let command = assert_command(
            build_launcher(LauncherKind::Antigravity, &[], &test_home(), Path::new("/tmp"))
                .unwrap(),
        );
        assert_eq!(command.program, "agy");
        assert_eq!(
            command.args,
            strings(&["--dangerously-skip-permissions", "--continue"])
        );
    }

    #[test]
    fn agyo_tmux_wraps_continue_command() {
        let plan = build_launcher(
            LauncherKind::Antigravity,
            &strings(&["--tmux"]),
            &test_home(),
            Path::new("/tmp/project"),
        )
        .unwrap();
        let LaunchPlan::Tmux {
            session,
            window,
            unique_session,
            no_attach,
            command,
            fallback,
            ..
        } = plan
        else {
            panic!("expected tmux plan")
        };
        assert_eq!(session, "agyo-project");
        assert_eq!(window, "agyo");
        assert!(!unique_session);
        assert!(!no_attach);
        assert_eq!(command.program, "agy");
        assert_eq!(
            command.args,
            strings(&["--dangerously-skip-permissions", "--continue"])
        );
        assert!(fallback.is_none());
    }

    #[test]
    fn agyo_session_maps_to_conversation_with_remaining_tail() {
        for args in [
            strings(&["--session", "conv-1", "fix it"]),
            strings(&["--session=conv-1", "fix it"]),
        ] {
            let command = assert_command(
                build_launcher(LauncherKind::Antigravity, &args, &test_home(), Path::new("/tmp"))
                    .unwrap(),
            );
            assert_eq!(command.program, "agy");
            assert_eq!(
                command.args,
                strings(&[
                    "--dangerously-skip-permissions",
                    "--conversation",
                    "conv-1",
                    "fix it"
                ]),
            );
        }
    }

    #[test]
    fn agyo_session_without_id_errors_with_normal_exit_code() {
        for args in [
            vec![os("--session")],
            strings(&["--session="]),
            strings(&["--session", "--model"]),
        ] {
            let error = build_launcher(
                LauncherKind::Antigravity,
                &args,
                &test_home(),
                Path::new("/tmp"),
            )
            .unwrap_err();
            assert_eq!(error.exit_code(), 1, "{args:?} exits 1");
        }
    }

    #[test]
    fn agyo_native_options_forward_after_base_flag() {
        for args in [
            strings(&["--conversation", "conv-9"]),
            strings(&["--model", "gemini-3-pro", "prompt"]),
            strings(&["--help"]),
        ] {
            let command = assert_command(
                build_launcher(LauncherKind::Antigravity, &args, &test_home(), Path::new("/tmp"))
                    .unwrap(),
            );
            assert_eq!(command.program, "agy");
            let mut expected = vec![os("--dangerously-skip-permissions")];
            expected.extend(args);
            assert_eq!(command.args, expected, "base flag prefix for {expected:?}");
        }
    }

    #[test]
    fn agyo_user_flag_and_opt_out_are_not_duplicated() {
        for args in [
            strings(&["--dangerously-skip-permissions", "--conversation", "conv-9"]),
            strings(&["--dangerously-skip-permissions=false"]),
        ] {
            let command = assert_command(
                build_launcher(LauncherKind::Antigravity, &args, &test_home(), Path::new("/tmp"))
                    .unwrap(),
            );
            assert_eq!(command.program, "agy");
            assert_eq!(command.args, args, "verbatim forwarding for {args:?}");
        }
    }

    #[test]
    fn agyo_maintenance_subcommands_forward_verbatim_without_flag() {
        for args in [
            strings(&["models"]),
            strings(&["mcp", "list"]),
            strings(&["update"]),
            strings(&["help"]),
        ] {
            let command = assert_command(
                build_launcher(LauncherKind::Antigravity, &args, &test_home(), Path::new("/tmp"))
                    .unwrap(),
            );
            assert_eq!(command.program, "agy");
            assert_eq!(command.args, args, "verbatim forwarding for {args:?}");
        }
    }
    fn antigravity_fixture(home: &Path, conversation_id: &str, cwd: &Path) {
        let path = home
            .join(".gemini/antigravity-cli/conversations")
            .join(format!("{conversation_id}.db"));
        let session = crate::domain::Session {
            tool: crate::domain::SourceTool::Antigravity,
            session_id: conversation_id.to_owned(),
            cwd: cwd.to_path_buf(),
            start_timestamp: Some("2026-07-30T10:11:12.123Z".to_owned()),
            summary: "Antigravity conversation".to_owned(),
            messages: vec![crate::domain::Message {
                role: crate::domain::Role::User,
                text: "inspect the launcher".to_owned(),
                timestamp: None,
                parts: Vec::new(),
            }],
            path: path.clone(),
            modified_epoch: None,
            hints: crate::domain::SessionHints::default(),
        };
        crate::formats::antigravity::write(&session, &path, conversation_id).unwrap();
    }

    fn conversation_id(command: &CommandSpec) -> String {
        assert_eq!(command.program, "agy");
        assert_eq!(command.args[0], "--dangerously-skip-permissions");
        assert_eq!(command.args[1], "--conversation");
        command.args[2].to_str().unwrap().to_owned()
    }

    #[test]
    fn agyo_fork_emits_fresh_conversation_and_resumes_it() {
        let temp = TempDir::new().unwrap();
        let home = temp.path();
        let cwd = home.join("project");
        fs::create_dir_all(&cwd).unwrap();
        let source_id = "00000000-0000-4000-8000-000000000001";
        antigravity_fixture(home, source_id, &cwd);

        for args in [
            strings(&["--fork", source_id]),
            strings(&["--session", source_id, "--fork"]),
        ] {
            let command = assert_command(
                build_launcher(LauncherKind::Antigravity, &args, home, &cwd).unwrap(),
            );
            assert_eq!(command.program, "agy");
            assert_eq!(command.args.len(), 3);
            let new_id = conversation_id(&command);
            assert_ne!(new_id, source_id);
            assert!(crate::domain::is_canonical_uuid(&new_id));
            let carrier = home
                .join(".gemini/antigravity-cli/conversations")
                .join(format!("{new_id}.db"));
            assert!(carrier.is_file(), "fork carrier missing: {}", carrier.display());
        }
    }

    #[test]
    fn agyo_bare_fork_uses_workspace_cache_and_errors_without_one() {
        let temp = TempDir::new().unwrap();
        let home = temp.path();
        let cwd = home.join("project");
        fs::create_dir_all(&cwd).unwrap();

        // No cache entry: a readable NoSession instead of guessing a global newest.
        let error = build_launcher(
            LauncherKind::Antigravity,
            &strings(&["--fork"]),
            home,
            &cwd,
        )
        .unwrap_err();
        assert!(matches!(error, LauncherError::NoSession { .. }));

        let source_id = "00000000-0000-4000-8000-000000000002";
        antigravity_fixture(home, source_id, &cwd);
        let cache = home.join(".gemini/antigravity-cli/cache");
        fs::create_dir_all(&cache).unwrap();
        let key = fs::canonicalize(&cwd).unwrap().to_string_lossy().into_owned();
        fs::write(
            cache.join("last_conversations.json"),
            serde_json::json!({ key: source_id }).to_string(),
        )
        .unwrap();

        let command = assert_command(
            build_launcher(LauncherKind::Antigravity, &strings(&["--fork"]), home, &cwd)
                .unwrap(),
        );
        let new_id = conversation_id(&command);
        assert_ne!(new_id, source_id);
        assert!(crate::domain::is_canonical_uuid(&new_id));
    }

    #[test]
    fn agyo_fork_missing_conversation_errors_readably() {
        let temp = TempDir::new().unwrap();
        let error = build_launcher(
            LauncherKind::Antigravity,
            &strings(&["--fork", "00000000-0000-4000-8000-000000000099"]),
            temp.path(),
            temp.path(),
        )
        .unwrap_err();
        assert!(matches!(error, LauncherError::NoSession { .. }));
    }

    #[test]
    fn agyo_fork_rejects_non_uuid_selector_and_hostile_cache() {
        let temp = TempDir::new().unwrap();
        let home = temp.path();
        let cwd = home.join("project");
        fs::create_dir_all(&cwd).unwrap();

        let error = build_launcher(
            LauncherKind::Antigravity,
            &strings(&["--fork", "../../escape"]),
            home,
            &cwd,
        )
        .unwrap_err();
        assert!(matches!(error, LauncherError::OptionValue { .. }));

        let cache = home.join(".gemini/antigravity-cli/cache");
        fs::create_dir_all(&cache).unwrap();
        let key = fs::canonicalize(&cwd).unwrap().to_string_lossy().into_owned();
        fs::write(
            cache.join("last_conversations.json"),
            serde_json::json!({ key: "../../outside" }).to_string(),
        )
        .unwrap();
        let error = build_launcher(
            LauncherKind::Antigravity,
            &strings(&["--fork"]),
            home,
            &cwd,
        )
        .unwrap_err();
        assert!(matches!(error, LauncherError::Failed { .. }));

        fs::write(cache.join("last_conversations.json"), b"not json").unwrap();
        let error = build_launcher(
            LauncherKind::Antigravity,
            &strings(&["--fork"]),
            home,
            &cwd,
        )
        .unwrap_err();
        assert!(matches!(error, LauncherError::Failed { .. }));
    }

    #[test]
    fn rpilo_bare_fork_searches_rpi_sessions_not_pi() {
        let temp = TempDir::new().unwrap();
        let home = temp.path();
        let cwd = home.join("workspace/proj");
        fs::create_dir_all(&cwd).unwrap();
        let encoded = crate::formats::pi::encode_cwd(&cwd).unwrap();
        let rpi_dir = home.join(".rpi/sessions").join(&encoded);
        let pi_dir = home.join(".pi/agent/sessions").join(&encoded);
        fs::create_dir_all(&rpi_dir).unwrap();
        fs::create_dir_all(&pi_dir).unwrap();
        let rpi = rpi_dir.join("b.jsonl");
        let pi = pi_dir.join("a.jsonl");
        fs::write(&rpi, b"{}\n").unwrap();
        fs::write(&pi, b"{}\n").unwrap();

        let fork =
            build_pi_family(LauncherKind::Rpi, os("rpi"), &strings(&["--fork"]), home, &cwd)
                .unwrap();
        assert_eq!(fork.args, vec![os("--fork"), rpi.into_os_string()]);

        let fork =
            build_pi_family(LauncherKind::Pi, os("pi"), &strings(&["--fork"]), home, &cwd)
                .unwrap();
        assert_eq!(fork.args, vec![os("--fork"), pi.into_os_string()]);
    }

    #[test]
    fn agyo_protected_tail_forwards_controls_as_tool_args() {
        let command = assert_command(
            build_launcher(
                LauncherKind::Antigravity,
                &strings(&["--session", "conv-2", "--", "--tmux", "--host", "x"]),
                &test_home(),
                Path::new("/tmp"),
            )
            .unwrap(),
        );
        assert_eq!(
            command.args,
            strings(&[
                "--dangerously-skip-permissions",
                "--conversation",
                "conv-2",
                "--tmux",
                "--host",
                "x"
            ]),
        );
    }

    #[test]
    fn agyo_remote_argv_retains_agyo_subcommand() {
        let temp = TempDir::new().unwrap();
        fs::create_dir(temp.path().join(".git")).unwrap();
        let plan = build_launcher(
            LauncherKind::Antigravity,
            &strings(&[
                "--host",
                "host-a",
                "--tmux",
                "--wt",
                "feat",
                "--session",
                "conv-7",
                "prompt",
            ]),
            &test_home(),
            temp.path(),
        )
        .unwrap();
        let LaunchPlan::Remote {
            host,
            worktree,
            argv,
            ..
        } = plan
        else {
            panic!("expected remote plan, got {plan:?}");
        };
        assert_eq!(host, "host-a");
        assert_eq!(worktree, Some(os("feat")));
        assert_eq!(
            argv,
            strings(&[
                "al", "agyo", "--tmux", "--session", "conv-7", "prompt"
            ]),
        );
    }

    #[test]
    fn oclo_bare_continues_latest_session() {
        let command = assert_command(
            build_launcher(LauncherKind::OpenCode, &[], &test_home(), Path::new("/tmp"))
                .unwrap(),
        );
        assert_eq!(command.program, "opencode");
        assert_eq!(command.args, strings(&["--continue"]));
    }

    #[test]
    fn oclo_session_uses_native_session_flag() {
        for args in [
            strings(&["--session", "ses_1", "prompt"]),
            strings(&["--session=ses_1", "prompt"]),
        ] {
            let command = assert_command(
                build_launcher(LauncherKind::OpenCode, &args, &test_home(), Path::new("/tmp"))
                    .unwrap(),
            );
            assert_eq!(command.program, "opencode");
            assert_eq!(command.args, strings(&["--session", "ses_1", "prompt"]));
        }
    }

    #[test]
    fn oclo_session_fork_uses_native_flags() {
        for marker in ["--fork", "fork"] {
            let command = assert_command(
                build_launcher(
                    LauncherKind::OpenCode,
                    &strings(&["--session", "ses_1", marker, "prompt"]),
                    &test_home(),
                    Path::new("/tmp"),
                )
                .unwrap(),
            );
            assert_eq!(
                command.args,
                strings(&["--session", "ses_1", "--fork", "prompt"]),
            );
        }
    }

    #[test]
    fn oclo_bare_fork_continues_and_forks() {
        let command = assert_command(
            build_launcher(
                LauncherKind::OpenCode,
                &strings(&["--fork"]),
                &test_home(),
                Path::new("/tmp"),
            )
            .unwrap(),
        );
        assert_eq!(command.args, strings(&["--continue", "--fork"]));
    }

    #[test]
    fn oclo_fork_with_id_uses_native_flags() {
        let command = assert_command(
            build_launcher(
                LauncherKind::OpenCode,
                &strings(&["--fork", "ses_2", "prompt"]),
                &test_home(),
                Path::new("/tmp"),
            )
            .unwrap(),
        );
        assert_eq!(
            command.args,
            strings(&["--session", "ses_2", "--fork", "prompt"]),
        );
    }

    #[test]
    fn oclo_subcommands_flags_and_project_path_forward_verbatim() {
        for args in [
            strings(&["--help"]),
            strings(&["run", "do a thing"]),
            strings(&["export", "ses_9"]),
            strings(&["import", "session.json"]),
            strings(&["session", "list"]),
            strings(&["/tmp/project", "--port", "4096"]),
        ] {
            let command = assert_command(
                build_launcher(LauncherKind::OpenCode, &args, &test_home(), Path::new("/tmp"))
                    .unwrap(),
            );
            assert_eq!(command.program, "opencode");
            assert_eq!(command.args, args, "verbatim forwarding for {args:?}");
        }
    }

    #[test]
    fn oclo_session_without_id_errors_with_normal_exit_code() {
        for args in [
            vec![os("--session")],
            strings(&["--session="]),
            strings(&["--session", "--model"]),
        ] {
            let error = build_launcher(
                LauncherKind::OpenCode,
                &args,
                &test_home(),
                Path::new("/tmp"),
            )
            .unwrap_err();
            assert_eq!(error.exit_code(), 1, "{args:?} exits 1");
        }
    }

    #[test]
    fn oclo_protected_tail_forwards_controls_as_tool_args() {
        let command = assert_command(
            build_launcher(
                LauncherKind::OpenCode,
                &strings(&["--session", "ses_3", "--", "--tmux", "--host", "x"]),
                &test_home(),
                Path::new("/tmp"),
            )
            .unwrap(),
        );
        assert_eq!(
            command.args,
            strings(&["--session", "ses_3", "--tmux", "--host", "x"]),
        );
    }

    #[test]
    fn oclo_remote_argv_retains_oclo_subcommand() {
        let temp = TempDir::new().unwrap();
        fs::create_dir(temp.path().join(".git")).unwrap();
        let plan = build_launcher(
            LauncherKind::OpenCode,
            &strings(&["--host", "host-a", "--session", "ses_4", "prompt"]),
            &test_home(),
            temp.path(),
        )
        .unwrap();
        let LaunchPlan::Remote { argv, .. } = plan else {
            panic!("expected remote plan, got {plan:?}");
        };
        assert_eq!(argv, strings(&["al", "oclo", "--session", "ses_4", "prompt"]));
    }

    #[test]
    fn dash_dash_stops_option_parsing_for_every_launcher() {
        for kind in [
            LauncherKind::Omp,
            LauncherKind::Pi,
            LauncherKind::Rpi,
            LauncherKind::Grok,
            LauncherKind::Droid,
            LauncherKind::Codex,
            LauncherKind::Claude,
            LauncherKind::Agent,
            LauncherKind::Antigravity,
            LauncherKind::OpenCode,
        ] {
            let plan = build_launcher(
                kind,
                &strings(&["--", "--host", "evil", "--wt", "x", "--tmux"]),
                &test_home(),
                Path::new("/tmp"),
            );
            let plan = match plan {
                Ok(plan) => plan,
                Err(LauncherError::MissingExecutable { .. }) => continue,
                Err(error) => panic!("unexpected error for {kind:?}: {error}"),
            };
            let command = match plan {
                LaunchPlan::Command(command) => command,
                LaunchPlan::Fallback { fallback, .. } => fallback,
                _ => panic!("expected local command plan"),
            };
            assert!(
                command.args.iter().any(|arg| arg == "--host"),
                "{kind:?}: --host preserved after --"
            );
            assert!(
                command.args.iter().any(|arg| arg == "--tmux"),
                "{kind:?}: --tmux preserved after --"
            );
        }
    }

    #[test]
    fn equals_session_form_normalizes_for_every_launcher() {
        for kind in [
            LauncherKind::Omp,
            LauncherKind::Pi,
            LauncherKind::Rpi,
            LauncherKind::Grok,
            LauncherKind::Droid,
            LauncherKind::Codex,
            LauncherKind::Claude,
            LauncherKind::Agent,
            LauncherKind::Antigravity,
            LauncherKind::OpenCode,
        ] {
            let plan = build_launcher(
                kind,
                &strings(&["--session=my-id"]),
                &test_home(),
                Path::new("/tmp"),
            );
            let plan = match plan {
                Ok(plan) => plan,
                Err(LauncherError::MissingExecutable { .. }) => continue,
                Err(error) => panic!("unexpected error for {kind:?}: {error}"),
            };
            let command = match plan {
                LaunchPlan::Command(command) => command,
                LaunchPlan::Fallback { primary, .. } => primary,
                _ => panic!("expected local command plan"),
            };
            assert!(
                command.args.iter().any(|arg| arg == "my-id"),
                "{kind:?}: --session=value passes value through"
            );
            assert!(
                !command.args.iter().any(|arg| arg == "--session=my-id"),
                "{kind:?}: --session=value not left as literal equals form"
            );
        }
    }

    #[test]
    fn dash_host_with_empty_equals_form_errors_uniformly() {
        for kind in [
            LauncherKind::Omp,
            LauncherKind::Pi,
            LauncherKind::Rpi,
            LauncherKind::Grok,
            LauncherKind::Droid,
            LauncherKind::Codex,
            LauncherKind::Claude,
            LauncherKind::Agent,
            LauncherKind::Antigravity,
        ] {
            let error = build_launcher(kind, &[os("--host=")], &test_home(), Path::new("/tmp"))
                .unwrap_err();
            assert_eq!(error.exit_code(), 2, "{kind:?}: empty --host= exits 2");
        }
    }

    #[test]
    fn cclo_fork_without_id_forks_continue() {
        let command = assert_command(
            build_launcher(
                LauncherKind::Claude,
                &[os("--fork")],
                &test_home(),
                Path::new("/tmp"),
            )
            .unwrap(),
        );
        assert_eq!(
            command.args,
            strings(&[
                "--dangerously-skip-permissions",
                "--fork-session",
                "--continue",
            ])
        );
    }

    #[test]
    fn tmux_session_name_matches_fish_sanitization() {
        assert_eq!(
            tmux_session_name(
                "omlo",
                Some(Path::new("/work/--my.project:one")),
                Path::new("/")
            ),
            "omlo-my_project_one"
        );
        assert_eq!(tmux_session_name("pilo", None, Path::new("/")), "pilo-root");
    }

    #[test]
    fn rendered_command_preserves_environment_and_single_arguments() {
        let mut spec = command("tool path", strings(&["one arg", "a'b"]));
        spec.env_remove.push(os("NO_COLOR"));
        spec.env_set.push((os("TERM"), os("tmux-256color")));
        assert_eq!(
            render_command(&spec).unwrap(),
            "'env' '-u' 'NO_COLOR' 'TERM=tmux-256color' 'tool path' 'one arg' 'a'\\''b'"
        );
    }

    #[cfg(unix)]
    #[test]
    fn execute_plan_propagates_nonzero_child_status() {
        let plan = LaunchPlan::Command(command("/bin/sh", strings(&["-c", "exit 23"])));
        assert_eq!(execute_plan(&plan).unwrap(), 23);
    }

    #[cfg(unix)]
    #[test]
    fn fallback_primary_success_skips_fallback_and_returns_zero() {
        let temp = TempDir::new().unwrap();
        let sentinel = temp.path().join("ran");
        let fallback_script = format!("touch {} 2>/dev/null; exit 7", sentinel.display());
        let primary = command("/bin/sh", strings(&["-c", "exit 0"]));
        let fallback = command("/bin/sh", strings(&["-c", &fallback_script]));
        let plan = LaunchPlan::Fallback { primary, fallback };
        assert_eq!(execute_plan(&plan).unwrap(), 0);
        assert!(
            !sentinel.exists(),
            "fallback executed despite primary reporting success"
        );
    }

    #[cfg(unix)]
    #[test]
    fn fallback_primary_nonzero_runs_fallback_and_returns_fallback_status() {
        let temp = TempDir::new().unwrap();
        let sentinel = temp.path().join("ran");
        let fallback_script = format!("touch {} 2>/dev/null; exit 42", sentinel.display());
        let primary = command("/bin/sh", strings(&["-c", "exit 3"]));
        let fallback = command("/bin/sh", strings(&["-c", &fallback_script]));
        let plan = LaunchPlan::Fallback { primary, fallback };
        assert_eq!(
            execute_plan(&plan).unwrap(),
            42,
            "fallback status must replace the nonzero primary status"
        );
        assert!(
            sentinel.exists(),
            "fallback did not run after primary reported a nonzero status"
        );
    }

    #[test]
    fn remote_interactive_fish_quotes_exact_argv_and_branches_on_status() {
        let command = remote_command_string(
            Path::new("/work/a repo"),
            &strings(&["al", "omlo", "--session", "$(rm -rf ~); echo pwned"]),
            true,
        )
        .unwrap();
        assert_eq!(
            command,
            r#"fish -lic 'cd '\''/work/a repo'\''; and '\''al'\'' '\''omlo'\'' '\''--session'\'' '\''$(rm -rf ~); echo pwned'\''; set -l __al_status $status; if test $__al_status -eq 0; exec fish -li; else exit $__al_status; end'"#
        );
        // The malicious shell metacharacters must survive literally inside
        // single quotes rather than being interpolated by the remote fish.
        assert!(command.contains("'$(rm -rf ~); echo pwned'"));
        // Captured status drives the branch: success hands off to an
        // interactive login fish, failure re-exits with the captured status.
        assert!(command.contains("set -l __al_status $status"));
        assert!(command.contains("exec fish -li"));
        assert!(command.contains("else exit $__al_status; end"));
    }

    #[test]
    fn posix_quote_empty_returns_closed_single_quotes() {
        let path = Path::new("/work/repo");
        assert_eq!(posix_quote(OsStr::new(""), "remote", path).unwrap(), "''");
    }

    #[cfg(unix)]
    #[test]
    fn posix_quote_non_utf8_fails_closed() {
        use std::os::unix::ffi::OsStrExt;
        let path = Path::new("/work/repo");
        let invalid = OsStr::from_bytes(b"/work/\xff\xfe");
        let error = posix_quote(invalid, "remote", path).unwrap_err();
        match error {
            LauncherError::NonUtf8Path {
                launcher,
                code,
                path: reported,
            } => {
                assert_eq!(launcher, "remote");
                assert_eq!(code, 1);
                assert_eq!(reported, PathBuf::from("/work/repo"));
            }
            other => panic!("expected NonUtf8Path, got {other:?}"),
        }
    }

    #[test]
    fn remote_command_targets_al_and_quotes_exact_argv() {
        let command = remote_command_string(
            Path::new("/work/a repo"),
            &strings(&["al", "omlo", "--session", "id; echo nope"]),
            false,
        )
        .unwrap();
        assert!(command.contains("al"));
        assert!(command.contains("omlo"));
        assert!(command.contains("id; echo nope"));
        assert!(!command.contains("exec omlo"));
    }

    #[test]
    fn darwin_home_mapping_observes_component_boundaries() {
        let user = OsStr::new("alice");
        let root = Path::new("/");
        assert_eq!(
            darwin_remote_path(
                &root.join("Users").join(user).join("Projects").join("x"),
                user,
            ),
            root.join("home").join(user).join("Projects").join("x"),
        );
        assert_eq!(
            darwin_remote_path(
                &root.join("Users").join("alice2").join("Projects").join("x"),
                user,
            ),
            root.join("Users").join("alice2").join("Projects").join("x"),
        );
    }

    #[test]
    fn configured_darwin_mapping_is_component_aware() {
        let mappings =
            parse_remote_path_maps(Some(os(r#"[["/Volumes/workspace","/srv/workspace"]]"#)))
                .unwrap();
        let user = OsStr::new("alice");
        assert_eq!(
            darwin_remote_path_with_mappings(
                Path::new("/Volumes/workspace/project"),
                user,
                &mappings,
            ),
            PathBuf::from("/srv/workspace/project"),
        );
        assert_eq!(
            darwin_remote_path_with_mappings(
                Path::new("/Volumes/workspace-backup/project"),
                user,
                &mappings,
            ),
            PathBuf::from("/Volumes/workspace-backup/project"),
        );
    }

    #[test]
    fn remote_path_maps_reject_malformed_json() {
        let error = parse_remote_path_maps(Some(os("not-json"))).unwrap_err();
        assert_eq!(error.exit_code(), 2);
        assert!(
            error
                .to_string()
                .contains("invalid AL_REMOTE_PATH_MAPS JSON")
        );
    }

    #[test]
    fn remote_path_maps_reject_relative_paths() {
        for value in [
            r#"[["Volumes/workspace","/srv/workspace"]]"#,
            r#"[["/Volumes/workspace","srv/workspace"]]"#,
        ] {
            let error = parse_remote_path_maps(Some(os(value))).unwrap_err();
            assert_eq!(error.exit_code(), 2);
            assert!(error.to_string().contains("path must be absolute"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn remote_path_maps_reject_non_utf8_configuration() {
        use std::os::unix::ffi::OsStringExt;

        let error = parse_remote_path_maps(Some(OsString::from_vec(vec![0xff]))).unwrap_err();
        assert_eq!(error.exit_code(), 2);
        assert_eq!(error.to_string(), "AL_REMOTE_PATH_MAPS is not valid UTF-8");
    }

    #[test]
    fn worktree_validation_rejects_unsafe_names() {
        for name in ["", "-x", ".", "..", "a/b"] {
            let error = validate_worktree_name(OsStr::new(name)).unwrap_err();
            assert_eq!(error.exit_code(), 2);
        }
        validate_worktree_name(OsStr::new("feature.one")).unwrap();
    }

    #[test]
    fn recorded_cwd_is_canonical_only_when_it_exists() {
        let temp = TempDir::new().unwrap();
        let directory = temp.path().join("project");
        fs::create_dir(&directory).unwrap();
        assert_eq!(
            local_recorded_cwd(&directory),
            Some(directory.canonicalize().unwrap())
        );
        assert_eq!(local_recorded_cwd(&temp.path().join("missing")), None);
        assert_eq!(local_recorded_cwd(Path::new("")), None);
    }

    #[test]
    fn remote_plan_keeps_exact_argv_without_a_shell_command() {
        let temp = TempDir::new().unwrap();
        fs::create_dir(temp.path().join(".git")).unwrap();
        let plan = build_launcher(
            LauncherKind::Omp,
            &strings(&[
                "--host",
                "host-b",
                "--wt",
                "feature",
                "--tmux",
                "--session",
                "id with spaces",
            ]),
            &test_home(),
            temp.path(),
        )
        .unwrap();
        let LaunchPlan::Remote {
            host,
            repo_root,
            workdir,
            worktree,
            launcher,
            argv,
        } = plan
        else {
            panic!("expected remote plan");
        };
        assert_eq!(host, "host-b");
        assert_eq!(
            workdir,
            temp.path().parent().unwrap().join(format!(
                "{}-feature",
                temp.path().file_name().unwrap().to_string_lossy()
            ))
        );
        assert_eq!(
            argv,
            strings(&["al", "omlo", "--tmux", "--session", "id with spaces"])
        );
        assert_eq!(repo_root, temp.path().canonicalize().unwrap());
        assert_eq!(worktree, Some(os("feature")));
        assert_eq!(launcher, LauncherKind::Omp);
    }

    #[test]
    fn typed_argument_errors_retain_shell_exit_codes() {
        let error = build_launcher(
            LauncherKind::Grok,
            &[os("--session")],
            &test_home(),
            Path::new("/tmp"),
        )
        .unwrap_err();
        assert_eq!(error.exit_code(), 2);

        let error = build_launcher(
            LauncherKind::Omp,
            &strings(&["--wt", "feature"]),
            &test_home(),
            Path::new("/tmp"),
        )
        .unwrap_err();
        assert_eq!(error.exit_code(), 2);
    }

    #[test]
    fn remote_inserts_literal_delimiter_before_protected_tail() {
        let temp = TempDir::new().unwrap();
        fs::create_dir(temp.path().join(".git")).unwrap();

        // `--tmux` after the boundary is a protected tool arg, not a control:
        // the remote argv keeps `--` before it and no leading `--tmux` control
        // is added. The plan stays Remote (not Tmux).
        let plan = build_launcher(
            LauncherKind::Omp,
            &strings(&["--host", "host-a", "--", "--tmux"]),
            &test_home(),
            temp.path(),
        )
        .unwrap();
        let LaunchPlan::Remote { host, argv, .. } = plan else {
            panic!("expected remote plan, got {plan:?}");
        };
        assert_eq!(host, "host-a");
        assert_eq!(argv, strings(&["al", "omlo", "--", "--tmux"]));
        // The literal control was not reinterpreted as a launcher control.
        assert_ne!(argv.get(2), Some(&os("--tmux")));
    }

    #[test]
    fn remote_protected_tail_does_not_override_host() {
        let temp = TempDir::new().unwrap();
        fs::create_dir(temp.path().join(".git")).unwrap();

        // `--host host-shadow` after the boundary is protected and must not replace host-a.
        let plan = build_launcher(
            LauncherKind::Omp,
            &strings(&["--host", "host-a", "--", "--host", "host-shadow"]),
            &test_home(),
            temp.path(),
        )
        .unwrap();
        let LaunchPlan::Remote { host, argv, .. } = plan else {
            panic!("expected remote plan, got {plan:?}");
        };
        assert_eq!(host, "host-a");
        assert_eq!(
            argv,
            strings(&["al", "omlo", "--", "--host", "host-shadow"])
        );
    }

    #[test]
    fn remote_without_delimiter_has_no_reinserted_boundary() {
        let temp = TempDir::new().unwrap();
        fs::create_dir(temp.path().join(".git")).unwrap();

        // Normal remote args (no literal `--`) must not gain a boundary, and
        // ordinary tool args flow straight through to the remote argv.
        let plan = build_launcher(
            LauncherKind::Omp,
            &strings(&["--host", "host-a", "--session", "sid", "prompt"]),
            &test_home(),
            temp.path(),
        )
        .unwrap();
        let LaunchPlan::Remote { argv, .. } = plan else {
            panic!("expected remote plan, got {plan:?}");
        };
        assert_eq!(argv, strings(&["al", "omlo", "--session", "sid", "prompt"]));
        assert!(!argv.iter().any(|arg| arg == "--"));
    }

    #[cfg(unix)]
    #[test]
    fn remote_protected_tail_preserves_non_utf8_bytes() {
        use std::os::unix::ffi::OsStrExt;

        let temp = TempDir::new().unwrap();
        fs::create_dir(temp.path().join(".git")).unwrap();

        // A non-UTF8 protected tail must round-trip byte-for-byte through the
        // remote argv, with the literal `--` boundary retained before it.
        let non_utf8 = OsStr::from_bytes(b"\xff\xfe bad");
        let mut argv = strings(&["--host", "host-a", "--"]);
        argv.push(non_utf8.to_owned());

        let plan = build_launcher(LauncherKind::Omp, &argv, &test_home(), temp.path()).unwrap();
        let LaunchPlan::Remote {
            argv: remote_argv, ..
        } = plan
        else {
            panic!("expected remote plan, got {plan:?}");
        };
        assert_eq!(remote_argv.len(), 4);
        assert_eq!(remote_argv[0], os("al"));
        assert_eq!(remote_argv[1], os("omlo"));
        assert_eq!(remote_argv[2], os("--"));
        assert_eq!(OsStr::new(&remote_argv[3]).as_bytes(), non_utf8.as_bytes());
    }

    #[test]
    fn omlo_session_fork_forks_the_session() {
        let command = assert_command(
            build_launcher(
                LauncherKind::Omp,
                &strings(&["--session", "sid", "--fork"]),
                &test_home(),
                Path::new("/tmp"),
            )
            .unwrap(),
        );
        assert_eq!(command.program, "omp");
        assert_eq!(command.args, strings(&["--fork", "sid"]));
        assert!(command.cwd.is_none());
    }

    #[test]
    fn pilo_session_fork_forks_the_session() {
        let command = build_pi_family(
            LauncherKind::Pi,
            os("pi"),
            &strings(&["--session", "sid", "--fork"]),
            &test_home(),
            Path::new("/tmp"),
        )
        .unwrap();
        assert_eq!(command.program, "pi");
        assert_eq!(command.args, strings(&["--fork", "sid"]));
        assert!(command.cwd.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn rpilo_session_fork_forks_the_session() {
        use std::os::unix::fs::PermissionsExt;

        let temp = TempDir::new().unwrap();
        let rpi_home = temp.path().join("managed-rpi");
        let rpi = rpi_home.join("bin/rpi");
        fs::create_dir_all(rpi.parent().unwrap()).unwrap();
        fs::write(&rpi, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&rpi, fs::Permissions::from_mode(0o755)).unwrap();

        let program = preferred_rpi_executable_in(temp.path(), Some(rpi_home.as_os_str()));
        let command = build_pi_family(
            LauncherKind::Rpi,
            program,
            &strings(&["--session", "sid", "--fork"]),
            temp.path(),
            Path::new("/tmp"),
        )
        .unwrap();
        assert_eq!(command.program, rpi.as_os_str());
        assert_eq!(command.args, strings(&["--fork", "sid"]));
        assert!(command.cwd.is_none());
    }

    #[test]
    fn grolo_session_fork_forks_the_session() {
        let command = assert_command(
            build_launcher(
                LauncherKind::Grok,
                &strings(&["--session", "sid", "--fork"]),
                &test_home(),
                Path::new("/tmp"),
            )
            .unwrap(),
        );
        assert_eq!(command.program, "grok");
        assert_eq!(
            command.args,
            strings(&["--fork-session", "--resume", "sid"])
        );
        assert!(command.cwd.is_none());
    }

    #[test]
    fn dolo_resume_fork_forks_the_session() {
        let home = test_home();
        let command = assert_command(
            build_launcher(
                LauncherKind::Droid,
                &strings(&["--resume", "sid", "--fork"]),
                &home,
                Path::new("/tmp"),
            )
            .unwrap(),
        );
        assert_eq!(command.program, "droid");
        assert_eq!(
            command.args,
            vec![
                os("--settings"),
                home.join(".factory").join("settings.json").into_os_string(),
                os("--auto"),
                os("high"),
                os("--fork"),
                os("sid"),
            ]
        );
        assert!(command.cwd.is_none());
    }

    #[test]
    fn dolo_session_maps_to_resume_and_session_fork() {
        let home = test_home();
        let base = vec![
            os("--settings"),
            home.join(".factory").join("settings.json").into_os_string(),
            os("--auto"),
            os("high"),
        ];

        for args in [
            strings(&["--session", "sid", "prompt"]),
            strings(&["--session=sid", "prompt"]),
        ] {
            let command = assert_command(
                build_launcher(LauncherKind::Droid, &args, &home, Path::new("/tmp"))
                    .unwrap(),
            );
            let mut expected = base.clone();
            expected.extend(strings(&["--resume", "sid", "prompt"]));
            assert_eq!(command.program, "droid");
            assert_eq!(command.args, expected, "{args:?}");
        }

        let command = assert_command(
            build_launcher(
                LauncherKind::Droid,
                &strings(&["--session", "sid", "--fork"]),
                &home,
                Path::new("/tmp"),
            )
            .unwrap(),
        );
        let mut expected = base.clone();
        expected.extend(strings(&["--fork", "sid"]));
        assert_eq!(command.args, expected);

        for args in [
            vec![os("--session")],
            strings(&["--session="]),
            strings(&["--session", "--model"]),
        ] {
            let error = build_launcher(LauncherKind::Droid, &args, &home, Path::new("/tmp"))
                .unwrap_err();
            assert_eq!(error.exit_code(), 1, "{args:?} exits 1");
        }
    }

    #[test]
    fn colo_session_fork_forks_the_session() {
        let command = assert_command(
            build_launcher(
                LauncherKind::Codex,
                &strings(&["--session", "sid", "--fork"]),
                &test_home(),
                Path::new("/tmp"),
            )
            .unwrap(),
        );
        assert_eq!(command.program, "codex");
        assert_eq!(
            command.args,
            strings(&[
                "-c",
                "check_for_update_on_startup=false",
                "--ask-for-approval",
                "never",
                "--sandbox",
                "danger-full-access",
                "fork",
                "sid",
            ])
        );
        assert!(command.cwd.is_none());
    }

    #[test]
    fn cclo_session_fork_forks_the_session() {
        let command = assert_command(
            build_launcher(
                LauncherKind::Claude,
                &strings(&["--session", "sid", "--fork"]),
                &test_home(),
                Path::new("/tmp"),
            )
            .unwrap(),
        );
        assert_eq!(command.program, "claude");
        assert_eq!(
            command.args,
            strings(&[
                "--dangerously-skip-permissions",
                "--fork-session",
                "--resume",
                "sid",
            ])
        );
        assert!(command.cwd.is_none());
    }

    #[test]
    fn agentlo_fork_is_rejected() {
        let error = build_launcher(
            LauncherKind::Agent,
            &[os("--fork")],
            &test_home(),
            Path::new("/tmp"),
        )
        .unwrap_err();
        assert_eq!(error.exit_code(), 2);
        assert_eq!(
            error.to_string(),
            "agentlo: Agent sessions are read-only and cannot be forked"
        );
    }

    #[test]
    fn agentlo_session_fork_is_rejected() {
        let error = build_launcher(
            LauncherKind::Agent,
            &strings(&["--session", "sid", "--fork"]),
            &test_home(),
            Path::new("/tmp"),
        )
        .unwrap_err();
        assert_eq!(error.exit_code(), 2);
        assert_eq!(
            error.to_string(),
            "agentlo: Agent sessions are read-only and cannot be forked"
        );
    }

    // -- executable resolution --

    #[cfg(unix)]
    #[test]
    fn resolve_executable_scans_path_for_bare_program_names() {
        // Child branch: this test was re-executed with a controlled PATH; the
        // expected resolution path arrives via the environment.
        if let Some(expected) = env::var_os("AL_RESOLVE_PATH_EXPECT") {
            assert_eq!(
                resolve_executable(OsStr::new("al-path-probe")),
                Some(PathBuf::from(expected)),
                "a bare name must resolve through PATH to the executable there"
            );
            assert_eq!(
                resolve_executable(OsStr::new("al-path-probe-missing")),
                None,
                "a name absent from PATH must not resolve"
            );
            return;
        }

        use std::os::unix::fs::PermissionsExt;

        let temp = TempDir::new().unwrap();
        let directory = temp.path().join("bin");
        fs::create_dir(&directory).unwrap();
        let executable = directory.join("al-path-probe");
        fs::write(&executable, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();

        // Parent branch: re-run this test in a child process with a controlled
        // PATH, so this thread never mutates the process environment and the
        // test cannot race with other tests in this process.
        let output = Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "launcher::tests::resolve_executable_scans_path_for_bare_program_names",
            ])
            .env("AL_RESOLVE_PATH_EXPECT", &executable)
            .env("PATH", &directory)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "PATH probe child failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolve_executable_checks_absolute_paths_directly() {
        use std::os::unix::fs::PermissionsExt;

        let temp = TempDir::new().unwrap();
        let executable = temp.path().join("al-abs-probe");
        fs::write(&executable, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();

        // An absolute path is checked as-is and never falls through to a PATH
        // scan, even when PATH does not contain it.
        assert_eq!(
            resolve_executable(executable.as_os_str()),
            Some(executable.clone())
        );
        assert_eq!(
            resolve_executable(temp.path().join("al-abs-missing").as_os_str()),
            None
        );
        // An existing but non-executable file is rejected, not resolved by
        // name lookup in PATH.
        let plain = temp.path().join("al-abs-plain");
        fs::write(&plain, b"").unwrap();
        assert_eq!(resolve_executable(plain.as_os_str()), None);
    }

    #[cfg(unix)]
    #[test]
    fn resolve_executable_in_scans_split_path_directories_in_order() {
        use std::os::unix::fs::PermissionsExt;

        let temp = TempDir::new().unwrap();
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        fs::create_dir(&first).unwrap();
        fs::create_dir(&second).unwrap();

        let tool = "al-split-probe";
        let first_match = first.join(tool);
        let second_match = second.join(tool);
        for file in [&first_match, &second_match] {
            fs::write(file, b"#!/bin/sh\n").unwrap();
            fs::set_permissions(file, fs::Permissions::from_mode(0o755)).unwrap();
        }
        // A non-executable entry in the first directory must be skipped, and
        // search stops at the first executable match.
        let decoy = first.join("al-split-decoy");
        fs::write(&decoy, b"").unwrap();

        let path = env::join_paths([&first, &second]).unwrap();
        assert_eq!(
            resolve_executable_in(OsStr::new(tool), &path),
            Some(first_match)
        );
        // Non-executable and absent names yield no match after a full scan.
        assert_eq!(
            resolve_executable_in(OsStr::new("al-split-decoy"), &path),
            None
        );
        assert_eq!(
            resolve_executable_in(OsStr::new("al-split-missing"), &path),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolve_tool_executable_maps_each_target_to_its_own_program() {
        // Child branch: this test was re-executed with controlled PATH and
        // PI_HOME; the temp home arrives via the environment.
        if let Some(home) = env::var_os("AL_RESOLVE_TOOL_HOME") {
            let home = PathBuf::from(home);
            let results: Vec<_> = TargetTool::ALL
                .iter()
                .map(|target| (target, resolve_tool_executable(*target, &home)))
                .collect();
            for (target, result) in results {
                let expected = match target {
                    // Generic CLIs resolve through PATH to their own names.
                    TargetTool::Pi
                    | TargetTool::Omp
                    | TargetTool::Droid
                    | TargetTool::Codex
                    | TargetTool::Claude
                    | TargetTool::Grok
                    | TargetTool::Agent
                    | TargetTool::OpenCode
                    | TargetTool::Dsh => home.join("bin").join(target.as_str()).into_os_string(),
                    TargetTool::Antigravity => home.join("bin").join("agy").into_os_string(),
                    TargetTool::Rpi => home.join(".rpi/bin/rpi").into_os_string(),
                };
                assert_eq!(
                    result.unwrap(),
                    expected,
                    "{target:?} must resolve its own executable"
                );
            }
            return;
        }

        use std::os::unix::fs::PermissionsExt;

        let temp = TempDir::new().unwrap();
        let home = temp.path();
        let bin = home.join("bin");
        fs::create_dir(&bin).unwrap();
        for program in [
            "pi", "omp", "droid", "codex", "claude", "grok", "agent", "agy", "opencode", "dsh",
        ] {
            let executable = bin.join(program);
            fs::write(&executable, b"#!/bin/sh\n").unwrap();
            fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let managed = home.join(".rpi/bin/rpi");
        fs::create_dir_all(managed.parent().unwrap()).unwrap();
        fs::write(&managed, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&managed, fs::Permissions::from_mode(0o755)).unwrap();

        // Parent branch: re-run this test in a child process with controlled
        // PATH and PI_HOME, so this thread never mutates the
        // process environment and the test cannot race with other tests.
        let output = Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "launcher::tests::resolve_tool_executable_maps_each_target_to_its_own_program",
            ])
            .env("AL_RESOLVE_TOOL_HOME", home)
            .env("PATH", &bin)
            .env("PI_HOME", "")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "target mapping child failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(unix)]
    #[test]
    fn missing_executable_exits_with_shell_status_127() {
        // Child branch: this test was re-executed with a PATH that contains no
        // target executables at all.
        if env::var_os("AL_MISSING_EXEC_CHILD").is_some() {
            let error = resolve_tool_executable(TargetTool::Pi, Path::new("/")).unwrap_err();
            assert_eq!(
                error.to_string(),
                r#"target executable not found: "pi""#,
                "the failed target name must be reported"
            );
            assert_eq!(
                error.exit_code(),
                127,
                "a missing executable must surface as the shell's 127 code"
            );
            return;
        }

        let temp = TempDir::new().unwrap();
        let empty_bin = temp.path().join("empty-bin");
        fs::create_dir(&empty_bin).unwrap();

        // Parent branch: re-run this test in a child process with a PATH that
        // holds no executables, so this thread never mutates the process
        // environment and the test cannot race with other tests.
        let output = Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "launcher::tests::missing_executable_exits_with_shell_status_127",
            ])
            .env("AL_MISSING_EXEC_CHILD", "1")
            .env("PATH", &empty_bin)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "missing executable child failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn ocwo_defaults_to_all_interfaces_and_respects_explicit_hostname() {
        let temp = TempDir::new().unwrap();
        let home = temp.path();
        let cwd = temp.path();

        assert_eq!(
            build_launcher(LauncherKind::OpenCodeWeb, &[], home, cwd).unwrap(),
            LaunchPlan::Command(command(
                "opencode",
                [os("web"), os("--hostname"), os("0.0.0.0")],
            ))
        );
        assert_eq!(
            build_launcher(
                LauncherKind::OpenCodeWeb,
                &[os("--port"), os("4096")],
                home,
                cwd,
            )
            .unwrap(),
            LaunchPlan::Command(command(
                "opencode",
                [
                    os("web"),
                    os("--hostname"),
                    os("0.0.0.0"),
                    os("--port"),
                    os("4096"),
                ],
            ))
        );
        assert_eq!(
            build_launcher(
                LauncherKind::OpenCodeWeb,
                &[os("web"), os("--hostname"), os("127.0.0.1")],
                home,
                cwd,
            )
            .unwrap(),
            LaunchPlan::Command(command(
                "opencode",
                [os("web"), os("--hostname"), os("127.0.0.1")],
            ))
        );
    }

    #[test]
    fn dshto_uses_tui_profile_with_continue_fallback_and_resume_fork() {
        let temp = TempDir::new().unwrap();
        let home = temp.path();
        let cwd = temp.path();

        assert_eq!(
            build_launcher(LauncherKind::DshTui, &[], home, cwd).unwrap(),
            LaunchPlan::Fallback {
                primary: command("dsh", [os("--profile"), os("tui"), os("--continue")]),
                fallback: command("dsh", [os("--profile"), os("tui")]),
            }
        );
        assert_eq!(
            build_launcher(
                LauncherKind::DshTui,
                &[os("--session"), os("sess-1")],
                home,
                cwd,
            )
            .unwrap(),
            LaunchPlan::Command(command(
                "dsh",
                [os("--profile"), os("tui"), os("--resume"), os("sess-1")],
            ))
        );
        assert_eq!(
            build_launcher(
                LauncherKind::DshTui,
                &[os("--agent-preset"), os("standard")],
                home,
                cwd,
            )
            .unwrap(),
            LaunchPlan::Command(command(
                "dsh",
                [
                    os("--profile"),
                    os("tui"),
                    os("--agent-preset"),
                    os("standard"),
                ],
            ))
        );
    }

    #[test]
    fn dshwo_and_dshlo_default_to_lan_web_and_forward_profiles() {
        let temp = TempDir::new().unwrap();
        let home = temp.path();
        let cwd = temp.path();
        let lan = local_lan_ipv4();
        let mut expected_base = vec![os("web")];
        if let Some(ref ip) = lan {
            expected_base.push(os("--host"));
            expected_base.push(os(ip));
        }

        for kind in [LauncherKind::DshWeb, LauncherKind::Dsh] {
            assert_eq!(
                build_launcher(kind, &[], home, cwd).unwrap(),
                LaunchPlan::Command(command("dsh", expected_base.clone()))
            );
            let mut with_port = expected_base.clone();
            with_port.extend([os("--port"), os("8080"), os("--no-open")]);
            assert_eq!(
                build_launcher(
                    kind,
                    &[os("--port"), os("8080"), os("--no-open")],
                    home,
                    cwd,
                )
                .unwrap(),
                LaunchPlan::Command(command("dsh", with_port))
            );
            // Explicit `-- --host <ip>` skips auto-detected `--host`.
            assert_eq!(
                build_launcher(
                    kind,
                    &[os("--"), os("--host"), os("10.0.0.7"), os("--port"), os("3090")],
                    home,
                    cwd,
                )
                .unwrap(),
                LaunchPlan::Command(command(
                    "dsh",
                    [os("web"), os("--host"), os("10.0.0.7"), os("--port"), os("3090")],
                ))
            );
        }

        assert_eq!(
            build_launcher(
                LauncherKind::Dsh,
                &[os("headless"), os("run the tests")],
                home,
                cwd,
            )
            .unwrap(),
            LaunchPlan::Command(command("dsh", [os("headless"), os("run the tests")]))
        );
        assert_eq!(
            build_launcher(
                LauncherKind::Dsh,
                &[os("--profile"), os("tui"), os("--resume"), os("s1")],
                home,
                cwd,
            )
            .unwrap(),
            LaunchPlan::Command(command(
                "dsh",
                [os("--profile"), os("tui"), os("--resume"), os("s1")],
            ))
        );
        assert_eq!(
            build_launcher(LauncherKind::Dsh, &[os("--version")], home, cwd).unwrap(),
            LaunchPlan::Command(command("dsh", [os("--version")]))
        );
        let expected_web = dsh_web_command(&[]);
        assert_eq!(
            native_resume(TargetTool::Dsh, Path::new("/tmp/s.jsonl.zstd"), "s1", home),
            expected_web
        );
        assert_eq!(
            native_fork(TargetTool::Dsh, Path::new("/tmp/s.jsonl.zstd"), "s1", home),
            expected_web
        );
    }

    #[test]
    fn dshwo_and_dshto_fork_clone_session() {
        let temp = TempDir::new().unwrap();
        let home = temp.path();
        let project = home.join("workspace/demo");
        fs::create_dir_all(&project).unwrap();

        let source = crate::domain::Session {
            tool: crate::domain::SourceTool::Dsh,
            session_id: "dsh-orig".to_owned(),
            cwd: project.clone(),
            start_timestamp: Some("2026-12-01T10:00:00.000Z".to_owned()),
            summary: "hello dsh".to_owned(),
            messages: vec![
                crate::domain::Message::plain(crate::domain::Role::User, "hello dsh", None),
                crate::domain::Message::plain(crate::domain::Role::Assistant, "hi there", None),
            ],
            path: PathBuf::new(),
            modified_epoch: None,
            hints: crate::domain::SessionHints::default(),
        };
        let original = crate::emit::emit(
            &source,
            TargetTool::Dsh,
            &crate::emit::EmitContext::new(home).with_session_id("dsh-orig"),
        )
        .unwrap();

        let plan = build_launcher(
            LauncherKind::DshWeb,
            &[os("--fork"), os("--no-open")],
            home,
            &project,
        )
        .unwrap();
        let mut expected_args = vec![os("web")];
        if let Some(ip) = local_lan_ipv4() {
            expected_args.push(os("--host"));
            expected_args.push(os(&ip));
        }
        expected_args.push(os("--no-open"));
        assert_eq!(plan, LaunchPlan::Command(command("dsh", expected_args)));

        let tui_plan = build_launcher(
            LauncherKind::DshTui,
            &[os("--fork"), os("dsh-orig")],
            home,
            &project,
        )
        .unwrap();
        match tui_plan {
            LaunchPlan::Command(spec) => {
                assert_eq!(spec.program, os("dsh"));
                assert_eq!(&spec.args[..3], &[os("--profile"), os("tui"), os("--resume")]);
                assert_ne!(spec.args[3], os("dsh-orig"));
            }
            other => panic!("expected command plan, got {other:?}"),
        }

        let catalog = crate::sessions::Catalog::new(home);
        let discovered = catalog.discover(crate::domain::SourceTool::Dsh);
        assert_eq!(discovered.len(), 3, "two forks must create two fresh DSH sessions");
        assert!(discovered.contains(&original.path));

        // Bare `--fork` from a different workspace must not fork another project's session.
        let other = home.join("workspace/other");
        fs::create_dir_all(&other).unwrap();
        let err = build_launcher(LauncherKind::DshTui, &[os("--fork")], home, &other).unwrap_err();
        assert!(matches!(err, LauncherError::NoSession { .. }), "{err:?}");
    }

    #[test]
    fn omlo_bare_fork_is_cwd_scoped_and_skips_subagent_dirs() {
        let temp = TempDir::new().unwrap();
        let home = temp.path();
        let project_a = home.join("Projects/alpha");
        let project_b = home.join("Projects/beta");
        let project_empty = home.join("Projects/empty");
        fs::create_dir_all(&project_a).unwrap();
        fs::create_dir_all(&project_b).unwrap();
        fs::create_dir_all(&project_empty).unwrap();

        let sessions_root = home.join(".omp/agent/sessions");
        let dir_a = sessions_root.join(crate::formats::omp::encode_omp_cwd_with(
            &project_a,
            home,
            &env::temp_dir(),
        ));
        let dir_b = sessions_root.join(crate::formats::omp::encode_omp_cwd_with(
            &project_b,
            home,
            &env::temp_dir(),
        ));
        let subagent_dir = dir_a.join("2026-12-10T01-00-00Z_parent");
        fs::create_dir_all(&subagent_dir).unwrap();
        fs::create_dir_all(&dir_b).unwrap();

        let alpha_session = dir_a.join("2026-12-10T01-00-00Z_alpha.jsonl");
        fs::write(&alpha_session, b"{}\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        // Newer subagent transcript inside project A's subdir must be ignored.
        fs::write(subagent_dir.join("subagent.jsonl"), b"{}\n").unwrap();
        // Newer top-level session in another project must be ignored.
        fs::write(dir_b.join("2026-12-10T02-00-00Z_beta.jsonl"), b"{}\n").unwrap();

        let plan = build_launcher(LauncherKind::Omp, &[os("--fork")], home, &project_a).unwrap();
        assert_eq!(
            plan,
            LaunchPlan::Command(command("omp", [os("--fork"), alpha_session.into_os_string()]))
        );

        // A workspace with no OMP session must fail closed rather than forking another project.
        let err = build_launcher(LauncherKind::Omp, &[os("--fork")], home, &project_empty)
            .unwrap_err();
        assert!(matches!(err, LauncherError::NoSession { .. }), "{err:?}");

        // Explicit `--fork <id>` or `--session <id> --fork` still works from an empty workspace.
        let explicit = build_launcher(
            LauncherKind::Omp,
            &strings(&["--fork", "explicit-id"]),
            home,
            &project_empty,
        )
        .unwrap();
        assert_eq!(
            explicit,
            LaunchPlan::Command(command("omp", [os("--fork"), os("explicit-id")]))
        );
        let explicit_session = build_launcher(
            LauncherKind::Omp,
            &strings(&["--session", "explicit-id", "--fork"]),
            home,
            &project_empty,
        )
        .unwrap();
        assert_eq!(
            explicit_session,
            LaunchPlan::Command(command("omp", [os("--fork"), os("explicit-id")]))
        );
    }

    #[test]
    fn tmux_fork_uses_distinct_unique_session_name() {
        let temp = TempDir::new().unwrap();
        let home = temp.path();
        let project = home.join("Projects/demo");
        fs::create_dir_all(&project).unwrap();
        let omp_dir = home.join(".omp/agent/sessions").join(
            crate::formats::omp::encode_omp_cwd_with(&project, home, &env::temp_dir()),
        );
        fs::create_dir_all(&omp_dir).unwrap();
        let omp_session = omp_dir.join("latest.jsonl");
        fs::write(&omp_session, b"{}\n").unwrap();

        let normal = build_launcher(LauncherKind::Omp, &[os("--tmux")], home, &project).unwrap();
        match normal {
            LaunchPlan::Tmux {
                session,
                window,
                unique_session,
                no_attach,
                force_run,
                ..
            } => {
                assert_eq!(session, "omlo-demo");
                assert_eq!(window, "omlo");
                assert!(!unique_session);
                assert!(!no_attach);
                assert!(!force_run);
            }
            other => panic!("expected tmux plan, got {other:?}"),
        }

        let detached = build_launcher(
            LauncherKind::Omp,
            &strings(&["--tmux", "--no-attach"]),
            home,
            &project,
        )
        .unwrap();
        match detached {
            LaunchPlan::Tmux {
                session,
                window,
                no_attach,
                force_run,
                ..
            } => {
                assert_eq!(session, "omlo-demo");
                assert_eq!(window, "omlo");
                assert!(no_attach);
                assert!(!force_run);
            }
            other => panic!("expected detached tmux plan, got {other:?}"),
        }

        let err = build_launcher(LauncherKind::Omp, &[os("--no-attach")], home, &project)
            .unwrap_err();
        assert!(matches!(err, LauncherError::NoAttachRequiresTmux { code: 2, .. }));

        let bare_fork = build_launcher(
            LauncherKind::Omp,
            &strings(&["--tmux", "--fork"]),
            home,
            &project,
        )
        .unwrap();
        match bare_fork {
            LaunchPlan::Tmux {
                session,
                unique_session,
                command,
                ..
            } => {
                assert_eq!(session, "omlo-demo-fork");
                assert!(unique_session);
                assert_eq!(
                    command.args,
                    vec![os("--fork"), omp_session.into_os_string()]
                );
            }
            other => panic!("expected tmux fork plan, got {other:?}"),
        }

        let session_fork = build_launcher(
            LauncherKind::Omp,
            &strings(&["--tmux", "--session=sid-1", "--fork"]),
            home,
            &project,
        )
        .unwrap();
        match session_fork {
            LaunchPlan::Tmux {
                session,
                unique_session,
                command,
                ..
            } => {
                assert_eq!(session, "omlo-demo-fork");
                assert!(unique_session);
                assert_eq!(command.args, strings(&["--fork", "sid-1"]));
            }
            other => panic!("expected tmux session fork plan, got {other:?}"),
        }

        let codex_fork = build_launcher(
            LauncherKind::Codex,
            &strings(&["--tmux", "fork"]),
            home,
            &project,
        )
        .unwrap();
        match codex_fork {
            LaunchPlan::Tmux {
                session,
                unique_session,
                ..
            } => {
                assert_eq!(session, "colo-demo-fork");
                assert!(unique_session);
            }
            other => panic!("expected tmux codex fork plan, got {other:?}"),
        }

        // `--fork` after `--` is a protected tool argument, not a launcher fork.
        let literal_tail = build_launcher(
            LauncherKind::Omp,
            &strings(&["--tmux", "--", "--fork"]),
            home,
            &project,
        )
        .unwrap();
        match literal_tail {
            LaunchPlan::Tmux {
                session,
                unique_session,
                ..
            } => {
                assert_eq!(session, "omlo-demo");
                assert!(!unique_session);
            }
            other => panic!("expected tmux non-fork plan, got {other:?}"),
        }
    }
}

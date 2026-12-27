use std::ffi::OsString;
use std::io::{self, Write};
use std::path::PathBuf;

use clap::{Args, CommandFactory, Parser, Subcommand};

use crate::domain::{SourceTool, TargetTool};

#[derive(Debug, Parser)]
#[command(name = "al", version, about, propagate_version = true)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,
}

impl Cli {
    pub fn try_parse_from<I, T>(arguments: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString> + Clone,
    {
        let arguments = arguments
            .into_iter()
            .map(Into::into)
            .collect::<Vec<OsString>>();
        let mut cli = <Self as Parser>::try_parse_from(arguments.clone())?;
        restore_raw_tail(&mut cli, &arguments);
        Ok(cli)
    }
}

fn restore_raw_tail(cli: &mut Cli, arguments: &[OsString]) {
    let Some(command_name) = arguments.get(1).and_then(|argument| argument.to_str()) else {
        return;
    };
    if !matches!(
        command_name,
        "omlo"
            | "pilo"
            | "rpilo"
            | "grolo"
            | "dolo"
            | "colo"
            | "cclo"
            | "agentlo"
            | "agyo"
            | "oclo"
            | "octo"
            | "ocwo"
            | "dshlo"
            | "dshto"
            | "dshwo"
    ) {
        return;
    }
    let tail = match cli.command.as_mut() {
        Some(Command::Omlo(tail))
        | Some(Command::Pilo(tail))
        | Some(Command::Rpilo(tail))
        | Some(Command::Grolo(tail))
        | Some(Command::Dolo(tail))
        | Some(Command::Colo(tail))
        | Some(Command::Cclo(tail))
        | Some(Command::Agentlo(tail))
        | Some(Command::Agyo(tail))
        | Some(Command::Oclo(tail))
        | Some(Command::Ocwo(tail))
        | Some(Command::Dshlo(tail))
        | Some(Command::Dshto(tail))
        | Some(Command::Dshwo(tail)) => tail,
        _ => return,
    };
    tail.argv = arguments[2..].to_vec();
}
#[derive(Debug, Subcommand)]
pub enum Command {
    Sessions(SessionsCli),
    Omlo(RawTail),
    Pilo(RawTail),
    Rpilo(RawTail),
    Grolo(RawTail),
    Dolo(RawTail),
    Colo(RawTail),
    Cclo(RawTail),
    Agentlo(RawTail),
    Agyo(RawTail),
    #[command(visible_alias = "octo")]
    Oclo(RawTail),
    Ocwo(RawTail),
    Dshlo(RawTail),
    Dshto(RawTail),
    Dshwo(RawTail),
    New(NewProjectArgs),
    /// Launch one or more coding agents, optionally inside a new tmux session.
    Launch(LaunchArgs),
    /// List live tmux coding-agent panes, not saved sessions.
    #[command(about = "List live tmux coding-agent panes, not saved sessions")]
    List(LiveListArgs),
    /// Pick a live pane with fzf (or a direct target) and attach to it.
    Attach(AttachArgs),
    /// Refresh live tmux coding-agent panes across local and remote hosts.
    Watch(WatchArgs),
    /// Keep live panes running, or send/diff. Bare form keeps every live pane.
    Supervise(SuperviseCli),
    /// Fit every local tmux window to the most recent client viewport size.
    Fit,
    /// Report declarative launch and live-control capabilities for supported agent CLIs.
    Capabilities(CapabilitiesArgs),
    /// List available models for a supported agent CLI.
    Models(ModelsArgs),
    /// Switch the active model (and optionally effort/thinking level) in a live tmux agent pane.
    #[command(name = "switch-model")]
    SwitchModel(SwitchModelArgs),
    #[command(name = "__tmux-child", hide = true)]
    TmuxChild(TmuxChildArgs),
}

#[derive(Debug, Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct SessionsCli {
    #[command(subcommand)]
    pub command: Option<SessionsCommand>,
    #[command(flatten)]
    pub default_list: SessionListArgs,
}

#[derive(Debug, Subcommand)]
pub enum SessionsCommand {
    List(SessionListArgs),
    Search(SessionSearchArgs),
    /// Search message bodies, then pick a session with fzf and open it.
    Query(SessionQueryArgs),
    #[command(visible_alias = "migrate")]
    Convert(SessionConvertArgs),
    /// Move sessions from one directory to another.
    Move(SessionMoveArgs),
    Fork(SessionForkArgs),
    Open(SessionOpenArgs),
    Sync(SessionSyncArgs),
}

#[derive(Debug, Args, Default, PartialEq, Eq)]
pub struct SessionListArgs {
    #[arg(id = "count")]
    pub count: Option<usize>,
    #[arg(long)]
    pub all: bool,
    #[arg(long)]
    pub dedupe: bool,
    /// Include workflow/subagent child sessions in the listing.
    #[arg(long)]
    pub children: bool,
    /// Include temporary sessions in the listing.
    #[arg(long)]
    pub temporary: bool,
    #[arg(
        long = "host",
        value_name = "HOST",
        value_parser = nonempty_host,
        conflicts_with_all = ["fzf", "paths", "picker"]
    )]
    pub hosts: Vec<String>,
    /// Interactively pick a session with fzf, choose a target, and open it.
    #[arg(long, group = "output")]
    pub fzf: bool,
    #[arg(long, group = "output")]
    pub paths: bool,
    #[arg(long, group = "output")]
    pub picker: bool,
}

#[derive(Debug, Args, PartialEq, Eq)]
pub struct SessionSearchArgs {
    #[arg(long)]
    pub dedupe: bool,
    /// Include workflow/subagent child sessions in the search results.
    #[arg(long)]
    pub children: bool,
    /// Include temporary sessions in the search results.
    #[arg(long)]
    pub temporary: bool,
    #[arg(long)]
    pub picker: bool,
    #[arg(value_parser = nonempty_query)]
    pub query: String,
}

#[derive(Debug, Args, PartialEq, Eq)]
pub struct SessionConvertArgs {
    #[arg(value_parser = non_agent_source)]
    pub source_tool: SourceTool,
    #[arg(value_parser = non_agent_target)]
    pub target_tool: TargetTool,
    pub input: OsString,
    pub output: Option<PathBuf>,
}

#[derive(Debug, Args, PartialEq, Eq)]
pub struct SessionMoveArgs {
    pub from: PathBuf,
    pub to: PathBuf,
    #[arg(long = "tool", value_parser = non_agent_source)]
    pub tools: Vec<SourceTool>,
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, Args, PartialEq, Eq)]
pub struct SessionForkArgs {
    /// Print the launch plan instead of executing it. Converting to a native
    /// OpenCode session still imports the fresh clone into the store first —
    /// the printed `opencode --session` command only works once the session
    /// row exists.
    #[arg(long)]
    pub print_command: bool,
    pub session_ref: OsString,
    #[arg(value_parser = non_agent_target)]
    pub target_tool: TargetTool,
}

#[derive(Debug, Args, PartialEq, Eq)]
pub struct SessionOpenArgs {
    /// Print the launch plan instead of executing it. Converting to a native
    /// OpenCode session still imports the fresh clone into the store first —
    /// the printed `opencode --session` command only works once the session
    /// row exists.
    #[arg(long)]
    pub print_command: bool,
    pub session_ref: OsString,
    #[arg(value_parser = parse_target_tool)]
    pub target_tool: TargetTool,
}

#[derive(Debug, Args, PartialEq, Eq)]
pub struct SessionSyncArgs {
    #[arg(required = true, num_args = 1..=2)]
    pub hosts: Vec<String>,
    #[arg(long = "tool", value_parser = non_agent_source)]
    pub tools: Vec<SourceTool>,
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, Args, Default, PartialEq, Eq)]
pub struct LiveListArgs {
    #[arg(
        long = "host",
        value_name = "HOST",
        value_parser = nonempty_host
    )]
    pub hosts: Vec<String>,
    #[arg(long)]
    pub json: bool,
    /// Print each unique worktree's git diff after the table.
    #[arg(long)]
    pub diff: bool,
}

#[derive(Debug, Args, Default, PartialEq, Eq)]
pub struct AttachArgs {
    /// Remote host to scan. Repeatable. Omit for this machine.
    #[arg(
        long = "host",
        value_name = "HOST",
        value_parser = nonempty_host
    )]
    pub hosts: Vec<String>,
    /// Attach directly to a pane (`%12`), unique agent, session, or cwd without fzf.
    #[arg(long, value_name = "TARGET", conflicts_with = "all")]
    pub target: Option<String>,
    /// Create one local tmux session per host, with a window attached to each live session.
    #[arg(long, conflicts_with = "query")]
    pub all: bool,
    /// Initial fzf query when `--target` and `--all` are omitted. Requires `fzf` on PATH.
    #[arg(
        value_name = "QUERY",
        num_args = 0..,
        trailing_var_arg = true,
        conflicts_with = "target"
    )]
    pub query: Vec<String>,
}

#[derive(Debug, Args, Default, PartialEq, Eq)]
pub struct WatchArgs {
    /// Remote host to scan. Repeatable. Omit for this machine.
    #[arg(
        long = "host",
        value_name = "HOST",
        value_parser = nonempty_host
    )]
    pub hosts: Vec<String>,
    /// Seconds between table refreshes.
    #[arg(long, default_value_t = crate::live::default_interval())]
    pub interval: u64,
    /// Skip git status/diff lookups for a cheaper refresh.
    #[arg(long)]
    pub no_git: bool,
}

#[derive(Debug, Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct SuperviseCli {
    #[command(subcommand)]
    pub command: Option<SuperviseCommand>,
    /// Pin keep-alive to this pane, unique agent, window, or cwd.
    /// A tmux session name keeps every live pane in that session.
    #[arg(value_name = "TARGET")]
    pub target: Option<String>,
    /// Limit keep-alive to this tmux session. Omit to keep every live pane.
    #[arg(long, value_name = "NAME", value_parser = nonempty_session)]
    pub session: Option<String>,
    /// Nudge text when a pinned pane is idle.
    #[arg(long)]
    pub message: Option<String>,
    #[command(flatten)]
    pub watch: WatchArgs,
}

#[derive(Debug, Subcommand)]
pub enum SuperviseCommand {
    /// Paste a message into a live pane.
    Send(SuperviseSendArgs),
    /// Print the git diff for one live agent worktree.
    Diff(SuperviseDiffArgs),
}

#[derive(Debug, Args, PartialEq, Eq)]
pub struct SuperviseSendArgs {
    /// Pane (`%12`), unique agent name, window, or cwd. Omit for the first blocked/asking pane.
    pub target: Option<String>,
    /// Scope the send to this tmux session name.
    #[arg(long, value_name = "NAME", value_parser = nonempty_session)]
    pub session: Option<String>,
    /// Text to paste into the pane.
    #[arg(long, required = true)]
    pub message: String,
    /// Machine to send on. Omit for this machine.
    #[arg(long = "host", value_parser = nonempty_host)]
    pub host: Option<String>,
    /// Paste without pressing Enter.
    #[arg(long)]
    pub no_submit: bool,
}

#[derive(Debug, Args, PartialEq, Eq)]
pub struct SuperviseDiffArgs {
    /// Pane (`%12`), unique agent name, window, or cwd. Omit for the first blocked/asking pane.
    pub target: Option<String>,
    /// Scope the diff to this tmux session name.
    #[arg(long, value_name = "NAME", value_parser = nonempty_session)]
    pub session: Option<String>,
    /// Machine to read. Omit for this machine.
    #[arg(long = "host", value_parser = nonempty_host)]
    pub host: Option<String>,
}

#[derive(Debug, Args, PartialEq, Eq)]
pub struct SessionQueryArgs {
    /// Include workflow/subagent child sessions in the search results.
    #[arg(long)]
    pub children: bool,
    /// Include temporary sessions in the search results.
    #[arg(long)]
    pub temporary: bool,
    #[arg(required = true, num_args = 1.., value_parser = nonempty_query)]
    pub query: Vec<String>,
}

#[derive(Debug, Args, PartialEq, Eq)]
#[command(trailing_var_arg = true, disable_help_flag = true)]
pub struct RawTail {
    #[arg(value_name = "ARG", allow_hyphen_values = true, num_args = 0..)]
    pub argv: Vec<OsString>,
}

#[derive(Debug, Args, PartialEq, Eq)]
pub struct NewProjectArgs {
    /// `HOST NAME|PATH GOAL` on a remote machine, or `NAME|PATH GOAL` on this machine.
    /// A bare name goes under ~/Projects (or $AL_PROJECTS_HOME).
    #[arg(
        required = true,
        num_args = 2..=3,
        value_names = ["HOST|PATH", "PATH|GOAL", "GOAL"]
    )]
    pub args: Vec<String>,
    /// Launch the executor agent (`pilo`, `omlo`, `omp`, …). Unix tmux only.
    #[arg(long, value_parser = crate::new::parse_launcher_tool)]
    pub executor: Option<crate::launcher::LauncherKind>,
    /// Launch the orchestrator / supervisor agent in another tmux window (Unix only).
    #[arg(long, value_parser = crate::new::parse_launcher_tool)]
    pub orchestrator: Option<crate::launcher::LauncherKind>,
    /// Launch the reviewer agent in another tmux window (Unix only).
    #[arg(long, value_parser = crate::new::parse_launcher_tool)]
    pub reviewer: Option<crate::launcher::LauncherKind>,
    /// Without `--git`: create `~/Projects/<repo>-<NAME>` as a git worktree (NAME defaults to `wt`).
    /// With `--git`: clone into `~/Projects/<NAME>` (NAME defaults to `worktree`). Multiple `--git` require this flag.
    #[arg(long, visible_alias = "wt", num_args = 0..=1, default_missing_value = "wt", value_name = "NAME")]
    pub worktree: Option<String>,
    /// Clone this git URL instead of `git init`. Repeatable; more than one URL requires `--worktree`.
    #[arg(long = "git", value_name = "URL", value_parser = crate::new::parse_git_url)]
    pub gits: Vec<String>,
    /// Open the project in tmux (Unix only; implied by a role flag unless --no-tmux).
    #[arg(long, default_value_t = false, conflicts_with = "no_tmux")]
    pub tmux: bool,
    /// Write the goal (and optionally launch) without wrapping in tmux.
    #[arg(long)]
    pub no_tmux: bool,
    /// Print the create/open plan without writing files or running mosh/ssh.
    #[arg(long)]
    pub print_command: bool,
}

#[derive(Debug, Args, PartialEq, Eq)]
pub struct LaunchArgs {
    /// Coding agents to launch (`omlo`, `pilo`, `agyo`, ...). Repeatable; more than
    /// one tool requires `--tmux`.
    #[arg(required = true, value_name = "TOOL", value_parser = crate::new::parse_launcher_tool)]
    pub tools: Vec<crate::launcher::LauncherKind>,
    /// Wrap the launch in tmux (Unix only; required with more than one TOOL).
    #[arg(long)]
    pub tmux: bool,
    /// Continue each tool's previous session instead of starting fresh (the default).
    /// Rejects duplicate tools; repeats are only allowed for fresh launches.
    #[arg(long = "continue")]
    pub continue_session: bool,
    /// Run the agents on a remote host.
    #[arg(long, value_name = "HOST", value_parser = nonempty_host)]
    pub host: Option<String>,
    /// Give each agent its own git worktree (requires git).
    #[arg(long)]
    pub worktree: bool,
    /// Create the tmux session without attaching to it.
    #[arg(long, requires = "tmux")]
    pub no_attach: bool,
    /// Start the launched agent(s) on a specific model (for tools that support `--model`).
    #[arg(long, value_name = "MODEL")]
    pub model: Option<String>,
}

#[derive(Debug, Args, Default, PartialEq, Eq)]
pub struct CapabilitiesArgs {
    /// Emit machine-readable JSON instead of a table.
    #[arg(long)]
    pub json: bool,
    /// Restrict output to one tool (`omlo`, `pilo`, `agyo`, ...).
    #[arg(long, value_name = "TOOL", value_parser = crate::new::parse_launcher_tool)]
    pub tool: Option<crate::launcher::LauncherKind>,
    /// Include only interactive TUI coding agents (omits web-only launchers).
    #[arg(long)]
    pub tui_only: bool,
}

#[derive(Debug, Args, PartialEq, Eq)]
pub struct ModelsArgs {
    /// Coding agent tool (`pilo`, `rpilo`, `agyo`, `grolo`, `cclo`, `agentlo`, `oclo`, ...).
    #[arg(value_name = "TOOL", value_parser = crate::new::parse_launcher_tool)]
    pub tool: crate::launcher::LauncherKind,
    /// Emit machine-readable JSON instead of plain lines.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args, PartialEq, Eq)]
pub struct SwitchModelArgs {
    /// Pane (`%12`), unique agent name, session, window, or cwd.
    #[arg(value_name = "TARGET")]
    pub target: String,
    /// Model ID or alias to switch to. Omit to open the agent's interactive model picker.
    #[arg(value_name = "MODEL")]
    pub model: Option<String>,
    /// Optional reasoning effort / thinking level (when supported by the target agent).
    #[arg(long, value_name = "LEVEL")]
    pub effort: Option<String>,
    /// Scope target resolution to this tmux session name.
    #[arg(long, value_name = "NAME", value_parser = nonempty_session)]
    pub session: Option<String>,
    /// Machine hosting the live tmux pane. Omit for this machine.
    #[arg(long = "host", value_parser = nonempty_host)]
    pub host: Option<String>,
    /// Emit machine-readable JSON result.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args, PartialEq, Eq)]
pub struct TmuxChildArgs {
    #[arg(long)]
    pub payload: PathBuf,
    #[arg(long)]
    pub ready: PathBuf,
}

fn parse_target_tool(value: &str) -> Result<TargetTool, String> {
    value
        .parse::<TargetTool>()
        .map_err(|error| error.to_string())
}

fn non_agent_source(value: &str) -> Result<SourceTool, String> {
    let tool = value
        .parse::<SourceTool>()
        .map_err(|error| error.to_string())?;
    if tool == SourceTool::Agent {
        Err("Agent sessions do not support conversion, move, or sync".to_owned())
    } else {
        Ok(tool)
    }
}

fn non_agent_target(value: &str) -> Result<TargetTool, String> {
    let tool = parse_target_tool(value)?;
    if tool == TargetTool::Agent {
        Err("Agent is not a conversion or fork target".to_owned())
    } else {
        Ok(tool)
    }
}

fn nonempty_query(value: &str) -> Result<String, String> {
    if value.trim().is_empty() {
        Err("query must not be empty".to_owned())
    } else {
        Ok(value.to_owned())
    }
}

fn nonempty_session(value: &str) -> Result<String, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        Err("session must not be empty".to_owned())
    } else if trimmed != value {
        Err("session must not contain surrounding whitespace".to_owned())
    } else {
        Ok(value.to_owned())
    }
}

fn nonempty_host(value: &str) -> Result<String, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        Err("host must not be empty".to_owned())
    } else if trimmed != value {
        Err("host must not contain surrounding whitespace".to_owned())
    } else if value.starts_with('-') {
        Err("host must not start with '-'".to_owned())
    } else if value.chars().any(char::is_whitespace) {
        Err("host must not contain whitespace".to_owned())
    } else if value.chars().any(char::is_control) {
        Err("host must not contain control characters".to_owned())
    } else {
        Ok(value.to_owned())
    }
}

fn install_debug_log() {
    let _ = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("off"))
        .format_timestamp(None)
        .format_target(false)
        .format_indent(None)
        .try_init();
}

pub fn run() -> anyhow::Result<()> {
    install_debug_log();
    let cli = match Cli::try_parse_from(std::env::args_os()) {
        Ok(cli) => cli,
        Err(error) => error.exit(),
    };
    match cli.command {
        None => {
            let help = Cli::command().render_help().to_string();
            write_stdout(&help)
        }
        Some(command) => dispatch(command),
    }
}

fn dispatch(command: Command) -> anyhow::Result<()> {
    match command {
        Command::Sessions(sessions) => dispatch_sessions(sessions),
        Command::Omlo(args) => dispatch_launcher(crate::launcher::LauncherKind::Omp, args.argv),
        Command::Pilo(args) => dispatch_launcher(crate::launcher::LauncherKind::Pi, args.argv),
        Command::Rpilo(args) => dispatch_launcher(crate::launcher::LauncherKind::Rpi, args.argv),
        Command::Grolo(args) => dispatch_launcher(crate::launcher::LauncherKind::Grok, args.argv),
        Command::Dolo(args) => dispatch_launcher(crate::launcher::LauncherKind::Droid, args.argv),
        Command::Colo(args) => dispatch_launcher(crate::launcher::LauncherKind::Codex, args.argv),
        Command::Cclo(args) => dispatch_launcher(crate::launcher::LauncherKind::Claude, args.argv),
        Command::Agentlo(args) => {
            dispatch_launcher(crate::launcher::LauncherKind::Agent, args.argv)
        }
        Command::Agyo(args) => {
            dispatch_launcher(crate::launcher::LauncherKind::Antigravity, args.argv)
        }
        Command::Oclo(args) => {
            dispatch_launcher(crate::launcher::LauncherKind::OpenCode, args.argv)
        }
        Command::Ocwo(args) => {
            dispatch_launcher(crate::launcher::LauncherKind::OpenCodeWeb, args.argv)
        }
        Command::Dshlo(args) => {
            dispatch_launcher(crate::launcher::LauncherKind::Dsh, args.argv)
        }
        Command::Dshto(args) => {
            dispatch_launcher(crate::launcher::LauncherKind::DshTui, args.argv)
        }
        Command::Dshwo(args) => {
            dispatch_launcher(crate::launcher::LauncherKind::DshWeb, args.argv)
        }
        Command::New(args) => dispatch_new(args),
        Command::Launch(args) => dispatch_launch(args),
        Command::List(args) => dispatch_live_list(args),
        Command::Attach(args) => dispatch_attach(args),
        Command::Watch(args) => dispatch_watch(args, "watch"),
        Command::Supervise(args) => dispatch_supervise(args),
        Command::Fit => dispatch_fit(),
        Command::Capabilities(args) => dispatch_capabilities(args),
        Command::Models(args) => dispatch_models(args),
        Command::SwitchModel(args) => dispatch_switch_model(args),
        Command::TmuxChild(args) => dispatch_tmux_child(args),
    }
}

fn dispatch_sessions(sessions: SessionsCli) -> anyhow::Result<()> {
    match sessions.command {
        None => dispatch_list(sessions.default_list),
        Some(SessionsCommand::List(args)) => dispatch_list(args),
        Some(SessionsCommand::Search(args)) => dispatch_search(args),
        Some(SessionsCommand::Query(args)) => {
            dispatch_picker(Some(args.query.join(" ")), args.children, args.temporary)
        }
        Some(SessionsCommand::Convert(args)) => dispatch_convert(args),
        Some(SessionsCommand::Move(args)) => dispatch_move(args),
        Some(SessionsCommand::Fork(args)) => {
            dispatch_session_launch(args.session_ref, args.target_tool, args.print_command, true)
        }
        Some(SessionsCommand::Open(args)) => dispatch_session_launch(
            args.session_ref,
            args.target_tool,
            args.print_command,
            false,
        ),
        Some(SessionsCommand::Sync(args)) => dispatch_sync(args),
    }
}

fn dispatch_list(args: SessionListArgs) -> anyhow::Result<()> {
    if args.hosts.is_empty() {
        return dispatch_local_list(&args);
    }

    let remote_command = remote_session_list_command(&args);
    let mut failed = false;
    for host in &args.hosts {
        write_stdout_line(&format!("== {host} =="))?;
        if host == "local" {
            if dispatch_local_list(&args).is_err() {
                eprintln!("al: sessions list failed for host {host:?}");
                failed = true;
            }
        } else if !dispatch_remote_list(host, &remote_command)? {
            failed = true;
        }
    }

    if failed { exit_with(1) } else { Ok(()) }
}

fn dispatch_local_list(args: &SessionListArgs) -> anyhow::Result<()> {
    if args.fzf {
        return dispatch_picker(None, args.children, args.temporary);
    }
    let rows = crate::sessions::list_rows(&crate::sessions::ListOptions {
        count: args.count,
        show_all: args.all,
        dedupe: args.dedupe,
        include_children: args.children,
        include_temporary: args.temporary,
        tools: Vec::new(),
    })?;
    if args.paths {
        print_byte_lines(&crate::picker::render_paths_tsv(&rows))?;
    } else if args.picker {
        let use_color = crate::picker::use_color_for_picker();
        let lines = join_byte_lines(
            rows.iter()
                .filter_map(|row| crate::picker::format_picker_line(row, use_color)),
        );
        print_byte_lines(&lines)?;
    } else {
        let use_color = crate::picker::use_color_for_list();
        for row in rows {
            write_stdout_line(&crate::picker::format_row(&row, use_color))?;
        }
    }
    Ok(())
}

fn dispatch_remote_list(host: &str, remote_command: &str) -> anyhow::Result<bool> {
    let tool = crate::remote::preferred_for(host).as_str();
    let output = match crate::remote::output(host, &[remote_command], false) {
        Ok(output) => output,
        Err(error) => {
            eprintln!("al: sessions list failed for host {host:?}: could not run {tool}: {error}");
            return Ok(false);
        }
    };
    if !output.status.success() {
        eprintln!(
            "al: sessions list failed for host {host:?}: {tool} exited with {}",
            output.status
        );
        return Ok(false);
    }
    if !output.stdout.is_empty() {
        write_stdout_bytes(&output.stdout, !output.stdout.ends_with(b"\n"))?;
    }
    Ok(true)
}

fn remote_session_list_command(args: &SessionListArgs) -> String {
    let mut command = String::from("exec 'al' 'sessions' 'list'");
    if let Some(count) = args.count {
        command.push(' ');
        command.push_str(&shell_quote(&count.to_string()));
    }
    if args.all {
        command.push_str(" '--all'");
    }
    if args.dedupe {
        command.push_str(" '--dedupe'");
    }
    if args.children {
        command.push_str(" '--children'");
    }
    if args.temporary {
        command.push_str(" '--temporary'");
    }
    command
}

fn shell_quote(value: &str) -> String {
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
    quoted
}

fn dispatch_search(args: SessionSearchArgs) -> anyhow::Result<()> {
    let rows = crate::sessions::search_rows(
        &args.query,
        &crate::sessions::SearchOptions {
            dedupe: args.dedupe,
            include_children: args.children,
            include_temporary: args.temporary,
            tools: Vec::new(),
        },
    )?;
    if args.picker {
        let use_color = crate::picker::use_color_for_picker();
        let lines = join_byte_lines(
            rows.iter()
                .filter_map(|row| crate::picker::format_picker_line(row, use_color)),
        );
        print_byte_lines(&lines)?;
    } else {
        let use_color = crate::picker::use_color_for_list();
        for row in rows {
            write_stdout_line(&crate::picker::format_row(&row, use_color))?;
        }
    }
    Ok(())
}

fn dispatch_sync(args: SessionSyncArgs) -> anyhow::Result<()> {
    let (source, destination) = match args.hosts.as_slice() {
        [destination] => (
            crate::sync::Endpoint::Local,
            crate::sync::Endpoint::from_host(destination.clone()),
        ),
        [source, destination] => (
            crate::sync::Endpoint::from_host(source.clone()),
            crate::sync::Endpoint::from_host(destination.clone()),
        ),
        _ => unreachable!("Clap enforces one or two sync endpoints"),
    };
    let report = crate::sync::sync_default(
        &source,
        &destination,
        &crate::sync::SyncOptions {
            tools: args.tools,
            dry_run: args.dry_run,
        },
        &sessions_home()?,
    )?;
    for message in &report.messages {
        write_stdout_line(message)?;
    }
    exit_with(report.exit_code())
}

fn dispatch_launcher(
    kind: crate::launcher::LauncherKind,
    argv: Vec<OsString>,
) -> anyhow::Result<()> {
    let home = home_dir()?;
    let cwd = std::env::current_dir()?;
    let plan = match crate::launcher::build_launcher(kind, &argv, &home, &cwd) {
        Ok(plan) => plan,
        Err(error) => {
            eprintln!("al: {error}");
            return exit_with(error.exit_code());
        }
    };
    let is_info_flag = argv
        .iter()
        .take_while(|arg| *arg != "--")
        .any(|arg| matches!(arg.to_str(), Some("-h" | "--help" | "-V" | "--version")));
    if !is_info_flag && !matches!(plan, crate::launcher::LaunchPlan::Remote { .. }) {
        let trust_cwd = match &plan {
            crate::launcher::LaunchPlan::Command(spec) => spec.cwd.as_deref().unwrap_or(&cwd),
            crate::launcher::LaunchPlan::Fallback { primary, .. } => {
                primary.cwd.as_deref().unwrap_or(&cwd)
            }
            crate::launcher::LaunchPlan::Tmux { command, .. } => {
                command.cwd.as_deref().unwrap_or(&cwd)
            }
            crate::launcher::LaunchPlan::Remote { .. } => &cwd,
        };
        if let Err(error) = crate::launch::ensure_workspace_trusted(kind, trust_cwd, &home) {
            eprintln!(
                "al {}: warning: could not pre-trust {}: {error:#}",
                kind.as_str(),
                trust_cwd.display()
            );
        }
    }
    match crate::launcher::execute_plan(&plan) {
        Ok(code) => exit_with(code),
        Err(error) => {
            eprintln!("al: {error}");
            exit_with(error.exit_code())
        }
    }
}

fn join_byte_lines(lines: impl IntoIterator<Item = Vec<u8>>) -> Vec<u8> {
    let mut joined = Vec::new();
    for line in lines {
        if !joined.is_empty() {
            joined.push(b'\n');
        }
        joined.extend_from_slice(&line);
    }
    joined
}

fn print_byte_lines(lines: &[u8]) -> anyhow::Result<()> {
    if lines.is_empty() {
        Ok(())
    } else {
        write_stdout_bytes(lines, true)
    }
}

fn write_stdout(value: &str) -> anyhow::Result<()> {
    write_stdout_bytes(value.as_bytes(), false)
}

fn write_stdout_bytes(value: &[u8], newline: bool) -> anyhow::Result<()> {
    let mut stdout = io::stdout().lock();
    if let Err(error) = stdout.write_all(value) {
        return if error.kind() == io::ErrorKind::BrokenPipe {
            Ok(())
        } else {
            Err(error.into())
        };
    }
    if !newline {
        return Ok(());
    }
    match stdout.write_all(b"\n") {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn write_stdout_line(value: &str) -> anyhow::Result<()> {
    let mut stdout = io::stdout().lock();
    if let Err(error) = stdout.write_all(value.as_bytes()) {
        return if error.kind() == io::ErrorKind::BrokenPipe {
            Ok(())
        } else {
            Err(error.into())
        };
    }
    match stdout.write_all(b"\n") {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn home_dir() -> anyhow::Result<PathBuf> {
    let home = std::env::var_os("HOME");
    #[cfg(windows)]
    let user_profile = std::env::var_os("USERPROFILE");
    #[cfg(not(windows))]
    let user_profile = None;
    home_dir_from(home, user_profile)
}

fn home_dir_from(
    home: Option<OsString>,
    user_profile: Option<OsString>,
) -> anyhow::Result<PathBuf> {
    if let Some(home) = home.filter(|home| !home.is_empty()) {
        return Ok(PathBuf::from(home));
    }
    #[cfg(windows)]
    if let Some(user_profile) = user_profile.filter(|home| !home.is_empty()) {
        return Ok(PathBuf::from(user_profile));
    }
    #[cfg(windows)]
    anyhow::bail!("HOME and USERPROFILE are not set");
    #[cfg(not(windows))]
    {
        let _ = user_profile;
        anyhow::bail!("HOME is not set");
    }
}

fn sessions_home() -> anyhow::Result<PathBuf> {
    Ok(std::env::var_os("SESSIONS_HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .unwrap_or(home_dir()?))
}

fn exit_with(code: i32) -> anyhow::Result<()> {
    if code == 0 {
        Ok(())
    } else {
        std::process::exit(code.clamp(1, 255));
    }
}

fn dispatch_convert(args: SessionConvertArgs) -> anyhow::Result<()> {
    let home = sessions_home()?;
    let session = crate::sessions::resolve_input_session(args.source_tool, &args.input)?;
    let emitted = emit_session(&session, args.target_tool, &home, args.output.as_deref())?;
    write_stdout_line(&emitted.path.display().to_string())
}

/// Emit a session through the environment-aware CLI pipeline.
///
/// `emit::emit` contexts stay hermetic to `home`; a native OpenCode destination
/// instead resolves its physical database through the real catalog so an active
/// `OPENCODE_DB`/`XDG_DATA_HOME` picks the store the imported session lands in.
/// An explicit `--output` writes a portable export file and never imports, so
/// the database is not resolved at all (`:memory:` is fine there).
fn emit_session(
    session: &crate::domain::Session,
    target: TargetTool,
    home: &std::path::Path,
    output: Option<&std::path::Path>,
) -> anyhow::Result<crate::emit::EmittedSession> {
    let mut context = crate::emit::EmitContext::new(home);
    if let Some(output) = output {
        context = context.with_output(output);
    }
    if target == TargetTool::OpenCode && output.is_none() {
        context.roots.opencode = crate::sessions::Catalog::from_env()?.opencode_database()?;
    }
    if target == TargetTool::Dsh && output.is_none() {
        context.roots.dsh = crate::sessions::Catalog::from_env()?
            .root_for_tool(SourceTool::Dsh)
            .path;
    }
    crate::emit::emit(session, target, &context)
}

fn dispatch_move(args: SessionMoveArgs) -> anyhow::Result<()> {
    let catalog = crate::sessions::Catalog::from_env()?;
    let moved = crate::relocate::move_sessions(
        &catalog,
        &crate::relocate::MoveOptions {
            from: args.from,
            to: args.to,
            tools: args.tools,
            dry_run: args.dry_run,
        },
    )?;
    for item in moved {
        write_stdout_line(&item.destination.display().to_string())?;
    }
    Ok(())
}

fn dispatch_session_launch(
    session_ref: OsString,
    target: TargetTool,
    print_command: bool,
    fork: bool,
) -> anyhow::Result<()> {
    let home = home_dir()?;
    let session = crate::sessions::resolve_any_session(&session_ref)?;
    if session.tool == SourceTool::Agent && (fork || target != TargetTool::Agent) {
        eprintln!("al: Agent sessions can only be reopened with target agent");
        return exit_with(2);
    }
    if target == TargetTool::Agent && session.tool != SourceTool::Agent {
        eprintln!("al: target agent only supports native Agent sessions");
        return exit_with(2);
    }
    let same_format = target.source() == Some(session.tool)
        || (session.tool.uses_pi_jsonl() && target.uses_pi_storage());

    let (path, session_id, created_output) =
        prepare_session_launch(&session, target, same_format, print_command, fork, &home)?;

    let mut plan = if fork && !same_format {
        if matches!(target, TargetTool::Claude | TargetTool::OpenCode | TargetTool::Dsh) {
            crate::launcher::LaunchPlan::Command(crate::launcher::native_resume(
                target,
                &path,
                &session_id,
                &home,
            ))
        } else {
            let kind = launcher_kind_for_target(target);
            let args = match target {
                TargetTool::Droid => vec![OsString::from(&session_id)],
                TargetTool::Pi | TargetTool::Rpi | TargetTool::Omp => {
                    vec![OsString::from("--session"), path.as_os_str().to_owned()]
                }
                TargetTool::Codex | TargetTool::Grok => {
                    vec![OsString::from("--session"), OsString::from(&session_id)]
                }
                TargetTool::Claude | TargetTool::OpenCode | TargetTool::Dsh => unreachable!(),
                TargetTool::Agent => unreachable!("Agent cross-format launch rejected"),
                TargetTool::Antigravity => {
                    vec![OsString::from("--session"), OsString::from(&session_id)]
                }
            };
            crate::launcher::build_launcher(kind, &args, &home, &std::env::current_dir()?)?
        }
    } else {
        // Antigravity and DSH (`dsh web`) have no native fork flag: forks
        // arrive through an emitted clone with a fresh ID and resume it; every
        // other tool keeps its native fork flag, including on rematerialized
        // legacy copies. An OpenCode launch that emitted and imported a
        // fresh-ID clone resumes that clone — forking it again would
        // double-fork.
        let command = if fork
            && !matches!(target, TargetTool::Antigravity | TargetTool::Dsh)
            && !(target == TargetTool::OpenCode && created_output.is_some())
        {
            crate::launcher::native_fork(target, &path, &session_id, &home)
        } else {
            crate::launcher::native_resume(target, &path, &session_id, &home)
        };
        crate::launcher::LaunchPlan::Command(command)
    };

    if let crate::launcher::LaunchPlan::Command(command) = &mut plan {
        command.cwd = launch_cwd(&session.cwd);
    }
    if print_command {
        let command = plan_command(&plan)?;
        if fork {
            if let Some(path) = created_output {
                write_stdout_line(&path.display().to_string())?;
            }
        }
        write_stdout_line(&crate::launcher::render_command(command)?)?;
        return Ok(());
    }
    match crate::launcher::execute_plan(&plan) {
        Ok(code) => exit_with(code),
        Err(error) => {
            eprintln!("al: {error}");
            exit_with(1)
        }
    }
}

fn prepare_session_launch(
    session: &crate::domain::Session,
    target: TargetTool,
    same_format: bool,
    print_command: bool,
    fork: bool,
    home: &std::path::Path,
) -> anyhow::Result<(PathBuf, String, Option<PathBuf>)> {
    let rematerialize_legacy = same_format
        && !print_command
        && match session.tool {
            SourceTool::Omp => crate::migrate::needs_legacy_omp_conversion(&session.path)?,
            SourceTool::Codex if !fork => {
                crate::migrate::needs_legacy_codex_conversion(&session.path)?
            }
            _ => false,
        };

    // Antigravity and DSH (`dsh web`) have no native fork flag: a same-format
    // fork emits a cloned session with a fresh ID, then opens it like any
    // emitted copy.
    if same_format
        && !rematerialize_legacy
        && !(fork && matches!(target, TargetTool::Antigravity | TargetTool::Dsh))
    {
        // OpenCode export JSON is a portable file, not a catalog session:
        // emitting produces a fresh-ID clone imported into the native store.
        // A virtual database ref already is a native session and resumes/forks
        // by ID directly, never through another import.
        if target == TargetTool::OpenCode
            && session.tool == SourceTool::OpenCode
            && crate::formats::opencode::native_reference(&session.path)?.is_none()
        {
            crate::launcher::resolve_tool_executable(target, home)
                .map_err(|error| anyhow::anyhow!(error))?;
            let emitted = emit_session(session, target, &sessions_home()?, None)?;
            let created_output = emitted.path.clone();
            return Ok((emitted.path, emitted.session_id, Some(created_output)));
        }
        return Ok((session.path.clone(), session.session_id.clone(), None));
    }
    if !fork {
        crate::launcher::resolve_tool_executable(target, home)
            .map_err(|error| anyhow::anyhow!(error))?;
    }
    let emitted = emit_session(session, target, &sessions_home()?, None)?;
    let created_output = emitted.path.clone();
    Ok((emitted.path, emitted.session_id, Some(created_output)))
}
fn dispatch_picker(
    query: Option<String>,
    include_children: bool,
    include_temporary: bool,
) -> anyhow::Result<()> {
    let is_search = query.is_some();
    let rows = match query {
        Some(query) => crate::sessions::search_rows(
            &query,
            &crate::sessions::SearchOptions {
                dedupe: true,
                include_children,
                include_temporary,
                tools: Vec::new(),
            },
        )?,
        None => crate::sessions::list_rows(&crate::sessions::ListOptions {
            count: None,
            show_all: true,
            dedupe: true,
            include_children,
            include_temporary,
            tools: Vec::new(),
        })?,
    };
    let prompt = if is_search { "search> " } else { "sessions> " };
    let (source, path) = match crate::picker::select_session(rows, None, true, false, prompt)? {
        crate::picker::SessionOutcome::Selected { source, path } => (source, path),
        crate::picker::SessionOutcome::Cancelled => return exit_with(1),
        crate::picker::SessionOutcome::Error(code) => return exit_with(code),
    };
    let targets = crate::picker::target_tools_for_source(source);
    let target = match crate::picker::pick_target_tool(&targets)? {
        crate::picker::TargetOutcome::Selected(target) => target,
        crate::picker::TargetOutcome::Cancelled => return exit_with(1),
        crate::picker::TargetOutcome::Error(code) => return exit_with(code),
    };
    dispatch_session_launch(path.into_os_string(), target, false, false)
}

fn launcher_kind_for_target(target: TargetTool) -> crate::launcher::LauncherKind {
    match target {
        TargetTool::Pi => crate::launcher::LauncherKind::Pi,
        TargetTool::Rpi => crate::launcher::LauncherKind::Rpi,
        TargetTool::Omp => crate::launcher::LauncherKind::Omp,
        TargetTool::Droid => crate::launcher::LauncherKind::Droid,
        TargetTool::Codex => crate::launcher::LauncherKind::Codex,
        TargetTool::Claude => crate::launcher::LauncherKind::Claude,
        TargetTool::Grok => crate::launcher::LauncherKind::Grok,
        TargetTool::Agent => crate::launcher::LauncherKind::Agent,
        TargetTool::Antigravity => crate::launcher::LauncherKind::Antigravity,
        TargetTool::OpenCode => crate::launcher::LauncherKind::OpenCode,
        TargetTool::Dsh => crate::launcher::LauncherKind::Dsh,
    }
}

fn launch_cwd(recorded: &std::path::Path) -> Option<PathBuf> {
    let cwd = crate::launcher::local_recorded_cwd(recorded);
    if cwd.is_none() && !recorded.as_os_str().is_empty() {
        eprintln!(
            "warning: recorded session cwd does not exist; inheriting current directory: {}",
            recorded.display()
        );
    }
    cwd
}

fn plan_command(
    plan: &crate::launcher::LaunchPlan,
) -> anyhow::Result<&crate::launcher::CommandSpec> {
    match plan {
        crate::launcher::LaunchPlan::Command(command) => Ok(command),
        crate::launcher::LaunchPlan::Fallback { primary, .. } => Ok(primary),
        crate::launcher::LaunchPlan::Tmux { command, .. } => Ok(command),
        crate::launcher::LaunchPlan::Remote { .. } => {
            anyhow::bail!("cannot print a remote launcher command for a local session")
        }
    }
}

fn dispatch_new(args: NewProjectArgs) -> anyhow::Result<()> {
    let (host, path, goal) = crate::new::parse_new_targets(&args.args)?;
    let has_role =
        args.executor.is_some() || args.orchestrator.is_some() || args.reviewer.is_some();
    crate::new::run(crate::new::NewProject {
        host,
        path,
        goal,
        executor: args.executor,
        orchestrator: args.orchestrator,
        reviewer: args.reviewer,
        worktree: args.worktree,
        gits: args.gits,
        tmux: !args.no_tmux && (args.tmux || has_role),
        print_command: args.print_command,
    })
}

fn dispatch_launch(args: LaunchArgs) -> anyhow::Result<()> {
    if args.tools.len() > 1 && !args.tmux {
        anyhow::bail!("al: launching multiple agents requires --tmux");
    }
    exit_with(crate::launch::run(crate::launch::LaunchOptions {
        tools: args.tools,
        continue_session: args.continue_session,
        host: args.host,
        worktree: args.worktree,
        tmux: args.tmux,
        no_attach: args.no_attach,
        model: args.model,
    })?)
}

fn dispatch_live_list(args: LiveListArgs) -> anyhow::Result<()> {
    require_unix_live("list")?;
    crate::live::run_list(&crate::live::ListOptions {
        hosts: args.hosts,
        json: args.json,
        diff: args.diff,
    })
}

fn dispatch_attach(args: AttachArgs) -> anyhow::Result<()> {
    require_unix_live("attach")?;
    crate::live::run_attach(&crate::live::AttachOptions {
        hosts: args.hosts,
        query: args.query.join(" "),
        target: args.target,
        all: args.all,
    })
}

fn dispatch_watch(args: WatchArgs, label: &str) -> anyhow::Result<()> {
    require_unix_live(label)?;
    crate::live::run_watch(&crate::live::WatchOptions {
        hosts: args.hosts,
        interval: args.interval,
        no_git: args.no_git,
        label: label.to_owned(),
    })
}

fn dispatch_supervise(args: SuperviseCli) -> anyhow::Result<()> {
    require_unix_live("supervise")?;
    match args.command {
        None => crate::live::run_keep(&crate::live::KeepOptions {
            hosts: args.watch.hosts,
            target: args.target,
            session: args.session,
            message: args
                .message
                .unwrap_or_else(|| crate::live::DEFAULT_KEEP_MESSAGE.to_owned()),
            interval: args.watch.interval,
            max_ticks: None,
        }),
        Some(SuperviseCommand::Send(send)) => crate::live::run_send(&crate::live::SendOptions {
            host: send.host,
            target: send.target,
            session: send.session,
            message: send.message,
            submit: !send.no_submit,
        }),
        Some(SuperviseCommand::Diff(diff)) => crate::live::run_diff(&crate::live::DiffOptions {
            host: diff.host,
            target: diff.target,
            session: diff.session,
        }),
    }
}

fn require_unix_live(command: &str) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        let _ = command;
        Ok(())
    }
    #[cfg(not(unix))]
    anyhow::bail!(
        "al {command} is unsupported on this platform; live agent status requires Unix tmux"
    )
}

fn dispatch_fit() -> anyhow::Result<()> {
    let windows = crate::tmux::fit_windows()?;
    write_stdout_line(&format!("fitted {windows} windows"))
}

fn dispatch_capabilities(args: CapabilitiesArgs) -> anyhow::Result<()> {
    let home = home_dir()?;
    let catalog = crate::capabilities::build_catalog(args.tool, args.tui_only, &home);
    if args.json {
        write_stdout_line(&serde_json::to_string(&catalog)?)
    } else {
        write_stdout(&crate::capabilities::format_catalog_table(&catalog))
    }
}

fn dispatch_models(args: ModelsArgs) -> anyhow::Result<()> {
    let home = home_dir()?;
    let catalog = crate::capabilities::list_models(args.tool, &home)?;
    if args.json {
        write_stdout_line(&serde_json::to_string(&catalog)?)
    } else {
        write_stdout(&crate::capabilities::format_models_text(&catalog))
    }
}

fn dispatch_switch_model(args: SwitchModelArgs) -> anyhow::Result<()> {
    require_unix_live("switch-model")?;
    let result = crate::live::run_switch_model(&crate::live::SwitchModelOptions {
        host: args.host,
        target: Some(args.target),
        session: args.session,
        model: args.model,
        effort: args.effort,
    })?;
    if args.json {
        write_stdout_line(&serde_json::to_string(&result)?)
    } else {
        write_stdout_line(&format!(
            "switched {} ({} {}) via {}",
            result.agent, result.session, result.pane, result.method
        ))
    }
}

fn dispatch_tmux_child(args: TmuxChildArgs) -> anyhow::Result<()> {
    exit_with(crate::tmux::run_child(&args.payload, &args.ready)?)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use clap::CommandFactory;

    use super::{
        Cli, Command, NewProjectArgs, SessionListArgs, SessionsCommand, SuperviseCommand,
        home_dir_from, remote_session_list_command,
    };
    use crate::domain::{SourceTool, TargetTool};
    use crate::launcher::LauncherKind;

    #[test]
    fn home_selection_prefers_home_and_rejects_missing_values() {
        assert_eq!(
            home_dir_from(Some(OsString::from("/workspace/primary")), None).unwrap(),
            std::path::PathBuf::from("/workspace/primary")
        );
        assert!(home_dir_from(None, None).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn home_selection_falls_back_to_userprofile_on_windows() {
        assert_eq!(
            home_dir_from(None, Some(OsString::from(r"<workspace>\user"))).unwrap(),
            std::path::PathBuf::from(r"<workspace>\user")
        );
    }

    #[test]
    fn live_list_attach_watch_and_supervise_parse() {
        let list =
            Cli::try_parse_from(["al", "list", "--host", "host-a", "--json", "--diff"]).unwrap();
        let Some(Command::List(list)) = list.command else {
            panic!("expected list command");
        };
        assert_eq!(list.hosts, ["host-a"]);
        assert!(list.json);
        assert!(list.diff);
        assert!(Cli::try_parse_from(["al", "list", "--fzf"]).is_err());
        assert!(Cli::try_parse_from(["al", "list", "omp"]).is_err());

        let attach =
            Cli::try_parse_from(["al", "attach", "--host", "host-a", "omp", "demo"]).unwrap();
        let Some(Command::Attach(attach)) = attach.command else {
            panic!("expected attach command");
        };
        assert_eq!(attach.hosts, ["host-a"]);
        assert_eq!(attach.query, ["omp", "demo"]);
        assert!(attach.target.is_none());
        let direct = Cli::try_parse_from(["al", "attach", "--target", "%12"]).unwrap();
        let Some(Command::Attach(direct)) = direct.command else {
            panic!("expected attach command");
        };
        assert_eq!(direct.target.as_deref(), Some("%12"));
        assert!(Cli::try_parse_from(["al", "attach", "--target", "%12", "omp"]).is_err());
        let all = Cli::try_parse_from(["al", "attach", "--all", "--host", "host-a"]).unwrap();
        let Some(Command::Attach(all)) = all.command else {
            panic!("expected attach command");
        };
        assert!(all.all);
        assert_eq!(all.hosts, ["host-a"]);
        assert!(Cli::try_parse_from(["al", "attach", "--all", "--target", "%12"]).is_err());
        assert!(Cli::try_parse_from(["al", "attach", "--all", "omp"]).is_err());

        let watch = Cli::try_parse_from([
            "al",
            "watch",
            "--interval",
            "4",
            "--host",
            "host-b",
            "--no-git",
        ])
        .unwrap();
        let Some(Command::Watch(watch)) = watch.command else {
            panic!("expected watch command");
        };
        assert_eq!(watch.interval, 4);
        assert_eq!(watch.hosts, ["host-b"]);
        assert!(watch.no_git);

        let supervise =
            Cli::try_parse_from(["al", "supervise", "--interval", "4", "--host", "host-b"])
                .unwrap();
        let Some(Command::Supervise(supervise)) = supervise.command else {
            panic!("expected supervise command");
        };
        assert!(supervise.command.is_none());
        assert!(supervise.target.is_none());
        assert!(supervise.session.is_none());
        assert!(supervise.message.is_none());
        assert_eq!(supervise.watch.interval, 4);
        assert_eq!(supervise.watch.hosts, ["host-b"]);
        assert!(!supervise.watch.no_git);

        let keep = Cli::try_parse_from([
            "al",
            "supervise",
            "agentlo-demo",
            "--host",
            "host-a",
            "--interval",
            "5",
            "--message",
            "continue",
        ])
        .unwrap();
        let Some(Command::Supervise(keep)) = keep.command else {
            panic!("expected supervise command");
        };
        assert!(keep.command.is_none());
        assert_eq!(keep.target.as_deref(), Some("agentlo-demo"));
        assert!(keep.session.is_none());
        assert_eq!(keep.message.as_deref(), Some("continue"));
        assert_eq!(keep.watch.hosts, ["host-a"]);
        assert_eq!(keep.watch.interval, 5);

        let session = Cli::try_parse_from([
            "al",
            "supervise",
            "--session",
            "demo-app",
            "omp",
            "--message",
            "continue",
        ])
        .unwrap();
        let Some(Command::Supervise(session)) = session.command else {
            panic!("expected supervise command");
        };
        assert_eq!(session.target.as_deref(), Some("omp"));
        assert_eq!(session.session.as_deref(), Some("demo-app"));
        assert_eq!(session.message.as_deref(), Some("continue"));
        let delimited = Cli::try_parse_from(["al", "supervise", "--", "demo-app"]).unwrap();
        let Some(Command::Supervise(delimited)) = delimited.command else {
            panic!("expected supervise command");
        };
        assert_eq!(delimited.target.as_deref(), Some("demo-app"));
        assert!(delimited.session.is_none());
        assert!(Cli::try_parse_from(["al", "supervise", "--session", ""]).is_err());
        assert!(Cli::try_parse_from(["al", "supervise", "--session", "  demo"]).is_err());

        let send = Cli::try_parse_from([
            "al",
            "supervise",
            "send",
            "%12",
            "--message",
            "continue",
            "--no-submit",
        ])
        .unwrap();
        let Some(Command::Supervise(send)) = send.command else {
            panic!("expected supervise command");
        };
        let Some(SuperviseCommand::Send(send)) = send.command else {
            panic!("expected send subcommand");
        };
        assert_eq!(send.target.as_deref(), Some("%12"));
        assert!(send.session.is_none());
        assert_eq!(send.message, "continue");
        assert!(send.no_submit);

        let send_session = Cli::try_parse_from([
            "al",
            "supervise",
            "send",
            "--session",
            "demo-app",
            "--message",
            "continue",
        ])
        .unwrap();
        let Some(Command::Supervise(send_session)) = send_session.command else {
            panic!("expected supervise command");
        };
        let Some(SuperviseCommand::Send(send_session)) = send_session.command else {
            panic!("expected send subcommand");
        };
        assert!(send_session.target.is_none());
        assert_eq!(send_session.session.as_deref(), Some("demo-app"));

        let attention = Cli::try_parse_from([
            "al",
            "supervise",
            "send",
            "--host",
            "host-a",
            "--message",
            "continue",
        ])
        .unwrap();
        let Some(Command::Supervise(attention)) = attention.command else {
            panic!("expected supervise command");
        };
        let Some(SuperviseCommand::Send(attention)) = attention.command else {
            panic!("expected send subcommand");
        };
        assert_eq!(attention.target, None);
        assert_eq!(attention.host.as_deref(), Some("host-a"));
        assert_eq!(attention.message, "continue");

        let diff = Cli::try_parse_from(["al", "supervise", "diff", "--host", "host-a"]).unwrap();
        let Some(Command::Supervise(diff)) = diff.command else {
            panic!("expected supervise command");
        };
        let Some(SuperviseCommand::Diff(diff)) = diff.command else {
            panic!("expected diff subcommand");
        };
        assert_eq!(diff.target, None);
        assert!(diff.session.is_none());
        assert_eq!(diff.host.as_deref(), Some("host-a"));
    }

    #[test]
    fn bare_root_and_sessions_parse_as_defaults() {
        let root = Cli::try_parse_from(["al"]).unwrap();
        assert!(root.command.is_none());

        let sessions = Cli::try_parse_from(["al", "sessions"]).unwrap();
        let Some(Command::Sessions(sessions)) = sessions.command else {
            panic!("expected sessions command");
        };
        assert!(sessions.command.is_none());
        assert_eq!(sessions.default_list, Default::default());
    }

    #[test]
    fn sessions_list_supports_default_and_explicit_spellings() {
        let default = Cli::try_parse_from(["al", "sessions", "12", "--dedupe", "--paths"]).unwrap();
        let Some(Command::Sessions(default)) = default.command else {
            panic!("expected sessions command");
        };
        assert_eq!(default.default_list.count, Some(12));
        assert!(default.default_list.dedupe);
        assert!(!default.default_list.children);
        assert!(!default.default_list.temporary);
        assert!(default.default_list.paths);
        assert!(default.default_list.hosts.is_empty());

        let explicit = Cli::try_parse_from([
            "al",
            "sessions",
            "list",
            "7",
            "--all",
            "--children",
            "--temporary",
            "--picker",
        ])
        .unwrap();
        let Some(Command::Sessions(explicit)) = explicit.command else {
            panic!("expected sessions command");
        };
        let Some(SessionsCommand::List(list)) = explicit.command else {
            panic!("expected list command");
        };
        assert_eq!(list.count, Some(7));
        assert!(list.all);
        assert!(list.children);
        assert!(list.temporary);
        assert!(list.picker);
    }

    #[test]
    fn sessions_list_accepts_repeatable_validated_hosts() {
        let default = Cli::try_parse_from([
            "al",
            "sessions",
            "12",
            "--all",
            "--dedupe",
            "--host",
            "host-a",
            "--host=local",
        ])
        .unwrap();
        let Some(Command::Sessions(default)) = default.command else {
            panic!("expected sessions command");
        };
        assert_eq!(default.default_list.count, Some(12));
        assert_eq!(default.default_list.hosts, ["host-a", "local"]);

        let explicit =
            Cli::try_parse_from(["al", "sessions", "list", "7", "--host", "host-b;literal"])
                .unwrap();
        let Some(Command::Sessions(explicit)) = explicit.command else {
            panic!("expected sessions command");
        };
        let Some(SessionsCommand::List(list)) = explicit.command else {
            panic!("expected list command");
        };
        assert_eq!(list.count, Some(7));
        assert_eq!(list.hosts, ["host-b;literal"]);

        for argv in [
            vec!["al", "sessions", "--host="],
            vec!["al", "sessions", "--host=-host-a"],
            vec!["al", "sessions", "--host", "   "],
            vec!["al", "sessions", "list", "--host", " -host-a"],
            vec!["al", "sessions", "--host", "host-a "],
            vec!["al", "sessions", "--host", "host a"],
            vec!["al", "sessions", "--host", "host-a\nspoof"],
            vec!["al", "sessions", "--host", "host-a\u{1b}"],
        ] {
            assert!(Cli::try_parse_from(argv).is_err());
        }
    }

    #[test]
    fn sessions_default_args_conflict_with_subcommands() {
        assert!(Cli::try_parse_from(["al", "sessions", "--all", "list"]).is_err());
    }

    #[test]
    fn list_output_modes_are_mutually_exclusive() {
        assert!(Cli::try_parse_from(["al", "sessions", "list", "--fzf", "--paths"]).is_err());
        assert!(Cli::try_parse_from(["al", "sessions", "--picker", "--paths"]).is_err());
    }

    #[test]
    fn remote_hosts_conflict_with_interactive_and_path_modes() {
        for mode in ["--paths", "--picker", "--fzf"] {
            assert!(Cli::try_parse_from(["al", "sessions", "--host", "host-a", mode]).is_err());
            assert!(
                Cli::try_parse_from(["al", "sessions", "list", "--host", "host-a", mode]).is_err()
            );
        }
    }

    #[test]
    fn search_is_local_and_requires_a_nonempty_query() {
        let parsed =
            Cli::try_parse_from(["al", "sessions", "search", "--dedupe", "--picker", "Needle"])
                .unwrap();
        let Some(Command::Sessions(sessions)) = parsed.command else {
            panic!("expected sessions command");
        };
        let Some(SessionsCommand::Search(search)) = sessions.command else {
            panic!("expected search command");
        };
        assert!(search.dedupe);
        assert!(!search.children);
        assert!(!search.temporary);
        assert!(search.picker);
        assert_eq!(search.query, "Needle");
        let with_children = Cli::try_parse_from([
            "al",
            "sessions",
            "search",
            "--children",
            "--temporary",
            "Needle",
        ])
        .unwrap();
        let Some(Command::Sessions(sessions)) = with_children.command else {
            panic!("expected sessions command");
        };
        let Some(SessionsCommand::Search(search)) = sessions.command else {
            panic!("expected search command");
        };
        assert!(search.children);
        assert!(search.temporary);
        assert!(Cli::try_parse_from(["al", "sessions", "search", "   "]).is_err());
        assert!(
            Cli::try_parse_from(["al", "sessions", "search", "--host", "host-a", "q"]).is_err()
        );
    }

    #[test]
    fn remote_list_command_forwards_children_with_other_list_flags() {
        let args = SessionListArgs {
            count: Some(4),
            all: true,
            dedupe: true,
            children: true,
            temporary: true,
            ..SessionListArgs::default()
        };
        assert_eq!(
            remote_session_list_command(&args),
            "exec 'al' 'sessions' 'list' '4' '--all' '--dedupe' '--children' '--temporary'"
        );
        assert_eq!(
            remote_session_list_command(&SessionListArgs::default()),
            "exec 'al' 'sessions' 'list'"
        );
    }

    #[test]
    fn convert_and_migrate_compatibility_spellings_match() {
        for spelling in ["convert", "migrate"] {
            let parsed = Cli::try_parse_from([
                "al",
                "sessions",
                spelling,
                "omp",
                "grok",
                "session.jsonl",
                "output.jsonl",
            ])
            .unwrap();
            let Some(Command::Sessions(sessions)) = parsed.command else {
                panic!("expected sessions command");
            };
            let Some(SessionsCommand::Convert(convert)) = sessions.command else {
                panic!("expected convert command");
            };
            assert_eq!(convert.source_tool, SourceTool::Omp);
            assert_eq!(convert.target_tool, TargetTool::Grok);
            assert_eq!(convert.input, OsString::from("session.jsonl"));
            assert_eq!(
                convert.output.unwrap(),
                std::path::PathBuf::from("output.jsonl")
            );
        }
    }

    #[test]
    fn move_takes_from_and_to_directories() {
        let parsed = Cli::try_parse_from([
            "al",
            "sessions",
            "move",
            "/old/project",
            "/new/project",
            "--tool",
            "pi",
            "--dry-run",
        ])
        .unwrap();
        let Some(Command::Sessions(sessions)) = parsed.command else {
            panic!("expected sessions command");
        };
        let Some(SessionsCommand::Move(moved)) = sessions.command else {
            panic!("expected move command");
        };
        assert_eq!(moved.from, std::path::PathBuf::from("/old/project"));
        assert_eq!(moved.to, std::path::PathBuf::from("/new/project"));
        assert_eq!(moved.tools, [SourceTool::Pi]);
        assert!(moved.dry_run);
        assert!(Cli::try_parse_from(["al", "sessions", "move", "/only-one"]).is_err());
        let rpi = Cli::try_parse_from(["al", "sessions", "move", "/old", "/new", "--tool", "rpi"])
            .unwrap();
        let Some(Command::Sessions(sessions)) = rpi.command else {
            panic!("expected sessions command");
        };
        let Some(SessionsCommand::Move(moved)) = sessions.command else {
            panic!("expected move command");
        };
        assert_eq!(moved.tools, [SourceTool::Rpi]);
    }

    #[test]
    fn agent_is_open_only_on_the_cli_surface() {
        assert!(Cli::try_parse_from(["al", "sessions", "convert", "agent", "omp", "id"]).is_err());
        assert!(Cli::try_parse_from(["al", "sessions", "convert", "omp", "agent", "id"]).is_err());
        assert!(
            Cli::try_parse_from(["al", "sessions", "move", "/old", "/new", "--tool", "agent"])
                .is_err()
        );
        assert!(Cli::try_parse_from(["al", "sessions", "fork", "id", "agent"]).is_err());
        assert!(
            Cli::try_parse_from(["al", "sessions", "sync", "host", "--tool", "agent"]).is_err()
        );

        let parsed = Cli::try_parse_from(["al", "sessions", "open", "id", "agent"]).unwrap();
        let Some(Command::Sessions(sessions)) = parsed.command else {
            panic!("expected sessions")
        };
        let Some(SessionsCommand::Open(open)) = sessions.command else {
            panic!("expected open")
        };
        assert_eq!(open.target_tool, TargetTool::Agent);
    }

    #[test]
    fn open_and_fork_preserve_session_ref_as_os_string() {
        for command in ["open", "fork"] {
            let parsed = Cli::try_parse_from([
                "al",
                "sessions",
                command,
                "--print-command",
                "session-ref",
                "claude",
            ])
            .unwrap();
            let Some(Command::Sessions(sessions)) = parsed.command else {
                panic!("expected sessions command");
            };
            match sessions.command.unwrap() {
                SessionsCommand::Open(args) => {
                    assert!(args.print_command);
                    assert_eq!(args.session_ref, OsString::from("session-ref"));
                    assert_eq!(args.target_tool, TargetTool::Claude);
                }
                SessionsCommand::Fork(args) => {
                    assert!(args.print_command);
                    assert_eq!(args.session_ref, OsString::from("session-ref"));
                    assert_eq!(args.target_tool, TargetTool::Claude);
                }
                other => panic!("unexpected command: {other:?}"),
            }
        }
    }

    #[test]
    fn antigravity_parses_as_session_target_with_alias() {
        for spelling in ["antigravity", "agy"] {
            let parsed = Cli::try_parse_from(["al", "sessions", "open", "ref", spelling]).unwrap();
            let Some(Command::Sessions(sessions)) = parsed.command else {
                panic!("expected sessions command");
            };
            let Some(SessionsCommand::Open(open)) = sessions.command else {
                panic!("expected open");
            };
            assert_eq!(open.target_tool, TargetTool::Antigravity);

            let parsed =
                Cli::try_parse_from(["al", "sessions", "fork", "ref", spelling]).unwrap();
            let Some(Command::Sessions(sessions)) = parsed.command else {
                panic!("expected sessions command");
            };
            let Some(SessionsCommand::Fork(fork)) = sessions.command else {
                panic!("expected fork");
            };
            assert_eq!(fork.target_tool, TargetTool::Antigravity);
        }
    }

    #[test]
    fn sync_accepts_exactly_one_or_two_hosts() {
        for hosts in [&["host-a"][..], &["host-a", "local"][..]] {
            let mut argv = vec!["al", "sessions", "sync"];
            argv.extend(hosts);
            argv.extend(["--tool", "omp", "--tool", "claude", "--dry-run"]);
            let parsed = Cli::try_parse_from(argv).unwrap();
            let Some(Command::Sessions(sessions)) = parsed.command else {
                panic!("expected sessions command");
            };
            let Some(SessionsCommand::Sync(sync)) = sessions.command else {
                panic!("expected sync command");
            };
            assert_eq!(sync.hosts, hosts);
            assert_eq!(sync.tools, [SourceTool::Omp, SourceTool::Claude]);
            assert!(sync.dry_run);
        }

        assert!(Cli::try_parse_from(["al", "sessions", "sync"]).is_err());
        assert!(
            Cli::try_parse_from(["al", "sessions", "sync", "host-a", "host-b", "host-c"]).is_err()
        );
    }

    #[test]
    fn removed_sessions_all_spellings_are_rejected_and_hidden_from_help() {
        assert!(Cli::try_parse_from(["al", "sessions-all"]).is_err());
        assert!(Cli::try_parse_from(["al", "sessions", "all"]).is_err());

        let mut root = Cli::command();
        let root_help = root.render_long_help().to_string();
        assert!(!root_help.contains("sessions-all"));
        let sessions_help = root
            .find_subcommand_mut("sessions")
            .expect("sessions command")
            .render_long_help()
            .to_string();
        assert!(!sessions_help.contains("  all"));
    }

    #[test]
    fn compatibility_command_spellings_parse() {
        let cases = [
            "omlo", "pilo", "rpilo", "grolo", "dolo", "colo", "cclo", "agentlo", "agyo",
            "oclo",
        ];
        for spelling in cases {
            let parsed = Cli::try_parse_from(["al", spelling, "--unknown", "value"]).unwrap();
            let argv = match parsed.command.unwrap() {
                Command::Omlo(tail)
                | Command::Pilo(tail)
                | Command::Rpilo(tail)
                | Command::Grolo(tail)
                | Command::Dolo(tail)
                | Command::Colo(tail)
                | Command::Cclo(tail)
                | Command::Agentlo(tail)
                | Command::Agyo(tail)
                | Command::Oclo(tail) => tail.argv,
                other => panic!("unexpected command: {other:?}"),
            };
            assert_eq!(argv, [OsString::from("--unknown"), OsString::from("value")]);
        }
    }

    #[test]
    fn tmux_run_is_rejected_and_hidden_from_help() {
        assert!(Cli::try_parse_from(["al", "tmux-run", "--fresh"]).is_err());
        let help = Cli::command().render_long_help().to_string();
        assert!(!help.contains("tmux-run"));
    }

    #[test]
    fn hyperlo_is_rejected_and_hidden_from_help() {
        assert!(Cli::try_parse_from(["al", "hyperlo"]).is_err());
        assert!(Cli::try_parse_from(["al", "sessions", "convert", "grok", "hyper", "in"]).is_err());
        let help = Cli::command().render_long_help().to_string();
        assert!(!help.contains("hyperlo"));
    }

    #[test]
    fn raw_tail_restoration_does_not_match_program_name() {
        let parsed = Cli::try_parse_from(["/tmp/omlo", "sessions", "list", "--paths"]).unwrap();
        let Some(Command::Sessions(sessions)) = parsed.command else {
            panic!("expected sessions command");
        };
        assert!(matches!(sessions.command, Some(SessionsCommand::List(_))));
    }

    #[test]
    fn launcher_tail_preserves_stop_parsing_delimiter() {
        let parsed = Cli::try_parse_from(["al", "omlo", "--", "--host", "tool-host"]).unwrap();
        let Some(Command::Omlo(tail)) = parsed.command else {
            panic!("expected omlo command");
        };
        assert_eq!(
            tail.argv,
            [
                OsString::from("--"),
                OsString::from("--host"),
                OsString::from("tool-host"),
            ]
        );
    }

    #[test]
    fn agyo_tail_restores_full_argv_including_controls() {
        let parsed = Cli::try_parse_from([
            "al",
            "agyo",
            "--tmux",
            "--session=conv-1",
            "--",
            "--host",
            "literal",
        ])
        .unwrap();
        let Some(Command::Agyo(tail)) = parsed.command else {
            panic!("expected agyo command");
        };
        assert_eq!(
            tail.argv,
            [
                OsString::from("--tmux"),
                OsString::from("--session=conv-1"),
                OsString::from("--"),
                OsString::from("--host"),
                OsString::from("literal"),
            ]
        );
    }

    #[test]
    fn oclo_tail_restores_full_argv_including_controls() {
        let parsed = Cli::try_parse_from([
            "al",
            "oclo",
            "--tmux",
            "--session=ses_1",
            "--",
            "--host",
            "literal",
        ])
        .unwrap();
        let Some(Command::Oclo(tail)) = parsed.command else {
            panic!("expected oclo command");
        };
        assert_eq!(
            tail.argv,
            [
                OsString::from("--tmux"),
                OsString::from("--session=ses_1"),
                OsString::from("--"),
                OsString::from("--host"),
                OsString::from("literal"),
            ]
        );
    }

    #[test]
    fn opencode_parses_as_session_target() {
        for subcommand in ["open", "fork"] {
            let parsed =
                Cli::try_parse_from(["al", "sessions", subcommand, "ref", "opencode"]).unwrap();
            let Some(Command::Sessions(sessions)) = parsed.command else {
                panic!("expected sessions command");
            };
            match sessions.command {
                Some(SessionsCommand::Open(open)) => {
                    assert_eq!(open.target_tool, TargetTool::OpenCode)
                }
                Some(SessionsCommand::Fork(fork)) => {
                    assert_eq!(fork.target_tool, TargetTool::OpenCode)
                }
                _ => panic!("expected {subcommand}"),
            }
        }
    }

    #[test]
    fn launcher_help_is_forwarded_but_top_level_help_is_available() {
        let parsed = Cli::try_parse_from(["al", "omlo", "--help"]).unwrap();
        let Some(Command::Omlo(tail)) = parsed.command else {
            panic!("expected omlo command");
        };
        assert_eq!(tail.argv, [OsString::from("--help")]);

        let mut command = Cli::command();
        let help = command
            .find_subcommand_mut("omlo")
            .expect("omlo command")
            .render_help()
            .to_string();
        assert!(help.contains("Usage: omlo"));
    }

    #[test]
    fn query_joins_words_and_rejects_empty() {
        let parsed = Cli::try_parse_from(["al", "sessions", "query", "one", "two"]).unwrap();
        let Some(Command::Sessions(sessions)) = parsed.command else {
            panic!("expected sessions command");
        };
        let Some(SessionsCommand::Query(args)) = sessions.command else {
            panic!("expected query command");
        };
        assert_eq!(args.query, ["one", "two"]);
        let filtered =
            Cli::try_parse_from(["al", "sessions", "query", "--children", "--temporary", "one"])
                .unwrap();
        let Some(Command::Sessions(sessions)) = filtered.command else {
            panic!("expected sessions command");
        };
        let Some(SessionsCommand::Query(args)) = sessions.command else {
            panic!("expected query command");
        };
        assert!(args.children);
        assert!(args.temporary);
        assert_eq!(args.query, ["one"]);
        assert!(Cli::try_parse_from(["al", "sessions", "query"]).is_err());
        assert!(Cli::try_parse_from(["al", "sessions", "query", "   "]).is_err());
    }

    #[test]
    fn removed_sks_spellings_are_rejected_and_hidden_from_help() {
        assert!(Cli::try_parse_from(["al", "sks"]).is_err());
        assert!(Cli::try_parse_from(["al", "skss", "needle"]).is_err());

        let mut root = Cli::command();
        assert!(root.find_subcommand("sks").is_none());
        assert!(root.find_subcommand("skss").is_none());
        let help = root.render_long_help().to_string();
        assert!(!help.contains("  sks"));
        assert!(!help.contains("  skss"));
    }

    #[test]
    fn hidden_tmux_child_parses_but_is_absent_from_root_help() {
        let parsed = Cli::try_parse_from([
            "al",
            "__tmux-child",
            "--payload",
            "/tmp/payload",
            "--ready",
            "/tmp/ready",
        ])
        .unwrap();
        assert!(matches!(parsed.command, Some(Command::TmuxChild(_))));

        let help = Cli::command().render_long_help().to_string();
        assert!(!help.contains("__tmux-child"));
    }

    #[test]
    fn new_project_parses_host_path_goal_and_worktree_flag() {
        let parsed = Cli::try_parse_from([
            "al",
            "new",
            "x3",
            "~/Projects/pi-zig",
            "完成zig版本的pi-coding-agent",
            "--executor",
            "omp",
            "--worktree",
        ])
        .unwrap();
        let Some(Command::New(args)) = parsed.command else {
            panic!("expected new command");
        };
        assert_eq!(
            args,
            NewProjectArgs {
                args: vec![
                    "x3".to_owned(),
                    "~/Projects/pi-zig".to_owned(),
                    "完成zig版本的pi-coding-agent".to_owned(),
                ],
                executor: Some(LauncherKind::Omp),
                orchestrator: None,
                reviewer: None,
                worktree: Some("wt".to_owned()),
                gits: Vec::new(),
                tmux: false,
                no_tmux: false,
                print_command: false,
            }
        );

        let named = Cli::try_parse_from([
            "al",
            "new",
            "~/Projects/pi-zig",
            "ship it",
            "--wt",
            "feat",
            "--print-command",
        ])
        .unwrap();
        let Some(Command::New(named)) = named.command else {
            panic!("expected new command");
        };
        assert_eq!(named.args, ["~/Projects/pi-zig", "ship it"]);
        assert_eq!(named.worktree.as_deref(), Some("feat"));
        assert!(named.print_command);

        let cloned = Cli::try_parse_from([
            "al",
            "new",
            "bundle",
            "ship both",
            "--git",
            "https://example.test/org/alpha.git",
            "--git",
            "https://example.test/org/beta.git",
            "--worktree",
        ])
        .unwrap();
        let Some(Command::New(cloned)) = cloned.command else {
            panic!("expected new command");
        };
        assert_eq!(
            cloned.gits,
            [
                "https://example.test/org/alpha.git",
                "https://example.test/org/beta.git"
            ]
        );
        assert_eq!(cloned.worktree.as_deref(), Some("wt"));
        assert!(
            Cli::try_parse_from(["al", "new", "bundle", "ship", "--git", "-evil.git"]).is_err()
        );
        let mut cmd = Cli::command();
        let help = cmd.render_long_help().to_string();
        assert!(help.contains("new"));
        assert!(!help.contains("set-goal"));
        let new_help = cmd
            .find_subcommand_mut("new")
            .expect("new command")
            .render_long_help()
            .to_string();
        assert!(new_help.contains("Unix"));
        assert!(new_help.contains("--git"));
        assert!(Cli::try_parse_from(["al", "new", "sample-app"]).is_err());
        assert!(
            Cli::try_parse_from(["al", "set-goal", "x3", "~/Projects/pi-zig", "goal"]).is_err()
        );
        assert!(
            Cli::try_parse_from(["al", "new", "sample-app", "x", "--tmux", "--no-tmux"]).is_err()
        );
        assert!(
            Cli::try_parse_from(["al", "new", "sample-app", "x", "--executor", "sks"]).is_err()
        );
        let fleet = Cli::try_parse_from([
            "al",
            "new",
            "x3",
            "~/Projects/pi-zig",
            "goal",
            "--orchestrator",
            "pilo",
            "--executor",
            "omp",
            "--reviewer",
            "grok",
        ])
        .unwrap();
        let Some(Command::New(fleet)) = fleet.command else {
            panic!("expected new command");
        };
        assert_eq!(fleet.orchestrator, Some(LauncherKind::Pi));
        assert_eq!(fleet.executor, Some(LauncherKind::Omp));
        assert_eq!(fleet.reviewer, Some(LauncherKind::Grok));
    }

    #[test]
    fn launch_parses_tools_and_flags() {
        let parsed = Cli::try_parse_from([
            "al", "launch", "omp", "agyo", "--tmux", "--host", "host-a", "--worktree",
            "--no-attach",
        ])
        .unwrap();
        let Some(Command::Launch(launch)) = parsed.command else {
            panic!("expected launch command");
        };
        assert_eq!(launch.tools, [LauncherKind::Omp, LauncherKind::Antigravity]);
        assert!(launch.tmux);
        assert!(!launch.continue_session);
        assert_eq!(launch.host.as_deref(), Some("host-a"));
        assert!(launch.worktree);
        assert!(launch.no_attach);

        let repeated = Cli::try_parse_from(["al", "launch", "pilo", "pi", "--tmux"]).unwrap();
        let Some(Command::Launch(repeated)) = repeated.command else {
            panic!("expected launch command");
        };
        assert_eq!(repeated.tools, [LauncherKind::Pi, LauncherKind::Pi]);

        let continued = Cli::try_parse_from(["al", "launch", "colo", "--continue"]).unwrap();
        let Some(Command::Launch(continued)) = continued.command else {
            panic!("expected launch command");
        };
        assert_eq!(continued.tools, [LauncherKind::Codex]);
        assert!(continued.continue_session);
        assert!(!continued.tmux);

        assert!(Cli::try_parse_from(["al", "launch"]).is_err());
        assert!(Cli::try_parse_from(["al", "launch", "not-a-tool"]).is_err());
        assert!(Cli::try_parse_from(["al", "launch", "omp", "--no-attach"]).is_err());
        assert!(Cli::try_parse_from(["al", "launch", "omp", "--host", " "]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn raw_launcher_tail_preserves_non_utf8_argv() {
        use std::os::unix::ffi::OsStringExt;

        let raw = OsString::from_vec(vec![b'a', 0xff, b'z']);
        let parsed =
            Cli::try_parse_from([OsString::from("al"), OsString::from("pilo"), raw.clone()])
                .unwrap();
        let Some(Command::Pilo(tail)) = parsed.command else {
            panic!("expected pilo command");
        };
        assert_eq!(tail.argv, [raw]);
    }
}

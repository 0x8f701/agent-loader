//! Launch fresh or continuing coding agents without replacing existing sessions.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::launcher::{self, CommandSpec, LaunchPlan, LauncherKind};
use crate::tmux::NamedWindow;

pub(crate) struct LaunchOptions {
    pub tools: Vec<LauncherKind>,
    pub continue_session: bool,
    pub host: Option<String>,
    pub worktree: bool,
    pub tmux: bool,
    pub no_attach: bool,
    pub model: Option<String>,
}

pub(crate) fn run(options: LaunchOptions) -> Result<i32> {
    validate(&options)?;
    let cwd = env::current_dir().context("reading launch directory")?;
    if let Some(host) = &options.host {
        return run_remote(&options, host, &cwd);
    }
    let home = env::var_os("HOME").or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from).context("locating home directory for launch")?;
    let root = if options.worktree { Some(repo_root(&cwd)?) } else { None };
    let mut windows = Vec::with_capacity(options.tools.len());
    let mut failed = false;
    let mut counts = Vec::new();
    for &tool in &options.tools {
        let total = options.tools.iter().filter(|&&item| item == tool).count();
        let name = window_name(tool, total, &mut counts);
        let prepared = (|| -> Result<NamedWindow> {
            let workdir = match &root {
                Some(root) => create_worktree(root, &cwd, &name)?,
                None => cwd.clone(),
            };
            if let Err(error) = ensure_workspace_trusted(tool, &workdir, &home) {
                eprintln!(
                    "al launch: warning: could not pre-trust {} for {}: {error:#}",
                    workdir.display(),
                    tool.as_str()
                );
            }
            let (spec, fallback) = commands(
                tool,
                options.continue_session,
                options.model.as_deref(),
                &home,
                &workdir,
            )?;
            Ok(NamedWindow { name: name.clone(), spec, fallback })
        })();
        match prepared {
            Ok(window) => windows.push(window),
            Err(error) => {
                failed = true;
                eprintln!("al launch: {name} could not be prepared: {error:#}");
            }
        }
    }
    if windows.is_empty() {
        return Ok(1);
    }
    let status = if options.tmux {
        let session = launcher::tmux_session_name("al-launch", root.as_deref(), &cwd);
        crate::tmux::run_batch_windows(&session, &windows, !options.no_attach)?
    } else {
        let window = windows.remove(0);
        let plan = match window.fallback {
            Some(fallback) => LaunchPlan::Fallback { primary: window.spec, fallback },
            None => LaunchPlan::Command(window.spec),
        };
        launcher::execute_plan(&plan)?
    };
    Ok(if failed && status == 0 { 1 } else { status })
}

fn validate(options: &LaunchOptions) -> Result<()> {
    if options.tools.is_empty() {
        bail!("al launch: at least one tool is required");
    }
    if options.continue_session {
        for (index, tool) in options.tools.iter().enumerate() {
            if !crate::capabilities::descriptor(*tool).supports_continue {
                bail!("al launch: --continue is unsupported for {}", tool.as_str());
            }
            if options.tools[..index].contains(tool) {
                bail!("al launch: --continue cannot repeat the same tool ({})", tool.as_str());
            }
        }
    }
    if let Some(model) = options.model.as_deref() {
        validate_model_value(model)?;
        for &tool in &options.tools {
            if crate::capabilities::descriptor(tool).model_flag.is_none() {
                bail!("al launch: --model is unsupported for {}", tool.as_str());
            }
        }
    }
    if options.tools.len() > 1 && !options.tmux {
        bail!("al launch: multiple interactive agents require --tmux");
    }
    if options.no_attach && !options.tmux {
        bail!("al launch: --no-attach requires --tmux");
    }
    if let Some(host) = &options.host {
        if host.is_empty() || host.starts_with('-') || host.chars().any(char::is_whitespace) {
            bail!("al launch: invalid remote host");
        }
    }
    Ok(())
}

fn window_name(tool: LauncherKind, total: usize, counts: &mut Vec<(LauncherKind, usize)>) -> String {
    let count = match counts.iter_mut().find(|(kind, _)| *kind == tool) {
        Some((_, count)) => { *count += 1; *count }
        None => { counts.push((tool, 1)); 1 }
    };
    let argv = crate::new::launch_argv(Some(tool));
    let base = argv[0].to_string_lossy();
    if total <= 1 {
        base.into_owned()
    } else {
        format!("{base}-{count}")
    }
}

fn validate_model_value(model: &str) -> Result<()> {
    let trimmed = model.trim();
    if trimmed.is_empty() || trimmed != model {
        bail!("al launch: --model must not be empty or have surrounding whitespace");
    }
    if model.starts_with('-') {
        bail!("al launch: --model must not start with '-'");
    }
    if model.chars().any(|ch| {
        ch.is_control()
            || ch.is_whitespace()
            || matches!(ch, '\\' | '\u{2028}' | '\u{2029}')
    }) {
        bail!("al launch: --model must not contain whitespace, backslashes, or control characters");
    }
    Ok(())
}

fn append_model_flag(spec: &mut CommandSpec, tool: LauncherKind, model: Option<&str>) {
    let Some(model) = model else {
        return;
    };
    let Some(flag) = crate::capabilities::descriptor(tool).model_flag else {
        return;
    };
    spec.args.push(OsString::from(flag));
    spec.args.push(OsString::from(model));
}

fn set_droid_term(spec: &mut CommandSpec, tool: LauncherKind) {
    if tool == LauncherKind::Droid {
        spec.env_set.retain(|(key, _)| key != "TERM");
        spec.env_set
            .push((OsString::from("TERM"), OsString::from("xterm-256color")));
    }
}

fn commands(
    tool: LauncherKind,
    continuing: bool,
    model: Option<&str>,
    home: &Path,
    cwd: &Path,
) -> Result<(CommandSpec, Option<CommandSpec>)> {
    if continuing {
        return match launcher::build_launcher(tool, &[], home, cwd)? {
            LaunchPlan::Command(mut spec) => {
                spec.cwd = Some(cwd.to_owned());
                set_droid_term(&mut spec, tool);
                append_model_flag(&mut spec, tool, model);
                Ok((spec, None))
            }
            LaunchPlan::Fallback { mut primary, mut fallback } => {
                primary.cwd = Some(cwd.to_owned());
                fallback.cwd = Some(cwd.to_owned());
                set_droid_term(&mut primary, tool);
                set_droid_term(&mut fallback, tool);
                append_model_flag(&mut primary, tool, model);
                append_model_flag(&mut fallback, tool, model);
                Ok((primary, Some(fallback)))
            }
            _ => bail!("al launch: unexpected nonlocal continuation plan"),
        };
    }
    let mut argv = crate::new::launch_argv(Some(tool)).into_iter();
    let program = argv.next().context("missing fresh launcher program")?;
    let mut spec = CommandSpec::new(program, argv.collect());
    spec.cwd = Some(cwd.to_owned());
    if matches!(tool, LauncherKind::Droid | LauncherKind::Codex) {
        spec.env_remove.push(OsString::from("NO_COLOR"));
    }
    set_droid_term(&mut spec, tool);
    append_model_flag(&mut spec, tool, model);
    Ok((spec, None))
}

fn codex_home_override() -> Option<PathBuf> {
    env::var_os("CODEX_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

pub(crate) fn ensure_workspace_trusted(tool: LauncherKind, cwd: &Path, home: &Path) -> Result<()> {
    ensure_workspace_trusted_with(tool, cwd, home, codex_home_override().as_deref())
}

fn ensure_workspace_trusted_with(
    tool: LauncherKind,
    cwd: &Path,
    home: &Path,
    codex_home: Option<&Path>,
) -> Result<()> {
    let canonical = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let cwd_str = canonical
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("workspace path is not valid UTF-8: {}", canonical.display()))?;
    match tool {
        LauncherKind::Antigravity => {
            let path = home.join(".gemini").join("antigravity-cli").join("settings.json");
            ensure_json_array_trust(&path, "trustedWorkspaces", cwd_str)
        }
        LauncherKind::Claude => {
            let path = home.join(".claude.json");
            ensure_claude_trust(&path, cwd_str)
        }
        LauncherKind::Codex => {
            let path = match codex_home {
                Some(dir) => dir.join("config.toml"),
                None => home.join(".codex").join("config.toml"),
            };
            ensure_codex_trust(&path, cwd_str)
        }
        LauncherKind::Droid => {
            let path = home.join(".factory").join("settings.json");
            ensure_droid_trust(&path, cwd_str)
        }
        _ => Ok(()),
    }
}

fn resolve_trust_write_target(path: &Path) -> Result<PathBuf> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => fs::canonicalize(path)
            .with_context(|| format!("resolving symlinked trust config {}", path.display())),
        Ok(meta) if !meta.is_file() => {
            bail!("trust config {} is not a regular file", path.display())
        }
        Ok(_) => Ok(path.to_path_buf()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(path.to_path_buf()),
        Err(err) => Err(err).with_context(|| format!("inspecting trust config {}", path.display())),
    }
}

fn read_trust_json_object(target: &Path) -> Result<serde_json::Map<String, Value>> {
    match fs::read_to_string(target) {
        Ok(raw) => {
            let value: Value = serde_json::from_str(&raw)
                .with_context(|| format!("parsing trust config {}", target.display()))?;
            match value {
                Value::Object(map) => Ok(map),
                _ => bail!("trust config {} is not a JSON object", target.display()),
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(serde_json::Map::new()),
        Err(err) => Err(err).with_context(|| format!("reading trust config {}", target.display())),
    }
}

fn write_trust_target(target: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("creating trust config directory {}", parent.display()))?;
    }
    crate::fs::atomic_write_bytes(target, bytes)
}

fn write_trust_json(target: &Path, map: &serde_json::Map<String, Value>) -> Result<()> {
    let mut bytes = serde_json::to_vec_pretty(&Value::Object(map.clone()))
        .with_context(|| format!("serializing trust config {}", target.display()))?;
    bytes.push(b'\n');
    write_trust_target(target, &bytes)
}

fn ensure_json_array_trust(path: &Path, key: &str, cwd: &str) -> Result<()> {
    let target = resolve_trust_write_target(path)?;
    let mut map = read_trust_json_object(&target)?;
    match map.get_mut(key) {
        Some(Value::Array(items)) => {
            if items.iter().any(|item| item.as_str() == Some(cwd)) {
                return Ok(());
            }
            items.push(Value::String(cwd.to_owned()));
        }
        Some(_) => bail!(
            "trust config {} has non-array field {key:?}",
            target.display()
        ),
        None => {
            map.insert(key.to_owned(), Value::Array(vec![Value::String(cwd.to_owned())]));
        }
    }
    write_trust_json(&target, &map)
}

fn ensure_droid_trust(path: &Path, cwd: &str) -> Result<()> {
    let target = resolve_trust_write_target(path)?;
    let mut map = read_trust_json_object(&target)?;
    let folders = match map
        .entry("trustedFolders".to_owned())
        .or_insert_with(|| Value::Object(serde_json::Map::new()))
    {
        Value::Object(folders) => folders,
        _ => bail!(
            "trust config {} has non-object field \"trustedFolders\"",
            target.display()
        ),
    };
    if folders.contains_key(cwd) {
        return Ok(());
    }
    let timestamp = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let mut entry = serde_json::Map::new();
    entry.insert("trustedAt".to_owned(), Value::String(timestamp));
    folders.insert(cwd.to_owned(), Value::Object(entry));
    write_trust_json(&target, &map)
}

fn ensure_claude_trust(path: &Path, cwd: &str) -> Result<()> {
    let target = resolve_trust_write_target(path)?;
    let mut map = read_trust_json_object(&target)?;
    let projects = match map
        .entry("projects".to_owned())
        .or_insert_with(|| Value::Object(serde_json::Map::new()))
    {
        Value::Object(projects) => projects,
        _ => bail!(
            "trust config {} has non-object field \"projects\"",
            target.display()
        ),
    };
    let project = match projects
        .entry(cwd.to_owned())
        .or_insert_with(|| Value::Object(serde_json::Map::new()))
    {
        Value::Object(project) => project,
        _ => bail!(
            "trust config {} has non-object entry for project {:?}",
            target.display(),
            cwd
        ),
    };
    if project.get("hasTrustDialogAccepted").and_then(Value::as_bool) == Some(true) {
        return Ok(());
    }
    project.insert("hasTrustDialogAccepted".to_owned(), Value::Bool(true));
    write_trust_json(&target, &map)
}

fn escape_toml_basic_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\u{08}' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{0c}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            ch if (ch as u32) < 0x20 || ch == '\u{7f}' => {
                out.push_str(&format!("\\u{:04x}", ch as u32));
            }
            ch => out.push(ch),
        }
    }
    out
}

fn strip_toml_inline_comment(value: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (idx, ch) in value.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }
        match ch {
            '"' => in_double = true,
            '\'' => in_single = true,
            '#' => return &value[..idx],
            _ => {}
        }
    }
    value
}

fn ensure_codex_trust(path: &Path, cwd: &str) -> Result<()> {
    let target = resolve_trust_write_target(path)?;
    let existing = match fs::read_to_string(&target) {
        Ok(content) => content,
        Err(err) if err.kind() == io::ErrorKind::NotFound => String::new(),
        Err(err) => {
            return Err(err).with_context(|| format!("reading trust config {}", target.display()));
        }
    };
    let header = format!("[projects.\"{}\"]", escape_toml_basic_string(cwd));
    let mut lines: Vec<String> = existing.lines().map(str::to_owned).collect();
    let had_trailing_newline = existing.ends_with('\n');
    let mut section_idx: Option<usize> = None;
    let mut trust_line_idx: Option<usize> = None;
    let mut in_section = false;

    for (idx, line) in lines.iter().enumerate() {
        let trimmed = strip_toml_inline_comment(line).trim();
        if trimmed == header {
            section_idx = Some(idx);
            in_section = true;
            continue;
        }
        if in_section {
            if trimmed.starts_with('[') {
                break;
            }
            if let Some((key, raw_val)) = trimmed.split_once('=') {
                if key.trim() == "trust_level" {
                    let val = raw_val.trim();
                    if val == "\"trusted\"" || val == "'trusted'" {
                        return Ok(());
                    }
                    trust_line_idx = Some(idx);
                    break;
                }
            }
        }
    }

    let updated = match (section_idx, trust_line_idx) {
        (Some(_), Some(line_idx)) => {
            lines[line_idx] = "trust_level = \"trusted\"".to_owned();
            let mut out = lines.join("\n");
            if had_trailing_newline || !out.is_empty() {
                out.push('\n');
            }
            out
        }
        (Some(hdr_idx), None) => {
            lines.insert(hdr_idx + 1, "trust_level = \"trusted\"".to_owned());
            let mut out = lines.join("\n");
            if had_trailing_newline || !out.is_empty() {
                out.push('\n');
            }
            out
        }
        (None, _) => {
            let mut out = existing;
            if !out.is_empty() {
                if !out.ends_with('\n') {
                    out.push('\n');
                }
                out.push('\n');
            }
            out.push_str(&header);
            out.push_str("\ntrust_level = \"trusted\"\n");
            out
        }
    };
    write_trust_target(&target, updated.as_bytes())
}

fn repo_root(cwd: &Path) -> Result<PathBuf> {
    let output = Command::new("git").args(["rev-parse", "--show-toplevel"])
        .current_dir(cwd).output().context("locating launch repository")?;
    if !output.status.success() {
        bail!("al launch: this option requires a git repository");
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        let mut bytes = output.stdout;
        if bytes.last() == Some(&b'\n') { bytes.pop(); }
        Ok(PathBuf::from(OsString::from_vec(bytes)))
    }
    #[cfg(not(unix))]
    {
        Ok(PathBuf::from(String::from_utf8(output.stdout)?.trim_end_matches(['\r', '\n'])))
    }
}

fn create_worktree(root: &Path, cwd: &Path, name: &str) -> Result<PathBuf> {
    let parent = root.parent().context("repository has no parent directory")?;
    let repository = root.file_name().context("repository has no directory name")?;
    let mut prefix = OsString::from(repository);
    prefix.push(format!("-al-{name}-"));
    let directory = tempfile::Builder::new().prefix(&prefix).tempdir_in(parent)
        .context("reserving unique worktree directory")?.keep();
    let status = Command::new("git").current_dir(root)
        .args(["worktree", "add", "--detach", "--"]).arg(&directory).arg("HEAD")
        .status().context("creating launch worktree")?;
    if !status.success() {
        bail!("git worktree add failed (exit {}); reserved directory retained", status.code().unwrap_or(1));
    }
    let relative = cwd.strip_prefix(root).context("launch directory is outside repository")?;
    let workdir = directory.join(relative);
    if !workdir.is_dir() {
        bail!("current subdirectory is absent in the new worktree; worktree retained");
    }
    Ok(workdir)
}

fn remote_argv(options: &LaunchOptions) -> Vec<&str> {
    let mut argv = vec!["al", "launch"];
    argv.extend(options.tools.iter().map(|tool| tool.as_str()));
    if options.continue_session { argv.push("--continue"); }
    if options.worktree { argv.push("--worktree"); }
    if options.tmux { argv.push("--tmux"); }
    if options.no_attach { argv.push("--no-attach"); }
    if let Some(model) = options.model.as_deref() {
        argv.push("--model");
        argv.push(model);
    }
    argv
}

fn run_remote(options: &LaunchOptions, host: &str, cwd: &Path) -> Result<i32> {
    let root = repo_root(cwd)?;
    let user = env::var_os("USER").unwrap_or_default();
    let mapped = launcher::remote_path(&root, &user, cfg!(target_os = "macos"))?;
    let workdir = remote_workdir(&root, cwd, &mapped)?;
    let workdir = workdir.to_str().context("remote launch directory is not UTF-8")?;
    let inner = remote_inner(options, workdir);
    let argv = crate::remote::shell_argv(host, &["fish", "-lic", &inner], !options.no_attach);
    let status = Command::new(&argv[0]).args(&argv[1..]).status()
        .context("running remote al launch")?;
    Ok(status.code().unwrap_or(1))
}

fn remote_workdir(root: &Path, cwd: &Path, mapped_root: &Path) -> Result<PathBuf> {
    let relative = cwd.strip_prefix(root).context("launch directory is outside repository")?;
    Ok(mapped_root.join(relative))
}

fn remote_inner(options: &LaunchOptions, workdir: &str) -> String {
    format!("cd -- {}; and exec {}", crate::new::posix_quote(workdir),
        remote_argv(options).iter().map(|arg| crate::new::posix_quote(arg))
            .collect::<Vec<_>>().join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(tools: Vec<LauncherKind>) -> LaunchOptions {
        LaunchOptions { tools, continue_session: false, host: None, worktree: false,
            tmux: true, no_attach: true, model: None }
    }

    #[test]
    fn continuation_preserves_fallback_and_sets_both_workdirs() {
        let cwd = Path::new("fixture-project");
        let (primary, fallback) = commands(LauncherKind::Claude, true, None, Path::new("fixture-home"), cwd).unwrap();
        assert!(primary.args.iter().any(|arg| arg == "-c"));
        let fallback = fallback.unwrap();
        assert!(!fallback.args.iter().any(|arg| arg == "-c"));
        assert_eq!(primary.cwd.as_deref(), Some(cwd));
        assert_eq!(fallback.cwd.as_deref(), Some(cwd));
    }

    #[test]
    fn model_flag_appends_to_supported_tools_and_rejects_unsupported() {
        let (primary, fallback) = commands(
            LauncherKind::Claude,
            true,
            Some("opus"),
            Path::new("fixture-home"),
            Path::new("fixture-project"),
        )
        .unwrap();
        assert!(primary.args.ends_with(&[OsString::from("--model"), OsString::from("opus")]));
        assert!(fallback.unwrap().args.ends_with(&[OsString::from("--model"), OsString::from("opus")]));

        let mut droid_opts = options(vec![LauncherKind::Droid]);
        droid_opts.model = Some("gpt-5".to_owned());
        assert!(validate(&droid_opts).unwrap_err().to_string().contains("--model is unsupported"));

        let mut web_opts = options(vec![LauncherKind::OpenCodeWeb]);
        web_opts.continue_session = true;
        assert!(validate(&web_opts).unwrap_err().to_string().contains("--continue is unsupported"));
    }

    #[test]
    fn continuing_duplicate_tools_is_rejected_before_launch() {
        let mut options = options(vec![LauncherKind::Claude, LauncherKind::Claude]);
        assert!(validate(&options).is_ok());
        options.continue_session = true;
        assert!(validate(&options).unwrap_err().to_string().contains("cannot repeat"));
    }

    #[test]
    fn repeated_tools_receive_stable_numbered_windows() {
        let mut counts = Vec::new();
        assert_eq!(window_name(LauncherKind::Claude, 2, &mut counts), "claude-1");
        assert_eq!(window_name(LauncherKind::Pi, 1, &mut counts), "pi");
        assert_eq!(window_name(LauncherKind::Claude, 2, &mut counts), "claude-2");
    }

    #[test]
    fn fresh_commands_reuse_new_arguments_without_resume() {
        for tool in [LauncherKind::Claude, LauncherKind::Codex, LauncherKind::Omp,
            LauncherKind::Pi, LauncherKind::Rpi, LauncherKind::Droid, LauncherKind::Grok,
            LauncherKind::Agent, LauncherKind::Antigravity, LauncherKind::OpenCode] {
            let (spec, fallback) = commands(tool, false, None, Path::new("fixture-home"), Path::new("fixture-project")).unwrap();
            let expected = crate::new::launch_argv(Some(tool));
            assert_eq!(spec.program, expected[0]);
            assert_eq!(spec.args, expected[1..]);
            if tool == LauncherKind::Droid {
                assert!(spec
                    .env_set
                    .contains(&(OsString::from("TERM"), OsString::from("xterm-256color"))));
            }
            assert!(fallback.is_none());
        }
    }

    #[test]
    fn remote_arguments_preserve_repetition_and_flags_without_recursing_host() {
        let mut options = options(vec![LauncherKind::Pi, LauncherKind::Pi]);
        options.host = Some("fixture-host".into());
        options.worktree = true;
        assert_eq!(remote_argv(&options), ["al", "launch", "pilo", "pilo", "--worktree", "--tmux", "--no-attach"]);
    }

    #[test]
    fn remote_workdir_preserves_repository_relative_suffix() {
        let root = Path::new("fixture-local/project");
        let mapped = Path::new("fixture-remote/project");
        assert_eq!(remote_workdir(root, root, mapped).unwrap(), mapped);
        assert_eq!(remote_workdir(root, &root.join("src/nested"), mapped).unwrap(), mapped.join("src/nested"));
        assert!(remote_workdir(root, Path::new("fixture-local/other"), mapped).is_err());
    }

    #[test]
    fn remote_shell_words_keep_nested_cwd_distinct_for_ssh_and_mosh() {
        use crate::remote::{RemoteTool, shell_argv_with};
        let options = options(vec![LauncherKind::Pi]);
        let inner = remote_inner(&options, "fixture project/it's $(literal)");
        assert!(inner.starts_with("cd -- 'fixture project/it'\\''s $(literal)'; and exec "));
        let words = ["fish", "-lic", inner.as_str()];
        let mosh = shell_argv_with(RemoteTool::Mosh, "fixture-host", &words, false);
        assert_eq!(&mosh[3..], &["fish", "-lic", inner.as_str()]);
        let ssh = shell_argv_with(RemoteTool::Ssh, "fixture-host", &words, false);
        assert_eq!(&ssh[ssh.len() - 3..], &[
            crate::new::posix_quote("fish"), crate::new::posix_quote("-lic"),
            crate::new::posix_quote(&inner),
        ]);
    }

    #[test]
    fn multiple_agents_and_detachment_require_tmux() {
        let mut options = options(vec![LauncherKind::Pi, LauncherKind::Claude]);
        options.tmux = false;
        assert!(validate(&options).is_err());
        options.tools.pop();
        assert!(validate(&options).is_err());
        options.no_attach = false;
        assert!(validate(&options).is_ok());
    }

    #[test]
    fn ensure_workspace_trusted_creates_merges_and_stays_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let codex_home = dir.path().join("custom-codex");
        let ws = dir.path().join("workspace with \"quote\"");
        fs::create_dir_all(&ws).unwrap();
        let ws_canon = fs::canonicalize(&ws).unwrap();
        let ws_str = ws_canon.to_str().unwrap();

        ensure_workspace_trusted_with(LauncherKind::Antigravity, &ws, &home, None).unwrap();
        ensure_workspace_trusted_with(LauncherKind::Antigravity, &ws, &home, None).unwrap();
        let agy_path = home.join(".gemini/antigravity-cli/settings.json");
        let agy: Value = serde_json::from_str(&fs::read_to_string(&agy_path).unwrap()).unwrap();
        assert_eq!(agy["trustedWorkspaces"], serde_json::json!([ws_str]));

        let claude_path = home.join(".claude.json");
        fs::create_dir_all(&home).unwrap();
        fs::write(
            &claude_path,
            serde_json::json!({
                "theme": "dark",
                "projects": {
                    ws_str: { "allowedTools": ["Read"] },
                    "other": { "hasTrustDialogAccepted": false }
                }
            })
            .to_string(),
        )
        .unwrap();
        ensure_workspace_trusted_with(LauncherKind::Claude, &ws, &home, None).unwrap();
        ensure_workspace_trusted_with(LauncherKind::Claude, &ws, &home, None).unwrap();
        let claude: Value = serde_json::from_str(&fs::read_to_string(&claude_path).unwrap()).unwrap();
        assert_eq!(claude["theme"], "dark");
        assert_eq!(claude["projects"][ws_str]["hasTrustDialogAccepted"], true);
        assert_eq!(claude["projects"][ws_str]["allowedTools"], serde_json::json!(["Read"]));
        assert_eq!(claude["projects"]["other"]["hasTrustDialogAccepted"], false);

        let codex_path = codex_home.join("config.toml");
        fs::create_dir_all(&codex_home).unwrap();
        let escaped = escape_toml_basic_string(ws_str);
        fs::write(
            &codex_path,
            format!("model = \"gpt-6.2-sol\"\n\n[projects.\"{escaped}\"]\ntrust_level = \"untrusted\"\n"),
        )
        .unwrap();
        ensure_workspace_trusted_with(LauncherKind::Codex, &ws, &home, Some(&codex_home)).unwrap();
        let after_update = fs::read_to_string(&codex_path).unwrap();
        assert!(after_update.contains("model = \"gpt-6.2-sol\""));
        assert!(after_update.contains(&format!("[projects.\"{escaped}\"]\ntrust_level = \"trusted\"")));
        ensure_workspace_trusted_with(LauncherKind::Codex, &ws, &home, Some(&codex_home)).unwrap();
        assert_eq!(fs::read_to_string(&codex_path).unwrap(), after_update);

        let ws2 = dir.path().join("second-ws");
        fs::create_dir_all(&ws2).unwrap();
        let ws2_canon = fs::canonicalize(&ws2).unwrap();
        let ws2_str = ws2_canon.to_str().unwrap();
        ensure_workspace_trusted_with(LauncherKind::Codex, &ws2, &home, Some(&codex_home)).unwrap();
        let after_append = fs::read_to_string(&codex_path).unwrap();
        assert!(after_append.contains(&format!("[projects.\"{}\"]\ntrust_level = \"trusted\"", escape_toml_basic_string(ws2_str))));
        assert!(after_append.contains(&format!("[projects.\"{escaped}\"]\ntrust_level = \"trusted\"")));

        let factory_path = home.join(".factory/settings.json");
        fs::create_dir_all(factory_path.parent().unwrap()).unwrap();
        fs::write(
            &factory_path,
            r#"{"customModels":[],"trustedFolders":{"existing":{"trustedAt":"2026-01-01T00:00:00.000Z"}}}"#,
        )
        .unwrap();
        ensure_workspace_trusted_with(LauncherKind::Droid, &ws, &home, None).unwrap();
        let after_factory = fs::read_to_string(&factory_path).unwrap();
        let factory: Value = serde_json::from_str(&after_factory).unwrap();
        assert_eq!(factory["customModels"], serde_json::json!([]));
        assert_eq!(
            factory["trustedFolders"]["existing"]["trustedAt"],
            "2026-01-01T00:00:00.000Z"
        );
        let ts = factory["trustedFolders"][ws_str]["trustedAt"]
            .as_str()
            .expect("trustedAt string");
        assert!(ts.ends_with('Z') && ts.contains('T'));
        ensure_workspace_trusted_with(LauncherKind::Droid, &ws, &home, None).unwrap();
        assert_eq!(fs::read_to_string(&factory_path).unwrap(), after_factory);
    }

    #[cfg(unix)]
    #[test]
    fn ensure_workspace_trusted_preserves_symlinks_and_rejects_corrupt_json() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let dotfiles = dir.path().join("dotfiles");
        let ws = dir.path().join("proj");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&dotfiles).unwrap();
        fs::create_dir_all(&ws).unwrap();
        let ws_canon = fs::canonicalize(&ws).unwrap();
        let ws_str = ws_canon.to_str().unwrap();

        let real_factory = dotfiles.join("factory-settings.json");
        fs::write(&real_factory, r#"{"keep":1}"#).unwrap();
        let link_dir = home.join(".factory");
        fs::create_dir_all(&link_dir).unwrap();
        let link_path = link_dir.join("settings.json");
        std::os::unix::fs::symlink(&real_factory, &link_path).unwrap();

        ensure_workspace_trusted_with(LauncherKind::Droid, &ws, &home, None).unwrap();
        assert!(fs::symlink_metadata(&link_path).unwrap().file_type().is_symlink());
        let parsed: Value = serde_json::from_str(&fs::read_to_string(&real_factory).unwrap()).unwrap();
        assert_eq!(parsed["keep"], 1);
        let ts = parsed["trustedFolders"][ws_str]["trustedAt"]
            .as_str()
            .expect("trustedAt string");
        assert!(ts.ends_with('Z') && ts.contains('T'));

        let corrupt_agy = home.join(".gemini/antigravity-cli/settings.json");
        fs::create_dir_all(corrupt_agy.parent().unwrap()).unwrap();
        fs::write(&corrupt_agy, "{not valid json").unwrap();
        assert!(ensure_workspace_trusted_with(LauncherKind::Antigravity, &ws, &home, None).is_err());
        assert_eq!(fs::read_to_string(&corrupt_agy).unwrap(), "{not valid json");
    }
}

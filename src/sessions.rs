//! Local session roots, discovery, catalog queries, and resolution.
//!
//! This module deliberately stops at the local filesystem boundary. It discovers
//! native session files, delegates parsing to the format adapters, and turns
//! successfully parsed sessions into rows suitable for list/search workflows.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, Metadata};
use std::io;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::{Local, TimeZone};
use walkdir::WalkDir;

use crate::domain::{Session, SessionRow, SourceTool, is_canonical_uuid};
use crate::formats::{agent, antigravity, claude, codex, droid, dsh, grok, omp, opencode, pi};
use crate::fs::{is_agent_store, is_grok_summary, is_tree_top_level_session, path_under_root};

pub const DEFAULT_RECENT_COUNT: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRoot {
    pub tool: SourceTool,
    pub path: PathBuf,
    pub pattern: &'static str,
}

#[derive(Debug, Clone)]
pub struct Catalog {
    sessions_home: PathBuf,
    user_home: PathBuf,
    /// XDG-style OpenCode data root holding `opencode*.db` stores.
    opencode_root: PathBuf,
    /// `OPENCODE_DB` override: `Some(stores)` replaces root enumeration
    /// entirely; `Some([])` (for example `:memory:`) means no local store.
    opencode_stores: Option<Vec<PathBuf>>,
    /// DeepSeek Harness (`dsh`) session root (`$DSH_HOME/sessions`, default `~/.dsh/sessions`).
    dsh_root: PathBuf,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListOptions {
    pub count: Option<usize>,
    pub show_all: bool,
    pub dedupe: bool,
    /// Include workflow/subagent child sessions. Default hides them.
    pub include_children: bool,
    /// Include sessions whose cwd is a generated temporary directory.
    /// Default hides them. Independent of `include_children`.
    pub include_temporary: bool,
    /// An empty list selects every source. Repeated values are harmless.
    pub tools: Vec<SourceTool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchOptions {
    pub dedupe: bool,
    /// Include workflow/subagent child sessions. Default hides them.
    pub include_children: bool,
    /// Include sessions whose cwd is a generated temporary directory.
    /// Default hides them. Independent of `include_children`.
    pub include_temporary: bool,
    /// An empty list selects every source. Repeated values are harmless.
    pub tools: Vec<SourceTool>,
}

impl Catalog {
    /// Build a local catalog rooted at `home`.
    ///
    /// This is the hermetic entry point for callers and tests. In normal CLI
    /// operation, use `from_env` so `SESSIONS_HOME` can override `HOME`.
    pub fn new(home: impl Into<PathBuf>) -> Self {
        let home = home.into();
        Self::with_homes(home.clone(), home)
    }

    pub fn from_env() -> Result<Self> {
        let sessions_home = env::var_os("SESSIONS_HOME");
        let mut catalog = Self::from_environment(
            sessions_home.clone(),
            env::var_os("HOME"),
            user_home_fallback(),
            env::var_os("XDG_DATA_HOME"),
            env::var_os("OPENCODE_DB"),
        )?;
        if nonempty_os_path(sessions_home).is_none() {
            catalog.apply_dsh_home(env::var_os("DSH_HOME"));
        }
        Ok(catalog)
    }

    fn apply_dsh_home(&mut self, dsh_home: Option<OsString>) {
        let Some(value) = dsh_home else {
            return;
        };
        if value
            .to_str()
            .is_some_and(|text| text.trim().is_empty())
            || value.is_empty()
        {
            return;
        }
        let expanded = expand_tilde(Path::new(&value), &self.user_home);
        self.dsh_root = make_absolute(expanded).join("sessions");
    }

    pub fn with_homes(sessions_home: impl Into<PathBuf>, user_home: impl Into<PathBuf>) -> Self {
        let user_home = make_absolute(user_home.into());
        let sessions_home = expand_tilde(&sessions_home.into(), &user_home);
        let sessions_home = make_absolute(sessions_home);
        Self {
            sessions_home: sessions_home.clone(),
            user_home,
            opencode_root: sessions_home.join(".local/share/opencode"),
            opencode_stores: None,
            dsh_root: sessions_home.join(".dsh/sessions"),
        }
    }

    fn from_environment(
        sessions_home: Option<OsString>,
        home: Option<OsString>,
        home_fallback: Option<OsString>,
        xdg_data_home: Option<OsString>,
        opencode_db: Option<OsString>,
    ) -> Result<Self> {
        let home = nonempty_os_path(home)
            .or_else(|| nonempty_os_path(home_fallback))
            .ok_or_else(|| anyhow::anyhow!(missing_user_home_message()))?;
        // `SESSIONS_HOME` is hermetic: a real `XDG_DATA_HOME`/`OPENCODE_DB`
        // environment must not leak into it, so those overrides are ignored.
        match nonempty_os_path(sessions_home) {
            Some(sessions_home) => Ok(Self::with_homes(sessions_home, home)),
            None => {
                let mut catalog = Self::with_homes(home.clone(), home);
                if let Some(data_home) = nonempty_os_path(xdg_data_home) {
                    catalog.opencode_root =
                        make_absolute(expand_tilde(&data_home, &catalog.user_home))
                            .join("opencode");
                }
                catalog.opencode_stores = match opencode_db.as_deref() {
                    None => None,
                    Some(value) if value == OsStr::new(":memory:") => Some(Vec::new()),
                    Some(value) => {
                        let path = expand_tilde(Path::new(value), &catalog.user_home);
                        let path = if path.is_absolute() {
                            path
                        } else {
                            catalog.opencode_root.join(path)
                        };
                        Some(vec![path])
                    }
                };
                Ok(catalog)
            }
        }
    }

    pub fn sessions_home(&self) -> &Path {
        &self.sessions_home
    }

    pub fn user_home(&self) -> &Path {
        &self.user_home
    }

    pub fn absolute_path(&self, path: impl AsRef<Path>) -> PathBuf {
        make_absolute(expand_tilde(path.as_ref(), &self.user_home))
    }

    /// Physical store an OpenCode native import should target.
    ///
    /// An explicit `OPENCODE_DB` override wins; otherwise the released-channel
    /// `opencode.db` inside this catalog's data root (channel variants are
    /// discovery inputs, never emission targets). Errors when the override
    /// resolved to `:memory:` — an in-memory store has no filesystem target.
    pub fn opencode_database(&self) -> Result<PathBuf> {
        match &self.opencode_stores {
            Some(stores) => stores
                .first()
                .cloned()
                .context("OpenCode store is :memory:; no filesystem database target"),
            None => Ok(self.opencode_root.join("opencode.db")),
        }
    }

    pub fn root_for_tool(&self, tool: SourceTool) -> SessionRoot {
        let (relative, pattern) = root_spec(tool);
        let path = if tool == SourceTool::Dsh {
            self.dsh_root.clone()
        } else {
            self.sessions_home.join(relative)
        };
        SessionRoot {
            tool,
            path,
            pattern,
        }
    }

    pub fn roots(&self) -> Vec<SessionRoot> {
        SourceTool::ALL
            .into_iter()
            .map(|tool| self.root_for_tool(tool))
            .collect()
    }

    /// Discover valid native session files for one source.
    ///
    /// Missing roots and unreadable entries are isolated. Pi/OMP and Grok use
    /// the exact-depth validators in `fs`; every source rejects symlinks,
    /// special files, escapes, and rsync partial state.
    pub fn discover(&self, tool: SourceTool) -> Vec<PathBuf> {
        if tool == SourceTool::OpenCode {
            return self.discover_opencode();
        }
        let root = self.root_for_tool(tool);
        let mut paths = Vec::new();
        if !root.path.is_dir() {
            return paths;
        }

        for entry in WalkDir::new(&root.path).follow_links(false) {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    log::debug!(
                        "skip {} session discovery under {}: {error}",
                        tool,
                        root.path.display()
                    );
                    continue;
                }
            };
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            if !matches_pattern(tool, path) || contains_rsync_partial(path, &root.path) {
                continue;
            }
            if !self.is_session_path(tool, path) {
                continue;
            }
            paths.push(path.to_path_buf());
        }
        if tool == SourceTool::Dsh {
            return dsh::select_highest_generations(paths);
        }
        paths.sort();
        paths
    }

    /// Enumerate OpenCode session references: one virtual
    /// `database/<session-id>` per row across the catalog's physical stores.
    ///
    /// The data root is scanned only for the two real store shapes —
    /// `opencode.db` and `opencode-<channel>.db` regular non-symlink files
    /// directly inside it (never an arbitrary user directory). An explicit
    /// `OPENCODE_DB` override list replaces enumeration; `:memory:` already
    /// resolved to an empty list. Stores that fail the adapter's read-only
    /// schema validation are isolated, like corrupt files for other tools.
    fn discover_opencode(&self) -> Vec<PathBuf> {
        let mut refs = Vec::new();
        for database in self.opencode_databases() {
            match opencode::discover(&database) {
                Ok(database_refs) => refs.extend(database_refs),
                Err(error) => {
                    log::debug!(
                        "skip OpenCode store {}: {}",
                        database.display(),
                        error.root_cause()
                    );
                }
            }
        }
        refs.sort();
        refs
    }

    /// Physical OpenCode stores visible to this catalog.
    fn opencode_databases(&self) -> Vec<PathBuf> {
        if let Some(stores) = &self.opencode_stores {
            return stores.clone();
        }
        let mut databases = Vec::new();
        let entries = match fs::read_dir(&self.opencode_root) {
            Ok(entries) => entries,
            Err(_) => return databases,
        };
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_file())
                && is_opencode_database_name(&entry.file_name())
            {
                databases.push(entry.path());
            }
        }
        databases.sort();
        databases
    }

    /// Whether `store` is a physical store this catalog enumerates.
    fn is_opencode_store(&self, store: &Path) -> bool {
        match &self.opencode_stores {
            // Explicit overrides are user-pinned; the adapter re-validates the
            // store on every discovery/parse before opening it read-only.
            Some(stores) => stores.iter().any(|path| path == store),
            None => {
                store.parent() == Some(self.opencode_root.as_path())
                    && store.file_name().is_some_and(is_opencode_database_name)
                    && path_under_root(store, &self.opencode_root)
                    && std::fs::symlink_metadata(store)
                        .is_ok_and(|metadata| metadata.is_file() && !metadata.file_type().is_symlink())
            }
        }
    }

    /// Resolve an OpenCode selector before any filesystem `is_file` check:
    /// a virtual `database/<session-id>` reference, a bare physical store,
    /// or a managed export file. Returns `None` when the input is not an
    /// OpenCode-shaped selector.
    fn resolve_opencode_reference(&self, candidate: &Path) -> Option<Result<PathBuf>> {
        if self.is_opencode_store(candidate) {
            return Some(Err(anyhow::anyhow!(
                "an OpenCode database is not a session: {}\n\
                 pass a session id or a <database>/<session-id> reference such as {}",
                candidate.display(),
                candidate.join("<session-id>").display()
            )));
        }
        if candidate
            .parent()
            .is_some_and(|parent| self.is_opencode_store(parent))
        {
            let (database, reference) = match opencode::native_reference(candidate) {
                Ok(Some((database, _))) => (database, candidate.to_path_buf()),
                Ok(None) => {
                    return Some(Err(anyhow::anyhow!(
                        "invalid OpenCode session reference: {}",
                        candidate.display()
                    )));
                }
                Err(error) => return Some(Err(error)),
            };
            match opencode::discover(&database) {
                Ok(refs) if refs.contains(&reference) => return Some(Ok(reference)),
                Ok(_) => {}
                Err(error) => {
                    return Some(Err(error.context(format!(
                        "reading OpenCode store {}",
                        database.display()
                    ))));
                }
            }
            let session_id = candidate.file_name().map(OsStr::to_string_lossy);
            return Some(Err(anyhow::anyhow!(
                "session not found for opencode: {}",
                session_id.unwrap_or_default()
            )));
        }
        None
    }

    /// `is_session_path` for OpenCode: a validated virtual reference
    /// whose parent is an enumerated store, or an explicit `.json` regular
    /// non-symlink file that structurally parses as an official export.
    /// Explicit exports may live anywhere — managed `al-exports` files too —
    /// so this check runs before the generic root-containment rule.
    fn is_opencode_session_path(&self, path: &Path) -> bool {
        if path
            .parent()
            .is_some_and(|parent| self.is_opencode_store(parent))
            && matches!(opencode::native_reference(path), Ok(Some(_)))
        {
            return true;
        }
        path.extension() == Some(OsStr::new("json"))
            && std::fs::symlink_metadata(path)
                .is_ok_and(|metadata| metadata.is_file() && !metadata.file_type().is_symlink())
            && opencode::is_export(path)
    }

    pub fn is_session_path(&self, tool: SourceTool, path: &Path) -> bool {
        if tool == SourceTool::OpenCode {
            // Virtual refs never exist on disk and explicit exports may live
            // outside the data root, so this runs before the root gate.
            return self.is_opencode_session_path(path);
        }
        let root = self.root_for_tool(tool).path;
        if contains_rsync_partial(path, &root) || !path_under_root(path, &root) {
            return false;
        }
        match tool {
            SourceTool::Pi | SourceTool::Rpi | SourceTool::Omp => {
                is_tree_top_level_session(path, &root)
            }
            SourceTool::Grok => is_grok_summary(path, &root),
            SourceTool::Agent => is_agent_store(path, &root),
            SourceTool::Antigravity => is_antigravity_conversation(path, &root),
            SourceTool::Dsh => dsh::is_dsh_session_path(path, &root),
            SourceTool::Droid | SourceTool::Codex | SourceTool::Claude => true,
            SourceTool::OpenCode => unreachable!(),
        }
    }

    pub fn parse(&self, tool: SourceTool, path: &Path) -> Result<Session> {
        let mut session = match tool {
            SourceTool::Pi | SourceTool::Rpi => pi::parse(path),
            SourceTool::Omp => omp::parse(path),
            SourceTool::Droid => droid::parse(path),
            SourceTool::Codex => codex::parse(path),
            SourceTool::Claude => claude::parse(path),
            SourceTool::Grok => grok::parse(path, &self.root_for_tool(SourceTool::Grok).path),
            SourceTool::Agent => agent::parse(path),
            SourceTool::Antigravity => antigravity::parse(path),
            SourceTool::OpenCode => opencode::parse(path),
            SourceTool::Dsh => dsh::parse(path),
        }
        .with_context(|| format!("parsing {tool} session {}", path.display()))?;
        session.tool = tool;
        session.path = path.to_path_buf();
        Ok(session)
    }

    /// Scan selected tools and return newest-first rows.
    ///
    /// A malformed, unreadable, or concurrently removed file only removes that
    /// file from the result; the remaining catalog is still returned.
    pub fn scan(&self, tools: &[SourceTool]) -> Vec<SessionRow> {
        self.scan_matching(tools, |_| true)
    }

    pub fn list(&self, options: &ListOptions) -> Vec<SessionRow> {
        let include_children = options.include_children;
        let include_temporary = options.include_temporary;
        let rows = self.scan_matching(&options.tools, |session| {
            (include_children || !session.is_catalog_child())
                && (include_temporary || !session.is_catalog_temporary())
        });
        select_rows(rows, options.count, options.show_all, options.dedupe)
    }

    pub fn search(&self, query: &str, options: &SearchOptions) -> Result<Vec<SessionRow>> {
        if query.trim().is_empty() {
            bail!("search query must not be empty");
        }
        let needle = query.to_lowercase();
        let include_children = options.include_children;
        let include_temporary = options.include_temporary;
        let rows = self.scan_matching(&options.tools, |session| {
            (include_children || !session.is_catalog_child())
                && (include_temporary || !session.is_catalog_temporary())
                && session
                    .messages
                    .iter()
                    .any(|message| message.text.to_lowercase().contains(&needle))
        });
        Ok(if options.dedupe {
            dedupe_rows(&rows)
        } else {
            rows
        })
    }

    pub fn resolve_path_for_tool(
        &self,
        tool: SourceTool,
        input: impl AsRef<OsStr>,
    ) -> Result<PathBuf> {
        let input = input.as_ref();
        let candidate = self.input_path(input);
        if tool == SourceTool::OpenCode {
            if let Some(resolution) = self.resolve_opencode_reference(&candidate) {
                return resolution;
            }
        }
        if candidate.is_file() {
            if self.is_session_path(tool, &candidate) {
                return Ok(candidate);
            }
            bail!("invalid {tool} session path: {}", candidate.display());
        }

        let input = input
            .to_str()
            .context("session id is not valid UTF-8 and is not an existing path")?;
        let matches = self.matching_paths(tool, input);
        match matches.as_slice() {
            [] => bail!("session not found for {tool}: {input}"),
            [path] => Ok(path.clone()),
            _ => bail!(
                "session id is ambiguous for {tool}: {input}\n{}",
                display_paths(matches.iter().take(10).map(|path| (None, path)))
            ),
        }
    }

    pub fn resolve_for_tool(&self, tool: SourceTool, input: impl AsRef<OsStr>) -> Result<Session> {
        let path = self.resolve_path_for_tool(tool, input)?;
        self.parse(tool, &path)
    }

    pub fn resolve_any_path(&self, input: impl AsRef<OsStr>) -> Result<(SourceTool, PathBuf)> {
        let input = input.as_ref();
        let candidate = self.input_path(input);
        if let Some(resolution) = self.resolve_opencode_reference(&candidate) {
            return resolution.map(|path| (SourceTool::OpenCode, path));
        }
        if candidate.is_file() {
            for tool in SourceTool::ALL {
                if self.is_session_path(tool, &candidate) {
                    return Ok((tool, candidate));
                }
            }
            bail!(
                "cannot infer source tool from path: {}",
                candidate.display()
            );
        }

        let input = input
            .to_str()
            .context("session id is not valid UTF-8 and is not an existing path")?;
        let mut matches = Vec::new();
        for tool in SourceTool::ALL {
            matches.extend(
                self.matching_paths(tool, input)
                    .into_iter()
                    .map(|path| (tool, path)),
            );
        }
        match matches.as_slice() {
            [] => bail!("session not found: {input}"),
            [(tool, path)] => Ok((*tool, path.clone())),
            _ => bail!(
                "session id is ambiguous across tools: {input}\n{}",
                display_paths(
                    matches
                        .iter()
                        .take(10)
                        .map(|(tool, path)| (Some(*tool), path))
                )
            ),
        }
    }

    pub fn resolve_any(&self, input: impl AsRef<OsStr>) -> Result<Session> {
        let (tool, path) = self.resolve_any_path(input)?;
        self.parse(tool, &path)
    }

    fn scan_matching<F>(&self, tools: &[SourceTool], mut predicate: F) -> Vec<SessionRow>
    where
        F: FnMut(&Session) -> bool,
    {
        let mut rows = Vec::new();
        for tool in selected_tools(tools) {
            for path in self.discover(tool) {
                // OpenCode refs are virtual (database/<session-id>): stat the
                // physical store the adapter validates, not the ref itself.
                let stat_path = if tool == SourceTool::OpenCode {
                    match opencode::native_reference(&path) {
                        Ok(Some((database, _))) => database,
                        Ok(None) | Err(_) => continue,
                    }
                } else {
                    path.clone()
                };
                let metadata = match std::fs::symlink_metadata(&stat_path) {
                    Ok(metadata) if metadata.is_file() => metadata,
                    Ok(_) => continue,
                    Err(error) => {
                        log::debug!("skip {tool} session {}: {error}", path.display());
                        continue;
                    }
                };
                let (physical_epoch, size) = session_file_stats(tool, &stat_path, &metadata);
                let session = match self.parse(tool, &path) {
                    Ok(session) => session,
                    Err(error) if is_expected_skip(&error) => continue,
                    Err(error) => {
                        log::debug!(
                            "skip {tool} session {}: {}",
                            path.display(),
                            error.root_cause()
                        );
                        continue;
                    }
                };
                if session.session_id.is_empty() {
                    log::debug!("skip {tool} session {}: missing session id", path.display());
                    continue;
                }
                if !predicate(&session) {
                    continue;
                }
                // Session-native `time_updated` orders rows meaningfully; the
                // shared database mtime only falls back when a parser didn't
                // supply per-session metadata.
                let modified_epoch = session.modified_epoch.unwrap_or(physical_epoch);
                rows.push(SessionRow {
                    modified_epoch,
                    tool,
                    display_time: format_epoch(modified_epoch),
                    session_id: session.session_id,
                    summary: session.summary,
                    path,
                    size,
                    cwd: session.cwd,
                });
            }
        }
        rows.sort_by(|left, right| {
            right
                .modified_epoch
                .partial_cmp(&left.modified_epoch)
                .unwrap_or(Ordering::Equal)
                .then_with(|| left.path.cmp(&right.path))
        });
        rows
    }

    fn matching_paths(&self, tool: SourceTool, input: &str) -> Vec<PathBuf> {
        let mut matches = Vec::new();
        for path in self.discover(tool) {
            // OpenCode refs are `database/<session-id>`: the final component
            // already is the session id, so match it directly without parsing.
            if tool == SourceTool::OpenCode {
                let Some(session_id) = path.file_name().and_then(OsStr::to_str) else {
                    continue;
                };
                if input == session_id || session_id.starts_with(input) {
                    matches.push(path);
                }
                continue;
            }
            let Some(file_stem) = path.file_stem().and_then(OsStr::to_str) else {
                continue;
            };
            let stem_without_rollout = file_stem.strip_prefix("rollout-").unwrap_or(file_stem);
            let session = match self.parse(tool, &path) {
                Ok(session) => session,
                Err(_) => continue,
            };
            if session.session_id.is_empty() {
                continue;
            }
            if input == session.session_id
                || input == file_stem
                || input == stem_without_rollout
                || session.session_id.starts_with(input)
                || file_stem.starts_with(input)
                || stem_without_rollout.starts_with(input)
            {
                matches.push(path);
            }
        }
        matches
    }

    fn input_path(&self, input: &OsStr) -> PathBuf {
        let expanded = expand_tilde(Path::new(input), &self.user_home);
        make_absolute(expanded)
    }
}

pub fn list_rows(options: &ListOptions) -> Result<Vec<SessionRow>> {
    Ok(Catalog::from_env()?.list(options))
}

pub fn search_rows(query: &str, options: &SearchOptions) -> Result<Vec<SessionRow>> {
    Catalog::from_env()?.search(query, options)
}

pub fn resolve_input_path(tool: SourceTool, input: impl AsRef<OsStr>) -> Result<PathBuf> {
    Catalog::from_env()?.resolve_path_for_tool(tool, input)
}

pub fn resolve_input_session(tool: SourceTool, input: impl AsRef<OsStr>) -> Result<Session> {
    Catalog::from_env()?.resolve_for_tool(tool, input)
}

pub fn resolve_any_path(input: impl AsRef<OsStr>) -> Result<(SourceTool, PathBuf)> {
    Catalog::from_env()?.resolve_any_path(input)
}

pub fn resolve_any_session(input: impl AsRef<OsStr>) -> Result<Session> {
    Catalog::from_env()?.resolve_any(input)
}

/// Keep the newest session for each tool / cwd / normalized-summary
/// combination by comparing `modified_epoch`.
///
/// When the cwd or normalized summary is empty the key falls back to
/// `(tool, session_id, "")` so sessions that lack a usable summary are
/// still deduplicated by identity rather than collapsing together.
pub fn dedupe_rows(rows: &[SessionRow]) -> Vec<SessionRow> {
    let mut best: std::collections::HashMap<(SourceTool, String, String), SessionRow> =
        std::collections::HashMap::new();
    for row in rows {
        let normalized_summary = normalize_summary(&row.summary);
        let cwd_empty = row.cwd.as_os_str().is_empty();
        let key = if cwd_empty || normalized_summary.is_empty() {
            (row.tool, row.session_id.clone(), String::new())
        } else {
            let normalized_cwd = normalize_cwd(&row.cwd);
            (row.tool, normalized_cwd, normalized_summary)
        };
        match best.get(&key) {
            Some(existing) if existing.modified_epoch >= row.modified_epoch => {}
            _ => {
                best.insert(key, row.clone());
            }
        }
    }
    let mut result: Vec<SessionRow> = best.into_values().collect();
    result.sort_by(|a, b| {
        b.modified_epoch
            .partial_cmp(&a.modified_epoch)
            .unwrap_or(Ordering::Equal)
    });
    result
}

/// Apply optional dedupe, then truncate to `count` (default
/// [`DEFAULT_RECENT_COUNT`]) unless `show_all` is true.
pub fn select_rows(
    rows: Vec<SessionRow>,
    count: Option<usize>,
    show_all: bool,
    dedupe: bool,
) -> Vec<SessionRow> {
    let selected = if dedupe { dedupe_rows(&rows) } else { rows };
    if show_all {
        selected
    } else {
        let limit = count.unwrap_or(DEFAULT_RECENT_COUNT);
        selected.into_iter().take(limit).collect()
    }
}

fn normalize_summary(summary: &str) -> String {
    summary
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn normalize_cwd(cwd: &Path) -> String {
    let expanded = expand_tilde(cwd, &user_home_path());
    expanded
        .canonicalize()
        .unwrap_or(expanded)
        .to_string_lossy()
        .into_owned()
}

fn user_home_path() -> PathBuf {
    nonempty_os_path(env::var_os("HOME"))
        .or_else(|| {
            #[cfg(windows)]
            {
                nonempty_os_path(env::var_os("USERPROFILE"))
            }
            #[cfg(not(windows))]
            {
                None
            }
        })
        .or_else(|| nonempty_os_path(user_home_fallback()))
        .unwrap_or_default()
}

/// Path `remove_source_session` will delete: the session file, or the Grok session directory.
pub fn source_removal_path(session: &Session) -> PathBuf {
    if session.tool == SourceTool::Grok {
        session
            .path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| session.path.clone())
    } else {
        session.path.clone()
    }
}

/// Whether writing or deleting `destination` would also remove `source`.
pub fn destination_overlaps_source(source: &Path, destination: &Path) -> bool {
    let source = resolved_path(source);
    let destination = resolved_path(destination);
    destination == source || destination.starts_with(&source)
}

/// Delete the source export after a successful move. Grok sessions remove the
/// whole session directory (locks and native extras included). Other tools
/// remove the session file; callers move sidecars separately.
pub fn remove_source_session(session: &Session) -> Result<()> {
    if session.tool == SourceTool::Grok {
        remove_grok_session_dir(&session.path)
    } else {
        remove_regular_file(&session.path)
    }
}

/// Delete a file or directory without following symlinks.
pub fn remove_path_nofollow(path: &Path) -> Result<()> {
    refuse_symlinks(path)?;
    remove_path_nofollow_after_check(path)
}

fn refuse_symlinks(path: &Path) -> Result<()> {
    let metadata =
        fs::symlink_metadata(path).with_context(|| format!("inspecting {}", path.display()))?;
    if metadata.file_type().is_symlink() {
        bail!("refusing to delete symlink {}", path.display());
    }
    if metadata.is_dir() {
        for entry in fs::read_dir(path).with_context(|| format!("reading {}", path.display()))? {
            let entry = entry.with_context(|| format!("reading entry under {}", path.display()))?;
            refuse_symlinks(&entry.path())?;
        }
    }
    Ok(())
}

fn remove_path_nofollow_after_check(path: &Path) -> Result<()> {
    let metadata =
        fs::symlink_metadata(path).with_context(|| format!("inspecting {}", path.display()))?;
    if metadata.file_type().is_symlink() {
        bail!("refusing to delete symlink {}", path.display());
    }
    if metadata.is_file() {
        return fs::remove_file(path).with_context(|| format!("deleting {}", path.display()));
    }
    if !metadata.is_dir() {
        bail!("refusing to delete special file {}", path.display());
    }
    for entry in fs::read_dir(path).with_context(|| format!("reading {}", path.display()))? {
        let entry = entry.with_context(|| format!("reading entry under {}", path.display()))?;
        remove_path_nofollow_after_check(&entry.path())?;
    }
    match fs::remove_dir(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("removing directory {}", path.display())),
    }
}

fn resolved_path(path: &Path) -> PathBuf {
    if let Ok(canonical) = path.canonicalize() {
        return canonical;
    }
    if let Some(parent) = path.parent() {
        if let (Ok(parent), Some(name)) = (parent.canonicalize(), path.file_name()) {
            return parent.join(name);
        }
    }
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

fn remove_regular_file(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("inspecting source session {}", path.display()))?;
    if metadata.file_type().is_symlink() {
        bail!("refusing to delete symlink {}", path.display());
    }
    if !metadata.is_file() {
        bail!("refusing to delete non-file {}", path.display());
    }
    fs::remove_file(path).with_context(|| format!("deleting source session {}", path.display()))
}

fn remove_grok_session_dir(summary: &Path) -> Result<()> {
    if summary.file_name() != Some(OsStr::new("summary.json")) {
        bail!(
            "grok session path is not summary.json: {}",
            summary.display()
        );
    }
    let directory = summary
        .parent()
        .with_context(|| format!("grok session has no directory: {}", summary.display()))?;
    let metadata = fs::symlink_metadata(directory)
        .with_context(|| format!("inspecting grok session directory {}", directory.display()))?;
    if metadata.file_type().is_symlink() {
        bail!(
            "refusing to delete symlink directory {}",
            directory.display()
        );
    }
    if !metadata.is_dir() {
        bail!("refusing to delete non-directory {}", directory.display());
    }

    remove_path_nofollow(directory)
}

fn root_spec(tool: SourceTool) -> (&'static Path, &'static str) {
    match tool {
        SourceTool::Pi => (Path::new(".pi/agent/sessions"), "*.jsonl"),
        SourceTool::Rpi => (Path::new(".rpi/sessions"), "*.jsonl"),
        SourceTool::Omp => (Path::new(".omp/agent/sessions"), "*.jsonl"),
        SourceTool::Droid => (Path::new(".factory/sessions"), "*.jsonl"),
        SourceTool::Codex => (Path::new(".codex/sessions"), "rollout-*.jsonl"),
        SourceTool::Claude => (Path::new(".claude/projects"), "*.jsonl"),
        SourceTool::Grok => (Path::new(".grok/sessions"), "summary.json"),
        SourceTool::Agent => (Path::new(".cursor/chats"), "store.db"),
        SourceTool::Antigravity => (Path::new(".gemini/antigravity-cli/conversations"), "*.db"),
        SourceTool::OpenCode => (Path::new(".local/share/opencode"), "opencode*.db"),
        SourceTool::Dsh => (Path::new(".dsh/sessions"), "session*.jsonl*"),
    }
}

fn selected_tools(filters: &[SourceTool]) -> Vec<SourceTool> {
    if filters.is_empty() {
        return SourceTool::ALL.to_vec();
    }
    let selected: HashSet<_> = filters.iter().copied().collect();
    SourceTool::ALL
        .into_iter()
        .filter(|tool| selected.contains(tool))
        .collect()
}

/// Empty OMP drafts and Cursor subagent stores are catalog-excluded by design.
fn is_expected_skip(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<omp::OmpParseError>()
        .is_some_and(|kind| *kind == omp::OmpParseError::Empty)
        || error
            .downcast_ref::<agent::AgentParseError>()
            .is_some_and(|kind| *kind == agent::AgentParseError::Subagent)
}

fn matches_pattern(tool: SourceTool, path: &Path) -> bool {
    let Some(file_name) = path.file_name() else {
        return false;
    };
    match tool {
        SourceTool::Pi
        | SourceTool::Rpi
        | SourceTool::Omp
        | SourceTool::Droid
        | SourceTool::Claude => path.extension() == Some(OsStr::new("jsonl")),
        SourceTool::Codex => {
            path.extension() == Some(OsStr::new("jsonl"))
                && file_name
                    .to_str()
                    .is_some_and(|name| name.starts_with("rollout-"))
        }
        SourceTool::Grok => file_name == OsStr::new("summary.json"),
        SourceTool::Agent => file_name == OsStr::new("store.db"),
        SourceTool::Antigravity => path.extension() == Some(OsStr::new("db")),
        SourceTool::OpenCode => is_opencode_database_name(file_name),
        SourceTool::Dsh => file_name
            .to_str()
            .is_some_and(|name| dsh::parse_canonical_log_filename(name).is_some()),
    }
}

/// Whether `file_name` is a real OpenCode store name: `opencode.db` or a
/// channel-specific `opencode-<channel>.db`. Anything else in the data root
/// (auth, settings, plugin state) is never enumerated.
fn is_opencode_database_name(file_name: &OsStr) -> bool {
    let Some(name) = file_name.to_str() else {
        return false;
    };
    let Some(stem) = name.strip_suffix(".db") else {
        return false;
    };
    if stem == "opencode" {
        return true;
    }
    stem.strip_prefix("opencode-").is_some_and(|channel| {
        !channel.is_empty()
            && channel
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || "-._".contains(character))
    })
}

/// Validates an Antigravity conversation database at `root/<session-uuid>.db`.
///
/// Only a canonical-UUID `.db` directly inside the conversations root is a
/// session file — the surrounding `antigravity-cli` directory also holds
/// auth/settings state that must never be treated as a session. The final
/// `path_under_root` check applies the shared symlink/path-escape rules.
fn is_antigravity_conversation(path: &Path, root: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(root) else {
        return false;
    };
    let mut components = relative.components();
    let (Some(Component::Normal(file_name)), None) = (components.next(), components.next()) else {
        return false;
    };
    let name = Path::new(file_name);
    let valid_name = name.extension() == Some(OsStr::new("db"))
        && name
            .file_stem()
            .and_then(OsStr::to_str)
            .is_some_and(is_canonical_uuid);
    valid_name && path_under_root(path, root)
}

fn contains_rsync_partial(path: &Path, root: &Path) -> bool {
    path.strip_prefix(root).ok().is_some_and(|relative| {
        relative
            .components()
            .any(|component| component == Component::Normal(OsStr::new(".rsync-partial")))
    })
}

fn expand_tilde(path: &Path, home: &Path) -> PathBuf {
    if path == Path::new("~") {
        return home.to_path_buf();
    }
    match path.strip_prefix("~") {
        Ok(remainder) => home.join(remainder),
        Err(_) => path.to_path_buf(),
    }
}

fn make_absolute(path: PathBuf) -> PathBuf {
    if path.is_absolute() {
        path
    } else {
        env::current_dir().map_or(path.clone(), |cwd| cwd.join(path))
    }
}

fn nonempty_os_path(value: Option<OsString>) -> Option<PathBuf> {
    value.filter(|value| !value.is_empty()).map(PathBuf::from)
}

#[cfg(windows)]
fn user_home_fallback() -> Option<OsString> {
    env::var_os("USERPROFILE")
}

#[cfg(not(windows))]
fn user_home_fallback() -> Option<OsString> {
    None
}

fn missing_user_home_message() -> &'static str {
    if cfg!(windows) {
        "HOME or USERPROFILE is not set"
    } else {
        "HOME is not set"
    }
}

/// Catalog row stats for a session file. The SQLite stores (Agent store.db,
/// Antigravity <uuid>.db, OpenCode opencode*.db) also count their WAL/SHM
/// siblings and Cursor's meta.json sidecar — an uncheckpointed write changes
/// those without touching the main file, and they're physically part of the
/// store's footprint. For OpenCode `path` is the physical database of a
/// virtual reference; rows still order by per-session `time_updated`.
fn session_file_stats(tool: SourceTool, path: &Path, metadata: &Metadata) -> (f64, u64) {
    let Some(file_name) = path.file_name().and_then(OsStr::to_str) else {
        return (metadata_epoch(metadata), metadata.len());
    };
    let siblings: Vec<String> = match tool {
        SourceTool::Agent => vec![
            "store.db-wal".to_owned(),
            "store.db-shm".to_owned(),
            "meta.json".to_owned(),
        ],
        SourceTool::Antigravity | SourceTool::OpenCode => {
            vec![format!("{file_name}-wal"), format!("{file_name}-shm")]
        }
        _ => return (metadata_epoch(metadata), metadata.len()),
    };
    let mut modified = metadata_epoch(metadata);
    let mut size = metadata.len();
    let Some(directory) = path.parent() else {
        return (modified, size);
    };
    for name in siblings {
        if let Ok(metadata) = std::fs::symlink_metadata(directory.join(name)) {
            if metadata.is_file() && !metadata.file_type().is_symlink() {
                modified = modified.max(metadata_epoch(&metadata));
                size = size.saturating_add(metadata.len());
            }
        }
    }
    (modified, size)
}

#[cfg(unix)]
fn metadata_epoch(metadata: &Metadata) -> f64 {
    use std::os::unix::fs::MetadataExt;
    metadata.mtime() as f64 + metadata.mtime_nsec() as f64 / 1_000_000_000.0
}

#[cfg(not(unix))]
fn metadata_epoch(metadata: &Metadata) -> f64 {
    metadata
        .modified()
        .ok()
        .and_then(|value| value.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|value| value.as_secs_f64())
        .unwrap_or(0.0)
}

fn format_epoch(epoch: f64) -> String {
    let seconds = epoch.floor() as i64;
    let nanos = ((epoch - seconds as f64) * 1_000_000_000.0)
        .round()
        .clamp(0.0, 999_999_999.0) as u32;
    Local
        .timestamp_opt(seconds, nanos)
        .single()
        .map(|value| value.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_default()
}

fn display_paths<'a>(paths: impl Iterator<Item = (Option<SourceTool>, &'a PathBuf)>) -> String {
    paths
        .map(|(tool, path)| match tool {
            Some(tool) => format!("{tool}: {}", path.display()),
            None => path.display().to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File, FileTimes};
    use std::io::Write;
    #[cfg(unix)]
    use std::os::unix::ffi::OsStringExt;
    use std::time::{Duration, UNIX_EPOCH};

    use tempfile::TempDir;

    use super::*;

    fn catalog() -> (TempDir, Catalog) {
        let home = TempDir::new().expect("temporary home");
        let catalog = Catalog::new(home.path());
        (home, catalog)
    }

    fn write_pi(
        catalog: &Catalog,
        project: &str,
        file_name: &str,
        session_id: &str,
        cwd: &str,
        messages: &[(&str, &str)],
    ) -> PathBuf {
        let path = catalog
            .root_for_tool(SourceTool::Pi)
            .path
            .join(project)
            .join(file_name);
        fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
        let mut file = File::create(&path).expect("create Pi session");
        writeln!(
            file,
            r#"{{"type":"session","id":"{session_id}","cwd":"{cwd}","timestamp":"2026-01-01T00:00:00Z"}}"#
        )
        .expect("write header");
        let mut parent: Option<String> = None;
        for (index, (role, text)) in messages.iter().enumerate() {
            let id = format!("message-{index}");
            let parent_json = parent
                .as_ref()
                .map(|value| format!(r#""{value}""#))
                .unwrap_or_else(|| "null".to_owned());
            writeln!(
                file,
                r#"{{"type":"message","id":"{id}","parentId":{parent_json},"message":{{"role":"{role}","content":{}}}}}"#,
                serde_json::to_string(text).expect("text JSON")
            )
            .expect("write message");
            parent = Some(id);
        }
        file.flush().expect("flush Pi session");
        path
    }

    fn set_modified(path: &Path, seconds: u64) {
        let file = File::options()
            .write(true)
            .open(path)
            .expect("open for times");
        file.set_times(FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(seconds)))
            .expect("set modified");
    }

    fn write_grok(catalog: &Catalog, encoded: &str, id: &str, valid: bool) -> PathBuf {
        let directory = catalog
            .root_for_tool(SourceTool::Grok)
            .path
            .join(encoded)
            .join(id);
        fs::create_dir_all(&directory).expect("create Grok directory");
        let path = directory.join("summary.json");
        if valid {
            fs::write(
                &path,
                format!(
                    r#"{{"info":{{"id":"{id}","cwd":"/tmp/grok"}},"generated_title":"Grok session","created_at":"2026-01-01T00:00:00Z"}}"#
                ),
            )
            .expect("write Grok summary");
        } else {
            fs::write(&path, "not JSON").expect("write corrupt Grok summary");
        }
        path
    }

    #[test]
    fn roots_honor_sessions_home_without_duplicating_grok_for_hyper() {
        let catalog = Catalog::from_environment(
            Some(OsString::from("~/catalog")),
            Some(OsString::from("/workspace/user")),
            None,
            None,
            None,
        )
        .expect("catalog");
        assert_eq!(
            catalog.sessions_home(),
            Path::new("/workspace/user/catalog")
        );
        let roots = catalog.roots();
        assert_eq!(roots.len(), SourceTool::ALL.len());
        assert_eq!(
            roots
                .iter()
                .filter(|root| root.tool == SourceTool::Grok)
                .count(),
            1
        );
        assert_eq!(
            catalog.root_for_tool(SourceTool::Grok).path,
            Path::new("/workspace/user/catalog/.grok/sessions")
        );
        assert_eq!(
            catalog.root_for_tool(SourceTool::OpenCode).path,
            Path::new("/workspace/user/catalog/.local/share/opencode")
        );
        assert_eq!(
            catalog.root_for_tool(SourceTool::OpenCode).pattern,
            "opencode*.db"
        );
    }

    #[test]
    fn from_environment_prefers_nonempty_home_over_fallback() {
        let catalog = Catalog::from_environment(
            None,
            Some(OsString::from("/workspace/preferred")),
            Some(OsString::from("/workspace/fallback")),
            None,
            None,
        )
        .expect("catalog");
        assert_eq!(catalog.user_home(), Path::new("/workspace/preferred"));
        assert_eq!(catalog.sessions_home(), Path::new("/workspace/preferred"));
    }

    #[test]
    fn from_environment_uses_fallback_when_home_missing_or_empty() {
        let missing_home = Catalog::from_environment(
            None,
            None,
            Some(OsString::from("/workspace/fallback")),
            None,
            None,
        )
        .expect("catalog from fallback");
        assert_eq!(missing_home.user_home(), Path::new("/workspace/fallback"));

        let empty_home = Catalog::from_environment(
            Some(OsString::from("~/sessions")),
            Some(OsString::from("")),
            Some(OsString::from("/workspace/fallback")),
            None,
            None,
        )
        .expect("catalog from empty HOME");
        assert_eq!(empty_home.user_home(), Path::new("/workspace/fallback"));
        assert_eq!(
            empty_home.sessions_home(),
            Path::new("/workspace/fallback/sessions")
        );
    }

    #[test]
    fn from_environment_rejects_missing_home_with_platform_message() {
        let err = Catalog::from_environment(None, None, None, None, None)
            .expect_err("missing home should fail");
        assert_eq!(err.to_string(), missing_user_home_message());

        let err = Catalog::from_environment(
            Some(OsString::from("/sessions")),
            Some(OsString::from("")),
            Some(OsString::from("")),
            None,
            None,
        )
        .expect_err("empty homes should fail");
        assert_eq!(err.to_string(), missing_user_home_message());
    }

    #[test]
    fn discovery_enforces_exact_depths_containment_and_partial_exclusion() {
        let (_home, catalog) = catalog();
        let top = write_pi(&catalog, "project", "top.jsonl", "top", "/tmp", &[]);
        let nested = write_pi(
            &catalog,
            "project/top/subagent",
            "nested.jsonl",
            "nested",
            "/tmp",
            &[],
        );
        let partial = write_pi(
            &catalog,
            ".rsync-partial",
            "partial.jsonl",
            "partial",
            "/tmp",
            &[],
        );
        let shallow = catalog
            .root_for_tool(SourceTool::Pi)
            .path
            .join("shallow.jsonl");
        fs::create_dir_all(shallow.parent().expect("parent")).expect("create Pi root");
        fs::write(&shallow, "{}\n").expect("write shallow Pi file");
        let grok_top = write_grok(&catalog, "encoded", "grok-top", true);
        let grok_deep = catalog
            .root_for_tool(SourceTool::Grok)
            .path
            .join("encoded/grok-deep/subagent/summary.json");
        fs::create_dir_all(grok_deep.parent().expect("parent")).expect("create deep parent");
        fs::write(&grok_deep, "{}").expect("write deep summary");

        let grok_shallow = catalog
            .root_for_tool(SourceTool::Grok)
            .path
            .join("encoded/summary.json");
        fs::create_dir_all(grok_shallow.parent().expect("parent"))
            .expect("create shallow Grok parent");
        fs::write(&grok_shallow, "{}").expect("write shallow summary");
        assert_eq!(catalog.discover(SourceTool::Pi), vec![top]);
        assert!(!catalog.is_session_path(SourceTool::Pi, &nested));
        assert!(!catalog.is_session_path(SourceTool::Pi, &partial));
        assert!(!catalog.is_session_path(SourceTool::Pi, &shallow));
        assert_eq!(catalog.discover(SourceTool::Grok), vec![grok_top]);
        assert!(!catalog.is_session_path(SourceTool::Grok, &grok_deep));
        assert!(!catalog.is_session_path(SourceTool::Grok, &grok_shallow));

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let external = TempDir::new().expect("external directory");
            let external_path = external.path().join("outside.jsonl");
            fs::write(&external_path, "{}").expect("write external");
            let linked = catalog
                .root_for_tool(SourceTool::Pi)
                .path
                .join("project/linked.jsonl");
            symlink(&external_path, &linked).expect("create symlink");
            assert!(!catalog.discover(SourceTool::Pi).contains(&linked));
        }
    }

    #[test]
    fn antigravity_discovery_accepts_only_depth_one_uuid_dbs() {
        let (_home, catalog) = catalog();
        let root = catalog.root_for_tool(SourceTool::Antigravity).path;
        assert_eq!(
            root.file_name().and_then(OsStr::to_str),
            Some("conversations"),
            "antigravity root should be the conversations directory"
        );
        let uuid = "6f9619ff-8b86-d011-b42d-00c04fc964ff";
        let valid = root.join(format!("{uuid}.db"));
        fs::create_dir_all(&root).expect("create conversations root");
        fs::write(&valid, "").expect("write conversation db");
        // Same-name shapes that must never be treated as sessions:
        // non-UUID names, wrong extension, wrong depth.
        let rejected = [
            root.join("auth.db"),
            root.join("settings.db"),
            root.join(format!("{uuid}.jsonl")),
            root.join(format!("{uuid}0.db")),
            root.join("nested").join(format!("{uuid}.db")),
        ];
        fs::create_dir_all(root.join("nested")).expect("create nested dir");
        for path in &rejected {
            fs::write(path, "").expect("write rejected file");
        }
        // Auth/settings siblings live next to conversations, not inside it.
        let sibling = root
            .parent()
            .expect("parent")
            .join("auth")
            .join(format!("{uuid}.db"));
        fs::create_dir_all(sibling.parent().expect("parent")).expect("create auth dir");
        fs::write(&sibling, "").expect("write auth sibling");

        assert_eq!(
            catalog.discover(SourceTool::Antigravity),
            vec![valid.clone()]
        );
        assert!(catalog.is_session_path(SourceTool::Antigravity, &valid));
        for path in rejected.iter().chain(std::iter::once(&sibling)) {
            assert!(
                !catalog.is_session_path(SourceTool::Antigravity, path),
                "{} should not be a session path",
                path.display()
            );
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let external = TempDir::new().expect("external directory");
            let external_path = external.path().join("outside.db");
            fs::write(&external_path, "").expect("write external");
            let linked = root.join("6f9619ff-8b86-d011-b42d-00c04fc964aa.db");
            symlink(&external_path, &linked).expect("create symlink");
            assert!(!catalog.discover(SourceTool::Antigravity).contains(&linked));
            assert!(!catalog.is_session_path(SourceTool::Antigravity, &linked));
        }
    }

    #[test]
    fn scan_isolates_corrupt_files_and_uses_exact_size_and_mtime_order() {
        let (_home, catalog) = catalog();
        let old = write_grok(&catalog, "one", "old", true);
        let corrupt = write_grok(&catalog, "two", "corrupt", false);
        let new = write_grok(&catalog, "three", "new", true);
        set_modified(&old, 10);
        set_modified(&corrupt, 20);
        set_modified(&new, 30);

        let rows = catalog.scan(&[SourceTool::Grok]);
        assert_eq!(
            rows.iter()
                .map(|row| row.session_id.as_str())
                .collect::<Vec<_>>(),
            vec!["new", "old"]
        );
        assert_eq!(rows[0].path, new);
        assert_eq!(rows[0].modified_epoch, 30.0);
        assert_eq!(
            rows[0].size,
            fs::metadata(&rows[0].path).expect("metadata").len()
        );
        assert!(rows.iter().all(|row| row.path != corrupt));
    }

    #[test]
    fn list_preserves_zero_default_all_filters_and_dedupe_semantics() {
        let (_home, catalog) = catalog();
        for index in 0..6 {
            let (cwd, summary) = if index == 0 || index == 5 {
                ("/tmp/same", "Duplicate summary")
            } else {
                (
                    "/tmp/other",
                    match index {
                        1 => "one",
                        2 => "two",
                        3 => "three",
                        _ => "four",
                    },
                )
            };
            let path = write_pi(
                &catalog,
                &format!("project-{index}"),
                &format!("session-{index}.jsonl"),
                &format!("session-{index}"),
                cwd,
                &[("user", summary)],
            );
            set_modified(&path, index as u64 + 1);
        }
        let droid_path = catalog
            .root_for_tool(SourceTool::Droid)
            .path
            .join("project/droid.jsonl");
        fs::create_dir_all(droid_path.parent().expect("parent")).expect("create Droid parent");
        fs::write(&droid_path, "{}\n").expect("write Droid fixture");
        set_modified(&droid_path, 100);

        let filtered = ListOptions {
            tools: vec![SourceTool::Pi, SourceTool::Pi],
            ..ListOptions::default()
        };
        let rows = catalog.list(&filtered);
        assert_eq!(rows.len(), DEFAULT_RECENT_COUNT);
        assert!(rows.iter().all(|row| row.tool == SourceTool::Pi));
        assert_eq!(rows[0].session_id, "session-5");

        assert!(
            catalog
                .list(&ListOptions {
                    count: Some(0),
                    tools: vec![SourceTool::Pi],
                    ..ListOptions::default()
                })
                .is_empty()
        );
        assert_eq!(
            catalog
                .list(&ListOptions {
                    count: Some(0),
                    show_all: true,
                    tools: vec![SourceTool::Pi],
                    ..ListOptions::default()
                })
                .len(),
            6
        );
        let deduped = catalog.list(&ListOptions {
            show_all: true,
            dedupe: true,
            tools: vec![SourceTool::Pi],
            ..ListOptions::default()
        });
        assert_eq!(deduped.len(), 5);
        assert!(deduped.iter().any(|row| row.session_id == "session-5"));
        assert!(!deduped.iter().any(|row| row.session_id == "session-0"));
    }

    #[test]
    fn list_hides_workflow_children_unless_requested() {
        let (_home, catalog) = catalog();
        write_pi(
            &catalog,
            "project",
            "parent.jsonl",
            "parent",
            "/workspace/project",
            &[("user", "parent work")],
        );
        let child = catalog
            .root_for_tool(SourceTool::Pi)
            .path
            .join("project/child.jsonl");
        fs::write(
            &child,
            concat!(
                r#"{"type":"session","id":"child","cwd":"/workspace/project","timestamp":"2026-01-01T00:00:00Z","sessionKind":"workflowWorker"}"#,
                "\n",
                r#"{"type":"message","id":"m1","parentId":null,"message":{"role":"user","content":"worker task"}}"#,
                "\n",
            ),
        )
        .expect("write child");
        let fork = catalog
            .root_for_tool(SourceTool::Pi)
            .path
            .join("project/fork.jsonl");
        fs::write(
            &fork,
            concat!(
                r#"{"type":"session","id":"fork","cwd":"/workspace/project","timestamp":"2026-01-01T00:00:00Z","parentSession":"/workspace/parent.jsonl"}"#,
                "\n",
                r#"{"type":"message","id":"m1","parentId":null,"message":{"role":"user","content":"user fork"}}"#,
                "\n",
            ),
        )
        .expect("write fork");
        let user = catalog
            .root_for_tool(SourceTool::Pi)
            .path
            .join("project/user.jsonl");
        fs::write(
            &user,
            concat!(
                r#"{"type":"session","id":"user","cwd":"/workspace/project","timestamp":"2026-01-01T00:00:00Z","sessionKind":"user"}"#,
                "\n",
                r#"{"type":"message","id":"m1","parentId":null,"message":{"role":"user","content":"explicit user"}}"#,
                "\n",
            ),
        )
        .expect("write user");

        let hidden = catalog.list(&ListOptions {
            show_all: true,
            tools: vec![SourceTool::Pi],
            ..ListOptions::default()
        });
        let ids: Vec<&str> = hidden.iter().map(|row| row.session_id.as_str()).collect();
        assert!(ids.contains(&"parent"));
        assert!(ids.contains(&"fork"));
        assert!(ids.contains(&"user"));
        assert!(!ids.contains(&"child"));

        let shown = catalog.list(&ListOptions {
            show_all: true,
            include_children: true,
            tools: vec![SourceTool::Pi],
            ..ListOptions::default()
        });
        assert!(shown.iter().any(|row| row.session_id == "child"));
        assert_eq!(
            catalog
                .resolve_for_tool(SourceTool::Pi, "child")
                .expect("resolve child")
                .hints
                .session_kind
                .as_deref(),
            Some("workflowWorker")
        );
    }

    #[test]
    fn list_hides_grok_subagent_and_hidden_summaries() {
        let (_home, catalog) = catalog();
        write_grok(&catalog, "enc", "parent", true);
        let sub_dir = catalog
            .root_for_tool(SourceTool::Grok)
            .path
            .join("enc/child");
        fs::create_dir_all(&sub_dir).expect("create grok child");
        fs::write(
            sub_dir.join("summary.json"),
            r#"{"info":{"id":"child","cwd":"/tmp/grok"},"session_kind":"subagent_resume","created_at":"2026-01-01T00:00:00Z"}"#,
        )
        .expect("write subagent");
        let hidden_dir = catalog
            .root_for_tool(SourceTool::Grok)
            .path
            .join("enc/hidden");
        fs::create_dir_all(&hidden_dir).expect("create hidden grok");
        fs::write(
            hidden_dir.join("summary.json"),
            r#"{"info":{"id":"hidden","cwd":"/tmp/grok"},"hidden":true,"created_at":"2026-01-01T00:00:00Z"}"#,
        )
        .expect("write hidden");

        let rows = catalog.list(&ListOptions {
            show_all: true,
            tools: vec![SourceTool::Grok],
            ..ListOptions::default()
        });
        let ids: Vec<&str> = rows.iter().map(|row| row.session_id.as_str()).collect();
        assert_eq!(ids, ["parent"]);

        let all = catalog.list(&ListOptions {
            show_all: true,
            include_children: true,
            tools: vec![SourceTool::Grok],
            ..ListOptions::default()
        });
        assert_eq!(all.len(), 3);
    }

    #[test]
    fn search_hides_children_unless_requested() {
        let (_home, catalog) = catalog();
        write_pi(
            &catalog,
            "project",
            "parent.jsonl",
            "parent",
            "/workspace/project",
            &[("user", "parent unique token")],
        );
        let child = catalog
            .root_for_tool(SourceTool::Pi)
            .path
            .join("project/child.jsonl");
        fs::write(
            &child,
            concat!(
                r#"{"type":"session","id":"child","cwd":"/workspace/project","timestamp":"2026-01-01T00:00:00Z","sessionKind":"workflowPlanner"}"#,
                "\n",
                r#"{"type":"message","id":"m1","parentId":null,"message":{"role":"user","content":"child unique token"}}"#,
                "\n",
            ),
        )
        .expect("write child");

        let hidden = catalog
            .search("unique token", &SearchOptions::default())
            .expect("search");
        assert_eq!(
            hidden
                .iter()
                .map(|row| row.session_id.as_str())
                .collect::<Vec<_>>(),
            ["parent"]
        );

        let shown = catalog
            .search(
                "unique token",
                &SearchOptions {
                    include_children: true,
                    ..SearchOptions::default()
                },
            )
            .expect("search children");
        let ids: Vec<&str> = shown.iter().map(|row| row.session_id.as_str()).collect();
        assert!(ids.contains(&"parent"));
        assert!(ids.contains(&"child"));
    }

    #[test]
    fn list_and_search_hide_generated_temporary_cwds_unless_requested() {
        let (_home, catalog) = catalog();
        let cases = [
            (
                "scratch",
                "/tmp/.tmpAbc123",
                "scratch token",
                "workflowWorker",
            ),
            (
                "nested",
                "/private/tmp/.tmpAbc123/deeper/work",
                "nested token",
                "user",
            ),
            ("root", "/tmp", "root token", "user"),
            ("named", "/tmp/grok", "named token", "user"),
            ("short", "/tmp/.tmpAbc12", "short token", "user"),
            (
                "buried",
                "/workspace/project/.tmpAbc123",
                "buried token",
                "user",
            ),
            ("var", "/var/tmp/.tmp000000/job", "var token", "user"),
        ];
        for (id, cwd, text, kind) in cases {
            let path = catalog
                .root_for_tool(SourceTool::Pi)
                .path
                .join(format!("project/{id}.jsonl"));
            fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
            fs::write(
                &path,
                format!(
                    concat!(
                        r#"{{"type":"session","id":"{id}","cwd":"{cwd}","timestamp":"2026-01-01T00:00:00Z","sessionKind":"{kind}"}}"#,
                        "\n",
                        r#"{{"type":"message","id":"m1","parentId":null,"message":{{"role":"user","content":"{text}"}}}}"#,
                        "\n",
                    ),
                    id = id,
                    cwd = cwd,
                    kind = kind,
                    text = text,
                ),
            )
            .expect("write session");
        }

        fn ids(rows: &[SessionRow]) -> Vec<&str> {
            rows.iter().map(|row| row.session_id.as_str()).collect()
        }
        let listed = catalog.list(&ListOptions {
            show_all: true,
            tools: vec![SourceTool::Pi],
            ..ListOptions::default()
        });
        let listed_ids = ids(&listed);
        for kept in ["root", "named", "short", "buried"] {
            assert!(listed_ids.contains(&kept), "{kept}");
        }
        assert!(!listed_ids.contains(&"scratch"));
        assert!(!listed_ids.contains(&"nested"));
        assert!(!listed_ids.contains(&"var"));

        let temporary = catalog.list(&ListOptions {
            show_all: true,
            include_temporary: true,
            tools: vec![SourceTool::Pi],
            ..ListOptions::default()
        });
        let temporary_ids = ids(&temporary);
        assert!(temporary_ids.contains(&"nested"));
        assert!(temporary_ids.contains(&"var"));
        assert!(!temporary_ids.contains(&"scratch"));

        let both = catalog.list(&ListOptions {
            show_all: true,
            include_children: true,
            include_temporary: true,
            tools: vec![SourceTool::Pi],
            ..ListOptions::default()
        });
        assert!(ids(&both).contains(&"scratch"));

        let searched = catalog
            .search("token", &SearchOptions::default())
            .expect("search");
        let searched_ids = ids(&searched);
        assert!(searched_ids.contains(&"root"));
        assert!(!searched_ids.contains(&"nested"));
        assert!(!searched_ids.contains(&"scratch"));

        let searched_temporary = catalog
            .search(
                "token",
                &SearchOptions {
                    include_temporary: true,
                    ..SearchOptions::default()
                },
            )
            .expect("search temporary");
        let searched_temporary_ids = ids(&searched_temporary);
        assert!(searched_temporary_ids.contains(&"nested"));
        assert!(!searched_temporary_ids.contains(&"scratch"));

        let searched_both = catalog
            .search(
                "token",
                &SearchOptions {
                    include_children: true,
                    include_temporary: true,
                    ..SearchOptions::default()
                },
            )
            .expect("search both");
        assert!(ids(&searched_both).contains(&"scratch"));

        let scanned = catalog.scan(&[SourceTool::Pi]);
        assert!(ids(&scanned).contains(&"scratch"));
        assert_eq!(
            catalog
                .resolve_for_tool(SourceTool::Pi, "scratch")
                .expect("resolve scratch")
                .cwd,
            Path::new("/tmp/.tmpAbc123")
        );
    }

    #[test]
    fn list_and_search_recover_pi_session_scratch_cwds_only_with_temporary() {
        let (_home, catalog) = catalog();
        let uuid = "6f9619ff-8b86-d011-b42d-00c04fc964ff";
        let cases = [
            ("persist", format!("/tmp/pi-session-persist-now-{uuid}")),
            ("omit", format!("/tmp/pi-session-custom-omit-{uuid}")),
            ("plain", format!("/tmp/pi-session-custom-{uuid}")),
            ("durable", "/tmp/pi-session-custom-work".to_owned()),
        ];
        for (id, cwd) in cases {
            let path = catalog
                .root_for_tool(SourceTool::Pi)
                .path
                .join(format!("project/{id}.jsonl"));
            fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
            fs::write(
                &path,
                format!(
                    concat!(
                        r#"{{"type":"session","id":"{id}","cwd":"{cwd}","timestamp":"2026-01-01T00:00:00Z","sessionKind":"user"}}"#,
                        "\n",
                        r#"{{"type":"message","id":"m1","parentId":null,"message":{{"role":"user","content":"{id} scratch token"}}}}"#,
                        "\n",
                    ),
                    id = id,
                    cwd = cwd,
                ),
            )
            .expect("write session");
        }

        fn ids(rows: &[SessionRow]) -> Vec<&str> {
            rows.iter().map(|row| row.session_id.as_str()).collect()
        }
        // Default listing keeps only the durable project; the three scratch
        // sessions are hidden. `--temporary` (include_temporary) recovers the
        // three scratch sessions independently of include_children.
        let listed = catalog.list(&ListOptions {
            show_all: true,
            tools: vec![SourceTool::Pi],
            ..ListOptions::default()
        });
        let listed_ids = ids(&listed);
        assert!(listed_ids.contains(&"durable"));
        assert!(!listed_ids.contains(&"persist"));
        assert!(!listed_ids.contains(&"omit"));
        assert!(!listed_ids.contains(&"plain"));

        let temporary = catalog.list(&ListOptions {
            show_all: true,
            include_temporary: true,
            tools: vec![SourceTool::Pi],
            ..ListOptions::default()
        });
        let temporary_ids = ids(&temporary);
        assert!(temporary_ids.contains(&"persist"));
        assert!(temporary_ids.contains(&"omit"));
        assert!(temporary_ids.contains(&"plain"));

        let searched = catalog
            .search("scratch", &SearchOptions::default())
            .expect("search");
        let searched_ids = ids(&searched);
        assert!(searched_ids.contains(&"durable"));
        assert!(!searched_ids.contains(&"persist"));
        assert!(!searched_ids.contains(&"omit"));
        assert!(!searched_ids.contains(&"plain"));

        let searched_temporary = catalog
            .search(
                "scratch",
                &SearchOptions {
                    include_temporary: true,
                    ..SearchOptions::default()
                },
            )
            .expect("search temporary");
        let searched_temporary_ids = ids(&searched_temporary);
        assert!(searched_temporary_ids.contains(&"persist"));
        assert!(searched_temporary_ids.contains(&"omit"));
        assert!(searched_temporary_ids.contains(&"plain"));
    }

    #[test]
    fn list_keeps_grok_user_forks_with_parent_session_id() {
        let (_home, catalog) = catalog();
        let directory = catalog
            .root_for_tool(SourceTool::Grok)
            .path
            .join("enc/fork");
        fs::create_dir_all(&directory).expect("create grok fork");
        fs::write(
            directory.join("summary.json"),
            r#"{"info":{"id":"fork","cwd":"/tmp/grok"},"parent_session_id":"parent","created_at":"2026-01-01T00:00:00Z"}"#,
        )
        .expect("write fork");
        let rows = catalog.list(&ListOptions {
            show_all: true,
            tools: vec![SourceTool::Grok],
            ..ListOptions::default()
        });
        assert_eq!(
            rows.iter()
                .map(|row| row.session_id.as_str())
                .collect::<Vec<_>>(),
            ["fork"]
        );
    }

    #[test]
    fn list_hides_omp_workflow_workers_and_keeps_explicit_user_kind() {
        let (_home, catalog) = catalog();
        let directory = catalog.root_for_tool(SourceTool::Omp).path.join("project");
        fs::create_dir_all(&directory).expect("create omp dir");
        fs::write(
            directory.join("worker.jsonl"),
            concat!(
                r#"{"type":"title","v":1,"title":"Worker","updatedAt":"2026-01-01T00:00:00.000Z","pad":""}"#,
                "\n",
                r#"{"type":"session","version":3,"id":"worker","timestamp":"2026-01-01T00:00:00.000Z","cwd":"/tmp","sessionKind":"workflowWorker"}"#,
                "\n",
                r#"{"type":"message","id":"m1","parentId":null,"timestamp":"2026-01-01T00:00:01.000Z","message":{"role":"user","content":"worker prompt"}}"#,
                "\n",
            ),
        )
        .expect("write worker");
        fs::write(
            directory.join("user.jsonl"),
            concat!(
                r#"{"type":"title","v":1,"title":"User","updatedAt":"2026-01-01T00:00:00.000Z","pad":""}"#,
                "\n",
                r#"{"type":"session","version":3,"id":"user","timestamp":"2026-01-01T00:00:00.000Z","cwd":"/tmp","sessionKind":"user"}"#,
                "\n",
                r#"{"type":"message","id":"m1","parentId":null,"timestamp":"2026-01-01T00:00:01.000Z","message":{"role":"user","content":"user prompt"}}"#,
                "\n",
            ),
        )
        .expect("write user");

        let hidden = catalog.list(&ListOptions {
            show_all: true,
            tools: vec![SourceTool::Omp],
            ..ListOptions::default()
        });
        assert_eq!(
            hidden
                .iter()
                .map(|row| row.session_id.as_str())
                .collect::<Vec<_>>(),
            ["user"]
        );
        let shown = catalog.list(&ListOptions {
            show_all: true,
            include_children: true,
            tools: vec![SourceTool::Omp],
            ..ListOptions::default()
        });
        assert_eq!(shown.len(), 2);
    }

    #[test]
    fn search_is_case_insensitive_and_checks_non_summary_messages() {
        let (_home, catalog) = catalog();
        write_pi(
            &catalog,
            "project",
            "match.jsonl",
            "match",
            "/tmp",
            &[
                ("user", "ordinary summary"),
                ("assistant", "Hidden MiXeD Needle"),
            ],
        );
        write_pi(
            &catalog,
            "other",
            "miss.jsonl",
            "miss",
            "/tmp",
            &[("user", "unrelated")],
        );

        let rows = catalog
            .search("mixed needle", &SearchOptions::default())
            .expect("search");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].session_id, "match");
        assert!(catalog.search("  ", &SearchOptions::default()).is_err());
    }

    #[test]
    fn search_folds_unicode_case_orders_newest_first_and_reports_no_match() {
        let (_home, catalog) = catalog();
        let older = write_pi(
            &catalog,
            "older",
            "older.jsonl",
            "older",
            "/tmp/older",
            &[("assistant", "Σίγμα plan")],
        );
        let newer = write_pi(
            &catalog,
            "newer",
            "newer.jsonl",
            "newer",
            "/tmp/newer",
            &[("user", "σίγμα notes")],
        );
        set_modified(&older, 10);
        set_modified(&newer, 20);

        let rows = catalog
            .search("ΣΊΓΜΑ", &SearchOptions::default())
            .expect("unicode search");
        assert_eq!(
            rows.iter()
                .map(|row| row.session_id.as_str())
                .collect::<Vec<_>>(),
            ["newer", "older"]
        );
        assert!(
            catalog
                .search("absent token", &SearchOptions::default())
                .expect("empty search")
                .is_empty()
        );
    }

    #[test]
    fn search_dedupe_collapses_same_workspace_summary_after_matching() {
        let (_home, catalog) = catalog();
        let older = write_pi(
            &catalog,
            "one",
            "old.jsonl",
            "old",
            "/tmp/same",
            &[("user", "Shared summary"), ("assistant", "needle")],
        );
        let newer = write_pi(
            &catalog,
            "two",
            "new.jsonl",
            "new",
            "/tmp/same",
            &[("user", "shared   summary"), ("assistant", "needle")],
        );
        set_modified(&older, 10);
        set_modified(&newer, 30);

        let rows = catalog
            .search(
                "needle",
                &SearchOptions {
                    dedupe: true,
                    ..SearchOptions::default()
                },
            )
            .expect("deduped search");
        assert_eq!(
            rows.iter()
                .map(|row| row.session_id.as_str())
                .collect::<Vec<_>>(),
            ["new"]
        );
    }

    #[test]
    fn duplicate_uuid_is_ambiguous_but_an_exact_path_selects_one_file() {
        let (_home, catalog) = catalog();
        let first = write_pi(
            &catalog,
            "one",
            "first.jsonl",
            "duplicate-uuid",
            "/tmp/one",
            &[("user", "one")],
        );
        let second = write_pi(
            &catalog,
            "two",
            "second.jsonl",
            "duplicate-uuid",
            "/tmp/two",
            &[("user", "two")],
        );

        let error = catalog
            .resolve_path_for_tool(SourceTool::Pi, OsStr::new("duplicate-uuid"))
            .expect_err("duplicate id must be ambiguous");
        let message = format!("{error:#}");
        assert!(message.contains("ambiguous"));
        assert!(message.contains(&first.display().to_string()));
        assert!(message.contains(&second.display().to_string()));

        let resolved = catalog
            .resolve_for_tool(SourceTool::Pi, first.as_os_str())
            .expect("resolve exact path");
        assert_eq!(resolved.path, first);
        assert_eq!(resolved.cwd, Path::new("/tmp/one"));
    }

    #[test]
    fn resolve_path_for_tool_rejects_file_at_wrong_depth_for_pi() {
        let (_home, catalog) = catalog();
        let nested = write_pi(
            &catalog,
            "project/top/subagent",
            "nested.jsonl",
            "nested",
            "/tmp",
            &[],
        );
        let error = catalog
            .resolve_path_for_tool(SourceTool::Pi, nested.as_os_str())
            .expect_err("nested Pi file must not resolve");
        let message = format!("{error:#}");
        assert!(message.contains("invalid pi session path"));
        assert!(message.contains(&nested.display().to_string()));
    }

    #[test]
    fn resolve_path_for_tool_reports_missing_session_id() {
        let (_home, catalog) = catalog();
        write_pi(&catalog, "project", "known.jsonl", "known-id", "/tmp", &[]);
        let error = catalog
            .resolve_path_for_tool(SourceTool::Pi, OsStr::new("absent-session-xyz"))
            .expect_err("absent id must not resolve");
        let message = format!("{error:#}");
        assert!(message.contains("session not found for pi"));
        assert!(message.contains("absent-session-xyz"));
    }

    #[test]
    fn resolve_any_path_rejects_file_matching_no_tool() {
        let (_home, catalog) = catalog();
        let nested = write_pi(
            &catalog,
            "project/top/subagent",
            "nested.jsonl",
            "nested",
            "/tmp",
            &[],
        );
        let error = catalog
            .resolve_any_path(nested.as_os_str())
            .expect_err("file at no tool's depth must not resolve");
        let message = format!("{error:#}");
        assert!(message.contains("cannot infer source tool from path"));
        assert!(message.contains(&nested.display().to_string()));
    }

    #[test]
    fn resolve_any_path_lists_both_tools_for_cross_tool_duplicate_id() {
        let (_home, catalog) = catalog();
        let pi_path = write_pi(
            &catalog,
            "project",
            "shared.jsonl",
            "shared-id",
            "/tmp/pi",
            &[("user", "pi summary")],
        );
        let droid_path = catalog
            .root_for_tool(SourceTool::Droid)
            .path
            .join("project/shared.jsonl");
        fs::create_dir_all(droid_path.parent().expect("parent")).expect("create Droid parent");
        fs::write(
            &droid_path,
            r#"{"type":"session_start","id":"shared-id","title":"Droid title","cwd":"/tmp/droid","version":2}"#,
        )
        .expect("write Droid session");

        let error = catalog
            .resolve_any_path(OsStr::new("shared-id"))
            .expect_err("shared id across tools must be ambiguous");
        let message = format!("{error:#}");
        assert!(message.contains("ambiguous across tools"));
        assert!(message.contains("pi:"));
        assert!(message.contains(&pi_path.display().to_string()));
        assert!(message.contains("droid:"));
        assert!(message.contains(&droid_path.display().to_string()));
    }

    #[cfg(feature = "catalog")]
    fn write_agent(catalog: &Catalog, id: &str, message: &str) -> PathBuf {
        let directory = catalog
            .root_for_tool(SourceTool::Agent)
            .path
            .join("0123456789abcdef0123456789abcdef")
            .join(id);
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("store.db");
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute("CREATE TABLE meta(key TEXT PRIMARY KEY,value TEXT)", [])
            .unwrap();
        connection
            .execute("CREATE TABLE blobs(id TEXT PRIMARY KEY,data BLOB)", [])
            .unwrap();
        connection
            .execute(
                "INSERT INTO meta VALUES('0', ?1)",
                [format!(r#"{{"agentId":"{id}","name":"New Agent"}}"#)],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO blobs VALUES('message', ?1)",
                [
                    serde_json::to_vec(&serde_json::json!({"role":"user","content":message}))
                        .unwrap(),
                ],
            )
            .unwrap();
        drop(connection);
        fs::write(
            directory.join("meta.json"),
            r#"{"cwd":"/workspace/agent","title":"Agent title","updatedAtMs":1767225660000}"#,
        )
        .unwrap();
        fs::write(directory.join("store.db-wal"), b"wal").unwrap();
        path
    }

    #[cfg(feature = "catalog")]
    #[test]
    fn agent_discovery_search_and_row_stats_use_native_artifacts() {
        let (_home, catalog) = catalog();
        let path = write_agent(&catalog, "agent-session", "Needle in Agent conversation");
        let nested = path.parent().unwrap().join("nested/store.db");
        fs::create_dir_all(nested.parent().unwrap()).unwrap();
        fs::write(&nested, b"ignored").unwrap();
        assert_eq!(catalog.discover(SourceTool::Agent), [path.clone()]);
        let rows = catalog
            .search(
                "needle",
                &SearchOptions {
                    dedupe: false,
                    include_children: false,
                    include_temporary: false,
                    tools: vec![SourceTool::Agent],
                },
            )
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].tool, SourceTool::Agent);
        assert_eq!(rows[0].session_id, "agent-session");
        assert_eq!(rows[0].summary, "Agent title");
        assert_eq!(rows[0].cwd, Path::new("/workspace/agent"));
        assert!(rows[0].size > fs::metadata(&path).unwrap().len());
        assert_eq!(
            catalog
                .resolve_for_tool(SourceTool::Agent, "agent-session")
                .unwrap()
                .path,
            path
        );
    }

    #[cfg(feature = "catalog")]
    #[test]
    fn agent_subagents_are_excluded_from_catalog_rows() {
        let (_home, catalog) = catalog();
        let path = write_agent(&catalog, "subagent-session", "internal work");
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute(
                "UPDATE meta SET value = ?1 WHERE key = '0'",
                [r#"{"agentId":"subagent-session","subagentInfo":{"parentAgentId":"parent"}}"#],
            )
            .unwrap();
        assert!(catalog.scan(&[SourceTool::Agent]).is_empty());
        assert!(
            catalog
                .resolve_for_tool(SourceTool::Agent, "subagent-session")
                .is_err()
        );
    }

    #[test]
    fn converted_omp_title_slot_is_listed() {
        let (_home, catalog) = catalog();
        let directory = catalog.root_for_tool(SourceTool::Omp).path.join("project");
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("converted.jsonl");
        fs::write(
            &path,
            concat!(
                r#"{"type":"title","v":1,"title":"Converted Title","source":"converted","updatedAt":"2026-01-01T00:00:00.000Z","pad":""}"#,
                "\n",
                r#"{"type":"session","version":3,"id":"converted-id","timestamp":"2026-01-01T00:00:00.000Z","cwd":"/tmp","title":"Converted Title","titleSource":"converted"}"#,
                "\n",
                r#"{"type":"message","id":"m1","parentId":null,"timestamp":"2026-01-01T00:00:01.000Z","message":{"role":"user","content":"hello converted"}}"#,
                "\n",
            ),
        )
        .unwrap();
        let rows = catalog.scan(&[SourceTool::Omp]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].session_id, "converted-id");
        assert_eq!(rows[0].summary, "Converted Title");
        assert_eq!(rows[0].path, path);
    }

    #[test]
    fn expected_skips_are_typed_and_quiet() {
        let empty = anyhow::Error::new(omp::OmpParseError::Empty)
            .context("parsing omp session /tmp/empty.jsonl");
        let headerless = anyhow::Error::new(omp::OmpParseError::NoSessionHeader)
            .context("parsing omp session /tmp/bad.jsonl");
        let subagent = anyhow::Error::new(agent::AgentParseError::Subagent)
            .context("parsing agent session /tmp/store.db");
        let other = anyhow::anyhow!("disk full");
        assert!(is_expected_skip(&empty));
        assert!(is_expected_skip(&subagent));
        assert!(!is_expected_skip(&headerless));
        assert!(!is_expected_skip(&other));
    }

    fn stub_session(tool: SourceTool, path: PathBuf) -> Session {
        Session {
            tool,
            session_id: "sid".into(),
            cwd: PathBuf::from("/tmp"),
            start_timestamp: None,
            summary: "summary".into(),
            messages: Vec::new(),
            path,
            modified_epoch: None,
            hints: crate::domain::SessionHints::default(),
        }
    }

    #[test]
    fn remove_source_session_deletes_jsonl_file() {
        let home = TempDir::new().unwrap();
        let path = home.path().join("session.jsonl");
        fs::write(&path, "{}\n").unwrap();
        remove_source_session(&stub_session(SourceTool::Pi, path.clone())).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn remove_source_session_deletes_known_grok_files_and_empty_dir() {
        let home = TempDir::new().unwrap();
        let encoded = home.path().join("encoded");
        let directory = encoded.join("sid");
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("summary.json"), "{}").unwrap();
        fs::write(directory.join("chat_history.jsonl"), "{}\n").unwrap();
        fs::write(directory.join("updates.jsonl"), "{}\n").unwrap();
        fs::write(encoded.join(".cwd"), "/tmp").unwrap();
        remove_source_session(&stub_session(
            SourceTool::Grok,
            directory.join("summary.json"),
        ))
        .unwrap();
        assert!(!directory.exists());
        assert!(encoded.join(".cwd").is_file());
    }

    #[test]
    fn remove_source_session_deletes_native_grok_extras() {
        let home = TempDir::new().unwrap();
        let directory = home.path().join("encoded/sid");
        fs::create_dir_all(&directory).unwrap();
        let summary = directory.join("summary.json");
        fs::write(&summary, "{}").unwrap();
        fs::write(directory.join("prompt_context.json"), "{}").unwrap();
        fs::write(directory.join("system_prompt.txt"), "p").unwrap();
        remove_source_session(&stub_session(SourceTool::Grok, summary)).unwrap();
        assert!(!directory.exists());
    }

    #[cfg(unix)]
    #[test]
    fn remove_source_session_refuses_grok_symlink() {
        let home = TempDir::new().unwrap();
        let directory = home.path().join("encoded/sid");
        fs::create_dir_all(&directory).unwrap();
        let summary = directory.join("summary.json");
        fs::write(&summary, "{}").unwrap();
        std::os::unix::fs::symlink(&summary, directory.join("linked.json")).unwrap();
        let error =
            remove_source_session(&stub_session(SourceTool::Grok, summary.clone())).unwrap_err();
        assert!(error.to_string().contains("symlink"), "{error:#}");
        assert!(summary.is_file());
    }

    #[test]
    fn destination_overlaps_source_detects_same_file_and_nested_grok_path() {
        let home = TempDir::new().unwrap();
        let file = home.path().join("session.jsonl");
        fs::write(&file, "{}\n").unwrap();
        assert!(destination_overlaps_source(&file, &file));
        assert!(!destination_overlaps_source(
            &file,
            &home.path().join("other.jsonl")
        ));

        let directory = home.path().join("encoded/sid");
        fs::create_dir_all(&directory).unwrap();
        let summary = directory.join("summary.json");
        fs::write(&summary, "{}").unwrap();
        assert!(destination_overlaps_source(&directory, &summary));
        assert!(!destination_overlaps_source(
            &directory,
            &home.path().join("encoded/other/summary.json")
        ));
    }
    // ---- OpenCode (virtual database/session references) -------------------

    #[cfg(feature = "catalog")]
    /// Synthetic OpenCode 1.19.6 store: `session`, `message`, `part` tables
    /// with the documented columns; `data` holds the payload JSON without the
    /// authoritative relational IDs. All values are invented.
    fn write_opencode_db(
        catalog: &Catalog,
        name: &str,
        sessions: &[(&str, &str, &str, i64)],
    ) -> PathBuf {
        let root = catalog.root_for_tool(SourceTool::OpenCode).path;
        fs::create_dir_all(&root).expect("create opencode root");
        let database = root.join(name);
        let connection = rusqlite::Connection::open(&database).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE session(
                     id TEXT PRIMARY KEY, project_id TEXT, workspace_id TEXT,
                     parent_id TEXT, slug TEXT, directory TEXT, path TEXT,
                     title TEXT, version TEXT, agent TEXT, model TEXT,
                     metadata TEXT, cost REAL, tokens_input INTEGER,
                     tokens_output INTEGER, tokens_reasoning INTEGER,
                     tokens_cache_read INTEGER, tokens_cache_write INTEGER,
                     share_url TEXT, summary_additions INTEGER,
                     summary_deletions INTEGER, summary_files INTEGER,
                     summary_diffs TEXT, revert TEXT, permission TEXT,
                     time_created INTEGER, time_updated INTEGER,
                     time_compacting INTEGER, time_archived INTEGER);
                 CREATE TABLE message(
                     id TEXT PRIMARY KEY, session_id TEXT,
                     time_created INTEGER, time_updated INTEGER, data TEXT);
                 CREATE TABLE part(
                     id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT,
                     time_created INTEGER, time_updated INTEGER, data TEXT);",
            )
            .unwrap();
        for (index, (id, title, text, updated_ms)) in sessions.iter().enumerate() {
            connection
                .execute(
                    "INSERT INTO session(
                         id, project_id, slug, directory, title, version,
                         time_created, time_updated)
                     VALUES(?1, 'global', ?2, '/synthetic-project', ?2, '1.19.6',
                            1000, ?3)",
                    rusqlite::params![id, title, updated_ms],
                )
                .unwrap();
            let message_id = format!("msg_000000000000synthetic{index:04}");
            let part_id = format!("prt_000000000000synthetic{index:04}");
            connection
                .execute(
                    "INSERT INTO message(id, session_id, time_created, time_updated, data)
                     VALUES(?1, ?2, 1000, 1000,
                            '{\"role\":\"user\",\"time\":{\"created\":1000},\"agent\":\"build\"}')",
                    rusqlite::params![message_id, id],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO part(id, message_id, session_id, time_created,
                                     time_updated, data)
                     VALUES(?1, ?2, ?3, 1000, 1000, ?4)",
                    rusqlite::params![
                        part_id,
                        message_id,
                        id,
                        format!(r#"{{"type":"text","text":{}}}"#, serde_json::to_string(text).unwrap())
                    ],
                )
                .unwrap();
        }
        database
    }

    #[cfg(feature = "catalog")]
    fn write_opencode_export(path: &Path) -> PathBuf {
        fs::create_dir_all(path.parent().expect("export parent"))
            .expect("create export parent");
        let export = serde_json::json!({
            "info": {
                "id": "ses_exportSynthetic0001",
                "slug": "exported",
                "projectID": "global",
                "directory": "/synthetic-project",
                "title": "Exported",
                "version": "1.19.6",
                "time": {"created": 0, "updated": 0}
            },
            "messages": [{
                "info": {
                    "id": "msg_000000000000Exported0001",
                    "sessionID": "ses_exportSynthetic0001",
                    "role": "user",
                    "time": {"created": 0},
                    "agent": "build",
                    "model": {"providerID": "p", "modelID": "m"}
                },
                "parts": [{
                    "id": "prt_000000000000Exported0001",
                    "sessionID": "ses_exportSynthetic0001",
                    "messageID": "msg_000000000000Exported0001",
                    "type": "text",
                    "text": "exported text"
                }]
            }]
        });
        fs::write(path, export.to_string()).expect("write export");
        path.to_path_buf()
    }

    #[cfg(feature = "catalog")]
    #[test]
    fn opencode_discovery_enumerates_virtual_refs_not_the_store() {
        let (_home, catalog) = catalog();
        let database = write_opencode_db(
            &catalog,
            "opencode.db",
            &[
                ("ses_alphaSynthetic0001", "Alpha", "needle alpha", 2_000),
                ("ses_betaSynthetic0002", "Beta", "other beta", 5_000),
            ],
        );
        // A real WAL keeps the store consistent; keep a writer open so the
        // sibling exists while the catalog scans.
        let writer = rusqlite::Connection::open(&database).unwrap();
        writer
            .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
            .unwrap();
        writer
            .execute(
                "INSERT INTO session(id, project_id, slug, directory, title,
                                    version, time_created, time_updated)
                 VALUES('ses_walSynthetic0003', 'global', 'Wal', '/synthetic-project',
                        'Wal', '1.19.6', 3000, 8000)",
                [],
            )
            .unwrap();
        // Decoys: wrong names, wrong depth, and a managed export copy that
        // must never duplicate the native row in the catalog.
        for name in ["auth.db", "opencode-.db", "settings.db"] {
            fs::write(database.with_file_name(name), b"ignored").expect("write decoy");
        }
        let nested = database.with_file_name("nested/opencode.db");
        fs::create_dir_all(nested.parent().unwrap()).unwrap();
        fs::write(&nested, b"ignored").unwrap();
        let export = write_opencode_export(
            &database.with_file_name("al-exports/ses_alphaSynthetic0001.json"),
        );
        assert!(
            catalog.is_session_path(SourceTool::OpenCode, &export),
            "explicit export file resolves structurally"
        );

        let refs = catalog.discover(SourceTool::OpenCode);
        assert_eq!(
            refs,
            vec![
                database.join("ses_alphaSynthetic0001"),
                database.join("ses_betaSynthetic0002"),
                database.join("ses_walSynthetic0003"),
            ]
        );

        let rows = catalog.list(&ListOptions {
            show_all: true,
            tools: vec![SourceTool::OpenCode],
            ..ListOptions::default()
        });
        assert_eq!(
            rows.iter()
                .map(|row| row.session_id.as_str())
                .collect::<Vec<_>>(),
            ["ses_walSynthetic0003", "ses_betaSynthetic0002", "ses_alphaSynthetic0001"],
            "rows order by per-session time_updated, not database mtime"
        );
        // `time_updated` is milliseconds; the WAL row orders first.
        assert_eq!(rows[0].modified_epoch, 8.0);
        // WAL bytes committed through the real journal count toward the row's
        // physical store footprint.
        assert!(rows[0].size > fs::metadata(&database).unwrap().len());
        assert_eq!(rows[0].cwd, Path::new("/synthetic-project"));
        assert_eq!(rows[0].path, database.join("ses_walSynthetic0003"));
        drop(writer);
    }

    #[cfg(feature = "catalog")]
    #[test]
    fn opencode_search_and_resolves_cover_ids_refs_and_exports() {
        let (_home, catalog) = catalog();
        let database = write_opencode_db(
            &catalog,
            "opencode.db",
            &[
                ("ses_alphaSynthetic0001", "Alpha", "needle alpha", 2_000),
                ("ses_betaSynthetic0002", "Beta", "other beta", 5_000),
            ],
        );

        let hits = catalog
            .search(
                "needle",
                &SearchOptions {
                    tools: vec![SourceTool::OpenCode],
                    ..SearchOptions::default()
                },
            )
            .expect("search");
        assert_eq!(
            hits.iter()
                .map(|row| row.session_id.as_str())
                .collect::<Vec<_>>(),
            ["ses_alphaSynthetic0001"]
        );

        // Exact id, unambiguous prefix, virtual ref, resolve-any.
        let resolved = catalog
            .resolve_for_tool(SourceTool::OpenCode, "ses_alphaSynthetic0001")
            .expect("exact id");
        assert_eq!(resolved.path, database.join("ses_alphaSynthetic0001"));
        assert_eq!(resolved.summary, "Alpha");
        let by_prefix = catalog
            .resolve_path_for_tool(SourceTool::OpenCode, "ses_beta")
            .expect("unique prefix");
        assert_eq!(by_prefix, database.join("ses_betaSynthetic0002"));
        let by_ref = catalog
            .resolve_path_for_tool(
                SourceTool::OpenCode,
                database.join("ses_alphaSynthetic0001").as_os_str(),
            )
            .expect("virtual ref");
        assert_eq!(by_ref, database.join("ses_alphaSynthetic0001"));
        let (tool, path) = catalog
            .resolve_any_path(database.join("ses_betaSynthetic0002").as_os_str())
            .expect("resolve-any ref");
        assert_eq!((tool, path), (SourceTool::OpenCode, by_prefix.clone()));

        // Bare physical store: ambiguous container, never a silent first row.
        let bare = catalog
            .resolve_path_for_tool(SourceTool::OpenCode, database.as_os_str())
            .expect_err("physical database alone is not a session");
        assert!(format!("{bare:#}").contains("not a session"));

        // Ambiguous prefix across rows, missing id, foreign id in the store.
        let ambiguous = catalog
            .resolve_path_for_tool(SourceTool::OpenCode, "ses_")
            .expect_err("shared prefix is ambiguous");
        assert!(format!("{ambiguous:#}").contains("ambiguous"));
        let missing = catalog
            .resolve_path_for_tool(
                SourceTool::OpenCode,
                database.join("ses_absentSynthetic0009").as_os_str(),
            )
            .expect_err("absent row must fail");
        assert!(format!("{missing:#}").contains("not found"));

        // A ref's parent must be a real store, not an arbitrary directory.
        let fake_root = database.with_file_name("nested");
        let bad = catalog
            .resolve_path_for_tool(
                SourceTool::OpenCode,
                fake_root.join("ses_alphaSynthetic0001").as_os_str(),
            )
            .expect_err("refs only resolve under an enumerated store");
        assert!(format!("{bad:#}").contains("not found"));

        // Explicit export files resolve for this tool but not another tool.
        let export = write_opencode_export(&_home.path().join("export.json"));
        let parsed = catalog
            .resolve_for_tool(SourceTool::OpenCode, export.as_os_str())
            .expect("export parses");
        assert_eq!(parsed.session_id, "ses_exportSynthetic0001");
        assert!(
            catalog
                .resolve_for_tool(SourceTool::Pi, export.as_os_str())
                .is_err(),
            "opencode exports never resolve as another tool"
        );

        // Arbitrary JSON is not an export.
        let junk = _home.path().join("random.json");
        fs::write(&junk, r#"{"info":{"id":"not-a-session"},"messages":[]}"#).unwrap();
        assert!(!catalog.is_session_path(SourceTool::OpenCode, &junk));
        assert!(
            catalog
                .resolve_for_tool(SourceTool::OpenCode, junk.as_os_str())
                .is_err()
        );
    }

    #[cfg(feature = "catalog")]
    #[test]
    fn opencode_env_overrides_and_missing_schema_are_safe() {
        // Hermetic sessions_home ignores XDG_DATA_HOME/OPENCODE_DB entirely.
        let hermetic = Catalog::from_environment(
            Some(OsString::from("/sessions")),
            Some(OsString::from("/workspace/user")),
            None,
            Some(OsString::from("/real/xdg")),
            Some(OsString::from("/real/leaked.db")),
        )
        .expect("hermetic catalog");
        assert_eq!(
            hermetic.root_for_tool(SourceTool::OpenCode).path,
            Path::new("/sessions/.local/share/opencode")
        );
        assert!(
            hermetic
                .is_session_path(
                    SourceTool::OpenCode,
                    &Path::new("/real/leaked.db").join("ses_alphaSynthetic0001")
                )
                == false
        );
        assert!(hermetic.discover(SourceTool::OpenCode).is_empty());
        assert_eq!(
            hermetic.opencode_database().expect("default target"),
            Path::new("/sessions/.local/share/opencode/opencode.db")
        );

        // OPENCODE_DB: absolute honored, relative resolved inside the data
        // root, :memory: yields no stores at all.
        let absolute = Catalog::from_environment(
            None,
            Some(OsString::from("/workspace/user")),
            None,
            None,
            Some(OsString::from("/custom/dir/my.db")),
        )
        .expect("absolute override");
        assert!(
            absolute.is_session_path(
                SourceTool::OpenCode,
                &Path::new("/custom/dir/my.db").join("ses_alphaSynthetic0001")
            ) || !absolute.opencode_databases().is_empty()
        );
        assert_eq!(
            absolute.opencode_databases(),
            vec![PathBuf::from("/custom/dir/my.db")]
        );
        assert_eq!(
            absolute.opencode_database().expect("override target"),
            Path::new("/custom/dir/my.db")
        );
        let relative = Catalog::from_environment(
            None,
            Some(OsString::from("/workspace/user")),
            None,
            Some(OsString::from("/xdg-data")),
            Some(OsString::from("channel/my.db")),
        )
        .expect("relative override");
        assert_eq!(
            relative.opencode_databases(),
            vec![PathBuf::from("/xdg-data/opencode/channel/my.db")]
        );
        assert_eq!(
            relative.opencode_database().expect("relative override target"),
            Path::new("/xdg-data/opencode/channel/my.db")
        );
        let memory = Catalog::from_environment(
            None,
            Some(OsString::from("/workspace/user")),
            None,
            None,
            Some(OsString::from(":memory:")),
        )
        .expect(":memory: override");
        assert!(memory.opencode_databases().is_empty());
        let error = memory
            .opencode_database()
            .expect_err(":memory: has no filesystem target");
        assert!(format!("{error:#}").contains(":memory:"));

        // A store without the required schema contributes no rows instead of
        // failing the whole catalog; explicit resolution stays an error.
        let (_home, catalog) = catalog();
        let database = catalog
            .root_for_tool(SourceTool::OpenCode)
            .path
            .join("opencode.db");
        fs::create_dir_all(database.parent().unwrap()).unwrap();
        let connection = rusqlite::Connection::open(&database).unwrap();
        connection
            .execute_batch("CREATE TABLE unsupported(id TEXT)")
            .unwrap();
        drop(connection);
        assert!(catalog.discover(SourceTool::OpenCode).is_empty());
        assert!(catalog.scan(&[SourceTool::OpenCode]).is_empty());
        assert!(
            catalog
                .resolve_for_tool(
                    SourceTool::OpenCode,
                    database.join("ses_anySynthetic0001").as_os_str()
                )
                .is_err()
        );
    }

    #[test]
    fn dsh_discovery_selects_highest_generation_filters_children_and_ignores_segments() {
        let (_home, catalog) = catalog();
        let dsh_root = catalog.root_for_tool(SourceTool::Dsh).path;
        let project = Path::new("/workspace/app");

        let session_dir = dsh_root
            .join(dsh::project_dir_name(project.to_str().unwrap()).unwrap())
            .join("dsh-main");
        fs::create_dir_all(&session_dir).unwrap();

        // Older v3 plain generation + newer v4 zstd generation + lock file.
        let v3_header = serde_json::json!({
            "type": "session",
            "version": 3,
            "id": "dsh-main",
            "createdAt": 1_796_000_000_000_i64,
            "cwd": project.to_str().unwrap(),
            "isSeeded": false,
            "delegationDepth": 0
        });
        let v3_events = vec![serde_json::json!({
            "type": "user/message",
            "seq": 0,
            "time": 1_796_000_001_000_i64,
            "surfaceOp": "append",
            "data": {
                "id": "u0",
                "role": "user",
                "content": [{"type": "text", "text": "older generation"}],
                "source": {"kind": "user"}
            }
        })];
        dsh::write_new_records(&session_dir.join("session.v3.jsonl"), &v3_header, &v3_events)
            .unwrap();

        let v4_header = serde_json::json!({
            "type": "session",
            "version": 4,
            "id": "dsh-main",
            "createdAt": 1_796_000_000_000_i64,
            "cwd": project.to_str().unwrap(),
            "isSeeded": false,
            "delegationDepth": 0
        });
        let v4_events = vec![serde_json::json!({
            "type": "user/message",
            "seq": 0,
            "time": 1_796_000_005_000_i64,
            "surfaceOp": "append",
            "data": {
                "id": "u1",
                "role": "user",
                "content": [{"type": "text", "text": "newest v4 generation"}],
                "source": {"kind": "user"}
            }
        })];
        let v4_path = session_dir.join(dsh::CURRENT_ZSTD_FILENAME);
        dsh::write_new_records(&v4_path, &v4_header, &v4_events).unwrap();
        fs::write(session_dir.join("session.lock"), b"").unwrap();

        // Subagent child session should be hidden until include_children is set.
        let child_dir = dsh_root
            .join(dsh::project_dir_name(project.to_str().unwrap()).unwrap())
            .join("dsh-child");
        fs::create_dir_all(&child_dir).unwrap();
        let child_header = serde_json::json!({
            "type": "session",
            "version": 4,
            "id": "dsh-child",
            "createdAt": 1_796_000_010_000_i64,
            "cwd": project.to_str().unwrap(),
            "parentSession": "dsh-main",
            "isSeeded": false,
            "origin": "subagent",
            "delegationDepth": 1
        });
        dsh::write_new_records(
            &child_dir.join(dsh::CURRENT_ZSTD_FILENAME),
            &child_header,
            &v4_events,
        )
        .unwrap();

        // SQLite .segments directory must never be enumerated as JSONL sessions.
        let segments_dir = dsh_root.join(".segments/ignored");
        fs::create_dir_all(&segments_dir).unwrap();
        fs::write(segments_dir.join("session.v4.jsonl.zstd"), b"not-a-jsonl").unwrap();

        let discovered = catalog.discover(SourceTool::Dsh);
        assert_eq!(discovered.len(), 2);
        assert!(discovered.contains(&v4_path));

        let default_rows = catalog.list(&ListOptions {
            show_all: true,
            tools: vec![SourceTool::Dsh],
            ..ListOptions::default()
        });
        assert_eq!(default_rows.len(), 1);
        assert_eq!(default_rows[0].session_id, "dsh-main");
        assert_eq!(default_rows[0].summary, "newest v4 generation");

        let with_children = catalog.list(&ListOptions {
            show_all: true,
            include_children: true,
            tools: vec![SourceTool::Dsh],
            ..ListOptions::default()
        });
        assert_eq!(with_children.len(), 2);
    }
}

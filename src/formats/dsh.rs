use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::io::{Cursor, Read, Write};
use std::path::{Component, Path};

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Map, Value, json};

use crate::domain::{ContentPart, Message, Role, Session, SessionHints, SourceTool, ThinkingLevel};
use crate::formats::{content_parts, normalize, object_or_json, summarize_messages};
use crate::fs::{atomic_write_bytes, create_bytes, path_under_root};

pub const CURRENT_FORMAT_VERSION: u64 = 4;
pub const CURRENT_ZSTD_FILENAME: &str = "session.v4.jsonl.zstd";
pub const DEFAULT_PROVIDER: &str = "deepseek-official";
pub const DEFAULT_MODEL: &str = "deepseek-flash";

const ZSTD_MAGIC: u32 = 0xFD2F_B528;
const MAX_SAFE_JS_INTEGER: u64 = 9_007_199_254_740_991;
const MAX_PROJECT_SLUG_LEN: usize = 251;

/// Encode an arbitrary string as one safe path segment matching
/// `@deepseek-ai/dsh-session-persistence-jsonl`'s `encodeSegment`.
pub fn encode_segment(raw: &str) -> Result<String> {
    if raw.is_empty() {
        bail!("cannot encode an empty DSH path segment");
    }
    if raw == "." {
        return Ok("~002E".to_owned());
    }
    if raw == ".." {
        return Ok("~002E~002E".to_owned());
    }
    let mut out = String::with_capacity(raw.len());
    for code in raw.encode_utf16() {
        if is_safe_segment_code_unit(code) {
            out.push(char::from(code as u8));
        } else {
            out.push_str(&format!("~{code:04X}"));
        }
    }
    Ok(out)
}

/// Build the readable directory key for a project path matching
/// `@deepseek-ai/dsh-session-persistence-jsonl`'s `projectKey`.
pub fn project_key(cwd: &str) -> Result<String> {
    if cwd.is_empty() {
        bail!("cannot encode an empty DSH project path");
    }
    let mut readable = String::with_capacity(cwd.len());
    let mut separator_run = false;
    for code in cwd.encode_utf16() {
        if matches!(code, 0x2F | 0x5C | 0x3A) {
            if !separator_run {
                readable.push('-');
            }
            separator_run = true;
        } else if is_safe_segment_code_unit(code) {
            readable.push(char::from(code as u8));
            separator_run = false;
        } else {
            readable.push_str(&format!("~{code:04X}"));
            separator_run = false;
        }
    }
    let trimmed = readable.trim_start_matches('-');
    let slug = if trimmed.is_empty() { "root" } else { trimmed };
    let truncated = &slug[..slug.len().min(MAX_PROJECT_SLUG_LEN)];
    Ok(format!("--{truncated}--"))
}

/// Return the project directory name beneath `<dsh_home>/sessions`.
/// Empty `cwd` maps to `_no-cwd`, matching DSH's `projectDir`.
pub fn project_dir_name(cwd: &str) -> Result<String> {
    if cwd.is_empty() {
        Ok("_no-cwd".to_owned())
    } else {
        project_key(cwd)
    }
}

fn is_safe_segment_code_unit(code: u16) -> bool {
    code <= 0x7F
        && matches!(
            code as u8,
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-'
        )
}

/// Parse one canonical DSH session generation filename.
///
/// Accepts `session.jsonl`, `session.vN.jsonl`, `session.jsonl.zstd`, and
/// `session.vN.jsonl.zstd` where `N >= 1` has no leading zeroes and fits in a
/// safe JS integer. Returns `(version, is_zstd)`.
pub fn parse_canonical_log_filename(filename: &str) -> Option<(u64, bool)> {
    let (raw_name, is_zstd) = match filename.strip_suffix(".zstd") {
        Some(stripped) => (stripped, true),
        None => (filename, false),
    };
    let rest = raw_name.strip_prefix("session")?.strip_suffix(".jsonl")?;
    if rest.is_empty() {
        return Some((0, is_zstd));
    }
    let digits = rest.strip_prefix(".v")?;
    let first = digits.as_bytes().first().copied()?;
    if !matches!(first, b'1'..=b'9') || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let version = digits.parse::<u64>().ok()?;
    (version <= MAX_SAFE_JS_INTEGER).then_some((version, is_zstd))
}

/// Validate a DSH session file at `root/<project_dir>/<session_dir>/<canonical_filename>`.
pub fn is_dsh_session_path(path: &Path, root: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(root) else {
        return false;
    };
    let mut components = relative.components();
    let (
        Some(Component::Normal(project)),
        Some(Component::Normal(_session_dir)),
        Some(Component::Normal(file_name)),
        None,
    ) = (
        components.next(),
        components.next(),
        components.next(),
        components.next(),
    )
    else {
        return false;
    };
    if project == OsStr::new(".segments") || project == OsStr::new(".rsync-partial") {
        return false;
    }
    let Some(name) = file_name.to_str() else {
        return false;
    };
    parse_canonical_log_filename(name).is_some() && path_under_root(path, root)
}

/// Parse one DSH JSONL (plain or `.zstd`) session log into the portable domain model.
pub fn parse(path: &Path) -> Result<Session> {
    let records = read_records(path)?;
    let header = records
        .first()
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow!("DSH session log is empty or missing header: {}", path.display()))?;
    if header.get("type").and_then(Value::as_str) != Some("session") {
        bail!(
            "DSH session log does not start with a session header: {}",
            path.display()
        );
    }
    let session_id = header
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow!("DSH session header missing id: {}", path.display()))?
        .to_owned();
    let created_ms = header.get("createdAt").and_then(Value::as_i64);
    let start_timestamp = created_ms.and_then(millis_to_rfc3339);
    let cwd = header
        .get("cwd")
        .and_then(Value::as_str)
        .map(std::path::PathBuf::from)
        .unwrap_or_default();

    let mut hints = SessionHints::default();
    if let Some(origin) = header
        .get("origin")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        hints.session_kind = Some(origin.to_owned());
    }

    let mut messages = Vec::new();
    let mut latest_title: Option<String> = None;
    let mut first_human_prompt: Option<String> = None;
    let mut last_event_ms = created_ms;

    for record in records.iter().skip(1) {
        let Some(object) = record.as_object() else {
            continue;
        };
        if let Some(time) = object.get("time").and_then(Value::as_i64) {
            last_event_ms = Some(last_event_ms.map_or(time, |previous| previous.max(time)));
        }
        let timestamp = object.get("time").and_then(Value::as_i64).and_then(millis_to_rfc3339);
        let event_type = object.get("type").and_then(Value::as_str).unwrap_or("");
        let data = object.get("data");
        match event_type {
            "session/title" => {
                if let Some(title) = data
                    .and_then(|value| value.get("title"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                {
                    latest_title = Some(title.to_owned());
                }
            }
            "model/selection" => {
                if let Some(data) = data.and_then(Value::as_object) {
                    apply_model_hints(&mut hints, data);
                }
            }
            "request/header" => {
                if let Some(config) = data
                    .and_then(|value| value.pointer("/header/config"))
                    .and_then(Value::as_object)
                {
                    apply_model_hints(&mut hints, config);
                }
            }
            "compaction/summary" => {
                if let Some(summary) = data.and_then(|value| {
                    value
                        .get("summary")
                        .or_else(|| value.get("text"))
                        .and_then(Value::as_str)
                }) {
                    let trimmed = summary.trim();
                    if !trimmed.is_empty() {
                        hints.compaction_summary = Some(trimmed.to_owned());
                    }
                }
            }
            "user/message" => {
                let Some(data) = data.and_then(Value::as_object) else {
                    continue;
                };
                let parts = parse_dsh_content(data.get("content"));
                if parts.is_empty() {
                    continue;
                }
                let is_human = data
                    .get("source")
                    .and_then(|value| value.get("kind"))
                    .and_then(Value::as_str)
                    == Some("user");
                let message = Message::from_parts(Role::User, parts, timestamp);
                if is_human
                    && first_human_prompt.is_none()
                    && !message.text.trim().is_empty()
                    && !message.text.trim_start().starts_with('<')
                {
                    first_human_prompt = Some(message.text.clone());
                }
                messages.push(message);
            }
            "assistant/message" => {
                let Some(message_obj) = data
                    .and_then(|value| value.get("message"))
                    .and_then(Value::as_object)
                else {
                    continue;
                };
                if let Some(source) = message_obj.get("source").and_then(Value::as_object) {
                    apply_model_hints(&mut hints, source);
                }
                let parts = parse_dsh_content(message_obj.get("content"));
                if parts.is_empty() {
                    continue;
                }
                messages.push(Message::from_parts(Role::Assistant, parts, timestamp));
            }
            "tool/result" => {
                let Some(message_obj) = data
                    .and_then(|value| value.get("message"))
                    .and_then(Value::as_object)
                else {
                    continue;
                };
                let parts = parse_dsh_tool_result(message_obj);
                if parts.is_empty() {
                    continue;
                }
                messages.push(Message::from_parts(Role::Tool, parts, timestamp));
            }
            _ => {}
        }
    }

    let summary = latest_title
        .or(first_human_prompt)
        .map(|text| normalize(&text, 100))
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| normalize(&summarize_messages(&messages), 100));

    let modified_epoch = last_event_ms.map(|ms| ms as f64 / 1000.0);

    Ok(Session {
        tool: SourceTool::Dsh,
        session_id,
        cwd,
        start_timestamp,
        summary,
        messages,
        path: path.to_path_buf(),
        modified_epoch,
        hints,
    })
}

/// Build a canonical DSH V4 header and event stream from a portable session.
///
/// The emitted event log satisfies DSH's strict V4 header validation, message
/// shape validation, and turn/step/tool lifecycle invariants.
pub fn build_v4_records(
    session: &Session,
    session_id: &str,
    cwd: &str,
    start_ms: i64,
    mut next_id: impl FnMut() -> String,
) -> (Value, Vec<Value>) {
    let created_ms = start_ms.max(0);
    let mut header = Map::new();
    header.insert("type".to_owned(), json!("session"));
    header.insert("version".to_owned(), json!(CURRENT_FORMAT_VERSION));
    header.insert("id".to_owned(), json!(session_id));
    header.insert("createdAt".to_owned(), json!(created_ms));
    if !cwd.is_empty() && Path::new(cwd).is_absolute() {
        header.insert("cwd".to_owned(), json!(cwd));
    }
    header.insert("isSeeded".to_owned(), json!(false));
    header.insert("delegationDepth".to_owned(), json!(0));

    let provider = session
        .hints
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_PROVIDER)
        .to_owned();
    let model = session
        .hints
        .model
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_MODEL)
        .to_owned();

    let mut events = Vec::new();
    let mut seq: u64 = 0;
    let mut last_time = created_ms;
    let mut next_time = |timestamp: Option<&str>| -> i64 {
        let candidate = timestamp
            .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
            .map(|value| value.timestamp_millis())
            .unwrap_or(last_time);
        let monotonic = candidate.max(last_time).max(0);
        last_time = monotonic;
        monotonic
    };

    if session.hints.provider.is_some()
        || session.hints.model.is_some()
        || session.hints.thinking_level.is_some()
    {
        let mut selection = Map::new();
        selection.insert("provider".to_owned(), json!(&provider));
        selection.insert("model".to_owned(), json!(&model));
        if let Some(level) = session.hints.thinking_level {
            selection.insert("reasoningEffort".to_owned(), json!(level.as_str()));
        }
        events.push(json!({
            "type": "model/selection",
            "seq": seq,
            "time": next_time(None),
            "data": Value::Object(selection),
        }));
        seq += 1;
    }

    // Group messages into turns. Each new human user turn (when not carrying
    // only tool results for a pending assistant step) starts a fresh turn.
    let mut turn_number: u64 = 0;
    let mut turn_open = false;
    let mut step_number: u64 = 0;
    let mut step_open = false;
    let mut pending_tools: Vec<(String, String, String)> = Vec::new();

    let close_pending_tools = |events: &mut Vec<Value>,
                               seq: &mut u64,
                               turn: u64,
                               step: u64,
                               time: i64,
                               pending: &mut Vec<(String, String, String)>,
                               next_id: &mut dyn FnMut() -> String| {
        for (call_id, name, arguments) in pending.drain(..) {
            events.push(json!({
                "type": "tool/call",
                "seq": *seq,
                "time": time,
                "data": {
                    "turn": turn,
                    "step": step,
                    "callId": call_id,
                    "name": name,
                    "arguments": arguments,
                }
            }));
            *seq += 1;
            events.push(json!({
                "type": "tool/result",
                "seq": *seq,
                "time": time,
                "surfaceOp": "append",
                "data": {
                    "turn": turn,
                    "step": step,
                    "message": {
                        "id": next_id(),
                        "role": "tool",
                        "source": { "kind": "tool", "callId": call_id },
                        "toolCallId": call_id,
                        "content": [{ "type": "text", "text": "(missing tool result)" }],
                        "isError": true,
                    }
                }
            }));
            *seq += 1;
        }
    };

    let close_step = |events: &mut Vec<Value>,
                      seq: &mut u64,
                      turn: u64,
                      step: u64,
                      step_open: &mut bool,
                      time: i64,
                      pending: &mut Vec<(String, String, String)>,
                      next_id: &mut dyn FnMut() -> String| {
        if !*step_open {
            return;
        }
        close_pending_tools(events, seq, turn, step, time, pending, next_id);
        events.push(json!({
            "type": "step/end",
            "seq": *seq,
            "time": time,
            "data": { "turn": turn, "step": step }
        }));
        *seq += 1;
        *step_open = false;
    };

    let close_turn = |events: &mut Vec<Value>,
                      seq: &mut u64,
                      turn: u64,
                      turn_open: &mut bool,
                      step: u64,
                      step_open: &mut bool,
                      time: i64,
                      pending: &mut Vec<(String, String, String)>,
                      next_id: &mut dyn FnMut() -> String| {
        if !*turn_open {
            return;
        }
        close_step(events, seq, turn, step, step_open, time, pending, next_id);
        events.push(json!({
            "type": "turn/end",
            "seq": *seq,
            "time": time,
            "data": { "turn": turn, "reason": { "kind": "completed" } }
        }));
        *seq += 1;
        *turn_open = false;
    };

    // Coalesce consecutive Assistant messages (e.g. Codex splits reasoning,
    // text, custom_tool_call, and web_search_call into separate records before
    // emitting function_call_output) so every tool call advertised in the turn
    // remains open for its following tool results in the same DSH step.
    let mut coalesced: Vec<Message> = Vec::with_capacity(session.messages.len());
    for message in &session.messages {
        let parts = message.effective_parts();
        if parts.is_empty() {
            continue;
        }
        if message.role == Role::Assistant
            && coalesced
                .last()
                .is_some_and(|prev| prev.role == Role::Assistant)
        {
            let prev = coalesced.last_mut().expect("previous assistant message");
            let mut combined = prev.effective_parts();
            combined.extend(parts);
            let ts = prev.timestamp.clone().or_else(|| message.timestamp.clone());
            *prev = Message::from_parts(Role::Assistant, combined, ts);
        } else {
            coalesced.push(Message::from_parts(
                message.role,
                parts,
                message.timestamp.clone(),
            ));
        }
    }

    let mut used_call_ids: HashSet<String> = HashSet::new();

    for message in &coalesced {
        let time = next_time(message.timestamp.as_deref());
        let parts = message.effective_parts();
        if parts.is_empty() {
            continue;
        }

        match message.role {
            Role::Tool => {
                emit_tool_results_or_notes(
                    &parts,
                    &mut events,
                    &mut seq,
                    &mut turn_number,
                    &mut turn_open,
                    step_number,
                    step_open,
                    time,
                    &mut pending_tools,
                    &mut next_id,
                );
                if step_open && pending_tools.is_empty() {
                    close_step(
                        &mut events,
                        &mut seq,
                        turn_number,
                        step_number,
                        &mut step_open,
                        time,
                        &mut pending_tools,
                        &mut next_id,
                    );
                }
            }
            Role::User => {
                // Claude-style exports sometimes embed ToolResult blocks inside
                // a user turn. Match them against any pending tool calls first.
                let mut tool_results = Vec::new();
                let mut user_parts = Vec::new();
                for part in parts {
                    if matches!(part, ContentPart::ToolResult { .. }) {
                        tool_results.push(part);
                    } else {
                        user_parts.push(part);
                    }
                }
                if !tool_results.is_empty() {
                    emit_tool_results_or_notes(
                        &tool_results,
                        &mut events,
                        &mut seq,
                        &mut turn_number,
                        &mut turn_open,
                        step_number,
                        step_open,
                        time,
                        &mut pending_tools,
                        &mut next_id,
                    );
                    if step_open && pending_tools.is_empty() {
                        close_step(
                            &mut events,
                            &mut seq,
                            turn_number,
                            step_number,
                            &mut step_open,
                            time,
                            &mut pending_tools,
                            &mut next_id,
                        );
                    }
                }
                if !user_parts.is_empty() {
                    close_turn(
                        &mut events,
                        &mut seq,
                        turn_number,
                        &mut turn_open,
                        step_number,
                        &mut step_open,
                        time,
                        &mut pending_tools,
                        &mut next_id,
                    );
                    turn_number += 1;
                    step_number = 0;
                    turn_open = true;
                    events.push(json!({
                        "type": "turn/start",
                        "seq": seq,
                        "time": time,
                        "data": { "turn": turn_number }
                    }));
                    seq += 1;
                    let content = encode_user_blocks(&user_parts);
                    events.push(json!({
                        "type": "user/message",
                        "seq": seq,
                        "time": time,
                        "surfaceOp": "append",
                        "data": {
                            "id": next_id(),
                            "role": "user",
                            "content": content,
                            "source": { "kind": "user" },
                        }
                    }));
                    seq += 1;
                }
            }
            Role::Assistant => {
                if !turn_open {
                    turn_number += 1;
                    step_number = 0;
                    turn_open = true;
                    events.push(json!({
                        "type": "turn/start",
                        "seq": seq,
                        "time": time,
                        "data": { "turn": turn_number }
                    }));
                    seq += 1;
                }
                if step_open {
                    close_step(
                        &mut events,
                        &mut seq,
                        turn_number,
                        step_number,
                        &mut step_open,
                        time,
                        &mut pending_tools,
                        &mut next_id,
                    );
                }
                step_number += 1;
                step_open = true;
                events.push(json!({
                    "type": "step/start",
                    "seq": seq,
                    "time": time,
                    "data": { "turn": turn_number, "step": step_number }
                }));
                seq += 1;

                let mut content = Vec::new();
                let mut inline_tool_results = Vec::new();
                for part in parts {
                    match part {
                        ContentPart::Text(text) => {
                            if !text.is_empty() {
                                content.push(json!({ "type": "text", "text": text }));
                            }
                        }
                        ContentPart::Thinking { text, .. } => {
                            if !text.is_empty() {
                                content.push(json!({ "type": "reasoning", "text": text }));
                            }
                        }
                        ContentPart::ToolUse { id, name, input } => {
                            let call_id = unique_tool_call_id(&id, &mut used_call_ids, &mut next_id);
                            let name = if name.trim().is_empty() {
                                "tool".to_owned()
                            } else {
                                name
                            };
                            let arguments = match &input {
                                Value::String(raw) => raw.clone(),
                                other => serde_json::to_string(other)
                                    .unwrap_or_else(|_| "{}".to_owned()),
                            };
                            content.push(json!({
                                "type": "tool-call",
                                "id": call_id,
                                "name": name,
                                "arguments": arguments,
                            }));
                            pending_tools.push((call_id, name, arguments));
                        }
                        ContentPart::ToolResult { .. } => {
                            inline_tool_results.push(part);
                        }
                        ContentPart::Image { mime_type, .. } => {
                            let label = mime_type
                                .as_deref()
                                .map(|mime| format!("[image: {mime}]"))
                                .unwrap_or_else(|| "[image]".to_owned());
                            content.push(json!({ "type": "text", "text": label }));
                        }
                        ContentPart::Note { kind, text } => {
                            content.push(json!({
                                "type": "text",
                                "text": format!("[{kind}] {text}"),
                            }));
                        }
                    }
                }
                if content.is_empty() {
                    content.push(json!({ "type": "text", "text": "" }));
                }
                events.push(json!({
                    "type": "assistant/message",
                    "seq": seq,
                    "time": time,
                    "surfaceOp": "append",
                    "data": {
                        "turn": turn_number,
                        "step": step_number,
                        "message": {
                            "id": next_id(),
                            "role": "assistant",
                            "content": content,
                            "source": {
                                "kind": "model",
                                "provider": &provider,
                                "model": &model,
                            },
                        },
                        "stream": [],
                    }
                }));
                seq += 1;

                if !inline_tool_results.is_empty() {
                    emit_tool_results_or_notes(
                        &inline_tool_results,
                        &mut events,
                        &mut seq,
                        &mut turn_number,
                        &mut turn_open,
                        step_number,
                        step_open,
                        time,
                        &mut pending_tools,
                        &mut next_id,
                    );
                }

                if pending_tools.is_empty() {
                    close_step(
                        &mut events,
                        &mut seq,
                        turn_number,
                        step_number,
                        &mut step_open,
                        time,
                        &mut pending_tools,
                        &mut next_id,
                    );
                }
            }
        }
    }

    let end_time = last_time;
    close_turn(
        &mut events,
        &mut seq,
        turn_number,
        &mut turn_open,
        step_number,
        &mut step_open,
        end_time,
        &mut pending_tools,
        &mut next_id,
    );

    (Value::Object(header), events)
}

#[allow(clippy::too_many_arguments)]
fn emit_tool_results_or_notes(
    parts: &[ContentPart],
    events: &mut Vec<Value>,
    seq: &mut u64,
    turn_number: &mut u64,
    turn_open: &mut bool,
    step_number: u64,
    step_open: bool,
    time: i64,
    pending_tools: &mut Vec<(String, String, String)>,
    next_id: &mut dyn FnMut() -> String,
) {
    let mut extra_images = Vec::new();
    let mut unmatched_notes = Vec::new();
    for part in parts {
        match part {
            ContentPart::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => {
                let matched = if step_open {
                    pending_tools
                        .iter()
                        .position(|(id, _, _)| !tool_use_id.is_empty() && id == tool_use_id)
                        .or_else(|| {
                            if tool_use_id.is_empty() && !pending_tools.is_empty() {
                                Some(0)
                            } else {
                                None
                            }
                        })
                } else {
                    None
                };
                if let Some(index) = matched {
                    let (call_id, name, arguments) = pending_tools.remove(index);
                    events.push(json!({
                        "type": "tool/call",
                        "seq": *seq,
                        "time": time,
                        "data": {
                            "turn": *turn_number,
                            "step": step_number,
                            "callId": call_id,
                            "name": name,
                            "arguments": arguments,
                        }
                    }));
                    *seq += 1;
                    events.push(json!({
                        "type": "tool/result",
                        "seq": *seq,
                        "time": time,
                        "surfaceOp": "append",
                        "data": {
                            "turn": *turn_number,
                            "step": step_number,
                            "message": {
                                "id": next_id(),
                                "role": "tool",
                                "source": { "kind": "tool", "callId": call_id },
                                "toolCallId": call_id,
                                "content": [{ "type": "text", "text": content }],
                                "isError": is_error,
                            }
                        }
                    }));
                    *seq += 1;
                } else {
                    let label = if *is_error {
                        "tool error"
                    } else {
                        "tool result"
                    };
                    let text = if tool_use_id.is_empty() {
                        format!("[{label}] {content}")
                    } else {
                        format!("[{label} {tool_use_id}] {content}")
                    };
                    unmatched_notes.push(json!({ "type": "text", "text": text }));
                }
            }
            ContentPart::Image { mime_type, .. } => {
                let label = mime_type
                    .as_deref()
                    .map(|mime| format!("[image: {mime}]"))
                    .unwrap_or_else(|| "[image]".to_owned());
                extra_images.push(json!({ "type": "text", "text": label }));
            }
            ContentPart::Text(text) if !text.is_empty() => {
                unmatched_notes.push(json!({ "type": "text", "text": text }));
            }
            ContentPart::Note { kind, text } => {
                unmatched_notes.push(json!({
                    "type": "text",
                    "text": format!("[{kind}] {text}"),
                }));
            }
            _ => {}
        }
    }
    unmatched_notes.extend(extra_images);
    if !unmatched_notes.is_empty() && !step_open {
        if !*turn_open {
            *turn_number += 1;
            *turn_open = true;
            events.push(json!({
                "type": "turn/start",
                "seq": *seq,
                "time": time,
                "data": { "turn": *turn_number }
            }));
            *seq += 1;
        }
        events.push(json!({
            "type": "user/message",
            "seq": *seq,
            "time": time,
            "surfaceOp": "append",
            "data": {
                "id": next_id(),
                "role": "user",
                "content": unmatched_notes,
                "source": { "kind": "user" },
            }
        }));
        *seq += 1;
    }
}

fn unique_tool_call_id(
    raw: &str,
    used: &mut HashSet<String>,
    next_id: &mut dyn FnMut() -> String,
) -> String {
    let base = if raw.trim().is_empty() {
        format!("call-{}", next_id())
    } else {
        raw.to_owned()
    };
    if used.insert(base.clone()) {
        return base;
    }
    let mut suffix = 2_usize;
    loop {
        let candidate = format!("{base}-{suffix}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        suffix += 1;
    }
}

fn encode_user_blocks(parts: &[ContentPart]) -> Vec<Value> {
    let mut blocks = Vec::new();
    for part in parts {
        match part {
            ContentPart::Text(text) => {
                if !text.is_empty() {
                    blocks.push(json!({ "type": "text", "text": text }));
                }
            }
            ContentPart::Thinking { text, .. } => {
                if !text.is_empty() {
                    blocks.push(json!({ "type": "text", "text": text }));
                }
            }
            ContentPart::Image { mime_type, .. } => {
                let label = mime_type
                    .as_deref()
                    .map(|mime| format!("[image: {mime}]"))
                    .unwrap_or_else(|| "[image]".to_owned());
                blocks.push(json!({ "type": "text", "text": label }));
            }
            ContentPart::Note { kind, text } => {
                blocks.push(json!({
                    "type": "text",
                    "text": format!("[{kind}] {text}"),
                }));
            }
            ContentPart::ToolUse { id, name, input } => {
                let args = serde_json::to_string(input).unwrap_or_else(|_| "{}".to_owned());
                blocks.push(json!({
                    "type": "text",
                    "text": format!("[tool call {name} {id}] {args}"),
                }));
            }
            ContentPart::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => {
                let label = if *is_error { "tool error" } else { "tool result" };
                blocks.push(json!({
                    "type": "text",
                    "text": format!("[{label} {tool_use_id}] {content}"),
                }));
            }
        }
    }
    if blocks.is_empty() {
        blocks.push(json!({ "type": "text", "text": "" }));
    }
    blocks
}

/// Write a new DSH session file (refusing overwrite). Uses checksummed
/// Zstandard frames when `path` ends with `.zstd`, or plain JSONL otherwise.
pub fn write_new_records(path: &Path, header: &Value, events: &[Value]) -> Result<()> {
    let bytes = encode_records(path, header, events)?;
    create_bytes(path, &bytes)
}

/// Rewrite the header `cwd` of a DSH session file (plain or `.zstd`) and write
/// atomically to `destination`.
pub fn rewrite_cwd(
    source: &Path,
    destination: &Path,
    rewrite: impl FnOnce(&str) -> Result<String>,
) -> Result<()> {
    let mut records = read_records(source)?;
    let header = records
        .first_mut()
        .and_then(Value::as_object_mut)
        .ok_or_else(|| anyhow!("DSH session log missing header: {}", source.display()))?;
    if header.get("type").and_then(Value::as_str) != Some("session") {
        bail!(
            "DSH session log does not start with a session header: {}",
            source.display()
        );
    }
    let current = header
        .get("cwd")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let updated = rewrite(&current)?;
    if !updated.is_empty() && Path::new(&updated).is_absolute() {
        header.insert("cwd".to_owned(), Value::String(updated));
    }
    let header_value = records.remove(0);
    let bytes = encode_records(destination, &header_value, &records)?;
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    atomic_write_bytes(destination, &bytes)
}

/// Encode header and event records as either concatenated checksummed Zstandard
/// frames (`.zstd`) or plain newline-delimited JSONL.
pub fn encode_records(path: &Path, header: &Value, events: &[Value]) -> Result<Vec<u8>> {
    let header_line = format!(
        "{}\n",
        serde_json::to_string(header).context("serializing DSH session header")?
    );
    let mut event_lines = String::new();
    for event in events {
        event_lines.push_str(
            &serde_json::to_string(event).context("serializing DSH session event")?,
        );
        event_lines.push('\n');
    }

    if is_zstd_path(path) {
        let mut out = compress_zstd_frame(header_line.as_bytes())?;
        if !event_lines.is_empty() {
            out.extend_from_slice(&compress_zstd_frame(event_lines.as_bytes())?);
        }
        Ok(out)
    } else {
        let mut out = header_line.into_bytes();
        out.extend_from_slice(event_lines.as_bytes());
        Ok(out)
    }
}

fn is_zstd_path(path: &Path) -> bool {
    path.extension() == Some(OsStr::new("zstd"))
}

fn compress_zstd_frame(input: &[u8]) -> Result<Vec<u8>> {
    let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 0)
        .context("initializing zstd frame encoder")?;
    encoder
        .include_checksum(true)
        .context("enabling zstd frame checksum")?;
    encoder
        .write_all(input)
        .context("compressing DSH zstd frame")?;
    encoder.finish().context("finishing DSH zstd frame")
}

/// Read all JSON object records from a plain or Zstandard-compressed DSH session file.
pub fn read_records(path: &Path) -> Result<Vec<Value>> {
    let raw = fs::read(path).with_context(|| format!("reading DSH session {}", path.display()))?;
    let bytes = if is_zstd_path(path) || has_zstd_magic(&raw) {
        decompress_zstd_concat(&raw)
            .with_context(|| format!("decompressing DSH zstd session {}", path.display()))?
    } else {
        raw
    };
    let text = String::from_utf8_lossy(&bytes);
    let mut records = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if value.is_object() {
            records.push(value);
        }
    }
    Ok(records)
}

fn has_zstd_magic(bytes: &[u8]) -> bool {
    bytes.len() >= 4 && u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) == ZSTD_MAGIC
}

/// Decompress concatenated Zstandard frames, tolerating an incomplete torn
/// final frame by decoding all structurally complete leading frames.
fn decompress_zstd_concat(bytes: &[u8]) -> Result<Vec<u8>> {
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let mut decoder = zstd::stream::read::Decoder::new(Cursor::new(bytes))
        .context("creating zstd decoder")?;
    let mut output = Vec::new();
    if decoder.read_to_end(&mut output).is_ok() {
        return Ok(output);
    }

    // Fallback: scan structurally complete frames (matching DSH's scanZstdFrames)
    // so a crash-truncated tail frame does not hide the committed prefix.
    let frames = scan_complete_zstd_frames(bytes)?;
    if frames.is_empty() {
        bail!("corrupt or truncated Zstandard session log");
    }
    let mut recovered = Vec::new();
    for (start, end) in frames {
        let mut frame_decoder = zstd::stream::read::Decoder::new(Cursor::new(&bytes[start..end]))
            .context("creating zstd frame decoder")?;
        frame_decoder
            .read_to_end(&mut recovered)
            .context("decompressing complete zstd frame")?;
    }
    Ok(recovered)
}

fn scan_complete_zstd_frames(buffer: &[u8]) -> Result<Vec<(usize, usize)>> {
    let mut frames = Vec::new();
    let mut offset = 0;
    while offset < buffer.len() {
        let start = offset;
        if buffer.len() - offset < 4 {
            break;
        }
        let magic = u32::from_le_bytes([
            buffer[offset],
            buffer[offset + 1],
            buffer[offset + 2],
            buffer[offset + 3],
        ]);
        if magic != ZSTD_MAGIC {
            bail!("invalid Zstandard frame magic at byte {offset}");
        }
        offset += 4;
        if offset == buffer.len() {
            break;
        }
        let descriptor = buffer[offset];
        offset += 1;
        if (descriptor & 0x18) != 0 {
            bail!("reserved Zstandard frame header bit at byte {}", offset - 1);
        }
        let content_size_flag = (descriptor >> 6) as usize;
        let single_segment = (descriptor & 0x20) != 0;
        let checksum = (descriptor & 0x04) != 0;
        let dict_flag = (descriptor & 0x03) as usize;
        let dict_bytes = if dict_flag == 3 { 4 } else { dict_flag };
        let content_size_bytes = if content_size_flag == 0 {
            usize::from(single_segment)
        } else {
            1 << content_size_flag
        };
        let remaining_header = usize::from(!single_segment) + dict_bytes + content_size_bytes;
        if buffer.len() - offset < remaining_header {
            break;
        }
        offset += remaining_header;

        let mut complete = false;
        loop {
            if buffer.len() - offset < 3 {
                break;
            }
            let block_header = u32::from(buffer[offset])
                | (u32::from(buffer[offset + 1]) << 8)
                | (u32::from(buffer[offset + 2]) << 16);
            offset += 3;
            let last_block = (block_header & 1) != 0;
            let block_type = (block_header >> 1) & 0x03;
            let block_size = (block_header >> 3) as usize;
            if block_type == 0x03 {
                bail!("reserved Zstandard block type at byte {}", offset - 3);
            }
            let payload_bytes = if block_type == 0x01 { 1 } else { block_size };
            if buffer.len() - offset < payload_bytes {
                break;
            }
            offset += payload_bytes;
            if last_block {
                complete = true;
                break;
            }
        }
        if !complete {
            break;
        }
        if checksum {
            if buffer.len() - offset < 4 {
                break;
            }
            offset += 4;
        }
        frames.push((start, offset));
    }
    Ok(frames)
}

fn millis_to_rfc3339(millis: i64) -> Option<String> {
    DateTime::<Utc>::from_timestamp_millis(millis)
        .map(|dt| dt.to_rfc3339_opts(SecondsFormat::Millis, true))
}

fn apply_model_hints(hints: &mut SessionHints, map: &Map<String, Value>) {
    if let Some(provider) = map
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        hints.provider = Some(provider.to_owned());
    }
    if let Some(model) = map
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        hints.model = Some(model.to_owned());
    }
    if let Some(effort) = map
        .get("reasoningEffort")
        .and_then(Value::as_str)
        .and_then(|value| value.parse::<ThinkingLevel>().ok())
    {
        hints.thinking_level = Some(effort);
    }
}

fn parse_dsh_content(value: Option<&Value>) -> Vec<ContentPart> {
    let Some(value) = value else {
        return Vec::new();
    };
    let Some(items) = value.as_array() else {
        return content_parts(value);
    };
    let mut parts = Vec::new();
    for item in items {
        let Some(object) = item.as_object() else {
            parts.extend(content_parts(item));
            continue;
        };
        match object.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = object
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                {
                    parts.push(ContentPart::Text(text.to_owned()));
                }
            }
            Some("reasoning") => {
                if let Some(text) = object
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                {
                    parts.push(ContentPart::Thinking {
                        text: text.to_owned(),
                        signature: None,
                    });
                }
            }
            Some("tool-call") => {
                let id = object
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let name = object
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let input = object_or_json(
                    object
                        .get("arguments")
                        .cloned()
                        .unwrap_or_else(|| json!({})),
                );
                parts.push(ContentPart::ToolUse { id, name, input });
            }
            Some("image") => {
                if let Some(attachment) = object.get("attachment").and_then(Value::as_object) {
                    parts.push(attachment_note("image", attachment));
                } else {
                    parts.extend(content_parts(item));
                }
            }
            Some("file") => {
                if let Some(attachment) = object.get("attachment").and_then(Value::as_object) {
                    parts.push(attachment_note("file", attachment));
                } else {
                    parts.extend(content_parts(item));
                }
            }
            _ => parts.extend(content_parts(item)),
        }
    }
    parts
}

fn attachment_note(kind: &str, attachment: &Map<String, Value>) -> ContentPart {
    let mut fields = Vec::new();
    if let Some(name) = attachment
        .get("name")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        fields.push(name.to_owned());
    }
    if let Some(media) = attachment
        .get("mediaType")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        fields.push(media.to_owned());
    }
    if let Some(id) = attachment
        .get("attachmentId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        fields.push(id.to_owned());
    }
    let text = if fields.is_empty() {
        format!("[{kind}]")
    } else {
        fields.join(" ")
    };
    ContentPart::Note {
        kind: kind.to_owned(),
        text,
    }
}

fn parse_dsh_tool_result(message: &Map<String, Value>) -> Vec<ContentPart> {
    // V4 first-class tool-role message
    if message.get("role").and_then(Value::as_str) == Some("tool") {
        let call_id = message
            .get("toolCallId")
            .or_else(|| message.get("source").and_then(|value| value.get("callId")))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let is_error = message
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let inner = parse_dsh_content(message.get("content"));
        let mut texts = Vec::new();
        let mut extras = Vec::new();
        for part in inner {
            match part {
                ContentPart::Text(text) => texts.push(text),
                ContentPart::Image { .. } | ContentPart::Note { .. } => extras.push(part),
                other => {
                    if let Some(text) = other.searchable_text() {
                        texts.push(text.to_owned());
                    }
                }
            }
        }
        let mut out = vec![ContentPart::ToolResult {
            tool_use_id: call_id,
            content: texts.join("\n"),
            is_error,
        }];
        out.extend(extras);
        return out;
    }

    // Historical V0–V3 wrapper shape: role == "user", content == [{ type: "tool-result", ... }]
    if let Some(items) = message.get("content").and_then(Value::as_array) {
        let mut out = Vec::new();
        for item in items {
            let Some(wrapper) = item.as_object() else {
                continue;
            };
            if wrapper.get("type").and_then(Value::as_str) == Some("tool-result") {
                let call_id = wrapper
                    .get("toolCallId")
                    .or_else(|| message.get("source").and_then(|value| value.get("callId")))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let is_error = wrapper
                    .get("isError")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let inner = parse_dsh_content(wrapper.get("content"));
                let text = inner
                    .iter()
                    .filter_map(ContentPart::searchable_text)
                    .collect::<Vec<_>>()
                    .join("\n");
                out.push(ContentPart::ToolResult {
                    tool_use_id: call_id,
                    content: text,
                    is_error,
                });
            }
        }
        if !out.is_empty() {
            return out;
        }
    }

    Vec::new()
}

/// Select the highest canonical generation file per DSH session directory.
pub fn select_highest_generations(paths: Vec<std::path::PathBuf>) -> Vec<std::path::PathBuf> {
    let mut best: HashMap<std::path::PathBuf, (u64, bool, std::path::PathBuf)> = HashMap::new();
    for path in paths {
        let Some(parent) = path.parent() else {
            continue;
        };
        let Some((version, is_zstd)) = path
            .file_name()
            .and_then(OsStr::to_str)
            .and_then(parse_canonical_log_filename)
        else {
            continue;
        };
        let key = parent.to_path_buf();
        match best.get(&key) {
            Some((best_version, best_zstd, best_path))
                if (*best_version, *best_zstd, best_path.as_os_str())
                    > (version, is_zstd, path.as_os_str()) => {}
            _ => {
                best.insert(key, (version, is_zstd, path));
            }
        }
    }
    let mut selected: Vec<_> = best.into_values().map(|(_, _, path)| path).collect();
    selected.sort();
    selected
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use tempfile::tempdir;

    use super::*;

    #[test]
    fn encode_segment_matches_dsh_rules() {
        assert_eq!(encode_segment("session-1_2.3").unwrap(), "session-1_2.3");
        assert_eq!(encode_segment(".").unwrap(), "~002E");
        assert_eq!(encode_segment("..").unwrap(), "~002E~002E");
        assert_eq!(encode_segment("a/b~c").unwrap(), "a~002Fb~007Ec");
        assert!(encode_segment("").is_err());
    }

    #[test]
    fn project_key_matches_dsh_rules() {
        assert_eq!(
            project_key("/home/cj/Projects/agent-loader").unwrap(),
            "--home-cj-Projects-agent-loader--"
        );
        assert_eq!(project_key("/").unwrap(), "--root--");
        assert_eq!(
            project_key("C:\\Users\\demo\\my repo").unwrap(),
            "--C-Users-demo-my~0020repo--"
        );
        assert_eq!(project_dir_name("").unwrap(), "_no-cwd");
        let long = format!("/{}", "a".repeat(300));
        let key = project_key(&long).unwrap();
        assert_eq!(key.len(), 255);
        assert!(key.starts_with("--") && key.ends_with("--"));
    }

    #[test]
    fn canonical_log_filename_parsing() {
        assert_eq!(parse_canonical_log_filename("session.jsonl"), Some((0, false)));
        assert_eq!(
            parse_canonical_log_filename("session.jsonl.zstd"),
            Some((0, true))
        );
        assert_eq!(
            parse_canonical_log_filename("session.v4.jsonl.zstd"),
            Some((4, true))
        );
        assert_eq!(
            parse_canonical_log_filename("session.v12.jsonl"),
            Some((12, false))
        );
        assert_eq!(parse_canonical_log_filename("session.v0.jsonl"), None);
        assert_eq!(parse_canonical_log_filename("session.v01.jsonl.zstd"), None);
        assert_eq!(parse_canonical_log_filename("session.V4.jsonl"), None);
        assert_eq!(parse_canonical_log_filename("session.lock"), None);
    }

    #[test]
    fn zstd_v4_round_trip_preserves_messages_tools_thinking_and_hints() {
        let dir = tempdir().unwrap();
        let file = dir.path().join(CURRENT_ZSTD_FILENAME);
        let source = Session {
            tool: SourceTool::Dsh,
            session_id: "dsh-session-1".to_owned(),
            cwd: PathBuf::from("/workspace/demo"),
            start_timestamp: Some("2026-12-01T10:00:00.000Z".to_owned()),
            summary: "Fix parser".to_owned(),
            messages: vec![
                Message::plain(
                    Role::User,
                    "Fix parser",
                    Some("2026-12-01T10:00:01.000Z".to_owned()),
                ),
                Message::from_parts(
                    Role::Assistant,
                    vec![
                        ContentPart::Thinking {
                            text: "inspecting token stream".to_owned(),
                            signature: None,
                        },
                        ContentPart::Text("Checking the file.".to_owned()),
                        ContentPart::ToolUse {
                            id: "call_1".to_owned(),
                            name: "read_file".to_owned(),
                            input: json!({"path": "src/main.rs"}),
                        },
                    ],
                    Some("2026-12-01T10:00:02.000Z".to_owned()),
                ),
                Message::from_parts(
                    Role::Tool,
                    vec![ContentPart::ToolResult {
                        tool_use_id: "call_1".to_owned(),
                        content: "fn main() {}".to_owned(),
                        is_error: false,
                    }],
                    Some("2026-12-01T10:00:03.000Z".to_owned()),
                ),
                Message::plain(
                    Role::Assistant,
                    "All fixed.",
                    Some("2026-12-01T10:00:04.000Z".to_owned()),
                ),
            ],
            path: file.clone(),
            modified_epoch: None,
            hints: SessionHints {
                model: Some("deepseek-reasoner".to_owned()),
                provider: Some("deepseek-official".to_owned()),
                thinking_level: Some(ThinkingLevel::High),
                ..SessionHints::default()
            },
        };

        let mut counter = 0_u64;
        let (header, events) = build_v4_records(
            &source,
            "dsh-session-1",
            "/workspace/demo",
            1_796_119_200_000,
            || {
                counter += 1;
                format!("msg-{counter}")
            },
        );
        write_new_records(&file, &header, &events).unwrap();

        // Confirm physical encoding is checksummed multi-frame zstd.
        let raw = fs::read(&file).unwrap();
        assert!(has_zstd_magic(&raw));
        let frames = scan_complete_zstd_frames(&raw).unwrap();
        assert_eq!(frames.len(), 2);

        let parsed = parse(&file).unwrap();
        assert_eq!(parsed.tool, SourceTool::Dsh);
        assert_eq!(parsed.session_id, "dsh-session-1");
        assert_eq!(parsed.cwd, PathBuf::from("/workspace/demo"));
        assert_eq!(parsed.summary, "Fix parser");
        assert_eq!(parsed.hints.provider.as_deref(), Some("deepseek-official"));
        assert_eq!(parsed.hints.model.as_deref(), Some("deepseek-reasoner"));
        assert_eq!(parsed.hints.thinking_level, Some(ThinkingLevel::High));
        assert_eq!(parsed.messages.len(), 4);
        assert_eq!(parsed.messages[0].role, Role::User);
        assert_eq!(parsed.messages[1].role, Role::Assistant);
        assert_eq!(parsed.messages[2].role, Role::Tool);
        assert_eq!(parsed.messages[3].role, Role::Assistant);
    }

    #[test]
    fn parse_supports_legacy_v3_tool_result_wrapper_and_torn_zstd_tail() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("session.v3.jsonl.zstd");
        let header = json!({
            "type": "session",
            "version": 3,
            "id": "legacy-v3",
            "createdAt": 1700000000000_i64,
            "cwd": "/workspace/old",
            "isSeeded": false,
            "origin": "subagent",
            "delegationDepth": 1
        });
        let events = vec![
            json!({
                "type": "user/message",
                "seq": 0,
                "time": 1700000001000_i64,
                "surfaceOp": "append",
                "data": {
                    "id": "u1",
                    "role": "user",
                    "content": [{"type": "text", "text": "check status"}],
                    "source": {"kind": "user"}
                }
            }),
            json!({
                "type": "tool/result",
                "seq": 1,
                "time": 1700000002000_i64,
                "surfaceOp": "append",
                "data": {
                    "turn": 1,
                    "step": 1,
                    "message": {
                        "id": "t1",
                        "role": "user",
                        "source": {"kind": "tool", "callId": "c1"},
                        "content": [{
                            "type": "tool-result",
                            "toolCallId": "c1",
                            "content": [{"type": "text", "text": "clean"}],
                            "isError": false
                        }]
                    }
                }
            }),
        ];
        let mut bytes = encode_records(&file, &header, &events).unwrap();
        // Append a torn final zstd frame (valid magic + truncated header).
        bytes.extend_from_slice(&[0x28, 0xB5, 0x2F, 0xFD, 0x24]);
        fs::write(&file, &bytes).unwrap();

        let parsed = parse(&file).unwrap();
        assert_eq!(parsed.session_id, "legacy-v3");
        assert!(parsed.is_catalog_child());
        assert_eq!(parsed.messages.len(), 2);
        assert_eq!(parsed.messages[1].role, Role::Tool);
        assert_eq!(
            parsed.messages[1].parts,
            vec![ContentPart::ToolResult {
                tool_use_id: "c1".to_owned(),
                content: "clean".to_owned(),
                is_error: false,
            }]
        );
    }

    #[test]
    fn select_highest_generations_keeps_only_newest_per_session_dir() {
        let root = PathBuf::from("/tmp/dsh/--proj--/s1");
        let chosen = select_highest_generations(vec![
            root.join("session.jsonl.zstd"),
            root.join("session.v3.jsonl.zstd"),
            root.join("session.v4.jsonl.zstd"),
        ]);
        assert_eq!(chosen, vec![root.join("session.v4.jsonl.zstd")]);
    }
}

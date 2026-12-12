//! OpenAI Codex (`codex-rs`) rollout JSONL adapter.
//!
//! Source baseline: Codex CLI 0.153.4. Each rollout file is a JSONL of
//! `RolloutLine` records: a top-level `timestamp` plus a flattened
//! `RolloutItem` tagged as `{"type": ..., "payload": ...}`. Known kinds include
//! `session_meta`, `response_item`, `compacted`, `turn_context`, and
//! `event_msg`. Newer kinds such as `world_state` degrade to opaque unknowns.
//!
//! The adapter is intentionally **forward-compatible**: known item kinds and
//! the few event/response sub-variants it cares about are strongly typed, while
//! every unrecognized field is preserved verbatim in an `extra` bag and every
//! unknown item kind degrades to an opaque `CodexItem::Unknown` that retains the
//! fields beyond the audited source. Only the lossy `Session` contract is
//! produced: canonical id and cwd from the first SessionMeta, user/assistant
//! response messages, and native title/preview precedence.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::domain::{ContentPart, Message, Role, Session, SourceTool};
use crate::formats::{
    compaction_note, content_parts, first_text_from_content, normalize, parsed_message,
    read_jsonl_values, summarize_messages,
};

/// Sentinel Codex prepends to a synthesized user message body
/// (`protocol/src/protocol.rs:108`). Stripped when deriving a lossy preview,
/// matching `state/src/extract.rs:113-118`.
const USER_MESSAGE_BEGIN: &str = "## My request for Codex:";

/// Image-only placeholder used by the native preview extractor
/// (`state/src/extract.rs:131`, `IMAGE_ONLY_USER_MESSAGE_PLACEHOLDER`).
const IMAGE_ONLY_PLACEHOLDER: &str = "[Image]";

/// A classified Codex rollout line item. Known kinds are strongly typed; the
/// `Unknown` arm preserves the raw line so forward-compat drift never loses
/// data and never aborts the parse.
#[derive(Debug, Clone, PartialEq)]
pub enum CodexItem {
    SessionMeta(CodexSessionMeta),
    ResponseMessage {
        message: CodexResponseMessage,
        from_event: bool,
    },
    FunctionCall {
        call_id: String,
        name: String,
        arguments: Value,
    },
    FunctionCallOutput {
        call_id: String,
        output: Value,
    },
    Reasoning {
        text: String,
    },
    Compacted {
        text: String,
    },
    UserMessage(CodexUserMessageEvent),
    ThreadNameUpdated(CodexThreadNameUpdatedEvent),
    TurnContext(CodexTurnContext),
    Unknown {
        type_tag: Option<String>,
        raw: Value,
    },
}

/// typed; unrecognized fields (`git`, `source`, `agent_*`, lineage, future
/// fields) are preserved in `extra`.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct CodexSessionMeta {
    pub id: String,
    #[serde(default)]
    pub timestamp: String,
    #[serde(default)]
    pub cwd: PathBuf,
    #[serde(default)]
    pub originator: String,
    #[serde(default)]
    pub cli_version: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// `TurnContextItem`. Only `cwd` is load-bearing for the adapter; the remaining
/// required/optional fields (`approval_policy`, `sandbox_policy`, `model`,
/// `summary`, `turn_id`, …) are preserved in `extra`.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct CodexTurnContext {
    #[serde(default)]
    pub cwd: PathBuf,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// `ResponseItem::Message`. `content` is kept opaque so the shared
/// `first_text_from_content` helper can pull the first `input_text`/
/// `output_text` block regardless of wire shape; unknown fields (`id`, `phase`)
/// land in `extra`.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct CodexResponseMessage {
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub content: Value,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// `EventMsg::UserMessage` — the native source of the thread preview
/// (`state/src/extract.rs:89-99`).
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct CodexUserMessageEvent {
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub images: Vec<Value>,
    #[serde(default)]
    pub local_images: Vec<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// `EventMsg::ThreadNameUpdated` — overrides the thread title
/// (`state/src/extract.rs:100-106`). `thread_id` is left to `extra` so a
/// missing/renamed id never drops the title.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct CodexThreadNameUpdatedEvent {
    #[serde(default)]
    pub thread_name: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Parse a Codex rollout `.jsonl` file into the lossy `Session` contract.
///
/// Known `session_meta`, `turn_context`, `response_item` message, and
/// `event_msg` `user_message`/`thread_name_updated` payloads are strongly
/// typed; all other item kinds and any known-typed payload that fails strict
/// deserialization are preserved internally as `CodexItem::Unknown` and dropped
/// from the lossy output. Malformed JSON lines are isolated by
/// `read_jsonl_values`. Archived rollout paths and empty/non-session files
/// return errors so the caller can isolate them rather than crash a listing.
pub fn parse(path: &Path) -> Result<Session> {
    // Archive scoping (`rollout/src/helpers.rs:55-60`): any path component named
    // `archived_sessions` marks an archived rollout the catalog excludes.
    if path
        .components()
        .any(|component| component.as_os_str() == "archived_sessions")
    {
        bail!("codex rollout under archived_sessions: {}", path.display());
    }

    let metadata =
        fs::metadata(path).with_context(|| format!("reading codex rollout {}", path.display()))?;
    if !metadata.is_file() {
        bail!("codex rollout is not a regular file: {}", path.display());
    }

    let values = read_jsonl_values(path)?;
    if values.is_empty() {
        // Distinguish a genuinely empty file (`recorder.rs:860-861`) from a file
        // whose lines are all malformed/non-object (which simply yields nothing).
        let content = fs::read_to_string(path).unwrap_or_default();
        if content.trim().is_empty() {
            bail!("empty codex session file: {}", path.display());
        }
    }

    let mut session_meta: Option<CodexSessionMeta> = None;
    let mut messages: Vec<Message> = Vec::new();
    let mut first_user_message: Option<String> = None;
    let mut thread_title: Option<String> = None;
    let mut first_line_timestamp: Option<String> = None;
    let mut hints = crate::domain::SessionHints::default();
    let mut compaction_summary = None;
    let mut previous_assistant_from_event: Option<bool> = None;

    for value in values {
        let timestamp = value
            .get("timestamp")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if first_line_timestamp.is_none() {
            first_line_timestamp.clone_from(&timestamp);
        }
        match classify_line(value) {
            CodexItem::SessionMeta(meta) => {
                // First SessionMeta sets the canonical thread id; later
                // forked-embedded metas with a different id are ignored
                // (`state/src/extract.rs:62-66`).
                if session_meta.is_none() {
                    apply_codex_hints(&mut hints, &meta.extra);
                    if codex_source_is_subagent(meta.extra.get("source")) {
                        hints.session_kind = Some("subagent".to_owned());
                    }
                    session_meta = Some(meta);
                }
            }
            CodexItem::ResponseMessage { message, from_event } => {
                if let Some(projected) = project_message(&message, timestamp.as_deref()) {
                    let complementary = duplicate_assistant_text(&messages, &projected)
                        && previous_assistant_from_event
                            .is_some_and(|previous| previous != from_event);
                    if complementary {
                        previous_assistant_from_event = Some(from_event);
                    } else {
                        let remember = assistant_text_message(&projected);
                        messages.push(projected);
                        if remember {
                            previous_assistant_from_event = Some(from_event);
                        }
                    }
                }
            }
            CodexItem::FunctionCall {
                call_id,
                name,
                arguments,
            } => messages.push(Message::from_parts(
                Role::Assistant,
                vec![ContentPart::ToolUse {
                    id: call_id,
                    name,
                    input: arguments,
                }],
                timestamp.clone(),
            )),
            CodexItem::FunctionCallOutput { call_id, output } => {
                messages.push(project_function_output(call_id, output, timestamp.clone()));
            }
            CodexItem::Compacted { text } => {
                if !text.is_empty() {
                    compaction_summary = Some(text);
                }
            }
            CodexItem::Reasoning { text } => messages.push(Message::from_parts(
                Role::Assistant,
                vec![ContentPart::Thinking {
                    text,
                    signature: None,
                }],
                timestamp.clone(),
            )),
            CodexItem::UserMessage(user) => {
                if first_user_message.is_none() {
                    if let Some(preview) = user_message_preview(&user) {
                        first_user_message = Some(preview);
                    }
                }
                attach_event_images(&mut messages, &user);
            }
            CodexItem::ThreadNameUpdated(updated) => {
                if let Some(name) = updated.thread_name.as_deref() {
                    let trimmed = name.trim();
                    if !trimmed.is_empty() {
                        thread_title = Some(trimmed.to_owned());
                    }
                }
            }
            CodexItem::TurnContext(context) => apply_codex_hints(&mut hints, &context.extra),
            // Unknown item kinds and known kinds that failed strict
            // deserialization are preserved as raw values and intentionally
            // dropped from the lossy `Session` contract.
            CodexItem::Unknown { .. } => {}
        }
    }

    let session_id = session_meta
        .as_ref()
        .map(|meta| meta.id.clone())
        .filter(|id| !id.is_empty())
        .or_else(|| filename_uuid(path))
        .with_context(|| format!("codex rollout missing session id: {}", path.display()))?;

    // Canonical metadata/listing cwd is SessionMeta-primary; TurnContext only
    // supplies cwd when the meta value is absent.
    let cwd = session_meta
        .as_ref()
        .and_then(|meta| nonempty_path(&meta.cwd))
        .or_else(|| path.parent().map(Path::to_path_buf))
        .unwrap_or_default();

    let start_timestamp = session_meta
        .as_ref()
        .map(|meta| meta.timestamp.clone())
        .filter(|timestamp| !timestamp.is_empty())
        .or(first_line_timestamp);

    if let Some(summary) = compaction_summary.as_deref() {
        hints.compaction_summary = Some(summary.to_owned());
        if let Some(note) = compaction_note(Some(summary)) {
            messages.insert(0, note);
        }
    }

    let summary = summary_for(
        thread_title.as_deref(),
        first_user_message.as_deref(),
        &messages,
    );
    let modified_epoch = Some(metadata_epoch(&metadata));

    Ok(Session {
        tool: SourceTool::Codex,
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

/// Classify a raw rollout line into a known typed item or an opaque unknown.
/// A line whose `type` names a known kind but whose payload fails strict
/// deserialization degrades to `Unknown` carrying the raw line, so the value is
/// never lost and the parse never aborts.
fn classify_line(record: Value) -> CodexItem {
    let type_tag = record
        .get("type")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let Some(payload) = record.get("payload").cloned() else {
        return CodexItem::Unknown {
            type_tag,
            raw: record,
        };
    };
    match type_tag.as_deref() {
        Some("session_meta") => serde_json::from_value::<CodexSessionMeta>(payload)
            .map(CodexItem::SessionMeta)
            .unwrap_or(CodexItem::Unknown {
                type_tag,
                raw: record,
            }),
        Some("turn_context") => serde_json::from_value::<CodexTurnContext>(payload)
            .map(CodexItem::TurnContext)
            .unwrap_or(CodexItem::Unknown {
                type_tag,
                raw: record,
            }),
        Some("response_item") => classify_response_item(payload, type_tag, record),
        Some("event_msg") => classify_event_msg(payload, type_tag, record),
        Some("compacted") => CodexItem::Compacted {
            text: compacted_text(&payload),
        },
        _ => CodexItem::Unknown {
            type_tag,
            raw: record,
        },
    }
}

fn classify_response_item(payload: Value, type_tag: Option<String>, record: Value) -> CodexItem {
    let inner_type = payload
        .get("type")
        .and_then(Value::as_str)
        .map(str::to_owned);
    match inner_type.as_deref() {
        // `agent_message` response items are inter-agent turns with
        // `author`/`recipient` but no `role`; they are assistant-authored.
        Some("message" | "agent_message") => serde_json::from_value::<CodexResponseMessage>(payload)
            .map(|mut message| {
                if message.role.is_empty() {
                    message.role = "assistant".to_owned();
                }
                CodexItem::ResponseMessage {
                    message,
                    from_event: false,
                }
            })
            .unwrap_or(CodexItem::Unknown {
                type_tag,
                raw: record,
            }),
        Some("function_call" | "custom_tool_call") => CodexItem::FunctionCall {
            call_id: payload
                .get("call_id")
                .or_else(|| payload.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            name: payload
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            arguments: crate::formats::object_or_json(
                payload
                    .get("arguments")
                    .or_else(|| payload.get("input"))
                    .cloned()
                    .unwrap_or(Value::Null),
            ),
        },
        // `tool_search_call` names no tool; the synthetic name keeps the call
        // visible without inventing data. Restricted to this kind only.
        Some("tool_search_call") => CodexItem::FunctionCall {
            call_id: payload
                .get("call_id")
                .or_else(|| payload.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            name: payload
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .unwrap_or("tool_search")
                .to_owned(),
            arguments: crate::formats::object_or_json(
                payload
                    .get("arguments")
                    .or_else(|| payload.get("input"))
                    .cloned()
                    .unwrap_or(Value::Null),
            ),
        },
        Some("web_search_call") => CodexItem::FunctionCall {
            call_id: payload
                .get("id")
                .or_else(|| payload.get("call_id"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            name: "web_search".to_owned(),
            arguments: crate::formats::object_or_json(
                payload
                    .get("action")
                    .or_else(|| payload.get("query"))
                    .cloned()
                    .unwrap_or(Value::Null),
            ),
        },
        // `tool_search_output` carries discovered `tools` instead of `output`.
        Some("function_call_output" | "custom_tool_call_output" | "tool_search_output") => {
            CodexItem::FunctionCallOutput {
                call_id: payload
                    .get("call_id")
                    .or_else(|| payload.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                output: payload
                    .get("output")
                    .or_else(|| payload.get("tools"))
                    .cloned()
                    .unwrap_or(Value::Null),
            }
        }
        // Reasoning is almost always `encrypted_content`-only; when no
        // plaintext or summary text exists the record degrades to an opaque
        // `Unknown` instead of emitting an empty `Thinking` part.
        Some("reasoning") => {
            let text = first_text_from_content(payload.get("content").unwrap_or(&payload))
                .or_else(|| {
                    payload
                        .get("summary")
                        .and_then(|summary| match summary {
                            Value::String(_) => summary.as_str(),
                            _ => first_text_from_content(summary),
                        })
                })
                .unwrap_or("")
                .to_owned();
            if text.is_empty() {
                CodexItem::Unknown {
                    type_tag,
                    raw: record,
                }
            } else {
                CodexItem::Reasoning { text }
            }
        }
        _ => CodexItem::Unknown {
            type_tag,
            raw: record,
        },
    }
}

fn classify_event_msg(payload: Value, type_tag: Option<String>, record: Value) -> CodexItem {
    let inner_type = payload
        .get("type")
        .and_then(Value::as_str)
        .map(str::to_owned);
    match inner_type.as_deref() {
        Some("user_message") => serde_json::from_value::<CodexUserMessageEvent>(payload)
            .map(CodexItem::UserMessage)
            .unwrap_or(CodexItem::Unknown {
                type_tag,
                raw: record,
            }),
        Some("thread_name_updated") => {
            serde_json::from_value::<CodexThreadNameUpdatedEvent>(payload)
                .map(CodexItem::ThreadNameUpdated)
                .unwrap_or(CodexItem::Unknown {
                    type_tag,
                    raw: record,
                })
        }
        Some("agent_message" | "agent_reasoning") => {
            let text = payload
                .get("message")
                .or_else(|| payload.get("text"))
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned);
            match (inner_type.as_deref(), text) {
                (Some("agent_reasoning"), Some(text)) => CodexItem::Reasoning { text },
                (Some("agent_message"), Some(text)) => CodexItem::ResponseMessage {
                    message: CodexResponseMessage {
                        role: "assistant".to_owned(),
                        content: Value::String(text),
                        extra: Map::new(),
                    },
                    from_event: true,
                },
                _ => CodexItem::Unknown {
                    type_tag,
                    raw: record,
                },
            }
        }
        _ => CodexItem::Unknown {
            type_tag,
            raw: record,
        },
    }
}

/// Project a typed response-item message into the lossy `Message` contract via
/// the shared first-text helper. Non-user/assistant roles and content without a
/// text block yield `None`. Developer instructions become a note.
fn project_message(record: &CodexResponseMessage, timestamp: Option<&str>) -> Option<Message> {
    if record.role == "developer" {
        let text = crate::domain::joined_text(&content_parts(&record.content));
        if text.is_empty() {
            return None;
        }
        return Some(Message::from_parts(
            Role::Assistant,
            vec![ContentPart::Note {
                kind: "developer".to_owned(),
                text,
            }],
            timestamp.map(str::to_owned),
        ));
    }
    parsed_message(Some(&record.role), Some(&record.content), timestamp)
}

fn assistant_text_message(message: &Message) -> bool {
    message.role == Role::Assistant
        && message
            .parts
            .iter()
            .any(|part| matches!(part, ContentPart::Text(text) if !text.is_empty()))
}

fn duplicate_assistant_text(messages: &[Message], incoming: &Message) -> bool {
    assistant_text_message(incoming)
        && messages.last().is_some_and(|previous| {
            assistant_text_message(previous) && previous.text == incoming.text
        })
}

fn compacted_text(payload: &Value) -> String {
    if let Some(text) = ["message", "summary", "text"]
        .into_iter()
        .find_map(|key| payload.get(key).and_then(Value::as_str))
        .filter(|text| !text.is_empty())
    {
        return text.to_owned();
    }
    let Some(history) = payload.get("replacement_history").and_then(Value::as_array) else {
        return String::new();
    };
    // Real server-side encrypted compactions put replayed user messages plus
    // an opaque `{"type": "compaction", "encrypted_content": ...}` item inside
    // `replacement_history`. Never mislabel a replayed user prompt as a
    // compaction summary when an encrypted compaction entry is present.
    let has_compaction_item = history
        .iter()
        .any(|item| item.get("type").and_then(Value::as_str) == Some("compaction"));
    if has_compaction_item {
        return history
            .iter()
            .filter(|item| item.get("type").and_then(Value::as_str) == Some("compaction"))
            .find_map(|item| {
                ["summary", "text", "message"]
                    .into_iter()
                    .find_map(|key| item.get(key).and_then(Value::as_str))
                    .filter(|text| !text.is_empty())
                    .map(str::to_owned)
            })
            .unwrap_or_default();
    }
    history
        .iter()
        .find_map(|item| {
            first_text_from_content(item.get("content").unwrap_or(item))
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_default()
}

fn apply_codex_hints(hints: &mut crate::domain::SessionHints, extra: &Map<String, Value>) {
    if let Some(model) = extra
        .get("model")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        hints.model = Some(model.to_owned());
    }
    if let Some(provider) = extra
        .get("model_provider")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        hints.provider = Some(provider.to_owned());
    }
    if hints.thinking_level.is_none() {
        hints.thinking_level = ["reasoning_effort", "effort", "reasoningEffort"]
            .into_iter()
            .find_map(|key| extra.get(key).and_then(Value::as_str))
            .and_then(|value| value.parse().ok());
    }
}

/// Native `SessionSource` is externally tagged. Only the `subagent` variant is
/// a catalog child; string origins and other object variants stay main sessions.
fn codex_source_is_subagent(source: Option<&Value>) -> bool {
    source
        .and_then(Value::as_object)
        .is_some_and(|source| source.contains_key("subagent"))
}

fn project_function_output(call_id: String, output: Value, timestamp: Option<String>) -> Message {
    let parsed = match &output {
        Value::String(text) => serde_json::from_str(text).unwrap_or(output.clone()),
        _ => output.clone(),
    };
    let content = crate::formats::first_text_from_content(&parsed)
        .map(str::to_owned)
        .or_else(|| match &output {
            Value::String(text) => Some(text.clone()),
            _ => None,
        })
        // Structured outputs without a text block (e.g. `tool_search_output`'s
        // `tools` array) serialize to compact JSON instead of dropping.
        .or_else(|| match &parsed {
            Value::Null => None,
            value @ (Value::Array(_) | Value::Object(_)) => {
                serde_json::to_string(value).ok()
            }
            _ => None,
        })
        .unwrap_or_default();
    let mut parts = vec![ContentPart::ToolResult {
        tool_use_id: call_id,
        content,
        is_error: false,
    }];
    parts.extend(
        content_parts(&parsed)
            .into_iter()
            .filter(|part| matches!(part, ContentPart::Image { .. })),
    );
    Message::from_parts(Role::Tool, parts, timestamp)
}

fn attach_event_images(messages: &mut [Message], user: &CodexUserMessageEvent) {
    let images = user
        .images
        .iter()
        .chain(user.local_images.iter())
        .filter_map(image_from_codex_value)
        .collect::<Vec<_>>();
    if images.is_empty() {
        return;
    }
    let Some(message) = messages
        .iter_mut()
        .rev()
        .find(|message| message.role == Role::User)
    else {
        return;
    };
    for part in images {
        let ContentPart::Image { data, .. } = &part else {
            continue;
        };
        let already = message.parts.iter().any(|existing| {
            matches!(
                existing,
                ContentPart::Image {
                    data: existing_data,
                    ..
                } if existing_data == data
            )
        });
        if !already {
            message.parts.push(part);
        }
    }
    message.text = crate::domain::joined_text(&message.parts);
}

fn image_from_codex_value(value: &Value) -> Option<ContentPart> {
    match value {
        Value::String(data) if !data.is_empty() => Some(ContentPart::Image {
            mime_type: None,
            data: data.clone(),
        }),
        Value::Object(object) => crate::formats::image_from_object(object),
        _ => None,
    }
}

/// Native lossy preview for an `EventMsg::UserMessage`
/// (`state/src/extract.rs:120-133`): strip the `USER_MESSAGE_BEGIN` sentinel,
/// fall back to the image-only placeholder when the body is empty but images
/// are present, else `None`.
fn user_message_preview(user: &CodexUserMessageEvent) -> Option<String> {
    let stripped = strip_user_message_prefix(&user.message);
    if !stripped.is_empty() {
        return Some(stripped.to_owned());
    }
    if !user.images.is_empty() || !user.local_images.is_empty() {
        return Some(IMAGE_ONLY_PLACEHOLDER.to_owned());
    }
    None
}

fn strip_user_message_prefix(text: &str) -> &str {
    match text.find(USER_MESSAGE_BEGIN) {
        Some(idx) => text[idx + USER_MESSAGE_BEGIN.len()..].trim(),
        None => text.trim(),
    }
}

/// Build the lossy summary. Precedence mirrors `state/src/extract.rs`:
/// `thread_name_updated` overrides, else the first `user_message` preview, else
/// the shared message summary, finally `(no summary)`.
fn summary_for(
    thread_title: Option<&str>,
    first_user_message: Option<&str>,
    messages: &[Message],
) -> String {
    if let Some(title) = thread_title.filter(|value| !value.trim().is_empty()) {
        return normalize(title, 100);
    }
    if let Some(preview) = first_user_message.filter(|value| !value.is_empty()) {
        return normalize(preview, 100);
    }
    summarize_messages(messages)
}

fn nonempty_path(path: &Path) -> Option<PathBuf> {
    if path.as_os_str().is_empty() {
        None
    } else {
        Some(path.to_path_buf())
    }
}

/// Parse the trailing UUID out of a `rollout-<YYYY-MM-DD>T<hh-mm-ss>-<uuid>.jsonl`
/// filename by scanning `-` indices from the right and probing each growing
/// suffix as a UUID (`rollout/src/list.rs:926-937`).
fn filename_uuid(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    let mut search_end = stem.len();
    while let Some(dash) = stem[..search_end].rfind('-') {
        let suffix = &stem[dash + 1..];
        if Uuid::parse_str(suffix).is_ok() {
            return Some(suffix.to_owned());
        }
        search_end = dash;
    }
    None
}

#[cfg(unix)]
fn metadata_epoch(metadata: &fs::Metadata) -> f64 {
    use std::os::unix::fs::MetadataExt;
    metadata.mtime() as f64 + metadata.mtime_nsec() as f64 / 1_000_000_000.0
}

#[cfg(not(unix))]
fn metadata_epoch(metadata: &fs::Metadata) -> f64 {
    metadata
        .modified()
        .ok()
        .and_then(|value| value.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|value| value.as_secs_f64())
        .unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{ContentPart, Role};
    use std::fs as stdfs;
    use std::io::Write;
    use tempfile::NamedTempFile;

    fn session_file(lines: &[&str]) -> NamedTempFile {
        let mut file = NamedTempFile::new().expect("temp file");
        for line in lines {
            writeln!(file, "{line}").expect("write line");
        }
        file.flush().expect("flush");
        file
    }

    /// Name a temp file like a real rollout so filename-UUID extraction is
    /// exercised against the on-disk grammar. The returned `TempDir` owns the
    /// file's parent directory and must be kept alive (bound to `_dir`) for the
    /// test's duration so the path stays valid.
    fn rollout_named_file(uuid: &str, lines: &[&str]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let name = format!("rollout-2026-07-29T14-04-37-{uuid}.jsonl");
        let path = dir.path().join(name);
        let mut file = stdfs::File::create(&path).expect("create");
        for line in lines {
            writeln!(file, "{line}").expect("write line");
        }
        file.flush().expect("flush");
        drop(file);
        (dir, path)
    }

    const META: &str = r#"{"timestamp":"2026-07-29T06:04:37.826Z","type":"session_meta","payload":{"id":"11111111-1111-4111-8111-111111111111","session_id":"11111111-1111-4111-8111-111111111111","timestamp":"2026-07-29T06:04:37.826Z","cwd":"/workspace/project","originator":"codex-tui","source":"cli","cli_version":"sessions-convert","model_provider":"cliproxy"}}"#;
    const USER_RESPONSE: &str = r#"{"timestamp":"2026-07-29T06:04:38.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}}"#;
    const ASSISTANT_RESPONSE: &str = r#"{"timestamp":"2026-07-29T06:04:39.000Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Hello there!"}]}}"#;

    #[test]
    fn unknown_session_meta_fields_are_preserved_and_id_is_canonical() {
        let meta: CodexSessionMeta = serde_json::from_str(
            r#"{"id":"11111111-1111-4111-8111-111111111111","future_field":true,"timestamp":"2026-07-29T06:04:37.826Z","cwd":"/tmp","originator":"codex","cli_version":"x"}"#,
        )
        .expect("deserialize meta");
        assert_eq!(meta.id, "11111111-1111-4111-8111-111111111111");
        assert_eq!(
            meta.extra.get("future_field").and_then(Value::as_bool),
            Some(true)
        );

        let file = session_file(&[META, USER_RESPONSE]);
        let session = parse(file.path()).expect("parse");
        assert_eq!(session.tool, SourceTool::Codex);
        assert_eq!(session.session_id, "11111111-1111-4111-8111-111111111111");
        assert_eq!(session.cwd, PathBuf::from("/workspace/project"));
    }

    #[test]
    fn malformed_lines_are_isolated() {
        let file = session_file(&[
            "this is not json",
            META,
            "   ",
            "[1,2,3]",
            "null",
            USER_RESPONSE,
            "{not valid",
            ASSISTANT_RESPONSE,
        ]);
        let session = parse(file.path()).expect("parse");
        assert_eq!(session.messages.len(), 2);
        assert_eq!(session.messages[0].role, Role::User);
        assert_eq!(session.messages[0].text, "hi");
        assert_eq!(session.messages[1].role, Role::Assistant);
        assert_eq!(session.messages[1].text, "Hello there!");
        assert_eq!(
            session.messages[0].timestamp.as_deref(),
            Some("2026-07-29T06:04:38.000Z")
        );
    }

    #[test]
    fn unknown_top_level_item_kind_is_skipped() {
        let future = r#"{"timestamp":"2026-07-29T06:04:40.000Z","type":"future_kind","payload":{"anything":true}}"#;
        let file = session_file(&[META, future, USER_RESPONSE]);
        let session = parse(file.path()).expect("parse");
        assert_eq!(session.messages.len(), 1);
        assert_eq!(session.messages[0].text, "hi");
    }

    #[test]
    fn unknown_event_msg_variant_is_skipped() {
        let unknown_event = r#"{"timestamp":"2026-07-29T06:04:41.000Z","type":"event_msg","payload":{"type":"future_event","detail":"opaque"}}"#;
        let file = session_file(&[META, unknown_event, USER_RESPONSE]);
        let session = parse(file.path()).expect("parse");
        assert_eq!(session.messages.len(), 1);
        assert_eq!(session.summary, "hi");
    }

    #[test]
    fn filename_uuid_extracted_when_no_meta() {
        let uuid = "01900000-0000-7000-8000-000000000001";
        let (_dir, path) = rollout_named_file(uuid, &[USER_RESPONSE, ASSISTANT_RESPONSE]);
        let session = parse(&path).expect("parse");
        assert_eq!(session.session_id, uuid);
        assert_eq!(session.messages.len(), 2);
        // No meta and no turn_context: cwd falls back to the file's parent.
        assert_eq!(session.cwd, path.parent().unwrap().to_path_buf());
        assert_eq!(
            session.start_timestamp.as_deref(),
            Some("2026-07-29T06:04:38.000Z")
        );
    }

    #[test]
    fn filename_uuid_right_scan_parses_v7() {
        // Right-scan must skip the date/time dash segments and land on the full
        // UUID suffix (`rollout/src/list.rs:926`).
        let uuid = "01900000-0000-7000-8000-000000000001";
        let (_dir, path) = rollout_named_file(uuid, &[]);
        assert_eq!(filename_uuid(&path), Some(uuid.to_owned()));
    }

    #[test]
    fn content_first_text_block_extracted() {
        let msg = r#"{"timestamp":"2026-07-29T06:04:42.000Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"first answer"},{"type":"output_text","text":"second answer"}]}}"#;
        let file = session_file(&[META, msg]);
        let session = parse(file.path()).expect("parse");
        assert_eq!(session.messages.len(), 1);
        assert_eq!(session.messages[0].text, "first answer\nsecond answer");
    }

    #[test]
    fn session_meta_cwd_wins_over_later_turn_context() {
        let turn = r#"{"timestamp":"2026-07-29T06:04:38.000Z","type":"turn_context","payload":{"cwd":"/srv/late","approval_policy":"never","sandbox_policy":{"type":"read-only"},"model":"gpt-5","summary":"auto"}}"#;
        let file = session_file(&[META, turn, USER_RESPONSE]);
        let session = parse(file.path()).expect("parse");
        assert_eq!(session.cwd, PathBuf::from("/workspace/project"));
        assert_eq!(session.hints.model.as_deref(), Some("gpt-5"));
    }

    #[test]
    fn user_event_images_attach_to_the_last_user_message() {
        let user_event = r#"{"timestamp":"2026-07-29T06:04:38.000Z","type":"event_msg","payload":{"type":"user_message","message":"hi","images":["iVBORw0KGgo="],"local_images":[],"text_elements":[]}}"#;
        let file = session_file(&[META, USER_RESPONSE, user_event]);
        let session = parse(file.path()).expect("parse");
        assert!(session.messages.iter().any(|message| {
            message.parts.iter().any(|part| {
                matches!(
                    part,
                    ContentPart::Image { data, .. } if data == "iVBORw0KGgo="
                )
            })
        }));
    }

    #[test]
    fn thread_name_update_overrides_summary() {
        let user_event = r#"{"timestamp":"2026-07-29T06:04:38.000Z","type":"event_msg","payload":{"type":"user_message","message":"do thing","images":[],"local_images":[],"text_elements":[]}}"#;
        let title = r#"{"timestamp":"2026-07-29T06:04:45.000Z","type":"event_msg","payload":{"type":"thread_name_updated","thread_id":"11111111-1111-4111-8111-111111111111","thread_name":"Refactor parser"}}"#;
        let file = session_file(&[META, user_event, title, USER_RESPONSE]);
        let session = parse(file.path()).expect("parse");
        assert_eq!(session.summary, "Refactor parser");
    }

    #[test]
    fn summary_falls_back_to_first_user_message_event() {
        // No thread_name_updated: the first user_message preview drives the
        // summary, with the sentinel stripped (`extract.rs:113-127`).
        let user_event = r###"{"timestamp":"2026-07-29T06:04:38.000Z","type":"event_msg","payload":{"type":"user_message","message":"## My request for Codex: actual user request","images":[],"local_images":[],"text_elements":[]}}"###;
        let file = session_file(&[META, user_event, USER_RESPONSE]);
        let session = parse(file.path()).expect("parse");
        assert_eq!(session.summary, "actual user request");
    }

    #[test]
    fn summary_falls_back_to_response_message_when_no_events() {
        let file = session_file(&[META, USER_RESPONSE, ASSISTANT_RESPONSE]);
        let session = parse(file.path()).expect("parse");
        assert_eq!(session.summary, "hi");
    }

    #[test]
    fn empty_file_errors() {
        let file = NamedTempFile::new().expect("temp file");
        let error = parse(file.path()).expect_err("empty file should error");
        let msg = format!("{error:#}");
        assert!(msg.contains("empty codex session file"), "got: {msg}");
    }

    #[test]
    fn archived_path_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let archived = dir.path().join("archived_sessions").join("2026");
        stdfs::create_dir_all(&archived).expect("mkdir");
        let path = archived.join("rollout-2026-07-29T14-04-37-deadbeef.jsonl");
        stdfs::write(&path, META).expect("write");
        let error = parse(&path).expect_err("archived should error");
        let msg = format!("{error:#}");
        assert!(msg.contains("archived_sessions"), "got: {msg}");
    }

    #[test]
    fn forked_embedded_meta_with_different_id_ignored() {
        let forked = r#"{"timestamp":"2026-07-29T06:05:00.000Z","type":"session_meta","payload":{"id":"deadbeef-0000-0000-0000-000000000000","timestamp":"2026-07-29T06:05:00.000Z","cwd":"/elsewhere","originator":"codex-tui","cli_version":"x"}}"#;
        let file = session_file(&[META, forked, USER_RESPONSE]);
        let session = parse(file.path()).expect("parse");
        assert_eq!(session.session_id, "11111111-1111-4111-8111-111111111111");
        assert_eq!(session.cwd, PathBuf::from("/workspace/project"));
    }

    #[test]
    fn session_meta_subagent_source_object_is_a_child() {
        let meta = r#"{"timestamp":"2026-07-29T06:04:37.826Z","type":"session_meta","payload":{"id":"11111111-1111-4111-8111-111111111111","timestamp":"2026-07-29T06:04:37.826Z","cwd":"/workspace/project","originator":"codex-tui","source":{"subagent":{"thread_spawn":{"parent_thread_id":"22222222-2222-4222-8222-222222222222","depth":1,"agent_path":null,"agent_nickname":"worker"}}},"cli_version":"sessions-convert"}}"#;
        let file = session_file(&[meta, USER_RESPONSE]);
        let session = parse(file.path()).expect("parse");
        assert_eq!(session.hints.session_kind.as_deref(), Some("subagent"));
        assert!(session.is_catalog_child());
    }

    #[test]
    fn normal_source_and_forked_from_stay_main_sessions() {
        let cli = r#"{"timestamp":"2026-07-29T06:04:37.826Z","type":"session_meta","payload":{"id":"11111111-1111-4111-8111-111111111111","timestamp":"2026-07-29T06:04:37.826Z","cwd":"/workspace/project","originator":"codex-tui","source":"cli","cli_version":"sessions-convert"}}"#;
        let cli_session = parse(session_file(&[cli, USER_RESPONSE]).path()).expect("parse");
        assert_eq!(cli_session.hints.session_kind, None);
        assert!(!cli_session.is_catalog_child());

        let exec = r#"{"timestamp":"2026-07-29T06:04:37.826Z","type":"session_meta","payload":{"id":"11111111-1111-4111-8111-111111111111","timestamp":"2026-07-29T06:04:37.826Z","cwd":"/workspace/project","originator":"codex-exec","source":{"exec":{}},"cli_version":"sessions-convert"}}"#;
        let exec_session = parse(session_file(&[exec, USER_RESPONSE]).path()).expect("parse");
        assert_eq!(exec_session.hints.session_kind, None);

        let vscode = r#"{"timestamp":"2026-07-29T06:04:37.826Z","type":"session_meta","payload":{"id":"11111111-1111-4111-8111-111111111111","timestamp":"2026-07-29T06:04:37.826Z","cwd":"/workspace/project","originator":"codex-vscode","source":{"vscode":{}},"cli_version":"sessions-convert"}}"#;
        let vscode_session = parse(session_file(&[vscode, USER_RESPONSE]).path()).expect("parse");
        assert_eq!(vscode_session.hints.session_kind, None);

        let bare = r#"{"timestamp":"2026-07-29T06:04:37.826Z","type":"session_meta","payload":{"id":"11111111-1111-4111-8111-111111111111","timestamp":"2026-07-29T06:04:37.826Z","cwd":"/workspace/project","originator":"codex-tui","source":"subagent","cli_version":"sessions-convert"}}"#;
        let bare_session = parse(session_file(&[bare, USER_RESPONSE]).path()).expect("parse");
        assert_eq!(bare_session.hints.session_kind, None);
        assert!(!bare_session.is_catalog_child());

        let forked = r#"{"timestamp":"2026-07-29T06:04:37.826Z","type":"session_meta","payload":{"id":"11111111-1111-4111-8111-111111111111","timestamp":"2026-07-29T06:04:37.826Z","cwd":"/workspace/project","originator":"codex-tui","source":"cli","forked_from_id":"33333333-3333-4333-8333-333333333333","cli_version":"sessions-convert"}}"#;
        let forked_session = parse(session_file(&[forked, USER_RESPONSE]).path()).expect("parse");
        assert_eq!(forked_session.hints.session_kind, None);
        assert!(!forked_session.is_catalog_child());
    }

    #[test]
    fn later_session_meta_and_turn_context_do_not_set_subagent() {
        let later = r#"{"timestamp":"2026-07-29T06:05:00.000Z","type":"session_meta","payload":{"id":"deadbeef-0000-0000-0000-000000000000","timestamp":"2026-07-29T06:05:00.000Z","cwd":"/elsewhere","originator":"codex-tui","source":{"subagent":{"thread_spawn":{"parent_thread_id":"22222222-2222-4222-8222-222222222222","depth":1}}},"cli_version":"x"}}"#;
        let turn = r#"{"timestamp":"2026-07-29T06:04:38.000Z","type":"turn_context","payload":{"cwd":"/srv/late","source":{"subagent":{"thread_spawn":{"parent_thread_id":"22222222-2222-4222-8222-222222222222","depth":1}}}}}"#;
        let file = session_file(&[META, later, turn, USER_RESPONSE]);
        let session = parse(file.path()).expect("parse");
        assert_eq!(session.hints.session_kind, None);
        assert!(!session.is_catalog_child());
    }

    #[test]
    fn image_only_user_message_preview() {
        let user = CodexUserMessageEvent {
            message: String::new(),
            images: vec![Value::String("https://img".to_owned())],
            local_images: Vec::new(),
            extra: Map::new(),
        };
        assert_eq!(user_message_preview(&user).as_deref(), Some("[Image]"));
    }

    #[test]
    fn classify_routes_known_and_unknown() {
        let meta = classify_line(serde_json::from_str(META).unwrap());
        assert!(matches!(meta, CodexItem::SessionMeta(_)));

        let turn = classify_line(
            serde_json::from_str(
                r#"{"timestamp":"t","type":"turn_context","payload":{"cwd":"/x"}}"#,
            )
            .unwrap(),
        );
        assert!(matches!(turn, CodexItem::TurnContext(_)));

        let event = classify_line(
            serde_json::from_str(
                r#"{"timestamp":"t","type":"event_msg","payload":{"type":"future_event"}}"#,
            )
            .unwrap(),
        );
        assert!(matches!(event, CodexItem::Unknown { .. }));

        let top = classify_line(
            serde_json::from_str(r#"{"timestamp":"t","type":"brand_new","payload":{}}"#).unwrap(),
        );
        assert!(matches!(
            top,
            CodexItem::Unknown { type_tag, .. } if type_tag.as_deref() == Some("brand_new")
        ));
    }

    #[test]
    fn custom_tool_call_reads_input_and_web_search_is_a_tool() {
        let patch = r#"{"timestamp":"2026-07-29T06:04:40.000Z","type":"response_item","payload":{"type":"custom_tool_call","call_id":"call-1","name":"apply_patch","input":"*** Begin Patch\n*** End Patch\n"}}"#;
        let search = r#"{"timestamp":"2026-07-29T06:04:41.000Z","type":"response_item","payload":{"type":"web_search_call","id":"ws_1","action":{"type":"search","query":"capybaras"}}}"#;
        let file = session_file(&[META, patch, search]);
        let session = parse(file.path()).expect("parse");
        assert!(session.messages.iter().any(|message| {
            message.parts.iter().any(|part| {
                matches!(
                    part,
                    ContentPart::ToolUse { name, input, .. }
                        if name == "apply_patch"
                            && input.as_str() == Some("*** Begin Patch\n*** End Patch\n")
                )
            })
        }));
        assert!(session.messages.iter().any(|message| {
            message.parts.iter().any(|part| {
                matches!(
                    part,
                    ContentPart::ToolUse { name, input, .. }
                        if name == "web_search"
                            && input.get("query").and_then(Value::as_str) == Some("capybaras")
                )
            })
        }));
    }

    #[test]
    fn agent_message_event_fills_missing_assistant_text() {
        let event = r#"{"timestamp":"2026-07-29T06:04:39.000Z","type":"event_msg","payload":{"type":"agent_message","message":"checking the driver"}}"#;
        let duplicate = r#"{"timestamp":"2026-07-29T06:04:39.100Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"checking the driver"}]}}"#;
        let file = session_file(&[META, event, duplicate]);
        let session = parse(file.path()).expect("parse");
        let assistant: Vec<&str> = session
            .messages
            .iter()
            .filter(|message| message.role == Role::Assistant)
            .map(|message| message.text.as_str())
            .collect();
        assert_eq!(assistant, ["checking the driver"]);
    }

    #[test]
    fn consecutive_response_items_with_identical_text_are_kept() {
        let first = r#"{"timestamp":"2026-07-29T06:04:39.000Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"same answer"}]}}"#;
        let second = r#"{"timestamp":"2026-07-29T06:04:40.000Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"same answer"}]}}"#;
        let file = session_file(&[META, first, second]);
        let session = parse(file.path()).expect("parse");
        let assistant: Vec<&str> = session
            .messages
            .iter()
            .filter(|message| message.role == Role::Assistant)
            .map(|message| message.text.as_str())
            .collect();
        assert_eq!(assistant, ["same answer", "same answer"]);
    }

    #[test]
    fn response_then_matching_agent_event_collapses_to_one_assistant() {
        let response = r#"{"timestamp":"2026-07-29T06:04:39.000Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"checking the driver"}]}}"#;
        let event = r#"{"timestamp":"2026-07-29T06:04:39.100Z","type":"event_msg","payload":{"type":"agent_message","message":"checking the driver"}}"#;
        let file = session_file(&[META, response, event]);
        let session = parse(file.path()).expect("parse");
        let assistant: Vec<&str> = session
            .messages
            .iter()
            .filter(|message| message.role == Role::Assistant)
            .map(|message| message.text.as_str())
            .collect();
        assert_eq!(assistant, ["checking the driver"]);
    }

    #[test]
    fn event_then_two_identical_responses_keeps_the_second_response() {
        let event = r#"{"timestamp":"2026-07-29T06:04:39.000Z","type":"event_msg","payload":{"type":"agent_message","message":"same answer"}}"#;
        let first = r#"{"timestamp":"2026-07-29T06:04:39.100Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"same answer"}]}}"#;
        let second = r#"{"timestamp":"2026-07-29T06:04:40.000Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"same answer"}]}}"#;
        let file = session_file(&[META, event, first, second]);
        let session = parse(file.path()).expect("parse");
        let assistant: Vec<&str> = session
            .messages
            .iter()
            .filter(|message| message.role == Role::Assistant)
            .map(|message| message.text.as_str())
            .collect();
        assert_eq!(assistant, ["same answer", "same answer"]);
    }

    #[test]
    fn response_then_two_identical_events_keeps_the_second_event() {
        let response = r#"{"timestamp":"2026-07-29T06:04:39.000Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"same answer"}]}}"#;
        let first = r#"{"timestamp":"2026-07-29T06:04:39.100Z","type":"event_msg","payload":{"type":"agent_message","message":"same answer"}}"#;
        let second = r#"{"timestamp":"2026-07-29T06:04:40.000Z","type":"event_msg","payload":{"type":"agent_message","message":"same answer"}}"#;
        let file = session_file(&[META, response, first, second]);
        let session = parse(file.path()).expect("parse");
        let assistant: Vec<&str> = session
            .messages
            .iter()
            .filter(|message| message.role == Role::Assistant)
            .map(|message| message.text.as_str())
            .collect();
        assert_eq!(assistant, ["same answer", "same answer"]);
    }

    #[test]
    fn developer_note_does_not_drop_matching_assistant_text() {
        let developer = r#"{"timestamp":"2026-07-29T06:04:38.500Z","type":"response_item","payload":{"type":"message","role":"developer","content":[{"type":"input_text","text":"same answer"}]}}"#;
        let event = r#"{"timestamp":"2026-07-29T06:04:39.000Z","type":"event_msg","payload":{"type":"agent_message","message":"same answer"}}"#;
        let response = r#"{"timestamp":"2026-07-29T06:04:39.100Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"same answer"}]}}"#;
        let file = session_file(&[META, developer, event, response]);
        let session = parse(file.path()).expect("parse");
        assert!(session.messages.iter().any(|message| {
            message.parts.iter().any(|part| {
                matches!(part, ContentPart::Note { kind, text } if kind == "developer" && text == "same answer")
            })
        }));
        let assistant_text: Vec<&str> = session
            .messages
            .iter()
            .filter(|message| {
                message.parts.iter().any(|part| matches!(part, ContentPart::Text(_)))
            })
            .map(|message| message.text.as_str())
            .collect();
        assert_eq!(assistant_text, ["same answer"]);
    }

    #[test]
    fn compacted_replacement_history_is_used_when_message_is_empty() {
        let compacted = r#"{"timestamp":"2026-07-29T06:04:37.500Z","type":"compacted","payload":{"message":"","replacement_history":[{"type":"message","role":"user","content":[{"type":"input_text","text":"prior context"}]}]}}"#;
        let file = session_file(&[META, compacted, USER_RESPONSE]);
        let session = parse(file.path()).expect("parse");
        assert_eq!(
            session.hints.compaction_summary.as_deref(),
            Some("prior context")
        );
    }

    #[test]
    fn encrypted_compaction_replacement_history_does_not_mislabel_user_prompt() {
        let compacted = r#"{"timestamp":"2026-07-29T06:04:37.500Z","type":"compacted","payload":{"message":"","replacement_history":[{"type":"message","role":"user","content":[{"type":"input_text","text":"first user prompt"}]},{"type":"compaction","encrypted_content":"gAAAAABopaque"}]}}"#;
        let file = session_file(&[META, compacted, USER_RESPONSE]);
        let session = parse(file.path()).expect("parse");
        assert_eq!(session.hints.compaction_summary, None);
        assert!(
            session.messages.iter().all(|message| {
                !message
                    .parts
                    .iter()
                    .any(|part| matches!(part, ContentPart::Note { kind, .. } if kind == "compaction"))
            })
        );
    }

    #[test]
    fn compacted_item_becomes_a_compaction_note() {
        let compacted = r#"{"timestamp":"2026-07-29T06:04:37.500Z","type":"compacted","payload":{"message":"prior context"}}"#;
        let file = session_file(&[META, compacted, USER_RESPONSE]);
        let session = parse(file.path()).expect("parse");
        assert_eq!(
            session.hints.compaction_summary.as_deref(),
            Some("prior context")
        );
        assert!(session.messages.iter().any(|message| {
            message.parts.iter().any(|part| {
                matches!(part, ContentPart::Note { kind, text } if kind == "compaction" && text == "prior context")
            })
        }));
    }

    #[test]
    fn tool_search_call_and_output_survive_parse() {
        // Real rollouts name no `name` on `tool_search_call` and carry the
        // discovered tools under `tools` on `tool_search_output`.
        let call = r#"{"timestamp":"2026-07-29T06:04:40.000Z","type":"response_item","payload":{"type":"tool_search_call","call_id":"ts_1","id":"ts_1","arguments":{"limit":5},"status":"completed"}}"#;
        let output = r#"{"timestamp":"2026-07-29T06:04:41.000Z","type":"response_item","payload":{"type":"tool_search_output","call_id":"ts_1","tools":[{"name":"shell"}],"status":"completed"}}"#;
        let file = session_file(&[META, call, output]);
        let session = parse(file.path()).expect("parse");
        assert!(session.messages.iter().any(|message| {
            message.parts.iter().any(|part| {
                matches!(
                    part,
                    ContentPart::ToolUse { id, name, input }
                        if id == "ts_1"
                            && name == "tool_search"
                            && input.get("limit").and_then(Value::as_u64) == Some(5)
                )
            })
        }));
        assert!(session.messages.iter().any(|message| {
            message.parts.iter().any(|part| {
                matches!(
                    part,
                    ContentPart::ToolResult { tool_use_id, content, .. }
                        if tool_use_id == "ts_1" && content.contains("\"shell\"")
                )
            })
        }));
    }

    #[test]
    fn agent_message_response_item_projects_as_assistant() {
        // Inter-agent `agent_message` items carry `author`/`recipient` instead
        // of `role`; the text is assistant-authored and must not be dropped.
        let item = r#"{"timestamp":"2026-07-29T06:04:39.000Z","type":"response_item","payload":{"type":"agent_message","author":"planner","recipient":"worker","content":[{"type":"input_text","text":"delegated note"}]}}"#;
        let file = session_file(&[META, item]);
        let session = parse(file.path()).expect("parse");
        assert_eq!(session.messages.len(), 1);
        assert_eq!(session.messages[0].role, Role::Assistant);
        assert_eq!(session.messages[0].text, "delegated note");
    }

    #[test]
    fn encrypted_only_reasoning_degrades_without_empty_thinking() {
        // Almost all real reasoning items are `encrypted_content`-only with an
        // empty summary list; they must not emit an empty `Thinking` part.
        let item = r#"{"timestamp":"2026-07-29T06:04:39.000Z","type":"response_item","payload":{"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"opaque"}}"#;
        let record: Value = serde_json::from_str(item).expect("json");
        assert!(matches!(
            classify_line(record),
            CodexItem::Unknown {
                type_tag: Some(tag),
                ..
            } if tag == "response_item"
        ));
        let file = session_file(&[META, item, USER_RESPONSE]);
        let session = parse(file.path()).expect("parse");
        assert!(!session.messages.iter().any(|message| {
            message.parts.iter().any(|part| {
                matches!(part, ContentPart::Thinking { text, .. } if text.is_empty())
            })
        }));
    }

    #[test]
    fn summarized_reasoning_surfaces_summary_text() {
        let item = r#"{"timestamp":"2026-07-29T06:04:39.000Z","type":"response_item","payload":{"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"plan first"}],"encrypted_content":"opaque"}}"#;
        let file = session_file(&[META, item]);
        let session = parse(file.path()).expect("parse");
        assert!(session.messages.iter().any(|message| {
            message.parts.iter().any(|part| {
                matches!(part, ContentPart::Thinking { text, .. } if text == "plan first")
            })
        }));
    }
}

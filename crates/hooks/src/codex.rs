use std::{collections::HashMap, path::Path};

use concats_core::{
    error::{Error, Result},
    turn::{ToolCall, ToolKind, ToolStatus, TurnEntry, TurnEntryKind},
};
use serde::Deserialize;

use crate::{InstallScope, handler, open_repo, toml_config};

const AGENT: &str = "codex";
const PROMPT_EVENT: &str = "UserPromptSubmit";
const TOOL_EVENT: &str = "PostToolUse";
const STOP_EVENT: &str = "Stop";
/// Openings of the user messages Codex injects rather than the user typing.
const CODEX_INJECTED_TAGS: [&str; 3] = [
    "<environment_context>",
    "<user_instructions>",
    "# AGENTS.md instructions",
];
/// What is installed; `TOOL_EVENT` took snapshots, and an older install still
/// sends it, so it is still read and removed.
const EVENTS: [&str; 2] = [PROMPT_EVENT, STOP_EVENT];
/// How Codex should send its notifications. Its `auto` picks OSC 9 only in
/// terminals it recognises, and Concats isn't one, so they would arrive as a
/// bare bell without the message.
const NOTIFICATION_METHOD: &str = "osc9";

pub(crate) struct CodexAgent;

impl crate::Agent for CodexAgent {
    fn name(&self) -> &'static str {
        AGENT
    }

    fn is_detected(&self) -> bool {
        config_path().is_ok_and(|path| path.parent().is_some_and(Path::is_dir))
    }

    fn dispatch(&self, event: Option<&str>, payload_json: &str) -> Result<()> {
        let payload: Payload = serde_json::from_str(payload_json)
            .map_err(|error| Error::session(format!("invalid Codex payload: {error}")))?;
        let event = event
            .or(payload.hook_event_name.as_deref())
            .ok_or_else(|| Error::session("Codex requires a hook event name"))?;
        // NOTE: Stop reads every tool call from the transcript, so recording
        // `TOOL_EVENT` too would add each step twice.
        if event == TOOL_EVENT {
            return Ok(());
        }
        if !EVENTS.contains(&event) {
            return Err(Error::session(format!("unknown Codex hook event: {event}")));
        }
        let repo = open_repo(Some(&payload.cwd))?;
        // NOTE: Opened after the prompt check, so a bad payload creates no
        // session.
        let session = || handler::load_or_create_session(repo, &payload.session_id);
        if event == PROMPT_EVENT {
            let prompt = payload
                .prompt
                .as_deref()
                .ok_or_else(|| Error::session("Codex UserPromptSubmit is missing prompt"))?;
            return handler::on_prompt_submitted(&session()?, "Codex", prompt);
        }
        let transcript = payload
            .transcript_path
            .as_deref()
            .and_then(|path| std::fs::read_to_string(path).ok());
        let (entries, transcript_model) = resolve_codex_stop(
            transcript.as_deref(),
            payload.last_assistant_message.as_deref(),
        );
        let model = payload.model.or(transcript_model);
        handler::on_stop(&session()?, "Codex", &entries, model.as_deref())
    }

    fn install(&self, binary: &Path, _scope: &InstallScope) -> Result<()> {
        toml_config::apply(&config_path()?, |value| install_hooks(value, binary))
    }

    fn uninstall(&self, _scope: &InstallScope) -> Result<()> {
        let path = config_path()?;
        if !path.exists() {
            return Ok(());
        }
        toml_config::apply(&path, |value| Ok(remove_hooks(value)))
    }

    fn is_installed(&self, _scope: &InstallScope) -> bool {
        config_path().is_ok_and(|path| {
            toml_config::read(&path).is_ok_and(|value| {
                EVENTS.iter().all(|event| {
                    value
                        .get("hooks")
                        .and_then(|hooks| hooks.get(*event))
                        .and_then(::toml::Value::as_array)
                        .is_some_and(|groups| {
                            groups.iter().any(|group| {
                                group
                                    .get("hooks")
                                    .and_then(::toml::Value::as_array)
                                    .is_some_and(|hooks| hooks.iter().any(is_concats_hook))
                            })
                        })
                })
            })
        })
    }
}

#[derive(Debug, Deserialize)]
struct Payload {
    session_id: String,
    cwd: String,
    hook_event_name: Option<String>,
    prompt: Option<String>,
    last_assistant_message: Option<String>,
    #[serde(default)]
    transcript_path: Option<String>,
    #[serde(default)]
    model: Option<String>,
}

fn resolve_codex_stop(
    transcript: Option<&str>,
    last_assistant_message: Option<&str>,
) -> (Vec<TurnEntry>, Option<String>) {
    if let Some(data) = transcript {
        let (entries, model) = parse_codex_transcript(data);
        if !entries.is_empty() {
            let mut entries = entries;
            let has_response = entries
                .iter()
                .any(|e| matches!(e.kind, TurnEntryKind::Response { .. }));
            if !has_response && let Some(msg) = last_assistant_message {
                entries.push(TurnEntry::response_now(msg));
            }
            return (entries, model);
        }
    }
    let entries: Vec<_> = last_assistant_message
        .map(TurnEntry::response_now)
        .into_iter()
        .collect();
    (entries, None)
}

fn parse_codex_transcript(data: &str) -> (Vec<TurnEntry>, Option<String>) {
    let records: Vec<serde_json::Value> = data
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .collect();

    let model = records.iter().rev().find_map(|rec| {
        rec.get("payload")
            .and_then(|p| p.get("model"))
            .or_else(|| rec.get("model"))
            .and_then(|m| m.as_str())
            .filter(|m| !m.is_empty())
            .map(str::to_string)
    });

    // NOTE: Without a user message no record is known to belong to this turn,
    // so none is read rather than every earlier turn's.
    let start = records
        .iter()
        .rposition(is_codex_user_turn)
        .map_or(records.len(), |idx| idx + 1);
    let turn_records = &records[start..];
    let outputs = collect_codex_outputs(turn_records);

    let mut out = Vec::new();
    for rec in turn_records {
        let Some(payload) = rec.get("payload") else {
            continue;
        };
        match payload.get("type").and_then(|t| t.as_str()) {
            Some("reasoning") => {
                if let Some(text) = codex_reasoning_text(payload) {
                    out.push(TurnEntry::thought_now(crate::bound_summary(&text)));
                }
            }
            Some("function_call") => {
                if let Some(call) = parse_codex_function_call(payload, &outputs) {
                    out.push(TurnEntry::tool_call_now(call));
                }
            }
            Some("custom_tool_call") => {
                if let Some(call) = parse_codex_custom_tool(payload, &outputs) {
                    out.push(TurnEntry::tool_call_now(call));
                }
            }
            Some("message")
                if payload.get("role").and_then(|r| r.as_str()) == Some("assistant") =>
            {
                if let Some(text) = codex_message_text(payload) {
                    out.push(TurnEntry::response_now(text));
                }
            }
            _ => {}
        }
    }

    (out, model)
}

/// A message the user sent. Codex also writes the environment and project
/// instructions it injects as user messages, each opening with its own tag.
fn is_codex_user_turn(record: &serde_json::Value) -> bool {
    let Some(payload) = record.get("payload") else {
        return false;
    };
    let injected = codex_message_text(payload).is_some_and(|text| {
        let text = text.trim_start();
        CODEX_INJECTED_TAGS.iter().any(|tag| text.starts_with(tag))
    });
    payload.get("type").and_then(|t| t.as_str()) == Some("message")
        && payload.get("role").and_then(|r| r.as_str()) == Some("user")
        && !injected
}

fn collect_codex_outputs(records: &[serde_json::Value]) -> HashMap<String, serde_json::Value> {
    let mut map = HashMap::new();
    for rec in records {
        let Some(payload) = rec.get("payload") else {
            continue;
        };
        let ty = payload.get("type").and_then(|t| t.as_str());
        if matches!(ty, Some("function_call_output" | "custom_tool_call_output"))
            && let Some(id) = payload.get("call_id").and_then(|c| c.as_str())
            && let Some(output) = payload.get("output")
        {
            // NOTE: The shell tool reports `{"output", "metadata": {"exit_code"}}`
            // as a JSON string; parsed, its exit code is read like any other.
            let output = output
                .as_str()
                .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
                .filter(serde_json::Value::is_object)
                .unwrap_or_else(|| output.clone());
            map.insert(id.to_string(), output);
        }
    }
    map
}

fn parse_codex_function_call(
    payload: &serde_json::Value,
    outputs: &HashMap<String, serde_json::Value>,
) -> Option<ToolCall> {
    let name = payload.get("name")?.as_str()?;
    let args = payload.get("arguments").and_then(|v| {
        v.as_str()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
            .or_else(|| Some(v.clone()))
    });
    let output = payload
        .get("call_id")
        .and_then(|id| id.as_str())
        .and_then(|id| outputs.get(id));
    Some(crate::tool_call_from_fields(
        name,
        args.as_ref(),
        output,
        None,
        false,
    ))
}

fn parse_codex_custom_tool(
    payload: &serde_json::Value,
    outputs: &HashMap<String, serde_json::Value>,
) -> Option<ToolCall> {
    let name = payload.get("name")?.as_str()?;
    let input_str = payload.get("input").and_then(|v| v.as_str()).unwrap_or("");
    let output = payload
        .get("call_id")
        .and_then(|id| id.as_str())
        .and_then(|id| outputs.get(id));
    if name == "apply_patch" {
        let (kind, target) = parse_apply_patch_header(input_str);
        let mut call = ToolCall::new(kind)
            .with_name(name)
            .with_status(ToolStatus::Ok);
        if let Some(path) = target {
            call = call.with_target(path);
        }
        return Some(call);
    }
    Some(crate::tool_call_from_fields(
        name,
        payload.get("input"),
        output,
        None,
        false,
    ))
}

fn parse_apply_patch_header(patch: &str) -> (ToolKind, Option<String>) {
    for line in patch.lines() {
        if let Some(path) = line.strip_prefix("*** Add File: ") {
            return (ToolKind::Create, Some(path.trim().to_string()));
        }
        if let Some(path) = line.strip_prefix("*** Update File: ") {
            return (ToolKind::Edit, Some(path.trim().to_string()));
        }
        if let Some(path) = line.strip_prefix("*** Delete File: ") {
            return (ToolKind::Delete, Some(path.trim().to_string()));
        }
    }
    (ToolKind::Edit, None)
}

fn codex_reasoning_text(payload: &serde_json::Value) -> Option<String> {
    let parts: Vec<&str> = payload
        .get("summary")?
        .as_array()?
        .iter()
        .filter_map(|item| item.get("text").and_then(|t| t.as_str()))
        .collect();
    (!parts.is_empty()).then(|| parts.join(" "))
}

fn codex_message_text(payload: &serde_json::Value) -> Option<String> {
    let content = payload.get("content")?;
    if let Some(text) = content.as_str() {
        return (!text.trim().is_empty()).then(|| text.to_string());
    }
    let parts: Vec<&str> = content
        .as_array()?
        .iter()
        .filter_map(|block| block.get("text").and_then(|t| t.as_str()))
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n"))
}

fn config_path() -> Result<std::path::PathBuf> {
    std::env::var_os("CODEX_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".codex")))
        .map(|home| home.join("config.toml"))
        .ok_or_else(|| Error::session("cannot determine home directory"))
}

fn install_hooks(value: ::toml::Value, binary: &Path) -> Result<::toml::Value> {
    let mut value = remove_hooks(value);
    let table = value
        .as_table_mut()
        .ok_or_else(|| Error::session("codex config root is not a table"))?;
    let hooks = table
        .entry("hooks")
        .or_insert_with(|| ::toml::Value::Table(::toml::Table::new()))
        .as_table_mut()
        .ok_or_else(|| Error::session("codex hooks is not a table"))?;
    let binary = binary
        .to_str()
        .ok_or_else(|| Error::session("Codex hook executable path is not UTF-8"))?;
    let quoted = shlex::try_quote(binary).map_err(|error| Error::session(error.to_string()))?;
    for event in EVENTS {
        let groups = hooks
            .entry(event)
            .or_insert_with(|| ::toml::Value::Array(Vec::new()))
            .as_array_mut()
            .ok_or_else(|| Error::session(format!("codex hooks.{event} is not an array")))?;
        let group = ::toml::Value::try_from(serde_json::json!({
            "hooks": [{"type": "command", "command": format!("{quoted} hook {AGENT}")}]
        }))
        .map_err(|error| Error::session(format!("invalid Codex hook config: {error}")))?;
        groups.push(group);
    }
    // NOTE: a method the user chose stays, and uninstalling leaves this one.
    table
        .entry("tui")
        .or_insert_with(|| ::toml::Value::Table(::toml::Table::new()))
        .as_table_mut()
        .ok_or_else(|| Error::session("codex tui is not a table"))?
        .entry("notification_method")
        .or_insert_with(|| NOTIFICATION_METHOD.into());
    Ok(value)
}

// NOTE: is_installed passes it by name too, a use coland does not count.
// coland-ignore: @coland/single_caller_private_function
fn is_concats_hook(value: &::toml::Value) -> bool {
    value
        .get("command")
        .and_then(::toml::Value::as_str)
        .and_then(shlex::split)
        .is_some_and(|args| args.len() == 3 && args[1] == "hook" && args[2] == AGENT)
}

// NOTE: `notify` sits at the top and under `hooks`; one removal for both.
// coland-ignore: @coland/single_caller_private_function
fn remove_notify(table: &mut ::toml::Table) {
    if table
        .get("notify")
        .and_then(::toml::Value::as_array)
        .is_some_and(|args| {
            args.get(1).and_then(::toml::Value::as_str) == Some("hook")
                && args.get(2).and_then(::toml::Value::as_str) == Some(AGENT)
        })
    {
        table.remove("notify");
    }
}

fn remove_hooks(mut value: ::toml::Value) -> ::toml::Value {
    if let Some(table) = value.as_table_mut() {
        remove_notify(table);
        if let Some(hooks) = table.get_mut("hooks").and_then(::toml::Value::as_table_mut) {
            remove_notify(hooks);
            for event in EVENTS.into_iter().chain([TOOL_EVENT]) {
                if let Some(groups) = hooks.get_mut(event).and_then(::toml::Value::as_array_mut) {
                    groups.retain_mut(|group| {
                        if let Some(handlers) =
                            group.get_mut("hooks").and_then(::toml::Value::as_array_mut)
                        {
                            handlers.retain(|hook| !is_concats_hook(hook));
                            return !handlers.is_empty();
                        }
                        true
                    });
                }
            }
        }
    }
    value
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    #[test]
    fn installs_each_lifecycle_hook_with_a_quoted_executable() {
        let binary = Path::new("/Applications/Concats's app/$bin/concats");
        let value = install_hooks(::toml::Value::Table(::toml::Table::new()), binary).unwrap();
        for event in EVENTS {
            let group = &value["hooks"][event][0];
            assert!(group.get("matcher").is_none());
            let command = group["hooks"][0]["command"].as_str().unwrap();
            assert_eq!(
                shlex::split(command).unwrap(),
                [binary.to_str().unwrap(), "hook", AGENT]
            );
        }
        assert!(value.get("notify").is_none());
        assert_eq!(
            value["tui"]["notification_method"].as_str(),
            Some(NOTIFICATION_METHOD)
        );
    }

    #[test]
    fn keeps_a_notification_method_the_user_chose() {
        let chosen: ::toml::Value =
            ::toml::from_str("[tui]\nnotification_method = \"bel\"\nnotifications = true").unwrap();
        let value = install_hooks(chosen.clone(), Path::new("concats")).unwrap();
        assert_eq!(value["tui"], chosen["tui"]);
    }

    #[test]
    fn reinstall_and_uninstall_preserve_other_handlers_and_notify() {
        let original: ::toml::Value = ::toml::from_str(
            r#"
notify = ["computer-use", "turn-ended"]
[[hooks.Stop]]
matcher = "*"
[[hooks.Stop.hooks]]
type = "command"
command = "other-handler"
[[hooks.Stop.hooks]]
type = "command"
command = "'/old/concats' hook codex"
"#,
        )
        .unwrap();
        let installed = install_hooks(original.clone(), Path::new("/new/concats")).unwrap();
        assert_eq!(
            install_hooks(installed.clone(), Path::new("/new/concats")).unwrap(),
            installed
        );
        let removed = remove_hooks(installed);
        assert_eq!(removed["notify"], original["notify"]);
        let stop = removed["hooks"][STOP_EVENT].as_array().unwrap();
        assert_eq!(stop.len(), 1);
        assert_eq!(stop[0]["matcher"].as_str(), Some("*"));
        assert_eq!(stop[0]["hooks"].as_array().unwrap().len(), 1);
        assert_eq!(
            stop[0]["hooks"][0]["command"].as_str(),
            Some("other-handler")
        );
    }

    #[test]
    fn migrates_only_concats_notify_commands() {
        for source in [
            "notify = ['concats', 'hook', 'codex', '--payload']",
            "[hooks]\nnotify = ['concats', 'hook', 'codex']",
        ] {
            let value =
                install_hooks(::toml::from_str(source).unwrap(), Path::new("concats")).unwrap();
            assert!(value.get("notify").is_none());
            assert!(value["hooks"].get("notify").is_none());
            assert_eq!(value["hooks"][PROMPT_EVENT].as_array().unwrap().len(), 1);
        }
    }

    #[test]
    #[allow(clippy::cognitive_complexity)]
    fn parses_codex_rollout_jsonl_into_trajectory_and_model() {
        let jsonl = [
            serde_json::json!({
                "type": "turn_context",
                "payload": {"model": "gpt-5.3-codex"}
            }),
            serde_json::json!({
                "type": "response_item",
                "payload": {"type": "message", "role": "user", "content": "fix parser"}
            }),
            serde_json::json!({
                "type": "response_item",
                "payload": {"type": "reasoning", "summary": [{"text": "Update parser edge case"}]}
            }),
            serde_json::json!({
                "type": "response_item",
                "payload": {
                    "type": "custom_tool_call",
                    "call_id": "c1",
                    "name": "apply_patch",
                    "input": "*** Begin Patch\n*** Update File: src/parser.rs\n*** End Patch"
                }
            }),
            serde_json::json!({
                "type": "response_item",
                "payload": {
                    "type": "function_call",
                    "call_id": "c2",
                    "name": "exec_command",
                    "arguments": "{\"cmd\":\"cargo test\"}"
                }
            }),
            serde_json::json!({
                "type": "response_item",
                "payload": {
                    "type": "function_call_output",
                    "call_id": "c2",
                    "output": "Exit code: 0\ntest result: ok"
                }
            }),
            serde_json::json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "Updated parser; tests pass."}]
                }
            }),
        ]
        .into_iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join("\n");

        let (entries, model) = parse_codex_transcript(&jsonl);
        assert_eq!(model.as_deref(), Some("gpt-5.3-codex"));
        assert_eq!(entries.len(), 4);
        assert!(matches!(entries[0].kind, TurnEntryKind::Thought { .. }));
        assert!(matches!(
            &entries[1].kind,
            TurnEntryKind::ToolCall(call) if call.kind == ToolKind::Edit && call.target.as_deref() == Some("src/parser.rs")
        ));
        assert!(matches!(
            &entries[2].kind,
            TurnEntryKind::ToolCall(call) if call.kind == ToolKind::Execute && call.exit_code == Some(0)
        ));
        assert!(matches!(entries[3].kind, TurnEntryKind::Response { .. }));
    }

    fn rollout(payloads: impl IntoIterator<Item = serde_json::Value>) -> String {
        payloads
            .into_iter()
            .map(|payload| {
                serde_json::json!({"type": "response_item", "payload": payload}).to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn injected_context_does_not_start_a_turn() {
        let jsonl = rollout([
            serde_json::json!({"type": "message", "role": "user", "content": "fix parser"}),
            serde_json::json!({"type": "function_call", "call_id": "c1", "name": "exec_command", "arguments": "{\"cmd\":\"cargo test\"}"}),
            serde_json::json!({"type": "function_call_output", "call_id": "c1", "output": "Process exited with code 1\nFAILED"}),
            serde_json::json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "<environment_context>\n<cwd>/repo</cwd>\n</environment_context>"}]}),
            serde_json::json!({"type": "message", "role": "assistant", "content": "done"}),
        ]);

        let (entries, _) = parse_codex_transcript(&jsonl);

        assert!(matches!(
            &entries[0].kind,
            TurnEntryKind::ToolCall(call) if call.exit_code == Some(1)
        ));
    }

    #[test]
    fn transcript_without_a_user_message_reads_nothing() {
        let jsonl = rollout([
            serde_json::json!({"type": "function_call", "call_id": "c1", "name": "exec_command", "arguments": "{\"cmd\":\"ls\"}"}),
            serde_json::json!({"type": "message", "role": "assistant", "content": "old turn"}),
        ]);

        assert_eq!(parse_codex_transcript(&jsonl).0, []);
    }

    #[test]
    fn reads_the_exit_code_of_shell_json_string_output() {
        let jsonl = rollout([
            serde_json::json!({"type": "message", "role": "user", "content": "run tests"}),
            serde_json::json!({"type": "function_call", "call_id": "c1", "name": "shell", "arguments": "{\"command\":[\"bash\",\"-lc\",\"cargo test\"]}"}),
            serde_json::json!({"type": "function_call_output", "call_id": "c1", "output": "{\"output\":\"FAILED\",\"metadata\":{\"exit_code\":101}}"}),
        ]);

        let (entries, _) = parse_codex_transcript(&jsonl);

        assert!(matches!(
            &entries[0].kind,
            TurnEntryKind::ToolCall(call)
                if call.exit_code == Some(101)
                    && call.target.as_deref() == Some("bash -lc cargo test")
                    && call.summary.as_deref() == Some("FAILED")
        ));
    }

    #[test]
    fn rejects_missing_identity_and_unknown_events() {
        use crate::Agent;
        for payload in [
            r#"{"hook_event_name":"UserPromptSubmit","cwd":"/tmp","prompt":"hello"}"#,
            r#"{"hook_event_name":"Unknown","session_id":"test","cwd":"/tmp"}"#,
            r#"{"type":"agent-turn-complete","thread-id":"test","cwd":"/tmp"}"#,
        ] {
            assert!(CodexAgent.dispatch(None, payload).is_err());
        }
    }
}

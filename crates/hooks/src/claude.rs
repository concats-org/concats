use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use concats_core::{
    error::{Error, Result},
    turn::TurnEntry,
};
use serde::Deserialize;

use crate::{InstallScope, handler, json_config, open_repo};

const AGENT: &str = "claude";

pub(crate) struct ClaudeAgent;

impl crate::Agent for ClaudeAgent {
    fn name(&self) -> &'static str {
        AGENT
    }

    fn is_detected(&self) -> bool {
        dirs::home_dir().is_some_and(|home| home.join(".claude").is_dir())
    }

    fn dispatch(&self, event: Option<&str>, payload_json: &str) -> Result<()> {
        let event =
            event.ok_or_else(|| Error::session(format!("{AGENT} requires an event name")))?;
        match event {
            "SessionStart" => {
                let payload: SessionStartPayload =
                    serde_json::from_str(payload_json).map_err(|error| {
                        Error::session(format!("invalid SessionStart payload: {error}"))
                    })?;
                let repo = open_repo(payload.cwd.as_deref())?;
                handler::load_or_create_session(repo, &payload.session_id).map(drop)
            }
            "UserPromptSubmit" => {
                let payload: UserPromptSubmitPayload =
                    serde_json::from_str(payload_json).map_err(|error| {
                        Error::session(format!("invalid UserPromptSubmit payload: {error}"))
                    })?;
                let repo = open_repo(payload.cwd.as_deref())?;
                let session = handler::load_or_create_session(repo, &payload.session_id)?;
                handler::on_prompt_submitted(&session, "Claude", &payload.prompt)
            }
            // NOTE: no longer installed; an older install still sends it.
            "PostToolUse" => Ok(()),
            "Stop" => {
                let payload: StopPayload = serde_json::from_str(payload_json)
                    .map_err(|error| Error::session(format!("invalid Stop payload: {error}")))?;
                let repo = open_repo(payload.cwd.as_deref())?;
                let transcript = payload
                    .transcript_path
                    .as_deref()
                    .and_then(|path| std::fs::read_to_string(path).ok());
                let (entries, model) = resolve_stop_with_model(
                    transcript.as_deref(),
                    payload.last_assistant_message.as_deref(),
                );
                let session = handler::load_or_create_session(repo, &payload.session_id)?;
                handler::on_stop(&session, "Claude", &entries, model.as_deref())
            }
            _ => Err(Error::session(format!(
                "unknown Claude hook event: {event}"
            ))),
        }
    }

    fn install(&self, binary: &Path, scope: &InstallScope) -> Result<()> {
        json_config::apply(&settings_path(scope)?, |value| install_hooks(value, binary))
    }

    fn uninstall(&self, scope: &InstallScope) -> Result<()> {
        json_config::uninstall(&settings_path(scope)?, AGENT)
    }

    fn is_installed(&self, scope: &InstallScope) -> bool {
        settings_path(scope).is_ok_and(|path| json_config::is_installed(&path, AGENT))
    }
}

#[derive(Debug, Deserialize)]
pub struct SessionStartPayload {
    pub session_id: String,
    #[serde(default)]
    pub cwd: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct UserPromptSubmitPayload {
    pub session_id: String,
    pub prompt: String,
    #[serde(default)]
    pub cwd: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct StopPayload {
    pub session_id: String,
    #[serde(default)]
    pub transcript_path: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub last_assistant_message: Option<String>,
}

fn settings_path(scope: &InstallScope) -> Result<PathBuf> {
    match scope {
        InstallScope::User => dirs::home_dir()
            .map(|home| home.join(".claude").join("settings.json"))
            .ok_or_else(|| Error::session("cannot determine home directory")),
        InstallScope::Project { root } => Ok(root.join(".claude").join("settings.json")),
    }
}

fn install_hooks(value: serde_json::Value, binary: &Path) -> Result<serde_json::Value> {
    json_config::install_hooks(
        value,
        AGENT,
        &["SessionStart", "UserPromptSubmit", "Stop"],
        |_, command| {
            serde_json::json!({
                "matcher": "",
                "hooks": [{ "type": "command", "command": command }],
            })
        },
        binary,
    )
}

const APPROVED_PLAN_MARKER: &str = "\n## Approved Plan:";

// Resolve the transcript entries to append on a Claude Stop event.
// Plan-mode cycles can include user feedback delivered as tool results, so
// Claude may append both `Prompt` and `Response` entries for a single Stop.
#[cfg(test)]
fn resolve_stop_entries(
    transcript: Option<&str>,
    last_assistant_message: Option<&str>,
) -> Vec<TurnEntry> {
    resolve_stop_with_model(transcript, last_assistant_message).0
}

fn resolve_stop_with_model(
    transcript: Option<&str>,
    last_assistant_message: Option<&str>,
) -> (Vec<TurnEntry>, Option<String>) {
    let turn = transcript.map(current_turn).unwrap_or_default();
    let model = extract_model(&turn);

    // NOTE: Work after an approved plan happens in the same turn; the plan
    // entries cover the turn up to the last ExitPlanMode result, the trajectory
    // what follows it.
    let tool_names = tool_use_names(&turn);
    let plan_end = turn
        .iter()
        .rposition(|entry| {
            tool_result_ids(entry).any(|id| {
                tool_names
                    .get(id)
                    .is_some_and(|name| name == "ExitPlanMode")
            })
        })
        .map_or(turn.len(), |index| index + 1);
    let (planning, work) = turn.split_at(plan_end);
    if let Some(mut entries) = extract_plan_mode_entries(planning) {
        entries.extend(extract_trajectory_entries(work, None).unwrap_or_else(|| {
            work.iter()
                .filter_map(assistant_text)
                .map(TurnEntry::response_now)
                .collect()
        }));
        return (entries, model);
    }

    if let Some(entries) = extract_trajectory_entries(&turn, last_assistant_message) {
        return (entries, model);
    }

    let fallback = last_assistant_message
        .map(str::to_string)
        .or_else(|| turn.iter().rev().find_map(assistant_text))
        .unwrap_or_else(|| "(response not captured)".to_string());
    (vec![TurnEntry::response_now(fallback)], model)
}

/// The transcript entries after the last submitted prompt, in order. Empty
/// when there is no submitted prompt, so an earlier turn is never read as
/// this one.
fn current_turn(transcript: &str) -> Vec<serde_json::Value> {
    let mut turn = Vec::new();
    for line in transcript.lines().rev() {
        let Ok(entry) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if is_submitted_user_prompt(&entry) {
            turn.reverse();
            return turn;
        }
        turn.push(entry);
    }
    Vec::new()
}

fn extract_model(entries: &[serde_json::Value]) -> Option<String> {
    entries.iter().rev().find_map(|entry| {
        entry
            .get("message")
            .and_then(|msg| msg.get("model"))
            .or_else(|| entry.get("model"))
            .and_then(|m| m.as_str())
            .filter(|m| !m.is_empty())
            .map(str::to_string)
    })
}

fn extract_trajectory_entries(
    turn_entries: &[serde_json::Value],
    last_assistant_message: Option<&str>,
) -> Option<Vec<TurnEntry>> {
    let tool_results = collect_tool_results(turn_entries);
    let last_tool_entry_idx = turn_entries.iter().rposition(entry_has_recorded_tool);

    let mut out = Vec::new();
    let mut saw_trajectory = false;

    for (idx, entry) in turn_entries.iter().enumerate() {
        if entry_role(entry) != Some("assistant") {
            continue;
        }
        let has_later_tools = last_tool_entry_idx.is_some_and(|last| idx < last);
        collect_assistant_trajectory(
            entry,
            &tool_results,
            has_later_tools,
            &mut saw_trajectory,
            &mut out,
        );
    }

    if !saw_trajectory {
        return None;
    }

    let has_response = out
        .iter()
        .any(|e| matches!(e.kind, concats_core::turn::TurnEntryKind::Response { .. }));
    if !has_response
        && let Some(fallback) = last_assistant_message
            .map(str::to_string)
            .or_else(|| turn_entries.iter().rev().find_map(assistant_text))
    {
        out.push(TurnEntry::response_now(fallback));
    }

    Some(out)
}

struct ClaudeToolResult<'a> {
    content: Option<&'a serde_json::Value>,
    is_error: bool,
}

fn collect_tool_results(entries: &[serde_json::Value]) -> HashMap<String, ClaudeToolResult<'_>> {
    let mut map = HashMap::new();
    for entry in entries {
        if entry_role(entry) != Some("user") {
            continue;
        }
        for block in content_blocks(entry).unwrap_or_default() {
            if block.get("type").and_then(|t| t.as_str()) == Some("tool_result")
                && let Some(id) = block.get("tool_use_id").and_then(|v| v.as_str())
            {
                let is_error = block
                    .get("is_error")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                map.insert(
                    id.to_string(),
                    ClaudeToolResult {
                        content: block.get("content"),
                        is_error,
                    },
                );
            }
        }
    }
    map
}

fn is_plan_meta_tool(name: &str, input: Option<&serde_json::Value>) -> bool {
    if matches!(name, "ExitPlanMode" | "EnterPlanMode" | "AskUserQuestion") {
        return true;
    }
    name == "Write"
        && input
            .and_then(|i| i.get("file_path"))
            .and_then(|p| p.as_str())
            .and_then(plan_file_path)
            .is_some()
}

fn entry_has_recorded_tool(entry: &serde_json::Value) -> bool {
    if entry_role(entry) != Some("assistant") {
        return false;
    }
    content_blocks(entry).is_some_and(|blocks| {
        blocks.iter().any(|block| {
            block.get("type").and_then(|t| t.as_str()) == Some("tool_use")
                && block
                    .get("name")
                    .and_then(|n| n.as_str())
                    .is_some_and(|name| !is_plan_meta_tool(name, block.get("input")))
        })
    })
}

fn collect_assistant_trajectory(
    entry: &serde_json::Value,
    tool_results: &HashMap<String, ClaudeToolResult<'_>>,
    has_later_tools: bool,
    saw_trajectory: &mut bool,
    out: &mut Vec<TurnEntry>,
) {
    let Some(blocks) = content_blocks(entry) else {
        if let Some(text) = assistant_text(entry) {
            if has_later_tools {
                out.push(TurnEntry::thought_now(crate::bound_summary(&text)));
            } else {
                out.push(TurnEntry::response_now(text));
            }
        }
        return;
    };

    let last_tool_in_msg = blocks.iter().rposition(|block| {
        block.get("type").and_then(|t| t.as_str()) == Some("tool_use")
            && block
                .get("name")
                .and_then(|n| n.as_str())
                .is_some_and(|name| !is_plan_meta_tool(name, block.get("input")))
    });

    for (block_idx, block) in blocks.iter().enumerate() {
        match block.get("type").and_then(|t| t.as_str()) {
            Some("thinking") => {
                if let Some(text) = block.get("thinking").and_then(|t| t.as_str())
                    && !text.trim().is_empty()
                {
                    *saw_trajectory = true;
                    out.push(TurnEntry::thought_now(crate::bound_summary(text)));
                }
            }
            Some("text") => {
                if let Some(text) = block.get("text").and_then(|t| t.as_str())
                    && !text.trim().is_empty()
                {
                    let followed_by_tool =
                        has_later_tools || last_tool_in_msg.is_some_and(|last| block_idx < last);
                    if followed_by_tool {
                        out.push(TurnEntry::thought_now(crate::bound_summary(text)));
                    } else {
                        out.push(TurnEntry::response_now(text));
                    }
                }
            }
            Some("tool_use") => {
                let Some(name) = block.get("name").and_then(|n| n.as_str()) else {
                    continue;
                };
                if is_plan_meta_tool(name, block.get("input")) {
                    continue;
                }
                let result = block
                    .get("id")
                    .and_then(|id| id.as_str())
                    .and_then(|id| tool_results.get(id));
                let call = crate::tool_call_from_fields(
                    name,
                    block.get("input"),
                    result.and_then(|r| r.content),
                    None,
                    result.is_some_and(|r| r.is_error),
                );
                *saw_trajectory = true;
                out.push(TurnEntry::tool_call_now(call));
            }
            _ => {}
        }
    }
}

fn extract_plan_mode_entries(turn_entries: &[serde_json::Value]) -> Option<Vec<TurnEntry>> {
    let tool_names = tool_use_names(turn_entries);
    let mut out = Vec::new();
    let mut last_plan_path = None;
    let mut seen_plan_mode = false;

    for entry in turn_entries {
        if entry_role(entry) == Some("assistant") {
            collect_assistant_plan_entries(
                entry,
                &mut last_plan_path,
                &mut seen_plan_mode,
                &mut out,
            );
        } else if let Some(feedback) = plan_feedback_text(entry, &tool_names) {
            out.push(TurnEntry::prompt_now(feedback));
        }
    }

    if seen_plan_mode { Some(out) } else { None }
}

fn collect_assistant_plan_entries(
    entry: &serde_json::Value,
    last_plan_path: &mut Option<String>,
    seen_plan_mode: &mut bool,
    out: &mut Vec<TurnEntry>,
) {
    let Some(blocks) = content_blocks(entry) else {
        if *seen_plan_mode && let Some(text) = assistant_text(entry) {
            out.push(TurnEntry::response_now(text));
        }
        return;
    };

    let mut text = Vec::new();
    for block in blocks {
        if *seen_plan_mode && let Some(part) = block.get("text").and_then(|text| text.as_str()) {
            text.push(part);
        }
        let tool = block
            .get("name")
            .and_then(|name| name.as_str())
            .filter(|_| block.get("type").and_then(|t| t.as_str()) == Some("tool_use"));
        let input = |key: &'static str| block.get("input")?.get(key)?.as_str();
        if tool == Some("Write")
            && let Some(path) = input("file_path").and_then(plan_file_path)
        {
            *last_plan_path = Some(path);
        }
        if tool != Some("ExitPlanMode") {
            continue;
        }
        let read = |path: &str| std::fs::read_to_string(path).ok();
        let plan = input("plan")
            .map(str::to_string)
            .or_else(|| {
                input("planFilePath")
                    .and_then(plan_file_path)
                    .and_then(|path| read(&path))
            })
            .or_else(|| last_plan_path.as_deref().and_then(read));
        if let Some(plan) = plan {
            push_pending_text(&mut text, out);
            out.push(TurnEntry::response_now(plan));
            *seen_plan_mode = true;
        }
    }
    push_pending_text(&mut text, out);
}

// NOTE: flushes the gathered text before each plan and once at the end.
// coland-ignore: @coland/single_caller_private_function
fn push_pending_text(text: &mut Vec<&str>, out: &mut Vec<TurnEntry>) {
    if !text.is_empty() {
        out.push(TurnEntry::response_now(text.join("\n")));
        text.clear();
    }
}

/// A prompt the user typed. Claude Code also writes user entries it injects
/// itself, like skill bodies and compaction summaries, flagged as meta.
fn is_submitted_user_prompt(entry: &serde_json::Value) -> bool {
    let injected = ["isMeta", "isCompactSummary"]
        .iter()
        .any(|flag| entry.get(*flag).and_then(serde_json::Value::as_bool) == Some(true));
    if injected || entry_role(entry) != Some("user") {
        return false;
    }
    match entry_content(entry) {
        Some(serde_json::Value::String(_)) => true,
        Some(serde_json::Value::Array(blocks)) => blocks
            .iter()
            .any(|block| block.get("type").and_then(|t| t.as_str()) == Some("text")),
        _ => false,
    }
}

fn tool_result_ids(entry: &serde_json::Value) -> impl Iterator<Item = &str> {
    content_blocks(entry)
        .unwrap_or_default()
        .iter()
        .filter(|block| block.get("type").and_then(|t| t.as_str()) == Some("tool_result"))
        .filter_map(|block| block.get("tool_use_id")?.as_str())
}

fn tool_use_names(entries: &[serde_json::Value]) -> HashMap<String, String> {
    let mut names = HashMap::new();
    for entry in entries {
        if entry_role(entry) != Some("assistant") {
            continue;
        }
        for block in content_blocks(entry).unwrap_or_default() {
            if block.get("type").and_then(|t| t.as_str()) == Some("tool_use")
                && let (Some(id), Some(name)) = (
                    block.get("id").and_then(|id| id.as_str()),
                    block.get("name").and_then(|name| name.as_str()),
                )
            {
                names.insert(id.to_string(), name.to_string());
            }
        }
    }
    names
}

fn plan_feedback_text(
    entry: &serde_json::Value,
    tool_names: &HashMap<String, String>,
) -> Option<String> {
    if entry_role(entry) != Some("user") {
        return None;
    }
    for block in content_blocks(entry)? {
        if block.get("type").and_then(|t| t.as_str()) != Some("tool_result") {
            continue;
        }
        let tool_use_id = block.get("tool_use_id").and_then(|id| id.as_str())?;
        let tool_name = tool_names.get(tool_use_id)?;
        if tool_name != "AskUserQuestion" && tool_name != "ExitPlanMode" {
            continue;
        }
        let text = tool_result_text(block)?;
        let text = text
            .split_once(APPROVED_PLAN_MARKER)
            .map_or(text.as_str(), |(head, _)| head)
            .trim();
        if !text.is_empty() {
            return Some(text.to_string());
        }
    }
    None
}

fn tool_result_text(block: &serde_json::Value) -> Option<String> {
    let content = block.get("content")?;
    if let Some(text) = content.as_str() {
        return Some(text.to_string());
    }
    let parts: Vec<_> = content
        .as_array()?
        .iter()
        .filter_map(|block| block.get("text")?.as_str())
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
}

// NOTE: what counts as a plan file, asked of a Write's path and of ExitPlanMode's.
// coland-ignore: @coland/single_caller_private_function
fn plan_file_path(path: &str) -> Option<String> {
    let is_md = Path::new(path)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md"));
    if path.contains("/.claude/plans/") && is_md {
        Some(path.to_string())
    } else {
        None
    }
}

fn assistant_text(entry: &serde_json::Value) -> Option<String> {
    if entry_role(entry) != Some("assistant") {
        return None;
    }
    let content = entry_content(entry)?;
    if let Some(text) = content.as_str() {
        return Some(text.to_string());
    }
    let parts: Vec<_> = content
        .as_array()?
        .iter()
        .filter_map(|block| block.get("text")?.as_str())
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
}

fn content_blocks(entry: &serde_json::Value) -> Option<&[serde_json::Value]> {
    entry_content(entry)?.as_array().map(Vec::as_slice)
}

fn entry_content(entry: &serde_json::Value) -> Option<&serde_json::Value> {
    entry
        .get("content")
        .or_else(|| entry.get("message")?.get("content"))
}

fn entry_role(entry: &serde_json::Value) -> Option<&str> {
    entry
        .get("role")
        .and_then(|role| role.as_str())
        .or_else(|| {
            entry
                .get("message")
                .and_then(|message| message.get("role"))
                .and_then(|role| role.as_str())
        })
        .or_else(|| {
            let ty = entry.get("type").and_then(|ty| ty.as_str());
            if matches!(ty, Some("assistant" | "user")) {
                ty
            } else {
                None
            }
        })
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, clippy::needless_pass_by_value)]
mod tests {
    use std::path::Path;

    use concats_core::turn::TurnEntry;
    use concats_fixture::init_repo_with_commit;

    use super::*;
    use crate::Agent;

    fn project_scope(dir: &std::path::Path) -> InstallScope {
        InstallScope::Project {
            root: dir.to_path_buf(),
        }
    }

    mod install {
        use super::*;

        #[test]
        fn creates_settings() {
            let dir = tempfile::tempdir().unwrap();
            let scope = project_scope(dir.path());
            ClaudeAgent.install(Path::new("concats"), &scope).unwrap();

            let settings = dir.path().join(".claude/settings.json");
            assert!(settings.exists());
            let data = std::fs::read_to_string(&settings).unwrap();
            assert!(data.contains("concats hook claude SessionStart"));
            assert!(!data.contains("concats hook claude PostToolUse"));
        }

        #[test]
        fn merges_with_existing_hooks() {
            let dir = tempfile::tempdir().unwrap();
            let settings_dir = dir.path().join(".claude");
            std::fs::create_dir_all(&settings_dir).unwrap();
            std::fs::write(
                settings_dir.join("settings.json"),
                r#"{"hooks":{"PostToolUse":[{"matcher":"","hooks":[{"type":"command","command":"other-tool hook"}]}]}}"#,
            )
            .unwrap();

            let scope = project_scope(dir.path());
            ClaudeAgent.install(Path::new("concats"), &scope).unwrap();

            let data = std::fs::read_to_string(settings_dir.join("settings.json")).unwrap();
            assert!(data.contains("other-tool hook"));
            assert!(data.contains("concats hook claude Stop"));
        }
    }

    mod uninstall {
        use super::*;

        #[test]
        fn preserves_non_concats_hooks() {
            let dir = tempfile::tempdir().unwrap();
            let settings_dir = dir.path().join(".claude");
            std::fs::create_dir_all(&settings_dir).unwrap();
            std::fs::write(
                settings_dir.join("settings.json"),
                r#"{"hooks":{"PostToolUse":[{"matcher":"Write|Edit","hooks":[{"type":"command","command":"concats hook claude PostToolUse"}]},{"matcher":"Write|Edit","hooks":[{"type":"command","command":"other-tool hook"}]}]}}"#,
            )
            .unwrap();

            let scope = project_scope(dir.path());
            ClaudeAgent.uninstall(&scope).unwrap();

            let data = std::fs::read_to_string(settings_dir.join("settings.json")).unwrap();
            assert!(!data.contains("concats hook claude"));
            assert!(data.contains("other-tool hook"));
        }
    }

    mod is_installed {
        use super::*;

        #[test]
        fn reflects_state() {
            let dir = tempfile::tempdir().unwrap();
            let scope = project_scope(dir.path());
            assert!(!ClaudeAgent.is_installed(&scope));
            ClaudeAgent.install(Path::new("concats"), &scope).unwrap();
            assert!(ClaudeAgent.is_installed(&scope));
            ClaudeAgent.uninstall(&scope).unwrap();
            assert!(!ClaudeAgent.is_installed(&scope));
        }
    }

    mod dispatch {
        use super::*;

        #[test]
        fn creates_turn_lifecycle() {
            let dir = tempfile::tempdir().unwrap();
            init_repo_with_commit(dir.path());
            let cwd = dir.path().to_string_lossy().to_string();

            ClaudeAgent
                .dispatch(
                    Some("UserPromptSubmit"),
                    &serde_json::json!({
                        "session_id": "session-a",
                        "prompt": "hello",
                        "cwd": cwd,
                    })
                    .to_string(),
                )
                .unwrap();
            ClaudeAgent
                .dispatch(
                    Some("PostToolUse"),
                    &serde_json::json!({
                        "session_id": "session-a",
                        "cwd": cwd,
                    })
                    .to_string(),
                )
                .unwrap();
            ClaudeAgent
                .dispatch(
                    Some("Stop"),
                    &serde_json::json!({
                        "session_id": "session-a",
                        "cwd": cwd,
                        "last_assistant_message": "done",
                    })
                    .to_string(),
                )
                .unwrap();

            let repo = std::rc::Rc::new(gix::open(dir.path()).unwrap());
            let sessions = concats_core::session::list(&repo).unwrap();
            let turns = concats_core::turn::list(&sessions[0]).unwrap();
            assert_eq!(turns.len(), 1);
            assert_eq!(
                turns[0].entries(),
                [
                    TurnEntry::prompt_now("hello"),
                    TurnEntry::response_now("done")
                ]
            );
        }
    }

    mod plan_mode {
        use super::*;

        // Build a JSONL transcript with an assistant `Write` of `plan_path`
        // followed by `ExitPlanMode`, plus any additional assistant messages
        // given in `trailing_texts`.
        fn build_jsonl(plan_path: &str, trailing_texts: &[&str]) -> String {
            let mut lines = vec![
                serde_json::json!({"role": "user", "content": "please plan"}).to_string(),
                serde_json::json!({
                    "role": "assistant",
                    "content": [
                        {"type": "text", "text": "drafting"},
                        {
                            "type": "tool_use",
                            "name": "Write",
                            "input": {"file_path": plan_path, "content": "ignored"},
                        },
                        {"type": "tool_use", "name": "ExitPlanMode", "input": {}},
                    ],
                })
                .to_string(),
            ];
            for text in trailing_texts {
                lines.push(
                    serde_json::json!({
                        "role": "assistant",
                        "content": [{"type": "text", "text": *text}],
                    })
                    .to_string(),
                );
            }
            lines.join("\n")
        }

        fn dispatch_plan_stop(
            dir: &std::path::Path,
            transcript_path: &std::path::Path,
            last_assistant_message: Option<&str>,
        ) {
            let cwd = dir.to_string_lossy().to_string();
            ClaudeAgent
                .dispatch(
                    Some("UserPromptSubmit"),
                    &serde_json::json!({
                        "session_id": "session-plan",
                        "prompt": "please plan",
                        "cwd": cwd,
                    })
                    .to_string(),
                )
                .unwrap();

            let mut payload = serde_json::json!({
                "session_id": "session-plan",
                "cwd": cwd,
                "transcript_path": transcript_path.to_string_lossy(),
            });
            if let Some(msg) = last_assistant_message {
                payload["last_assistant_message"] = serde_json::Value::String(msg.to_string());
            }
            ClaudeAgent
                .dispatch(Some("Stop"), &payload.to_string())
                .unwrap();
        }

        fn jsonl(entries: impl IntoIterator<Item = serde_json::Value>) -> String {
            entries
                .into_iter()
                .map(|entry| entry.to_string())
                .collect::<Vec<_>>()
                .join("\n")
        }

        fn real_user_text(text: &str) -> serde_json::Value {
            serde_json::json!({
                "type": "user",
                "message": {"role": "user", "content": text},
            })
        }

        fn real_assistant_text(text: &str) -> serde_json::Value {
            serde_json::json!({
                "type": "assistant",
                "message": {"role": "assistant", "content": text},
            })
        }

        fn real_tool_use(id: &str, name: &str, input: serde_json::Value) -> serde_json::Value {
            serde_json::json!({
                "type": "assistant",
                "message": {
                    "role": "assistant",
                    "content": [{
                        "type": "tool_use",
                        "id": id,
                        "name": name,
                        "input": input,
                    }],
                },
            })
        }

        fn real_tool_result(tool_use_id: &str, content: &str) -> serde_json::Value {
            serde_json::json!({
                "type": "user",
                "message": {
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": tool_use_id,
                        "content": content,
                    }],
                },
            })
        }

        fn tool_calls(entries: &[TurnEntry]) -> Vec<&concats_core::turn::ToolCall> {
            entries
                .iter()
                .filter_map(|entry| match &entry.kind {
                    concats_core::turn::TurnEntryKind::ToolCall(call) => Some(call),
                    _ => None,
                })
                .collect()
        }

        #[test]
        fn meta_user_entries_do_not_start_a_turn() {
            let mut skill_body = real_user_text("Base directory for this skill: /skills/x");
            skill_body["isMeta"] = serde_json::json!(true);
            let jsonl = jsonl([
                real_user_text("fix the parser"),
                real_tool_use("t1", "Bash", serde_json::json!({"command": "cargo test"})),
                real_tool_result("t1", "Exit code 101\nFAILED"),
                skill_body,
                real_tool_use(
                    "t2",
                    "Edit",
                    serde_json::json!({"file_path": "src/parser.rs"}),
                ),
                real_tool_result("t2", "ok"),
                real_assistant_text("fixed"),
            ]);

            let entries = resolve_stop_entries(Some(&jsonl), None);
            let calls = tool_calls(&entries);

            assert_eq!(calls.len(), 2, "{entries:?}");
            assert_eq!(calls[0].target.as_deref(), Some("cargo test"));
            assert_eq!(calls[0].exit_code, Some(101));
        }

        #[test]
        fn transcript_without_a_prompt_reads_no_earlier_steps() {
            let jsonl = jsonl([
                real_tool_use("t1", "Edit", serde_json::json!({"file_path": "src/old.rs"})),
                real_tool_result("t1", "ok"),
                real_assistant_text("old turn"),
            ]);

            let entries = resolve_stop_entries(Some(&jsonl), Some("done"));

            assert_eq!(entries, [TurnEntry::response_now("done")]);
        }

        #[test]
        fn approved_plan_keeps_the_implementation_steps() {
            let jsonl = jsonl([
                real_user_text("please plan"),
                real_tool_use(
                    "exit-1",
                    "ExitPlanMode",
                    serde_json::json!({"plan": "the plan"}),
                ),
                real_tool_result(
                    "exit-1",
                    "User has approved your plan.\n## Approved Plan:\nthe plan",
                ),
                real_tool_use("t1", "Edit", serde_json::json!({"file_path": "src/lib.rs"})),
                real_tool_result("t1", "ok"),
                real_assistant_text("implemented"),
            ]);

            let entries = resolve_stop_entries(Some(&jsonl), None);

            assert_eq!(entries[0], TurnEntry::response_now("the plan"));
            assert_eq!(
                entries[1],
                TurnEntry::prompt_now("User has approved your plan.")
            );
            assert_eq!(
                tool_calls(&entries)[0].target.as_deref(),
                Some("src/lib.rs")
            );
            assert_eq!(
                entries.last(),
                Some(&TurnEntry::response_now("implemented"))
            );
        }

        #[test]
        fn records_plan_and_post_exit_responses() {
            let dir = tempfile::tempdir().unwrap();
            init_repo_with_commit(dir.path());

            let plans_dir = dir.path().join(".claude/plans");
            std::fs::create_dir_all(&plans_dir).unwrap();
            let plan_path = plans_dir.join("the-plan.md");
            std::fs::write(&plan_path, "# Plan\n\nStep one.\n").unwrap();

            let transcript_path = dir.path().join("transcript.jsonl");
            std::fs::write(
                &transcript_path,
                build_jsonl(
                    plan_path.to_str().unwrap(),
                    &["Implementing now.", "All done."],
                ),
            )
            .unwrap();

            dispatch_plan_stop(dir.path(), &transcript_path, None);

            let repo = std::rc::Rc::new(gix::open(dir.path()).unwrap());
            let session = concats_core::session::open(repo, "session-plan").unwrap();
            let turns = concats_core::turn::list(&session).unwrap();
            assert_eq!(
                turns[0].entries(),
                [
                    TurnEntry::prompt_now("please plan"),
                    TurnEntry::response_now("# Plan\n\nStep one.\n"),
                    TurnEntry::response_now("Implementing now."),
                    TurnEntry::response_now("All done.")
                ]
            );
        }

        #[test]
        fn records_real_transcript_plan_feedback_in_order() {
            let dir = tempfile::tempdir().unwrap();
            let plans_dir = dir.path().join(".claude/plans");
            std::fs::create_dir_all(&plans_dir).unwrap();
            let plan_path = plans_dir.join("plan.md");
            let plan_path = plan_path.to_str().unwrap();
            let jsonl = jsonl([
                real_user_text("please plan"),
                real_tool_use(
                    "ask-1",
                    "AskUserQuestion",
                    serde_json::json!({"question": "Which package split?"}),
                ),
                real_tool_result("ask-1", "User answered: keep provider packages separate"),
                real_tool_use(
                    "write-1",
                    "Write",
                    serde_json::json!({"file_path": plan_path, "content": "draft one"}),
                ),
                real_tool_use(
                    "exit-1",
                    "ExitPlanMode",
                    serde_json::json!({"plan": "plan one", "planFilePath": plan_path}),
                ),
                real_tool_result(
                    "exit-1",
                    "User rejected the plan: add the verification commands",
                ),
                real_tool_use(
                    "write-2",
                    "Write",
                    serde_json::json!({"file_path": plan_path, "content": "draft two"}),
                ),
                real_tool_use(
                    "exit-2",
                    "ExitPlanMode",
                    serde_json::json!({"plan": "plan two", "planFilePath": plan_path}),
                ),
                real_tool_result(
                    "exit-2",
                    "User has approved your plan.\n## Approved Plan:\nplan two",
                ),
                real_assistant_text("implementation done"),
            ]);

            let entries = resolve_stop_entries(Some(&jsonl), None);
            assert_eq!(
                entries,
                [
                    TurnEntry::prompt_now("User answered: keep provider packages separate"),
                    TurnEntry::response_now("plan one"),
                    TurnEntry::prompt_now("User rejected the plan: add the verification commands"),
                    TurnEntry::response_now("plan two"),
                    TurnEntry::prompt_now("User has approved your plan."),
                    TurnEntry::response_now("implementation done")
                ]
            );
        }

        #[test]
        fn later_non_plan_stop_ignores_prior_plan() {
            let jsonl = jsonl([
                real_user_text("please plan"),
                real_tool_use(
                    "exit-old",
                    "ExitPlanMode",
                    serde_json::json!({"plan": "stale plan"}),
                ),
                real_user_text("now answer normally"),
                real_assistant_text("current response"),
            ]);

            let entries = resolve_stop_entries(Some(&jsonl), Some("fallback response"));
            assert_eq!(entries, [TurnEntry::response_now("fallback response")]);
        }

        #[test]
        fn ask_user_question_without_plan_falls_back() {
            let jsonl = jsonl([
                real_user_text("ask then answer"),
                real_tool_use(
                    "ask-1",
                    "AskUserQuestion",
                    serde_json::json!({"question": "Continue?"}),
                ),
                real_tool_result("ask-1", "User answered: yes"),
                real_assistant_text("normal response"),
            ]);

            let entries = resolve_stop_entries(Some(&jsonl), Some("normal response"));
            assert_eq!(entries, [TurnEntry::response_now("normal response")]);
        }

        #[test]
        fn exit_uses_nearest_write_before_it() {
            let dir = tempfile::tempdir().unwrap();
            let plans_dir = dir.path().join(".claude/plans");
            std::fs::create_dir_all(&plans_dir).unwrap();
            let old_path = plans_dir.join("old.md");
            let nearest_path = plans_dir.join("nearest.md");
            let after_path = plans_dir.join("after.md");
            std::fs::write(&old_path, "old").unwrap();
            std::fs::write(&nearest_path, "nearest").unwrap();
            std::fs::write(&after_path, "after").unwrap();

            let jsonl = jsonl([
                serde_json::json!({"role": "user", "content": "please plan"}),
                serde_json::json!({
                    "role": "assistant",
                    "content": [
                        {
                            "type": "tool_use",
                            "name": "Write",
                            "input": {"file_path": old_path.to_str().unwrap(), "content": "old"},
                        },
                        {
                            "type": "tool_use",
                            "name": "Write",
                            "input": {"file_path": nearest_path.to_str().unwrap(), "content": "nearest"},
                        },
                        {"type": "tool_use", "name": "ExitPlanMode", "input": {}},
                        {
                            "type": "tool_use",
                            "name": "Write",
                            "input": {"file_path": after_path.to_str().unwrap(), "content": "after"},
                        },
                    ],
                }),
            ]);

            let entries = resolve_stop_entries(Some(&jsonl), None);
            assert_eq!(entries, [TurnEntry::response_now("nearest")]);
        }

        #[test]
        fn plan_only_yields_single_response() {
            let dir = tempfile::tempdir().unwrap();
            init_repo_with_commit(dir.path());

            let plans_dir = dir.path().join(".claude/plans");
            std::fs::create_dir_all(&plans_dir).unwrap();
            let plan_path = plans_dir.join("the-plan.md");
            std::fs::write(&plan_path, "plan body").unwrap();

            let transcript_path = dir.path().join("transcript.jsonl");
            std::fs::write(
                &transcript_path,
                build_jsonl(plan_path.to_str().unwrap(), &[]),
            )
            .unwrap();

            dispatch_plan_stop(dir.path(), &transcript_path, None);

            let repo = std::rc::Rc::new(gix::open(dir.path()).unwrap());
            let session = concats_core::session::open(repo, "session-plan").unwrap();
            let turns = concats_core::turn::list(&session).unwrap();
            assert_eq!(
                turns[0].entries(),
                [
                    TurnEntry::prompt_now("please plan"),
                    TurnEntry::response_now("plan body")
                ]
            );
        }

        #[test]
        fn missing_plan_file_falls_back_to_last_message() {
            let dir = tempfile::tempdir().unwrap();
            init_repo_with_commit(dir.path());

            // Reference a plan path that will not be created on disk.
            let plans_dir = dir.path().join(".claude/plans");
            std::fs::create_dir_all(&plans_dir).unwrap();
            let plan_path = plans_dir.join("ghost.md");

            let transcript_path = dir.path().join("transcript.jsonl");
            std::fs::write(
                &transcript_path,
                build_jsonl(plan_path.to_str().unwrap(), &["done"]),
            )
            .unwrap();

            dispatch_plan_stop(dir.path(), &transcript_path, Some("fallback"));

            let repo = std::rc::Rc::new(gix::open(dir.path()).unwrap());
            let session = concats_core::session::open(repo, "session-plan").unwrap();
            let turns = concats_core::turn::list(&session).unwrap();
            assert_eq!(
                turns[0].entries(),
                [
                    TurnEntry::prompt_now("please plan"),
                    TurnEntry::response_now("fallback")
                ]
            );
        }
    }

    mod trajectory_evidence {
        use super::*;

        fn sample_claude_trajectory() -> String {
            [
                serde_json::json!({
                    "type": "user",
                    "message": {"role": "user", "content": "fix 404 handling"}
                }),
                serde_json::json!({
                    "type": "assistant",
                    "message": {
                        "role": "assistant",
                        "model": "claude-opus-4-6",
                        "content": [
                            {"type": "tool_use", "id": "t1", "name": "Read", "input": {"file_path": "README.md"}},
                            {"type": "tool_use", "id": "t2", "name": "Bash", "input": {"command": "pytest"}}
                        ]
                    }
                }),
                serde_json::json!({
                    "type": "user",
                    "message": {
                        "role": "user",
                        "content": [
                            {"type": "tool_result", "tool_use_id": "t1", "content": "# Docs"},
                            {"type": "tool_result", "tool_use_id": "t2", "is_error": true, "content": "Exit code 1\nFAILED test_404"}
                        ]
                    }
                }),
                serde_json::json!({
                    "type": "assistant",
                    "message": {
                        "role": "assistant",
                        "model": "claude-opus-4-6",
                        "content": [
                            {"type": "text", "text": "Use optional-metadata pattern to return None on 404."},
                            {"type": "tool_use", "id": "t3", "name": "Edit", "input": {"file_path": "src/meta.py"}},
                            {"type": "tool_use", "id": "t4", "name": "Bash", "input": {"command": "pytest"}}
                        ]
                    }
                }),
                serde_json::json!({
                    "type": "user",
                    "message": {
                        "role": "user",
                        "content": [
                            {"type": "tool_result", "tool_use_id": "t3", "content": "ok"},
                            {"type": "tool_result", "tool_use_id": "t4", "content": "Exit code 0\n2 passed"}
                        ]
                    }
                }),
                serde_json::json!({
                    "type": "assistant",
                    "message": {
                        "role": "assistant",
                        "model": "claude-opus-4-6",
                        "content": [{"type": "text", "text": "Fixed 404 handling; all tests pass."}]
                    }
                }),
            ]
            .into_iter()
            .map(|v| v.to_string())
            .collect::<Vec<_>>()
            .join("\n")
        }

        #[test]
        #[allow(clippy::cognitive_complexity)]
        fn ingests_claude_jsonl_trajectory_and_writes_verified_evidence() {
            let dir = tempfile::tempdir().unwrap();
            init_repo_with_commit(dir.path());
            let cwd = dir.path().to_string_lossy().to_string();

            let transcript_path = dir.path().join("claude.jsonl");
            std::fs::write(&transcript_path, sample_claude_trajectory()).unwrap();

            ClaudeAgent
                .dispatch(
                    Some("UserPromptSubmit"),
                    &serde_json::json!({
                        "session_id": "session-traj",
                        "prompt": "fix 404 handling",
                        "cwd": cwd,
                    })
                    .to_string(),
                )
                .unwrap();
            ClaudeAgent
                .dispatch(
                    Some("Stop"),
                    &serde_json::json!({
                        "session_id": "session-traj",
                        "cwd": cwd,
                        "transcript_path": transcript_path.to_string_lossy(),
                    })
                    .to_string(),
                )
                .unwrap();

            let repo = std::rc::Rc::new(gix::open(dir.path()).unwrap());
            let session = concats_core::session::open(repo.clone(), "session-traj").unwrap();
            let turns = concats_core::turn::list(&session).unwrap();
            assert_eq!(turns.len(), 1);
            assert_eq!(turns[0].message().model(), Some("claude-opus-4-6"));
            assert_eq!(turns[0].entries().len(), 7);

            let ev = concats_core::evidence::latest(&repo, &session.id)
                .unwrap()
                .expect("evidence ref written on Stop");
            let rendered = ev.message().to_string();
            assert!(rendered.contains("A4 Provenance:"));
            assert!(rendered.contains("claude-opus-4-6"));
            assert!(rendered.contains("N4 Context:"));
            assert!(rendered.contains("README.md"));
            assert!(rendered.contains("N5 Necessity:"));
            assert!(rendered.contains("N2, N3 Rationale:"));
            assert!(rendered.contains("(agent's explanation)"));
            assert!(rendered.contains("A1 Verification:"));
            assert!(rendered.contains("\"Tests pass\" supported"));

            let turn_msgs: Vec<_> = turns.iter().map(|t| t.message().clone()).collect();
            let report = concats_core::evidence::verify(ev.message(), &turn_msgs);
            assert!(report.issues.is_empty(), "issues: {:?}", report.issues);
        }
    }

    mod find_worktree_root {
        use super::*;

        #[test]
        fn discovers_repo() {
            let dir = tempfile::tempdir().unwrap();
            init_repo_with_commit(dir.path());
            let sub = dir.path().join("nested/dir");
            std::fs::create_dir_all(&sub).unwrap();
            let root = crate::find_worktree_root(Some(sub.as_path())).unwrap();
            assert_eq!(
                root.canonicalize().unwrap(),
                dir.path().canonicalize().unwrap()
            );
        }
    }
}

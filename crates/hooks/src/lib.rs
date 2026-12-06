use std::{
    fmt,
    path::{Path, PathBuf},
    rc::Rc,
};

use concats_core::{
    error::{Error, Result},
    turn::{ToolCall, ToolKind, ToolStatus, TurnEntry},
};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct HookPayload {
    #[serde(alias = "sessionId")]
    session_id: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    response: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default, alias = "tool")]
    tool_name: Option<String>,
    #[serde(default, alias = "input")]
    tool_input: Option<serde_json::Value>,
    #[serde(default, alias = "tool_response", alias = "output")]
    tool_output: Option<serde_json::Value>,
    #[serde(default)]
    exit_code: Option<i32>,
}

enum HandlerAction {
    SessionStarted,
    PromptSubmitted,
    Stop,
    /// A tool finished: record it as a trajectory step.
    ToolUsed,
    // NOTE: the pre-tool events that took snapshots, droid and copilot
    // `PreToolUse`, amp `tool.call`, opencode `tool.execute.before`, gemini
    // `BeforeTool` and windsurf `pre_write_code`, are no longer installed, but
    // an older install still sends them until it is reinstalled.
    Ignore,
}

// NOTE: the one dispatch every agent without its own payload shares; its spread is the point.
// coland-ignore: @coland/cross_file_call_coupling, @coland/high_call_degree
fn dispatch_simple(
    agent_name: &str,
    default_session_id: &str,
    event: &str,
    payload_json: &str,
    resolve: fn(&str) -> Result<HandlerAction>,
) -> Result<()> {
    let payload: HookPayload = serde_json::from_str(payload_json)
        .map_err(|error| Error::session(format!("invalid {agent_name} payload: {error}")))?;
    let session_id = payload.session_id.as_deref().unwrap_or(default_session_id);
    let repo = open_repo(payload.cwd.as_deref())?;
    // NOTE: Opened per action, so an ignored event, or a submit without a
    // prompt, creates no session.
    let session = || handler::load_or_create_session(repo, session_id);

    match resolve(event)? {
        HandlerAction::SessionStarted => session().map(drop),
        HandlerAction::PromptSubmitted => match payload.prompt.as_deref() {
            Some(prompt) => handler::on_prompt_submitted(&session()?, agent_name, prompt),
            None => Ok(()),
        },
        HandlerAction::Stop => {
            let response = payload
                .response
                .as_deref()
                .unwrap_or("(response not captured)");
            handler::on_stop(
                &session()?,
                agent_name,
                &[TurnEntry::response_now(response)],
                payload.model.as_deref(),
            )
        }
        HandlerAction::ToolUsed => match payload.tool_name.as_deref() {
            Some(tool_name) => {
                let call = tool_call_from_fields(
                    tool_name,
                    payload.tool_input.as_ref(),
                    payload.tool_output.as_ref(),
                    payload.exit_code,
                    false,
                );
                handler::on_tool_use(&session()?, agent_name, call)
            }
            None => Ok(()),
        },
        HandlerAction::Ignore => Ok(()),
    }
}

/// Where to install hooks for an agent.
///
/// Only Claude distinguishes between project-level and user-level settings;
/// all other agents install at the user level and ignore the project root.
#[derive(Debug, Clone)]
pub enum InstallScope {
    /// User-level settings (e.g. `~/.claude/settings.json`).
    User,
    /// Project-level settings (e.g. `<project_root>/.claude/settings.json`).
    Project { root: PathBuf },
}

/// Resolve the git worktree root from an optional starting directory,
/// falling back to the process's current directory.
///
/// # Errors
///
/// Returns an error if the current directory cannot be read, no enclosing
/// git repository is found, or the repository is bare.
pub fn find_worktree_root(cwd: Option<&Path>) -> Result<PathBuf> {
    let start = match cwd {
        Some(dir) => dir.to_path_buf(),
        None => std::env::current_dir()?,
    };
    let repo = gix::discover(&start).map_err(Error::git)?;
    let workdir = repo
        .workdir()
        .ok_or_else(|| Error::session("bare repository not supported"))?;
    Ok(workdir.to_path_buf())
}

fn open_repo(cwd: Option<&str>) -> Result<Rc<gix::Repository>> {
    let worktree_root = find_worktree_root(cwd.map(Path::new))?;
    // NOTE: Not the repository `find_worktree_root` discovered: for a repo
    // the user does not own, discovery caps its object store at 32 index
    // slots, which `gix::open` does not.
    Ok(Rc::new(gix::open(&worktree_root).map_err(Error::git)?))
}

/// Longest tool-output summary or reasoning text kept in a turn entry.
const MAX_ENTRY_CHARS: usize = 512;

/// What Codex prints for a command that is still running when it yields.
const STILL_RUNNING_MARKER: &str = "Process running with session ID";

/// Map agent tool names and structured JSON input/output into a normalized
/// trajectory [`ToolCall`].
pub(crate) fn tool_call_from_fields(
    tool_name: &str,
    input: Option<&serde_json::Value>,
    output: Option<&serde_json::Value>,
    explicit_exit_code: Option<i32>,
    is_error: bool,
) -> ToolCall {
    let kind = classify_tool_name(tool_name);
    let target = extract_tool_target(kind, input);
    let raw_output = output.and_then(value_to_text);
    let exit_code = if kind == ToolKind::Execute {
        command_exit_code(
            explicit_exit_code,
            input,
            output,
            raw_output.as_deref(),
            is_error,
        )
    } else {
        explicit_exit_code
    };

    let failed = is_error || exit_code.is_some_and(|code| code != 0);
    // NOTE: A command without an exit code never reported one (backgrounded,
    // still running, or no result in the transcript), so it gets no status.
    let status = if failed {
        Some(ToolStatus::Error)
    } else if kind == ToolKind::Execute && exit_code.is_none() {
        None
    } else {
        Some(ToolStatus::Ok)
    };

    let mut call = ToolCall::new(kind).with_name(tool_name);
    if let Some(status) = status {
        call = call.with_status(status);
    }
    if let Some(target) = target {
        call = call.with_target(target);
    }
    if let Some(code) = exit_code {
        call = call.with_exit_code(code);
    }
    if matches!(kind, ToolKind::Search | ToolKind::Execute)
        && let Some(text) = raw_output
    {
        let summary = bound_summary(&text);
        if !summary.is_empty() {
            call = call.with_summary(summary);
        }
    }
    call
}

/// The exit code a finished command reported, structured or as a leading
/// `Exit code N` line. Claude flags a non-zero exit as an error, so a finished
/// command with output and no error flag exited 0.
fn command_exit_code(
    explicit: Option<i32>,
    input: Option<&serde_json::Value>,
    output: Option<&serde_json::Value>,
    raw_output: Option<&str>,
    is_error: bool,
) -> Option<i32> {
    let structured = || {
        let output = output?;
        let code = output
            .get("exit_code")
            .or_else(|| output.pointer("/metadata/exit_code"))?;
        i32::try_from(code.as_i64()?).ok()
    };
    let backgrounded = input
        .and_then(|input| input.get("run_in_background"))
        .and_then(serde_json::Value::as_bool)
        == Some(true);
    let still_running = raw_output.is_some_and(|text| text.contains(STILL_RUNNING_MARKER));
    explicit
        .or_else(structured)
        .or_else(|| raw_output.and_then(parse_exit_code))
        .or_else(|| {
            (!is_error && raw_output.is_some() && !backgrounded && !still_running).then_some(0)
        })
}

fn classify_tool_name(name: &str) -> ToolKind {
    match name.to_ascii_lowercase().as_str() {
        "read" | "read_file" | "view" | "view_file" | "cat" => ToolKind::Read,
        "edit" | "edit_file" | "multiedit" | "replace" | "notebookedit" | "apply_patch"
        | "patch" => ToolKind::Edit,
        "write" | "write_file" | "create" | "create_file" => ToolKind::Create,
        "delete" | "delete_file" | "remove" => ToolKind::Delete,
        "move" | "move_file" | "rename" => ToolKind::Move,
        "grep" | "glob" | "search" | "find" | "find_by_name" | "ripgrep" | "ls" | "list_dir" => {
            ToolKind::Search
        }
        "bash" | "shell" | "exec" | "exec_command" | "run_command" | "execute" | "terminal" => {
            ToolKind::Execute
        }
        "revert" | "undo" => ToolKind::Revert,
        "webfetch" | "websearch" | "fetch" | "search_web" => ToolKind::Fetch,
        "switch_mode" | "enterplanmode" | "exitplanmode" => ToolKind::SwitchMode,
        _ => ToolKind::Other,
    }
}

fn extract_tool_target(kind: ToolKind, input: Option<&serde_json::Value>) -> Option<String> {
    let input = input?;
    if let Some(s) = input.as_str() {
        return (!s.trim().is_empty()).then(|| s.trim().to_string());
    }
    if kind == ToolKind::Execute
        && let Some(argv) = ["command", "cmd"]
            .iter()
            .find_map(|key| input.get(*key)?.as_array())
    {
        let words: Vec<&str> = argv.iter().filter_map(serde_json::Value::as_str).collect();
        return (!words.is_empty()).then(|| words.join(" "));
    }
    let keys: &[&str] = match kind {
        ToolKind::Execute => &["command", "cmd", "script"],
        ToolKind::Search => &["pattern", "query", "glob", "path"],
        ToolKind::Fetch => &["url", "query"],
        _ => &["file_path", "path", "notebook_path", "target", "filename"],
    };
    for key in keys {
        if let Some(val) = input.get(*key).and_then(|v| v.as_str())
            && !val.trim().is_empty()
        {
            return Some(val.trim().to_string());
        }
    }
    None
}

fn value_to_text(value: &serde_json::Value) -> Option<String> {
    if let Some(s) = value.as_str() {
        return Some(s.to_string());
    }
    if let Some(arr) = value.as_array() {
        let parts: Vec<&str> = arr
            .iter()
            .filter_map(|item| item.get("text").and_then(|t| t.as_str()))
            .collect();
        if !parts.is_empty() {
            return Some(parts.join("\n"));
        }
    }
    for key in ["output", "stdout", "stderr", "content", "text"] {
        if let Some(s) = value.get(key).and_then(|v| v.as_str()) {
            return Some(s.to_string());
        }
    }
    None
}

/// An exit code reported on a line of its own near the top or bottom of a
/// command's output. Only line starts count, so command output that merely
/// mentions an exit code, like a search for one, is not read as the result.
fn parse_exit_code(text: &str) -> Option<i32> {
    text.lines()
        .take(5)
        .chain(text.lines().rev().take(5))
        .find_map(|line| {
            let lower = line.trim().to_ascii_lowercase();
            let rest = [
                "exit code:",
                "exit code ",
                "exit status:",
                "process exited with code ",
            ]
            .iter()
            .find_map(|prefix| lower.strip_prefix(prefix))?;
            rest.split_whitespace()
                .next()?
                .trim_matches(|c: char| !c.is_ascii_digit() && c != '-')
                .parse()
                .ok()
        })
}

pub(crate) fn bound_summary(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= MAX_ENTRY_CHARS {
        return trimmed.to_string();
    }
    let cut = trimmed
        .char_indices()
        .nth(MAX_ENTRY_CHARS)
        .map_or(trimmed.len(), |(idx, _)| idx);
    format!("{}...", trimmed[..cut].trim_end())
}

pub mod amp;
pub mod claude;
pub mod codex;
pub mod copilot;
pub mod cursor;
pub mod droid;
pub mod gemini;
pub mod git_hook;
pub mod handler;
pub mod json_config;
pub mod opencode;
pub mod plugin;
pub mod toml_config;
pub mod windsurf;

pub trait Agent: Sync {
    #[must_use]
    fn name(&self) -> &'static str;

    #[must_use]
    fn is_detected(&self) -> bool;

    /// Dispatch an incoming hook payload for this agent.
    ///
    /// # Errors
    ///
    /// Returns an error if the event is missing when required, the payload is
    /// invalid, or the underlying handler fails.
    fn dispatch(&self, event: Option<&str>, payload: &str) -> Result<()>;

    /// Install concats integration for this agent.
    ///
    /// # Errors
    ///
    /// Returns an error if the agent configuration cannot be read or written.
    fn install(&self, binary: &Path, scope: &InstallScope) -> Result<()>;

    /// Remove concats integration for this agent.
    ///
    /// # Errors
    ///
    /// Returns an error if the agent configuration cannot be read or written.
    fn uninstall(&self, scope: &InstallScope) -> Result<()>;

    #[must_use]
    fn is_installed(&self, scope: &InstallScope) -> bool;
}

impl fmt::Display for dyn Agent + '_ {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

static ALL_AGENTS: [&'static dyn Agent; 9] = [
    &claude::ClaudeAgent,
    &codex::CodexAgent,
    &cursor::CursorAgent,
    &windsurf::WindsurfAgent,
    &gemini::GeminiAgent,
    &copilot::CopilotAgent,
    &droid::DroidAgent,
    &amp::AmpAgent,
    &opencode::OpenCodeAgent,
];

#[must_use]
pub fn all_agents() -> &'static [&'static dyn Agent] {
    &ALL_AGENTS
}

#[must_use]
pub fn find_agent(name: &str) -> Option<&'static dyn Agent> {
    all_agents()
        .iter()
        .copied()
        .find(|agent| agent.name().eq_ignore_ascii_case(name))
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use std::rc::Rc;

    use concats_core::session;
    use concats_fixture::init_repo_with_commit;

    use super::*;

    mod find_agent {
        use super::*;

        #[test]
        fn resolves_names_case_insensitively() {
            assert_eq!(super::find_agent("ClAuDe").unwrap().name(), "claude");
            assert_eq!(super::find_agent("cOdEx").unwrap().name(), "codex");
            assert!(super::find_agent("missing").is_none());
        }

        #[test]
        fn dispatches_claude_session_start() {
            let dir = tempfile::tempdir().unwrap();
            init_repo_with_commit(dir.path());

            super::find_agent("claude")
                .unwrap()
                .dispatch(
                    Some("SessionStart"),
                    &format!(
                        r#"{{"session_id":"session-a","cwd":"{}"}}"#,
                        dir.path().display()
                    ),
                )
                .unwrap();

            let repo = Rc::new(gix::open(dir.path()).unwrap());
            assert!(session::open(repo, "session-a").is_ok());
        }
    }

    mod tool_call_from_fields {
        use serde_json::json;

        use super::*;

        fn bash(input: &serde_json::Value, output: &str, is_error: bool) -> ToolCall {
            super::tool_call_from_fields("Bash", Some(input), Some(&json!(output)), None, is_error)
        }

        #[test]
        fn finished_command_without_error_exited_zero() {
            let call = bash(&json!({"command": "cargo test"}), "test result: ok", false);
            assert_eq!(call.exit_code, Some(0));
            assert_eq!(call.status, Some(ToolStatus::Ok));
        }

        #[test]
        fn unfinished_commands_report_no_result() {
            let background = bash(
                &json!({"command": "cargo test", "run_in_background": true}),
                "Command running in background with ID: bash_1",
                false,
            );
            let running = bash(
                &json!({"cmd": "cargo test"}),
                "Chunk ID: 1\nProcess running with session ID 7\nOutput:\nCompiling",
                false,
            );
            let unmatched = super::tool_call_from_fields(
                "Bash",
                Some(&json!({"command": "ls"})),
                None,
                None,
                false,
            );
            for call in [background, running, unmatched] {
                assert_eq!(call.exit_code, None, "{call:?}");
                assert_eq!(call.status, None, "{call:?}");
            }
        }

        #[test]
        fn reads_structured_and_leading_exit_codes() {
            let structured = super::tool_call_from_fields(
                "shell",
                Some(&json!({"command": ["bash", "-lc", "cargo test"]})),
                Some(&json!({"output": "FAILED", "metadata": {"exit_code": 101}})),
                None,
                false,
            );
            assert_eq!(structured.exit_code, Some(101));
            assert_eq!(structured.status, Some(ToolStatus::Error));
            assert_eq!(structured.target.as_deref(), Some("bash -lc cargo test"));

            let codex = bash(
                &json!({"cmd": "cargo test"}),
                "Chunk ID: 1\nWall time: 2s\nProcess exited with code 1\nOutput:\nFAILED",
                false,
            );
            assert_eq!(codex.exit_code, Some(1));
        }

        #[test]
        fn output_mentioning_an_exit_code_is_not_the_result() {
            let search = bash(
                &json!({"command": "rg 'Exit code' crates"}),
                "crates/hooks/src/claude.rs:1138: Exit code 1",
                false,
            );
            assert_eq!(search.exit_code, Some(0));

            let read = super::tool_call_from_fields(
                "Read",
                Some(&json!({"file_path": "log.txt"})),
                Some(&json!("Exit code 1\nFAILED")),
                None,
                false,
            );
            assert_eq!(read.exit_code, None);
            assert_eq!(read.status, Some(ToolStatus::Ok));
        }
    }

    mod dispatch_simple {
        use super::*;

        fn tool_steps(agent: &str, events: &[&str]) -> usize {
            let dir = tempfile::tempdir().unwrap();
            init_repo_with_commit(dir.path());
            let payload = format!(
                r#"{{"session_id":"session-a","cwd":"{}","tool_name":"write_file","tool_input":{{"file_path":"a.txt"}},"tool_response":"ok"}}"#,
                dir.path().display()
            );
            let agent = super::find_agent(agent).unwrap();
            for event in events {
                agent.dispatch(Some(event), &payload).unwrap();
            }
            let repo = Rc::new(gix::open(dir.path()).unwrap());
            session::open(repo, "session-a").map_or(0, |session| {
                concats_core::turn::list(&session)
                    .unwrap()
                    .iter()
                    .map(|turn| turn.entries().len())
                    .sum()
            })
        }

        #[test]
        fn records_finished_tools_once_and_ignores_pre_tool_events() {
            assert_eq!(tool_steps("gemini", &["BeforeTool", "AfterTool"]), 1);
            assert_eq!(tool_steps("droid", &["PreToolUse", "PostToolUse"]), 1);
            assert_eq!(tool_steps("windsurf", &["pre_write_code"]), 0);
        }
    }

    mod all_agents {
        #[test]
        fn preserve_current_order() {
            let names: Vec<_> = super::super::all_agents()
                .iter()
                .map(|agent| agent.name())
                .collect();
            assert_eq!(
                names,
                vec![
                    "claude", "codex", "cursor", "windsurf", "gemini", "copilot", "droid", "amp",
                    "opencode"
                ]
            );
        }
    }
}

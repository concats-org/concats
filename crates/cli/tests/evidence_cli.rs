use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

use concats_fixture::{git, init_repo_with_commit};

fn run_concats(root: &Path, args: &[&str], stdin_payload: Option<&str>) -> String {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_concats"));
    cmd.current_dir(root)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if stdin_payload.is_some() {
        cmd.stdin(Stdio::piped());
    }
    let mut child = cmd.spawn().unwrap();
    if let Some(payload) = stdin_payload {
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.as_bytes())
            .unwrap();
    }
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "concats {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn sample_claude_jsonl() -> String {
    [
        serde_json::json!({
            "type": "user",
            "message": {"role": "user", "content": "Fix 404 handling"}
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
                    {"type": "tool_result", "tool_use_id": "t1", "content": "docs"},
                    {"type": "tool_result", "tool_use_id": "t2", "is_error": true, "content": "Exit code 1\nHTTPError"}
                ]
            }
        }),
        serde_json::json!({
            "type": "assistant",
            "message": {
                "role": "assistant",
                "model": "claude-opus-4-6",
                "content": [
                    {"type": "text", "text": "Return None for optional 404 metadata."},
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
                    {"type": "tool_result", "tool_use_id": "t4", "content": "Exit code 0\nok"}
                ]
            }
        }),
        serde_json::json!({
            "type": "assistant",
            "message": {
                "role": "assistant",
                "model": "claude-opus-4-6",
                "content": [{"type": "text", "text": "Fixed; all tests pass."}]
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
fn claude_hook_end_to_end_log_evidence_verify_and_range() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    init_repo_with_commit(root);
    let base = git(root, &["rev-parse", "HEAD"]);

    // Commit a change on the branch so `base..HEAD` has a non-empty range.
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/meta.py"), "return None\n").unwrap();
    git(root, &["add", "src/meta.py"]);
    git(root, &["commit", "-qm", "fix 404"]);

    let transcript_dir = tempfile::tempdir().unwrap();
    let transcript_path = transcript_dir.path().join("claude.jsonl");
    std::fs::write(&transcript_path, sample_claude_jsonl()).unwrap();

    let submit_payload = serde_json::json!({
        "session_id": "session-e2e",
        "prompt": "Fix 404 handling",
        "cwd": root,
    })
    .to_string();
    run_concats(
        root,
        &["hook", "claude", "UserPromptSubmit"],
        Some(&submit_payload),
    );

    let stop_payload = serde_json::json!({
        "session_id": "session-e2e",
        "cwd": root,
        "transcript_path": transcript_path,
    })
    .to_string();
    run_concats(root, &["hook", "claude", "Stop"], Some(&stop_payload));

    // `concats log` prints 1-based step indices matching evidence citations.
    let log_out = run_concats(root, &["log", "session-e2e"], None);
    assert!(log_out.contains("[1] > Fix 404 handling"));
    assert!(log_out.contains("[2] [read] README.md"));

    // `concats evidence --verify` succeeds and renders CAFE(S) sections.
    let ev_out = run_concats(root, &["evidence", "session-e2e", "--verify"], None);
    assert!(ev_out.contains("A4 Provenance:"));
    assert!(ev_out.contains("N4 Context:"));
    assert!(ev_out.contains("N5 Necessity:"));
    assert!(ev_out.contains("N2, N3 Rationale:"));
    assert!(ev_out.contains("A1 Verification:"));

    // `--markdown` renders PR-ready Markdown without git trailers.
    let md_out = run_concats(root, &["evidence", "session-e2e", "--markdown"], None);
    assert!(md_out.contains("**A4 Provenance.**"));
    assert!(!md_out.contains("Session: session-e2e"));

    // `--json` produces valid JSON.
    let json_out = run_concats(root, &["evidence", "session-e2e", "--json"], None);
    let parsed: serde_json::Value = serde_json::from_str(&json_out).unwrap();
    assert_eq!(parsed.as_array().unwrap().len(), 1);

    // Range query `base..HEAD` resolves evidence linked to the branch diff.
    let range = format!("{base}..HEAD");
    let range_out = run_concats(root, &["evidence", &range], None);
    assert!(range_out.contains("Session: session-e2e"));
}

#[test]
fn showing_evidence_never_writes_a_ref() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    init_repo_with_commit(root);
    let submit_payload = serde_json::json!({
        "session_id": "session-open",
        "prompt": "Fix 404 handling",
        "cwd": root,
    })
    .to_string();
    run_concats(
        root,
        &["hook", "claude", "UserPromptSubmit"],
        Some(&submit_payload),
    );
    let evidence_refs = || {
        git(
            root,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/agent/evidence/",
            ],
        )
    };

    let shown = run_concats(root, &["evidence", "session-open"], None);
    assert!(shown.contains("no evidence found"), "{shown}");
    assert_eq!(evidence_refs(), "");

    let rebuilt = run_concats(root, &["evidence", "session-open", "--rebuild"], None);
    assert!(rebuilt.contains("Session: session-open"), "{rebuilt}");
    assert_eq!(evidence_refs(), "refs/agent/evidence/session-open");
}

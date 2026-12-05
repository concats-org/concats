pub mod support;

use std::{collections::HashMap, rc::Rc};

use concats_core::{
    evidence, rewrite, session,
    turn::{self, ToolCall, ToolKind, ToolStatus, TurnEntry},
};
use concats_fixture::git;

#[test]
#[allow(clippy::cognitive_complexity)]
fn build_and_write_stores_parallel_redacted_evidence_ref() {
    let (dir, repo, session, head) = support::session("session-a");

    let msg = support::turn_message("session-a")
        .with_subject("fix 404 handling")
        .unwrap()
        .with_model("claude-opus-4-6")
        .unwrap()
        .with_entry(TurnEntry::prompt_now(
            "Fix 404 using sk-ant-1234567890abcdef",
        ))
        .with_entry(TurnEntry::tool_call_now(
            ToolCall::new(ToolKind::Read)
                .with_target("README.md")
                .with_status(ToolStatus::Ok),
        ))
        .with_entry(TurnEntry::tool_call_now(
            ToolCall::new(ToolKind::Execute)
                .with_target("pytest")
                .with_exit_code(1)
                .with_status(ToolStatus::Error),
        ))
        .with_entry(TurnEntry::thought_now("Return None on 404"))
        .with_entry(TurnEntry::tool_call_now(
            ToolCall::new(ToolKind::Edit)
                .with_target("src/meta.py")
                .with_status(ToolStatus::Ok),
        ))
        .with_entry(TurnEntry::tool_call_now(
            ToolCall::new(ToolKind::Execute)
                .with_target("pytest")
                .with_exit_code(0)
                .with_status(ToolStatus::Ok),
        ))
        .with_entry(TurnEntry::response_now("All tests pass."));
    let turn = session::commit(&session, &msg).unwrap();

    let ev = evidence::build_and_write(&session, None, &[])
        .unwrap()
        .expect("evidence should be created");
    let ev_commit = repo.find_commit(ev.oid).unwrap();
    let parents: Vec<_> = ev_commit.parent_ids().map(gix::Id::detach).collect();

    assert_eq!(ev_commit.tree().unwrap().iter().count(), 0);
    assert_eq!(parents, vec![head]);
    assert_ne!(parents[0], turn.oid);
    assert_eq!(ev.turn_oid(), Some(turn.oid.to_string().as_str()));

    let rendered = ev.message().to_string();
    assert!(!rendered.contains("sk-ant-1234567890abcdef"));
    assert!(rendered.contains("[REDACTED:secret]"));
    assert!(rendered.contains("N4 Context:"));
    assert!(rendered.contains("N5 Necessity:"));
    assert!(rendered.contains("N2, N3 Rationale:"));
    assert!(rendered.contains("A1 Verification:"));

    let refs = git(
        dir.path(),
        &[
            "for-each-ref",
            "--format=%(refname)",
            "--contains",
            &head.to_string(),
        ],
    );
    assert!(
        refs.lines()
            .any(|line| line == "refs/agent/sessions/session-a")
    );
    assert!(
        refs.lines()
            .any(|line| line == "refs/agent/evidence/session-a")
    );
}

#[test]
fn pushing_evidence_ref_does_not_transfer_raw_transcripts() {
    let (dir, _repo, session, head) = support::session("session-a");

    let msg = support::turn_message("session-a")
        .with_entry(TurnEntry::prompt_now("secret prompt"))
        .with_entry(TurnEntry::response_now("done"));
    let turn = session::commit(&session, &msg).unwrap();
    let ev = evidence::build_and_write(&session, None, &[])
        .unwrap()
        .unwrap();

    let evidence_remote = tempfile::tempdir().unwrap();
    git(evidence_remote.path(), &["init", "--bare", "-q"]);
    let remote_url = evidence_remote.path().to_str().unwrap();
    git(
        dir.path(),
        &["push", "-q", remote_url, "refs/agent/evidence/session-a"],
    );

    let remote_repo = gix::open(evidence_remote.path()).unwrap();
    assert!(
        remote_repo
            .find_reference("refs/agent/evidence/session-a")
            .is_ok()
    );
    assert!(
        remote_repo
            .find_reference("refs/agent/sessions/session-a")
            .is_err()
    );
    assert!(remote_repo.find_commit(head).is_ok());
    assert!(remote_repo.find_commit(ev.oid).is_ok());
    assert!(
        remote_repo.find_commit(turn.oid).is_err(),
        "raw turn commit must NOT be pushed when pushing evidence ref alone"
    );

    // Conversely, pushing the session ref alone must not push the evidence ref.
    let session_remote = tempfile::tempdir().unwrap();
    git(session_remote.path(), &["init", "--bare", "-q"]);
    let session_url = session_remote.path().to_str().unwrap();
    git(
        dir.path(),
        &["push", "-q", session_url, "refs/agent/sessions/session-a"],
    );

    let session_remote_repo = gix::open(session_remote.path()).unwrap();
    assert!(
        session_remote_repo
            .find_reference("refs/agent/sessions/session-a")
            .is_ok()
    );
    assert!(
        session_remote_repo
            .find_reference("refs/agent/evidence/session-a")
            .is_err()
    );
    assert!(session_remote_repo.find_commit(ev.oid).is_err());
}

#[test]
fn for_range_and_containing_find_multiple_sessions_for_a_branch_diff() {
    let dir = tempfile::tempdir().unwrap();
    let repo = Rc::new(support::init_repo_with_commit(dir.path()));
    let base = repo.head_id().unwrap().detach();

    let commit_a = support::commit_head(&repo, dir.path(), "a.txt", "a");
    let session_a = session::create(repo.clone(), "session-a", commit_a).unwrap();
    session::commit(
        &session_a,
        &support::turn_message("session-a").with_entry(TurnEntry::prompt_now("work on a")),
    )
    .unwrap();
    evidence::build_and_write(&session_a, Some(base..commit_a), &[])
        .unwrap()
        .unwrap();

    let commit_b = support::commit_head(&repo, dir.path(), "b.txt", "b");
    let session_b = session::create(repo.clone(), "session-b", commit_b).unwrap();
    session::commit(
        &session_b,
        &support::turn_message("session-b").with_entry(TurnEntry::prompt_now("work on b")),
    )
    .unwrap();
    evidence::build_and_write(&session_b, Some(base..commit_b), &[])
        .unwrap()
        .unwrap();

    let range_ev = evidence::for_range(&repo, base, commit_b).unwrap();
    let ids: Vec<&str> = range_ev
        .iter()
        .map(|entry| entry.session_id().as_ref())
        .collect();
    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&"session-a"));
    assert!(ids.contains(&"session-b"));

    // Evidence for commit_a is reachable from both session-a and session-b (since commit_b descends from commit_a).
    let containing_a = evidence::containing(&repo, commit_a).unwrap();
    assert_eq!(containing_a.len(), 2);

    // Only session-b reaches commit_b.
    let containing_b = evidence::containing(&repo, commit_b).unwrap();
    assert_eq!(containing_b.len(), 1);
    assert_eq!(containing_b[0].session_id().as_ref(), "session-b");
}

#[test]
fn rewrite_updates_evidence_parents_and_turn_trailer() {
    let dir = tempfile::tempdir().unwrap();
    let repo = Rc::new(support::init_repo_with_commit(dir.path()));

    let anchor_a = support::commit_head(&repo, dir.path(), "a.txt", "A");
    let session = session::create(repo.clone(), "session-a", anchor_a).unwrap();
    let old_turn = session::commit(
        &session,
        &support::turn_message("session-a").with_entry(TurnEntry::prompt_now("hello")),
    )
    .unwrap();
    let old_ev = evidence::build_and_write(&session, None, &[])
        .unwrap()
        .unwrap();

    let tree = repo
        .find_commit(anchor_a)
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();
    let sig = gix::actor::Signature {
        name: "test".into(),
        email: "test@example.com".into(),
        time: gix::date::Time::new(2_000_000_000, 0),
    };
    let new_anchor = repo
        .write_object(&gix::objs::Commit {
            tree,
            parents: Vec::new().into(),
            author: sig.clone(),
            committer: sig,
            encoding: None,
            message: "rebased a".into(),
            extra_headers: Vec::new(),
        })
        .unwrap()
        .detach();

    let map = HashMap::from([(anchor_a, new_anchor)]);
    let report = rewrite::apply(&repo, &map).unwrap();

    assert_eq!(report.sessions.len(), 1);
    assert_eq!(report.evidence.len(), 1);

    let reloaded = session::open(repo.clone(), "session-a").unwrap();
    let new_turn = turn::list(&reloaded).unwrap().pop().unwrap();
    let new_ev = evidence::latest(&repo, &reloaded.id).unwrap().unwrap();

    assert_ne!(new_turn.oid, old_turn.oid);
    assert_ne!(new_ev.oid, old_ev.oid);
    assert_eq!(new_ev.turn_oid(), Some(new_turn.oid.to_string().as_str()));
    let new_ev_commit = repo.find_commit(new_ev.oid).unwrap();
    let parents: Vec<_> = new_ev_commit.parent_ids().map(gix::Id::detach).collect();
    assert_eq!(parents, vec![new_anchor]);
}

#[test]
fn build_and_write_matches_absolute_targets_against_the_diff() {
    let dir = tempfile::tempdir().unwrap();
    let repo = Rc::new(support::init_repo_with_commit(dir.path()));
    let base = repo.head_id().unwrap().detach();
    let head = support::commit_head(&repo, dir.path(), "meta.py", "return None\n");
    let session = session::create(repo.clone(), "session-a", head).unwrap();
    let target = dir.path().join("meta.py").to_string_lossy().to_string();
    session::commit(
        &session,
        &support::turn_message("session-a")
            .with_entry(TurnEntry::prompt_now("handle 404"))
            .with_entry(TurnEntry::tool_call_now(
                ToolCall::new(ToolKind::Read).with_target(&target),
            ))
            .with_entry(TurnEntry::thought_now("Return None on 404"))
            .with_entry(TurnEntry::tool_call_now(
                ToolCall::new(ToolKind::Edit).with_target(&target),
            )),
    )
    .unwrap();

    let ev = evidence::build_and_write(&session, Some(base..head), &[])
        .unwrap()
        .unwrap();
    let rendered = ev.message().to_string();

    assert!(
        rendered.contains("N2, N3 Rationale: Return None on 404"),
        "{rendered}"
    );
    assert!(!rendered.contains("Read unchanged"), "{rendered}");
    assert!(!rendered.contains(&dir.path().to_string_lossy().to_string()));
}

#[test]
fn build_and_write_applies_configured_redact_patterns() {
    let (_dir, _repo, session, _head) = support::session("session-a");
    session::commit(
        &session,
        &support::turn_message("session-a").with_entry(TurnEntry::prompt_now(
            "deploy with ACME-INTERNAL-42 credentials",
        )),
    )
    .unwrap();

    let ev = evidence::build_and_write(&session, None, &["ACME-INTERNAL".to_string()])
        .unwrap()
        .unwrap();
    let rendered = ev.message().to_string();

    assert!(!rendered.contains("ACME-INTERNAL"), "{rendered}");
    assert!(rendered.contains("[REDACTED:secret]"));
}

pub mod support;

use std::{collections::HashMap, rc::Rc};

use concats_core::{rewrite, session, turn};
use concats_fixture::git;

fn synthetic_commit(
    repo: &gix::Repository,
    tree: gix::ObjectId,
    parents: &[gix::ObjectId],
    seconds: i64,
    message: &str,
) -> gix::ObjectId {
    let sig = gix::actor::Signature {
        name: "test".into(),
        email: "test@example.com".into(),
        time: gix::date::Time::new(seconds, 0),
    };
    let commit = gix::objs::Commit {
        tree,
        parents: parents.iter().copied().collect(),
        author: sig.clone(),
        committer: sig,
        encoding: None,
        message: message.into(),
        extra_headers: Vec::new(),
    };
    repo.write_object(&commit).unwrap().detach()
}

fn simulate_rebase(
    repo: &gix::Repository,
    worktree: &std::path::Path,
    commits: &[(&str, &str)],
    base: gix::ObjectId,
) -> Vec<(gix::ObjectId, gix::ObjectId)> {
    let range = format!("{base}..HEAD");
    let original: Vec<gix::ObjectId> = git(worktree, &["rev-list", "--reverse", &range])
        .lines()
        .map(|line| gix::ObjectId::from_hex(line.as_bytes()).unwrap())
        .collect();

    git(worktree, &["checkout", "--detach", &base.to_string()]);

    let mut pairs = Vec::new();
    let mut parent = base;
    for (i, old_oid) in original.iter().enumerate() {
        let (file_name, contents) = commits[i];
        std::fs::write(worktree.join(file_name), contents).unwrap();
        git(worktree, &["add", "-A"]);
        let tree = gix::ObjectId::from_hex(git(worktree, &["write-tree"]).as_bytes()).unwrap();
        let new_oid = synthetic_commit(
            repo,
            tree,
            &[parent],
            2_000_000_000 + i64::try_from(i).unwrap(),
            &format!("rebased {file_name}"),
        );
        git(worktree, &["reset", "--hard", &new_oid.to_string()]);
        pairs.push((*old_oid, new_oid));
        parent = new_oid;
    }
    pairs
}

#[test]
fn linear_rebase_rewrites_all_turns() {
    let dir = tempfile::tempdir().unwrap();
    let repo = Rc::new(support::init_repo_with_commit(dir.path()));
    let base = repo.head_id().unwrap().detach();

    let anchor_a = support::commit_head(&repo, dir.path(), "a.txt", "A");
    let session = session::create(repo.clone(), "session-a", anchor_a).unwrap();
    let first = session::commit(&session, &support::turn_message("session-a")).unwrap();
    let _anchor_b = support::commit_head(&repo, dir.path(), "b.txt", "B");
    let second = session::commit(&session, &support::turn_message("session-a")).unwrap();
    let anchor_c = support::commit_head(&repo, dir.path(), "c.txt", "C");
    let third = session::commit(&session, &support::turn_message("session-a")).unwrap();

    let pairs = simulate_rebase(
        &repo,
        dir.path(),
        &[("a.txt", "A+"), ("b.txt", "B+"), ("c.txt", "C+")],
        base,
    );
    let map: HashMap<gix::ObjectId, gix::ObjectId> = pairs.iter().copied().collect();
    let new_c = map[&anchor_c];

    let report = rewrite::apply(&repo, &map).unwrap();

    assert_eq!(report.sessions.len(), 1);
    assert_eq!(report.dropped_anchors, []);

    let reloaded = session::open(repo.clone(), "session-a").unwrap();
    let turns = turn::list(&reloaded).unwrap();
    assert_eq!(turns.len(), 3);
    assert_ne!(turns[0].oid, first.oid);
    assert_ne!(turns[1].oid, second.oid);
    assert_ne!(turns[2].oid, third.oid);

    let tip_commit = repo.find_commit(turns[2].oid).unwrap();
    let parents: Vec<_> = tip_commit.parent_ids().map(gix::Id::detach).collect();
    assert_eq!(parents[1], new_c);
    assert_eq!(session::containing(&repo, new_c).unwrap().len(), 1);
}

#[test]
fn amend_rewrites_only_affected_turns() {
    let dir = tempfile::tempdir().unwrap();
    let repo = Rc::new(support::init_repo_with_commit(dir.path()));

    let anchor_a = support::commit_head(&repo, dir.path(), "a.txt", "A");
    let session = session::create(repo.clone(), "session-a", anchor_a).unwrap();
    let first = session::commit(&session, &support::turn_message("session-a")).unwrap();
    let anchor_b = support::commit_head(&repo, dir.path(), "b.txt", "B");
    let second = session::commit(&session, &support::turn_message("session-a")).unwrap();

    let tree = repo
        .find_commit(anchor_a)
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();
    let new_b = synthetic_commit(&repo, tree, &[anchor_a], 2_000_000_000, "amended");

    let map = HashMap::from([(anchor_b, new_b)]);
    let report = rewrite::apply(&repo, &map).unwrap();
    assert_eq!(report.sessions.len(), 1);
    assert_eq!(report.dropped_anchors, []);

    let reloaded = session::open(repo.clone(), "session-a").unwrap();
    let turns = turn::list(&reloaded).unwrap();
    assert_eq!(turns[0].oid, first.oid);
    assert_ne!(turns[1].oid, second.oid);
    let tip_commit = repo.find_commit(turns[1].oid).unwrap();
    let parents: Vec<_> = tip_commit.parent_ids().map(gix::Id::detach).collect();
    assert_eq!(parents, vec![first.oid, new_b]);

    let rerun = rewrite::apply(&repo, &map).unwrap();
    assert_eq!(rerun.sessions, []);
}

#[test]
fn dropped_anchor_is_reported_and_preserved() {
    let dir = tempfile::tempdir().unwrap();
    let repo = Rc::new(support::init_repo_with_commit(dir.path()));

    let anchor_a = support::commit_head(&repo, dir.path(), "a.txt", "A");
    let session = session::create(repo.clone(), "session-a", anchor_a).unwrap();
    let _turn1 = session::commit(&session, &support::turn_message("session-a")).unwrap();
    let anchor_b = support::commit_head(&repo, dir.path(), "b.txt", "B");
    let _turn2 = session::commit(&session, &support::turn_message("session-a")).unwrap();
    let anchor_c = support::commit_head(&repo, dir.path(), "c.txt", "C");
    let _turn3 = session::commit(&session, &support::turn_message("session-a")).unwrap();

    let tree = repo.head_commit().unwrap().tree_id().unwrap().detach();
    let new_a = synthetic_commit(&repo, tree, &[], 2_000_000_100, "new a");
    let new_c = synthetic_commit(&repo, tree, &[new_a], 2_000_000_200, "new c");

    let map = HashMap::from([(anchor_a, new_a), (anchor_c, new_c)]);
    let report = rewrite::apply(&repo, &map).unwrap();

    assert_eq!(report.sessions.len(), 1);
    assert!(
        report
            .dropped_anchors
            .iter()
            .any(|drop| drop.parent == anchor_b),
        "expected dropped anchor for B, got {:?}",
        report.dropped_anchors
    );

    let reloaded = session::open(repo.clone(), "session-a").unwrap();
    let turns = turn::list(&reloaded).unwrap();
    assert_eq!(turns.len(), 3);
    let turn2_commit = repo.find_commit(turns[1].oid).unwrap();
    let parents: Vec<_> = turn2_commit.parent_ids().map(gix::Id::detach).collect();
    assert_eq!(parents[1], anchor_b);
}

#[test]
fn concurrent_sessions_sharing_anchor_both_update() {
    let dir = tempfile::tempdir().unwrap();
    let repo = Rc::new(support::init_repo_with_commit(dir.path()));

    let anchor = support::commit_head(&repo, dir.path(), "a.txt", "A");
    let session_a = session::create(repo.clone(), "session-a", anchor).unwrap();
    let _ta = session::commit(&session_a, &support::turn_message("session-a")).unwrap();
    let session_b = session::create(repo.clone(), "session-b", anchor).unwrap();
    let _tb = session::commit(&session_b, &support::turn_message("session-b")).unwrap();

    let tree = repo.head_commit().unwrap().tree_id().unwrap().detach();
    let new_anchor = synthetic_commit(&repo, tree, &[], 2_000_000_300, "new anchor");

    let map = HashMap::from([(anchor, new_anchor)]);
    let report = rewrite::apply(&repo, &map).unwrap();
    assert_eq!(report.sessions.len(), 2);

    for name in ["session-a", "session-b"] {
        let reloaded = session::open(repo.clone(), name).unwrap();
        let turns = turn::list(&reloaded).unwrap();
        let tip = repo.find_commit(turns[0].oid).unwrap();
        let parents: Vec<_> = tip.parent_ids().map(gix::Id::detach).collect();
        assert_eq!(parents[0], new_anchor);
    }
}

#[test]
fn irrelevant_rewrite_is_no_op() {
    let dir = tempfile::tempdir().unwrap();
    let repo = Rc::new(support::init_repo_with_commit(dir.path()));

    let anchor = support::commit_head(&repo, dir.path(), "a.txt", "A");
    let session = session::create(repo.clone(), "session-a", anchor).unwrap();
    let original_turn = session::commit(&session, &support::turn_message("session-a")).unwrap();

    let tree = repo
        .find_commit(anchor)
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();
    let unrelated_old = synthetic_commit(&repo, tree, &[], 2_000_000_500, "unrelated old");
    let unrelated_new = synthetic_commit(&repo, tree, &[], 2_000_000_600, "unrelated new");

    let map = HashMap::from([(unrelated_old, unrelated_new)]);
    let report = rewrite::apply(&repo, &map).unwrap();
    assert_eq!(report.sessions, []);
    assert_eq!(report.dropped_anchors, []);

    let reloaded = session::open(repo.clone(), "session-a").unwrap();
    assert_eq!(session::tip(&reloaded).unwrap(), original_turn.oid);
}

#[test]
fn first_turn_with_single_parent_anchor_is_rewritten() {
    let dir = tempfile::tempdir().unwrap();
    let repo = Rc::new(support::init_repo_with_commit(dir.path()));
    let base = repo.head_id().unwrap().detach();

    let session = session::create(repo.clone(), "session-a", base).unwrap();
    let first = session::commit(&session, &support::turn_message("session-a")).unwrap();
    let first_commit = repo.find_commit(first.oid).unwrap();
    let parents: Vec<_> = first_commit.parent_ids().map(gix::Id::detach).collect();
    assert_eq!(parents, vec![base]);

    let tree = repo.find_commit(base).unwrap().tree_id().unwrap().detach();
    let new_base = synthetic_commit(&repo, tree, &[], 2_000_000_700, "new base");

    let map = HashMap::from([(base, new_base)]);
    let report = rewrite::apply(&repo, &map).unwrap();
    assert_eq!(report.sessions.len(), 1);

    let reloaded = session::open(repo.clone(), "session-a").unwrap();
    let turns = turn::list(&reloaded).unwrap();
    let new_t1 = repo.find_commit(turns[0].oid).unwrap();
    let new_parents: Vec<_> = new_t1.parent_ids().map(gix::Id::detach).collect();
    assert_eq!(new_parents, vec![new_base]);
}

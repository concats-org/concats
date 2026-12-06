//! Rebase-aware rewriting of session and evidence chains.
//!
//! When branch history is rewritten (`git rebase`, `git commit --amend`), turn
//! and evidence commits whose parents referenced the old SHAs are left anchored
//! to orphans. [`apply`] mirrors the rewrite onto `refs/agent/sessions/*` and
//! `refs/agent/evidence/*` so both graphs stay connected to the live branch.

use std::{
    collections::HashMap,
    hash::{BuildHasher, RandomState},
    rc::Rc,
};

use crate::{
    error::{Error, Result},
    evidence,
    session::{self, Session},
    turn,
};

/// A single ref update performed during [`apply`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdatedRef {
    pub name: String,
    pub old_tip: gix::ObjectId,
    pub new_tip: gix::ObjectId,
}

/// A turn or evidence commit whose parents include commits missing from the
/// rewrite map.
///
/// Typically an interactive rebase that dropped a commit outright: the anchor
/// has no replacement, so the commit keeps pointing at the orphaned commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DroppedAnchor {
    pub commit: gix::ObjectId,
    pub parent: gix::ObjectId,
}

/// Outcome of a rewrite pass.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RewriteReport {
    pub sessions: Vec<UpdatedRef>,
    pub evidence: Vec<UpdatedRef>,
    pub dropped_anchors: Vec<DroppedAnchor>,
}

/// Apply a commit rewrite map to every session and evidence ref.
///
/// The map is typically produced by a `post-rewrite` git hook. Each chain is
/// reconstructed base-to-tip so downstream commits see updated parents from
/// earlier commits in the same pass. Evidence commits also refresh their
/// `Turn:` trailer when the referenced turn commit was rewritten.
///
/// # Errors
///
/// Returns an error if refs cannot be enumerated, commits cannot be loaded or
/// written, or ref updates fail.
pub fn apply<S: BuildHasher>(
    repo: &Rc<gix::Repository>,
    initial: &HashMap<gix::ObjectId, gix::ObjectId, S>,
) -> Result<RewriteReport> {
    let mut report = RewriteReport::default();
    if initial.is_empty() {
        return Ok(report);
    }

    let mut map: HashMap<gix::ObjectId, gix::ObjectId, RandomState> =
        initial.iter().map(|(k, v)| (*k, *v)).collect();

    for session in session::list(repo)? {
        rewrite_session(&session, &mut map, &mut report)?;
    }

    for session_id in evidence::list_sessions(repo)? {
        rewrite_evidence(repo, &session_id, &mut map, &mut report)?;
    }

    Ok(report)
}

fn rewrite_session(
    session: &Session,
    map: &mut HashMap<gix::ObjectId, gix::ObjectId>,
    report: &mut RewriteReport,
) -> Result<()> {
    let turns = turn::list(session)?;
    let Some(original_tip) = turns.last().map(|turn| turn.oid) else {
        return Ok(());
    };

    let repo = session.repo();
    let mut new_tip = original_tip;
    let mut changed = false;

    for (i, turn) in turns.iter().enumerate() {
        let commit = repo.find_commit(turn.oid).map_err(Error::git)?;
        let original_parents: Vec<gix::ObjectId> =
            commit.parent_ids().map(gix::Id::detach).collect();
        let new_parents: Vec<gix::ObjectId> = original_parents
            .iter()
            .map(|parent| map.get(parent).copied().unwrap_or(*parent))
            .collect();

        if new_parents == original_parents {
            new_tip = turn.oid;
            continue;
        }

        // NOTE: For non-first turns parent[0] is the previous turn commit
        // (session chain), not a branch anchor — skip it.
        let anchor_parents = if i == 0 {
            &original_parents[..]
        } else {
            &original_parents[1..]
        };
        record_dropped(turn.oid, anchor_parents, map, report);

        let new_oid = write_rewritten(repo, &commit, &new_parents, None)?;
        map.insert(turn.oid, new_oid);
        new_tip = new_oid;
        changed = true;
    }

    if !changed {
        return Ok(());
    }

    let ref_name = session::ref_name(&session.id);
    repo.reference(
        ref_name.as_str(),
        new_tip,
        gix::refs::transaction::PreviousValue::Any,
        "concats rewrite: post-rewrite",
    )
    .map_err(Error::git)?;
    report.sessions.push(UpdatedRef {
        name: ref_name,
        old_tip: original_tip,
        new_tip,
    });

    Ok(())
}

fn rewrite_evidence(
    repo: &gix::Repository,
    session_id: &concats_message::SessionId,
    map: &mut HashMap<gix::ObjectId, gix::ObjectId>,
    report: &mut RewriteReport,
) -> Result<()> {
    let entries = evidence::list(repo, session_id)?;
    let Some(original_tip) = entries.last().map(|entry| entry.oid) else {
        return Ok(());
    };

    let mut new_tip = original_tip;
    let mut changed = false;

    for (i, entry) in entries.iter().enumerate() {
        let commit = repo.find_commit(entry.oid).map_err(Error::git)?;
        let original_parents: Vec<gix::ObjectId> =
            commit.parent_ids().map(gix::Id::detach).collect();
        let new_parents: Vec<gix::ObjectId> = original_parents
            .iter()
            .map(|parent| map.get(parent).copied().unwrap_or(*parent))
            .collect();
        let new_message = remapped_evidence_message(entry.message(), map)?;

        if new_parents == original_parents && new_message.is_none() {
            new_tip = entry.oid;
            continue;
        }

        let anchor_parents = if i == 0 {
            &original_parents[..]
        } else {
            &original_parents[1..]
        };
        record_dropped(entry.oid, anchor_parents, map, report);

        let new_oid = write_rewritten(repo, &commit, &new_parents, new_message.as_deref())?;
        map.insert(entry.oid, new_oid);
        new_tip = new_oid;
        changed = true;
    }

    if !changed {
        return Ok(());
    }

    let ref_name = evidence::ref_name(session_id);
    repo.reference(
        ref_name.as_str(),
        new_tip,
        gix::refs::transaction::PreviousValue::Any,
        "concats rewrite: post-rewrite",
    )
    .map_err(Error::git)?;
    report.evidence.push(UpdatedRef {
        name: ref_name,
        old_tip: original_tip,
        new_tip,
    });

    Ok(())
}

fn remapped_evidence_message(
    message: &concats_message::Evidence,
    map: &HashMap<gix::ObjectId, gix::ObjectId>,
) -> Result<Option<String>> {
    let Some(turn_hex) = message.turn_oid() else {
        return Ok(None);
    };
    let Ok(old_turn) = gix::ObjectId::from_hex(turn_hex.as_bytes()) else {
        return Ok(None);
    };
    let Some(&new_turn) = map.get(&old_turn) else {
        return Ok(None);
    };
    if new_turn == old_turn {
        return Ok(None);
    }
    let updated = message.clone().with_turn_oid(new_turn.to_string())?;
    Ok(Some(updated.to_string()))
}

fn write_rewritten(
    repo: &gix::Repository,
    commit: &gix::Commit<'_>,
    parents: &[gix::ObjectId],
    message_override: Option<&str>,
) -> Result<gix::ObjectId> {
    let mut owned = commit
        .decode()
        .map_err(Error::git)?
        .to_owned()
        .map_err(Error::git)?;
    owned.parents = parents.iter().copied().collect();
    if let Some(message) = message_override {
        owned.message = message.into();
    }
    let oid = repo.write_object(&owned).map_err(Error::git)?.detach();
    Ok(oid)
}

fn record_dropped(
    commit_oid: gix::ObjectId,
    parents: &[gix::ObjectId],
    map: &HashMap<gix::ObjectId, gix::ObjectId>,
    report: &mut RewriteReport,
) {
    for parent in parents {
        if map.contains_key(parent) {
            continue;
        }
        // NOTE: The parent was not in the rewrite map. When the commit is still
        // being rewritten (because another parent was remapped), surface this
        // parent as a potentially-dropped anchor so callers can warn the user.
        report.dropped_anchors.push(DroppedAnchor {
            commit: commit_oid,
            parent: *parent,
        });
    }
}

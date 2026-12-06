//! Rebase-aware rewriting of session chains.
//!
//! When branch history is rewritten (`git rebase`, `git commit --amend`), turn
//! commits whose parents referenced the old SHAs are left anchored to orphans.
//! [`apply`] mirrors the rewrite onto `refs/agent/sessions/*` so the graph
//! stays connected to the live branch.

use std::{
    collections::HashMap,
    hash::{BuildHasher, RandomState},
    rc::Rc,
};

use crate::{
    error::{Error, Result},
    session::{self, Session},
    turn::{self, Turn},
};

/// A single ref update performed during [`apply`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdatedRef {
    pub name: String,
    pub old_tip: gix::ObjectId,
    pub new_tip: gix::ObjectId,
}

/// A turn whose parents include commits missing from the rewrite map.
///
/// Typically an interactive rebase that dropped a commit outright: the anchor
/// has no replacement, so the turn keeps pointing at the orphaned commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DroppedAnchor {
    pub turn: gix::ObjectId,
    pub parent: gix::ObjectId,
}

/// Outcome of a rewrite pass.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RewriteReport {
    pub sessions: Vec<UpdatedRef>,
    pub dropped_anchors: Vec<DroppedAnchor>,
}

/// Apply a commit rewrite map to every session ref.
///
/// The map is typically produced by a `post-rewrite` git hook. Each session's
/// turns are reconstructed base-to-tip so downstream turns see the new parent 0
/// from the previous turn in the same pass. Trees, authors, committers, and
/// commit messages are preserved verbatim; only parents are remapped.
///
/// # Errors
///
/// Returns an error if session refs cannot be enumerated, commits cannot be
/// loaded or written, or ref updates fail.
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
        record_dropped(turn, anchor_parents, map, report);

        let new_oid = write_with_parents(repo, &commit, &new_parents)?;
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

fn write_with_parents(
    repo: &gix::Repository,
    commit: &gix::Commit<'_>,
    parents: &[gix::ObjectId],
) -> Result<gix::ObjectId> {
    let mut owned = commit
        .decode()
        .map_err(Error::git)?
        .to_owned()
        .map_err(Error::git)?;
    owned.parents = parents.iter().copied().collect();
    let oid = repo.write_object(&owned).map_err(Error::git)?.detach();
    Ok(oid)
}

fn record_dropped(
    turn: &Turn,
    parents: &[gix::ObjectId],
    map: &HashMap<gix::ObjectId, gix::ObjectId>,
    report: &mut RewriteReport,
) {
    for parent in parents {
        if map.contains_key(parent) {
            continue;
        }
        // NOTE: The parent was not in the rewrite map. When the turn is still
        // being rewritten (because another parent was remapped), surface this
        // parent as a potentially-dropped anchor so callers can warn the user.
        report.dropped_anchors.push(DroppedAnchor {
            turn: turn.oid,
            parent: *parent,
        });
    }
}

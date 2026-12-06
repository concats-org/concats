mod extract;
mod redact;
mod verify;

use std::ops::Range;

use concats_message::{EVIDENCE_REF_PREFIX, Evidence, SessionId};
use gix::bstr::ByteSlice;
use time::OffsetDateTime;
pub use verify::verify;

use crate::{
    error::{Error, Result},
    git::{self, CommitParts},
    session::Session,
    turn,
};

/// A recorded evidence commit stored on `refs/agent/evidence/<session-id>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceCommit {
    message: Evidence,
    pub oid: gix::ObjectId,
    pub created_at: OffsetDateTime,
}

impl EvidenceCommit {
    #[must_use]
    pub fn session_id(&self) -> &SessionId {
        self.message.session_id()
    }

    #[must_use]
    pub fn subject(&self) -> &str {
        self.message.subject()
    }

    #[must_use]
    pub fn turn_oid(&self) -> Option<&str> {
        self.message.turn_oid()
    }

    #[must_use]
    pub fn message(&self) -> &Evidence {
        &self.message
    }
}

impl TryFrom<&gix::Commit<'_>> for EvidenceCommit {
    type Error = Error;

    fn try_from(commit: &gix::Commit<'_>) -> Result<Self> {
        let message: Evidence = commit.message_raw_sloppy().to_string().parse()?;
        Ok(Self {
            message,
            oid: commit.id,
            created_at: git::commit_time(commit.time().map_err(Error::git)?)?,
        })
    }
}

#[must_use]
pub fn ref_name(session_id: &SessionId) -> String {
    format!("{EVIDENCE_REF_PREFIX}{session_id}")
}

/// Write an evidence commit to `refs/agent/evidence/<session-id>`.
///
/// Evidence refs form a parallel chain anchored to branch `HEAD`, with no Git
/// parent edge to `refs/agent/sessions/*` commits so pushing evidence never
/// transfers raw transcripts.
///
/// # Errors
///
/// Returns an error if the evidence commit cannot be written or the ref cannot
/// be updated.
pub fn write(repo: &gix::Repository, message: &Evidence) -> Result<EvidenceCommit> {
    let target_ref = ref_name(message.session_id());
    let prev = git::resolve_ref(repo, &target_ref);
    let head = repo.head_id().ok().map(gix::Id::detach);
    let parents = evidence_parents(prev.as_ref().map(|c| c.id), head);

    if let Some(prev_commit) = prev.as_ref()
        && let Ok(existing) = EvidenceCommit::try_from(prev_commit)
        && existing.message == *message
        && commit_parents(prev_commit) == parents
    {
        return Ok(existing);
    }

    let min_time = prev.as_ref().and_then(|c| c.time().ok().map(|t| t.seconds));
    let tree = repo
        .write_object(gix::objs::Tree::empty())
        .map_err(Error::git)?
        .detach();
    let oid = git::commit(
        repo,
        &target_ref,
        &message.to_string(),
        CommitParts {
            tree,
            parents,
            minimum_time_seconds: min_time,
            log_message: "evidence",
        },
    )?;
    let commit = repo.find_commit(oid).map_err(Error::git)?;
    EvidenceCommit::try_from(&commit)
}

/// Redact, extract, verify, and persist cumulative CAFE(S) evidence for
/// `session` onto `refs/agent/evidence/<session-id>`.
///
/// `diff` names the `base..head` commits whose changed paths scope the
/// evidence; without it, the files the agent edited stand in for the diff.
/// Returns `Ok(None)` when the session has no turns yet.
///
/// # Errors
///
/// Returns an error if turns or the diff cannot be read, the extracted evidence
/// fails verification against the redacted turns, or the evidence commit
/// cannot be written.
pub fn build_and_write(
    session: &Session,
    diff: Option<Range<gix::ObjectId>>,
    redact_patterns: &[String],
) -> Result<Option<EvidenceCommit>> {
    let turns = turn::list(session)?;
    let Some(last_turn) = turns.last() else {
        return Ok(None);
    };
    let options = redact::RedactOptions {
        worktree_root: session.repo().workdir().map(std::path::Path::to_path_buf),
        home_dir: dirs::home_dir(),
        extra_patterns: redact_patterns.to_vec(),
    };
    let redacted = turns
        .iter()
        .map(|turn| redact::redact_turn(turn.message(), &options))
        .collect::<Result<Vec<_>>>()?;
    let diff_paths = diff
        .map(|range| changed_paths(session.repo(), range))
        .transpose()?;

    let turn_oid = last_turn.oid.to_string();
    let Some(evidence) = extract::extract(&redacted, diff_paths.as_deref(), Some(&turn_oid))?
    else {
        return Ok(None);
    };
    let report = verify(&evidence, &redacted);
    if let Some(issue) = report.issues.first() {
        return Err(Error::session(format!(
            "evidence for {} failed verification [{}]: {}",
            session.id,
            issue.need.label(),
            issue.message
        )));
    }
    write(session.repo(), &evidence).map(Some)
}

/// Load the latest evidence commit for `session_id`, if any.
///
/// Works even when `refs/agent/sessions/<session-id>` is not present locally.
///
/// # Errors
///
/// Returns an error if the ref exists and points to a malformed evidence commit.
pub fn latest(repo: &gix::Repository, session_id: &SessionId) -> Result<Option<EvidenceCommit>> {
    let Some(tip) = git::resolve_ref(repo, &ref_name(session_id)) else {
        return Ok(None);
    };
    let commit = EvidenceCommit::try_from(&tip)?;
    if commit.session_id() != session_id {
        return Ok(None);
    }
    Ok(Some(commit))
}

/// List all evidence commits for `session_id` in chronological order.
///
/// # Errors
///
/// Returns an error if the revwalk or commit loading fails.
pub fn list(repo: &gix::Repository, session_id: &SessionId) -> Result<Vec<EvidenceCommit>> {
    let Some(tip) = git::resolve_ref(repo, &ref_name(session_id)) else {
        return Ok(Vec::new());
    };

    let mut entries = Vec::new();
    let revwalk = repo
        .rev_walk([tip.id])
        .first_parent_only()
        .all()
        .map_err(Error::git)?;
    for info in revwalk.filter_map(std::result::Result::ok) {
        let commit = repo.find_commit(info.id).map_err(Error::git)?;
        let Ok(evidence) = EvidenceCommit::try_from(&commit) else {
            break;
        };
        if evidence.session_id() != session_id {
            break;
        }
        entries.push(evidence);
    }

    entries.reverse();
    Ok(entries)
}

/// List all session IDs that have an evidence ref, newest first.
///
/// # Errors
///
/// Returns an error if evidence refs cannot be enumerated.
pub fn list_sessions(repo: &gix::Repository) -> Result<Vec<SessionId>> {
    let refs = repo.references().map_err(Error::git)?;
    let prefixed = refs.prefixed(EVIDENCE_REF_PREFIX).map_err(Error::git)?;
    let mut found: Vec<(SessionId, OffsetDateTime)> = Vec::new();

    for mut reference in prefixed.filter_map(std::result::Result::ok) {
        let Some(name) = reference.name().as_bstr().to_str().ok() else {
            continue;
        };
        let Some(raw_id) = name.strip_prefix(EVIDENCE_REF_PREFIX) else {
            continue;
        };
        let Ok(session_id) = raw_id.parse::<SessionId>() else {
            continue;
        };
        let Ok(id) = reference.peel_to_id() else {
            continue;
        };
        let Ok(tip) = repo.find_commit(id) else {
            continue;
        };
        let time = tip.time().map_err(Error::git)?;
        found.push((session_id, git::commit_time(time)?));
    }

    found.sort_by_key(|entry| std::cmp::Reverse(entry.1));
    Ok(found.into_iter().map(|(id, _)| id).collect())
}

/// Return whether the evidence ref for `session_id` can reach `oid`.
///
/// # Errors
///
/// Returns an error if graph reachability checks fail.
pub fn contains(
    repo: &gix::Repository,
    session_id: &SessionId,
    oid: gix::ObjectId,
) -> Result<bool> {
    if repo.find_commit(oid).is_err() {
        return Ok(false);
    }
    let Some(tip) = git::resolve_ref(repo, &ref_name(session_id)) else {
        return Ok(false);
    };
    if tip.id == oid {
        return Ok(true);
    }
    git::reachable_from(repo, tip.id, oid)
}

/// Return the latest evidence commit for every session whose evidence ref can
/// reach `oid`, ordered newest first.
///
/// # Errors
///
/// Returns an error if ref enumeration or reachability checks fail.
pub fn containing(repo: &gix::Repository, oid: gix::ObjectId) -> Result<Vec<EvidenceCommit>> {
    if repo.find_commit(oid).is_err() {
        return Ok(Vec::new());
    }

    let mut matched = Vec::new();
    for session_id in list_sessions(repo)? {
        if contains(repo, &session_id, oid)?
            && let Some(commit) = latest(repo, &session_id)?
        {
            matched.push(commit);
        }
    }
    Ok(matched)
}

/// Return the latest evidence commits anchored to any commit in `base..head`
/// (exclusive of `base`, inclusive of `head`; or matching `head` alone when
/// `base == head`), ordered newest first.
///
/// # Errors
///
/// Returns an error if revwalk, ref enumeration, or graph queries fail.
pub fn for_range(
    repo: &gix::Repository,
    base: gix::ObjectId,
    head: gix::ObjectId,
) -> Result<Vec<EvidenceCommit>> {
    let range_commits = git::range_commits(repo, base, head)?;
    if range_commits.is_empty() {
        return Ok(Vec::new());
    }

    let mut matched = Vec::new();
    for session_id in list_sessions(repo)? {
        let history = list(repo, &session_id)?;
        let linked = history.iter().any(|ev| {
            repo.find_commit(ev.oid).is_ok_and(|commit| {
                commit
                    .parent_ids()
                    .any(|parent| range_commits.contains(&parent.detach()))
            })
        });
        if linked && let Some(tip) = history.into_iter().last() {
            matched.push(tip);
        }
    }
    Ok(matched)
}

fn evidence_parents(
    prev_evidence: Option<gix::ObjectId>,
    head: Option<gix::ObjectId>,
) -> Vec<gix::ObjectId> {
    let mut parents = Vec::new();
    if let Some(prev) = prev_evidence {
        parents.push(prev);
    }
    if let Some(head_oid) = head
        && !parents.contains(&head_oid)
    {
        parents.push(head_oid);
    }
    parents
}

fn commit_parents(commit: &gix::Commit<'_>) -> Vec<gix::ObjectId> {
    commit.parent_ids().map(gix::Id::detach).collect()
}

fn changed_paths(repo: &gix::Repository, diff: Range<gix::ObjectId>) -> Result<Vec<String>> {
    let tree = |oid| -> Result<gix::Tree<'_>> {
        repo.find_commit(oid)
            .map_err(Error::git)?
            .tree()
            .map_err(Error::git)
    };
    let changes = repo
        .diff_tree_to_tree(Some(&tree(diff.start)?), Some(&tree(diff.end)?), None)
        .map_err(Error::git)?;
    let mut paths: Vec<String> = changes
        .iter()
        .map(|change| change.location().to_string())
        .collect();
    paths.sort();
    paths.dedup();
    Ok(paths)
}

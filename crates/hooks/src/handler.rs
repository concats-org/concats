use std::rc::Rc;

use concats_core::{
    Repository, current_head_oid,
    error::{Error, Result},
    evidence,
    session::{self, Session},
    turn::{self, ToolCall, Turn, TurnEntry},
};
use concats_message::Turn as TurnMessage;

/// Start a turn and record the submitted user prompt.
///
/// # Errors
///
/// Returns an error if the turn cannot be committed.
pub fn on_prompt_submitted(session: &Session, agent_name: &str, prompt: &str) -> Result<()> {
    commit_turn(session, agent_name, &[TurnEntry::prompt_now(prompt)], None).map(drop)
}

/// Record a single tool-call step onto the open turn (or start a turn if none
/// is open).
///
/// # Errors
///
/// Returns an error if the turn cannot be loaded, committed, or amended.
pub fn on_tool_use(session: &Session, agent_name: &str, call: ToolCall) -> Result<()> {
    let entry = TurnEntry::tool_call_now(call);
    match open_turn(session)? {
        Some(turn) => {
            let message = turn.message().clone().with_entry(entry);
            session::amend(session, &message).map(drop)
        }
        None => commit_turn(session, agent_name, &[entry], None).map(drop),
    }
}

/// Append transcript entries, record the turn's model when the agent reports
/// one, close the open turn, and update `refs/agent/evidence/<session-id>`.
///
/// # Errors
///
/// Returns an error if the current turn cannot be loaded, the entry commit or
/// amendment fails, the config cannot be loaded, or evidence persistence fails.
pub fn on_stop(
    session: &Session,
    agent_name: &str,
    entries: &[TurnEntry],
    model: Option<&str>,
) -> Result<()> {
    match open_turn(session)? {
        Some(turn) => {
            let message = entries
                .iter()
                .cloned()
                .fold(turn.message().clone(), TurnMessage::with_entry);
            session::amend(session, &with_model(message, model)?)?;
        }
        None => {
            commit_turn(session, agent_name, entries, model)?;
        }
    }
    // NOTE: Loaded after the turn is recorded, so a broken config loses no
    // transcript, but before evidence is written, so it never skips redaction.
    let config = concats_config::load_config()
        .map_err(|error| Error::session(format!("cannot load concats config: {error}")))?;
    evidence::build_and_write(session, None, &config.evidence.redact_patterns).map(drop)
}

/// Open the session, creating it at `HEAD` on its first hook.
///
/// # Errors
///
/// Returns an error if the session cannot be opened or created.
pub fn load_or_create_session(repo: Rc<Repository>, session_id: &str) -> Result<Session> {
    match session::open(repo.clone(), session_id) {
        Ok(session) => Ok(session),
        Err(Error::SessionNotFound { .. }) => {
            let base = current_head_oid(&repo)?;
            session::create(repo, session_id, base)
        }
        Err(error) => Err(error),
    }
}

/// Commit a new turn holding `entries`, titled after the first one with a
/// summary.
fn commit_turn(
    session: &Session,
    agent_name: &str,
    entries: &[TurnEntry],
    model: Option<&str>,
) -> Result<Turn> {
    let base = TurnMessage::new(session.id.clone()).with_agent_name(agent_name)?;
    let message = entries.iter().cloned().fold(base, TurnMessage::with_entry);
    let message = with_model(message, model)?;
    let subject = message
        .suggest_subject()
        .unwrap_or_else(|| "turn".to_string());
    session::commit(session, &message.with_subject(subject)?)
}

fn with_model(message: TurnMessage, model: Option<&str>) -> Result<TurnMessage> {
    match model.filter(|model| !model.is_empty()) {
        Some(model) => Ok(message.with_model(model)?),
        None => Ok(message),
    }
}

fn open_turn(session: &Session) -> Result<Option<Turn>> {
    let tip_oid = session::tip(session)?;
    // NOTE: A tip that is not one of this session's turns, like a new
    // session's base commit, means no turn is open.
    Ok(turn::get(session, tip_oid)
        .ok()
        .filter(|turn| !turn.has_response()))
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use std::rc::Rc;

    use concats_core::{
        evidence, session,
        turn::{self, ToolCall, ToolKind, TurnEntry},
    };
    use concats_fixture::init_repo_with_commit;

    use super::*;

    fn assert_no_snapshot(dir: &std::path::Path) {
        let repo = gix::open(dir).unwrap();
        let refs = repo.references().unwrap();
        let snapshots = refs.prefixed("refs/agent/snapshots/").unwrap().count();
        assert_eq!(snapshots, 0);
    }

    mod load_or_create_session {
        use super::*;

        #[test]
        fn creates_missing_session() {
            let dir = tempfile::tempdir().unwrap();
            init_repo_with_commit(dir.path());

            let repo = Rc::new(gix::open(dir.path()).unwrap());
            let session = super::load_or_create_session(repo.clone(), "session-a").unwrap();

            assert_eq!(session.id, "session-a");
            assert!(session::open(repo, "session-a").is_ok());
        }

        #[test]
        fn propagates_non_not_found_session_errors() {
            let dir = tempfile::tempdir().unwrap();
            init_repo_with_commit(dir.path());

            let repo = Rc::new(gix::open(dir.path()).unwrap());
            let error = super::load_or_create_session(repo.clone(), "bad\nsession").unwrap_err();

            assert!(matches!(error, Error::Session { .. }));
            assert_eq!(session::list(&repo).unwrap(), [] as [session::Session; 0]);
        }
    }

    mod on_prompt_submitted {
        use super::*;

        #[test]
        fn starts_turn() {
            let dir = tempfile::tempdir().unwrap();
            init_repo_with_commit(dir.path());

            let repo = Rc::new(gix::open(dir.path()).unwrap());
            let session = super::load_or_create_session(repo, "session-a").unwrap();
            super::on_prompt_submitted(&session, "Test", "hello").unwrap();

            let turns = turn::list(&session).unwrap();
            assert_eq!(turns[0].subject(), "hello");
            assert_eq!(turns[0].message().agent_name(), Some("Test"));
            assert_no_snapshot(dir.path());
            assert_eq!(turns[0].entries(), [TurnEntry::prompt_now("hello")]);
        }
    }

    mod on_stop {
        use super::*;

        #[test]
        fn closes_active_turn_and_writes_evidence_ref() {
            let dir = tempfile::tempdir().unwrap();
            init_repo_with_commit(dir.path());

            let repo = Rc::new(gix::open(dir.path()).unwrap());
            let session = super::load_or_create_session(repo.clone(), "session-a").unwrap();
            super::on_prompt_submitted(&session, "Test", "hello").unwrap();
            super::on_tool_use(
                &session,
                "Test",
                ToolCall::new(ToolKind::Read).with_target("README.md"),
            )
            .unwrap();
            super::on_stop(
                &session,
                "Test",
                &[TurnEntry::response_now("done")],
                Some("test-model"),
            )
            .unwrap();

            let turns = turn::list(&session).unwrap();
            assert_no_snapshot(dir.path());
            assert_eq!(turns[0].message().model(), Some("test-model"));
            assert_eq!(turns[0].entries().len(), 3);

            let ev = evidence::latest(&repo, &session.id)
                .unwrap()
                .expect("evidence ref should be created on stop");
            assert!(ev.message().to_string().contains("A4 Provenance:"));
            assert!(ev.message().to_string().contains("test-model"));
            assert!(ev.message().to_string().contains("README.md"));
        }

        #[test]
        fn closes_active_turn_with_multiple_responses() {
            let dir = tempfile::tempdir().unwrap();
            init_repo_with_commit(dir.path());

            let repo = Rc::new(gix::open(dir.path()).unwrap());
            let session = super::load_or_create_session(repo, "session-a").unwrap();
            super::on_prompt_submitted(&session, "Test", "hello").unwrap();
            super::on_stop(
                &session,
                "Test",
                &[
                    TurnEntry::response_now("first"),
                    TurnEntry::response_now("second"),
                ],
                None,
            )
            .unwrap();

            let turns = turn::list(&session).unwrap();
            assert_no_snapshot(dir.path());
            assert_eq!(
                turns[0].entries(),
                [
                    TurnEntry::prompt_now("hello"),
                    TurnEntry::response_now("first"),
                    TurnEntry::response_now("second")
                ]
            );
        }

        #[test]
        fn without_active_turn_uses_response_subject() {
            let dir = tempfile::tempdir().unwrap();
            init_repo_with_commit(dir.path());

            let repo = Rc::new(gix::open(dir.path()).unwrap());
            let session = super::load_or_create_session(repo, "session-a").unwrap();
            super::on_stop(
                &session,
                "Test",
                &[TurnEntry::response_now("done now")],
                None,
            )
            .unwrap();

            let turns = turn::list(&session).unwrap();
            assert_eq!(turns.len(), 1);
            assert_eq!(turns[0].subject(), "done now");
            assert_no_snapshot(dir.path());
            assert_eq!(turns[0].entries(), [TurnEntry::response_now("done now")]);
        }
    }
}

mod evidence;
mod session_id;
mod turn;

pub use evidence::{EpistemicSource, Evidence, EvidenceItem, EvidenceNeed, EvidencePhase, StepRef};
pub use session_id::SessionId;
pub use turn::{ToolCall, ToolKind, ToolStatus, Turn, TurnEntry, TurnEntryKind};

/// Git ref namespace for session (turn) refs: `refs/agent/sessions/<id>`.
/// Part of the wire format, so it lives beside the turn grammar rather than
/// being redefined by each reader.
pub const SESSION_REF_PREFIX: &str = "refs/agent/sessions/";

/// Git ref namespace for extracted review evidence: `refs/agent/evidence/<id>`.
pub const EVIDENCE_REF_PREFIX: &str = "refs/agent/evidence/";

/// Trailer naming the session a commit belongs to.
const SESSION_TRAILER_PREFIX: &str = "Session: ";
/// Trailer naming the agent that produced a turn or evidence commit.
const AGENT_TRAILER_PREFIX: &str = "Agent: ";
/// Trailer naming the model that produced a turn or evidence commit.
const MODEL_TRAILER_PREFIX: &str = "Model: ";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct Error(String);

pub type Result<T> = std::result::Result<T, Error>;

pub(crate) fn validate_trailer_value(label: &str, value: &str) -> Result<()> {
    if value.is_empty() {
        return Err(Error(format!("{label} must not be empty")));
    }
    if value.contains(['\n', '\r']) {
        return Err(Error(format!("{label} cannot contain newline characters")));
    }
    Ok(())
}

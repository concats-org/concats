use std::{fmt::Display, str::FromStr};

use serde::{Deserialize, Serialize};

use crate::{
    AGENT_TRAILER_PREFIX, Error, MODEL_TRAILER_PREFIX, Result, SESSION_TRAILER_PREFIX, SessionId,
    validate_trailer_value,
};

const DEFAULT_EVIDENCE_SUBJECT: &str = "evidence";
const TURN_TRAILER_PREFIX: &str = "Turn: ";
const AGENT_EXPLANATION_SUFFIX: &str = " (agent's explanation)";

/// Reviewer information needs answerable from an agent's trajectory
/// per Estes et al. (arXiv:2611.40622).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceNeed {
    Provenance,
    Context,
    Necessity,
    Rationale,
    Alternatives,
    CheckModified,
    Verification,
    Impact,
    Claims,
    Scope,
}

impl EvidenceNeed {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Provenance => "A4 Provenance",
            Self::Context => "N4 Context",
            Self::Necessity => "N5 Necessity",
            Self::Rationale => "N2, N3 Rationale",
            Self::Alternatives => "N1 Alternatives",
            Self::CheckModified => "A1 Check modified",
            Self::Verification => "A1 Verification",
            Self::Impact => "A2 Impact",
            Self::Claims => "A3 Claims",
            Self::Scope => "N7 Scope",
        }
    }

    #[must_use]
    pub fn default_phase(self) -> EvidencePhase {
        match self {
            Self::Provenance => EvidencePhase::Metadata,
            Self::Context | Self::Necessity => EvidencePhase::Before,
            Self::Rationale | Self::Alternatives | Self::CheckModified => EvidencePhase::During,
            Self::Verification | Self::Impact | Self::Claims | Self::Scope => EvidencePhase::After,
        }
    }

    fn parse_label(label: &str) -> Result<Self> {
        match label {
            "A4 Provenance" => Ok(Self::Provenance),
            "N4 Context" => Ok(Self::Context),
            "N5 Necessity" => Ok(Self::Necessity),
            "N2, N3 Rationale" => Ok(Self::Rationale),
            "N1 Alternatives" => Ok(Self::Alternatives),
            "A1 Check modified" => Ok(Self::CheckModified),
            "A1 Verification" => Ok(Self::Verification),
            "A2 Impact" => Ok(Self::Impact),
            "A3 Claims" => Ok(Self::Claims),
            "N7 Scope" => Ok(Self::Scope),
            _ => Err(Error(format!("unsupported evidence need: {label}"))),
        }
    }
}

/// Phase heading grouping evidence items chronologically.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidencePhase {
    Metadata,
    Before,
    During,
    After,
}

impl EvidencePhase {
    #[must_use]
    pub fn heading(self) -> Option<&'static str> {
        match self {
            Self::Metadata => None,
            Self::Before => Some("Before the fix"),
            Self::During => Some("During the fix"),
            Self::After => Some("After the fix"),
        }
    }

    fn parse_heading(line: &str) -> Option<Self> {
        match line {
            "Before the fix" => Some(Self::Before),
            "During the fix" => Some(Self::During),
            "After the fix" => Some(Self::After),
            _ => None,
        }
    }
}

/// Distinguishes observed tool evidence from the agent's own reasoning or claims.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EpistemicSource {
    Observed,
    AgentExplanation,
    ClaimedVsObserved,
}

/// Citation pointing to a 1-based step (or inclusive step range) in the
/// session trajectory, or to the branch/worktree diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StepRef {
    Step { step: usize },
    Range { start: usize, end: usize },
    Diff,
}

impl Display for StepRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Step { step } => write!(f, "{step}"),
            Self::Range { start, end } if start == end => write!(f, "{start}"),
            Self::Range { start, end } => write!(f, "{start}-{end}"),
            Self::Diff => f.write_str("diff"),
        }
    }
}

impl FromStr for StepRef {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self> {
        let value = value.trim();
        if value == "diff" {
            return Ok(Self::Diff);
        }
        if let Some((start, end)) = value.split_once('-') {
            let start = parse_step_index(start)?;
            let end = parse_step_index(end)?;
            if start > end {
                return Err(Error(format!("invalid step range: {value}")));
            }
            return Ok(Self::Range { start, end });
        }
        Ok(Self::Step {
            step: parse_step_index(value)?,
        })
    }
}

fn parse_step_index(raw: &str) -> Result<usize> {
    let step: usize = raw
        .trim()
        .parse()
        .map_err(|_| Error(format!("invalid step citation: {raw}")))?;
    if step == 0 {
        return Err(Error("step citations are 1-based and must be >= 1".into()));
    }
    Ok(step)
}

/// A single traceable evidence item extracted from a session trajectory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceItem {
    pub need: EvidenceNeed,
    pub phase: EvidencePhase,
    pub epistemic: EpistemicSource,
    pub text: String,
    pub citations: Vec<StepRef>,
    /// Exact commands, paths, or quoted claims expected in cited steps (used
    /// during fidelity verification; not duplicated in rendered text).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quoted: Vec<String>,
}

impl EvidenceItem {
    #[must_use]
    pub fn new(
        need: EvidenceNeed,
        epistemic: EpistemicSource,
        text: impl Into<String>,
        citations: Vec<StepRef>,
    ) -> Self {
        Self {
            need,
            phase: need.default_phase(),
            epistemic,
            text: sanitize_single_line(&text.into()),
            citations,
            quoted: Vec::new(),
        }
    }

    #[must_use]
    pub fn with_quoted(mut self, quoted: impl IntoIterator<Item = String>) -> Self {
        self.quoted = quoted.into_iter().filter(|s| !s.is_empty()).collect();
        self
    }

    fn format_body(&self) -> String {
        let mut out = format!("{}: {}", self.need.label(), self.text);
        if !self.citations.is_empty() {
            let refs: Vec<String> = self.citations.iter().map(ToString::to_string).collect();
            out.push_str(" [");
            out.push_str(&refs.join(", "));
            out.push(']');
        }
        if self.epistemic == EpistemicSource::AgentExplanation {
            out.push_str(AGENT_EXPLANATION_SUFFIX);
        }
        out
    }

    fn format_markdown_body(&self) -> String {
        let mut out = format!("**{}.** {}", self.need.label(), self.text);
        if !self.citations.is_empty() {
            let refs: Vec<String> = self.citations.iter().map(ToString::to_string).collect();
            out.push_str(" `[");
            out.push_str(&refs.join(", "));
            out.push_str("]`");
        }
        if self.epistemic == EpistemicSource::AgentExplanation {
            out.push_str(" *(agent's explanation)*");
        }
        out
    }
}

/// Structured CAFE(S) review evidence stored as the commit message on
/// `refs/agent/evidence/<session-id>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Evidence {
    subject: String,
    session_id: SessionId,
    turn_oid: Option<String>,
    agent_name: Option<String>,
    model: Option<String>,
    items: Vec<EvidenceItem>,
}

impl Evidence {
    #[must_use]
    pub fn new(session_id: SessionId) -> Self {
        Self {
            subject: DEFAULT_EVIDENCE_SUBJECT.to_string(),
            session_id,
            turn_oid: None,
            agent_name: None,
            model: None,
            items: Vec::new(),
        }
    }

    /// Return evidence with an explicit subject line.
    ///
    /// # Errors
    ///
    /// Returns an error if the subject is empty or contains newlines.
    pub fn with_subject(mut self, subject: impl Into<String>) -> Result<Self> {
        let subject = subject.into();
        validate_trailer_value("subject", &subject)?;
        self.subject = subject;
        Ok(self)
    }

    /// Return evidence linked to a specific turn commit OID.
    ///
    /// # Errors
    ///
    /// Returns an error if the OID string is empty or contains newlines.
    pub fn with_turn_oid(mut self, turn_oid: impl Into<String>) -> Result<Self> {
        let turn_oid = turn_oid.into();
        validate_trailer_value("turn oid", &turn_oid)?;
        self.turn_oid = Some(turn_oid);
        Ok(self)
    }

    /// Return evidence with an explicit agent name.
    ///
    /// # Errors
    ///
    /// Returns an error if the agent name is empty or contains newlines.
    pub fn with_agent_name(mut self, agent_name: impl Into<String>) -> Result<Self> {
        let agent_name = agent_name.into();
        validate_trailer_value("agent name", &agent_name)?;
        self.agent_name = Some(agent_name);
        Ok(self)
    }

    /// Return evidence with an explicit model identifier.
    ///
    /// # Errors
    ///
    /// Returns an error if the model is empty or contains newlines.
    pub fn with_model(mut self, model: impl Into<String>) -> Result<Self> {
        let model = model.into();
        validate_trailer_value("model", &model)?;
        self.model = Some(model);
        Ok(self)
    }

    #[must_use]
    pub fn with_item(mut self, item: EvidenceItem) -> Self {
        self.items.push(item);
        self
    }

    #[must_use]
    pub fn with_items(mut self, items: Vec<EvidenceItem>) -> Self {
        self.items = items;
        self
    }

    #[must_use]
    pub fn subject(&self) -> &str {
        &self.subject
    }

    #[must_use]
    pub fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    #[must_use]
    pub fn turn_oid(&self) -> Option<&str> {
        self.turn_oid.as_deref()
    }

    #[must_use]
    pub fn agent_name(&self) -> Option<&str> {
        self.agent_name.as_deref()
    }

    #[must_use]
    pub fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    #[must_use]
    pub fn items(&self) -> &[EvidenceItem] {
        &self.items
    }

    /// Render a clean PR-comment Markdown summary (without Git trailers).
    #[must_use]
    pub fn render_markdown(&self) -> String {
        self.sections(EvidenceItem::format_markdown_body, |heading| {
            format!("### {heading}")
        })
        .join("\n\n")
    }

    /// Metadata lines first, then one bulleted block per phase heading.
    fn sections(
        &self,
        format_item: fn(&EvidenceItem) -> String,
        format_heading: fn(&str) -> String,
    ) -> Vec<String> {
        let metadata: Vec<String> = self
            .items
            .iter()
            .filter(|item| item.phase == EvidencePhase::Metadata)
            .map(format_item)
            .collect();
        let phases = [
            EvidencePhase::Before,
            EvidencePhase::During,
            EvidencePhase::After,
        ]
        .into_iter()
        .filter_map(|phase| {
            let heading = phase.heading()?;
            let lines: Vec<String> = self
                .items
                .iter()
                .filter(|item| item.phase == phase)
                .map(|item| format!("- {}", format_item(item)))
                .collect();
            (!lines.is_empty())
                .then(|| format!("{}\n{}", format_heading(heading), lines.join("\n")))
        });
        (!metadata.is_empty())
            .then(|| metadata.join("\n"))
            .into_iter()
            .chain(phases)
            .collect()
    }
}

impl Display for Evidence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.subject)?;
        f.write_str("\n\n")?;

        let sections = self.sections(EvidenceItem::format_body, str::to_string);
        if !sections.is_empty() {
            f.write_str(&sections.join("\n\n"))?;
            f.write_str("\n\n")?;
        }

        f.write_str(SESSION_TRAILER_PREFIX)?;
        f.write_str(self.session_id.as_ref())?;
        if let Some(turn_oid) = &self.turn_oid {
            write!(f, "\n{TURN_TRAILER_PREFIX}{turn_oid}")?;
        }
        if let Some(agent_name) = &self.agent_name {
            write!(f, "\n{AGENT_TRAILER_PREFIX}{agent_name}")?;
        }
        if let Some(model) = &self.model {
            write!(f, "\n{MODEL_TRAILER_PREFIX}{model}")?;
        }

        Ok(())
    }
}

impl FromStr for Evidence {
    type Err = Error;

    fn from_str(input: &str) -> Result<Self> {
        let normalized = input.replace("\r\n", "\n");
        let trimmed = normalized.trim_end_matches('\n');
        let (subject, rest) = trimmed.split_once("\n\n").ok_or_else(|| {
            Error("evidence commit message must have subject and trailers".into())
        })?;
        validate_trailer_value("subject", subject)?;

        let blocks: Vec<&str> = rest.split("\n\n").collect();
        let (trailer_block, body_blocks) = blocks
            .split_last()
            .ok_or_else(|| Error("evidence trailers are required".into()))?;

        let trailers = parse_evidence_trailers(trailer_block)?;
        let mut items = Vec::new();
        for block in body_blocks {
            parse_evidence_block(block, &mut items)?;
        }

        Ok(Self {
            subject: subject.to_string(),
            session_id: trailers.session_id,
            turn_oid: trailers.turn_oid,
            agent_name: trailers.agent_name,
            model: trailers.model,
            items,
        })
    }
}

struct EvidenceTrailers {
    session_id: SessionId,
    turn_oid: Option<String>,
    agent_name: Option<String>,
    model: Option<String>,
}

fn parse_evidence_trailers(block: &str) -> Result<EvidenceTrailers> {
    let mut session_id = None;
    let mut turn_oid = None;
    let mut agent_name = None;
    let mut model = None;

    for line in block.lines() {
        if let Some(value) = line.strip_prefix(SESSION_TRAILER_PREFIX) {
            if session_id.replace(value.parse()?).is_some() {
                return Err(Error("evidence has multiple Session trailers".into()));
            }
        } else if let Some(value) = line.strip_prefix(TURN_TRAILER_PREFIX) {
            validate_trailer_value("turn oid", value)?;
            turn_oid = Some(value.to_string());
        } else if let Some(value) = line.strip_prefix(AGENT_TRAILER_PREFIX) {
            validate_trailer_value("agent name", value)?;
            agent_name = Some(value.to_string());
        } else if let Some(value) = line.strip_prefix(MODEL_TRAILER_PREFIX) {
            validate_trailer_value("model", value)?;
            model = Some(value.to_string());
        } else {
            return Err(Error(format!("unexpected evidence trailer line: {line}")));
        }
    }

    let session_id =
        session_id.ok_or_else(|| Error("evidence Session trailer is required".into()))?;
    Ok(EvidenceTrailers {
        session_id,
        turn_oid,
        agent_name,
        model,
    })
}

fn parse_evidence_block(block: &str, out: &mut Vec<EvidenceItem>) -> Result<()> {
    let mut lines = block.lines();
    let Some(first) = lines.next() else {
        return Ok(());
    };

    if let Some(phase) = EvidencePhase::parse_heading(first) {
        for line in lines {
            let body = line
                .strip_prefix("- ")
                .ok_or_else(|| Error(format!("expected bullet item in {first}: {line}")))?;
            out.push(parse_evidence_line(body, phase)?);
        }
        return Ok(());
    }

    out.push(parse_evidence_line(first, EvidencePhase::Metadata)?);
    for line in lines {
        out.push(parse_evidence_line(line, EvidencePhase::Metadata)?);
    }
    Ok(())
}

fn parse_evidence_line(line: &str, phase: EvidencePhase) -> Result<EvidenceItem> {
    let (label, rest) = line
        .split_once(": ")
        .ok_or_else(|| Error(format!("invalid evidence line: {line}")))?;
    let need = EvidenceNeed::parse_label(label)?;

    let (rest, epistemic) = match rest.strip_suffix(AGENT_EXPLANATION_SUFFIX) {
        Some(stripped) => (stripped, EpistemicSource::AgentExplanation),
        None if need == EvidenceNeed::Claims => (rest, EpistemicSource::ClaimedVsObserved),
        None => (rest, EpistemicSource::Observed),
    };

    let (text, citations) = extract_trailing_citations(rest);
    Ok(EvidenceItem {
        need,
        phase,
        epistemic,
        text: text.to_string(),
        citations,
        quoted: Vec::new(),
    })
}

fn extract_trailing_citations(input: &str) -> (&str, Vec<StepRef>) {
    let Some(without_close) = input.strip_suffix(']') else {
        return (input, Vec::new());
    };
    let Some((prefix, bracket_body)) = without_close.rsplit_once(" [") else {
        return (input, Vec::new());
    };
    let parsed: Result<Vec<StepRef>> = bracket_body
        .split(',')
        .map(|part| part.trim().parse::<StepRef>())
        .collect();
    match parsed {
        Ok(citations) if !citations.is_empty() => (prefix, citations),
        _ => (input, Vec::new()),
    }
}

fn sanitize_single_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    fn session_id(value: &str) -> SessionId {
        value.parse().unwrap()
    }

    #[test]
    fn evidence_round_trip_preserves_phases_citations_and_epistemic_tags() {
        let evidence = Evidence::new(session_id("session-a"))
            .with_subject("evidence: fix 404 handling")
            .unwrap()
            .with_turn_oid("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
            .unwrap()
            .with_agent_name("Claude")
            .unwrap()
            .with_model("claude-opus-4-6")
            .unwrap()
            .with_item(EvidenceItem::new(
                EvidenceNeed::Provenance,
                EpistemicSource::Observed,
                "Claude · claude-opus-4-6",
                vec![StepRef::Step { step: 1 }],
            ))
            .with_item(EvidenceItem::new(
                EvidenceNeed::Context,
                EpistemicSource::Observed,
                "Read unchanged README.md and tests/test_meta.py",
                vec![StepRef::Range { start: 3, end: 5 }],
            ))
            .with_item(EvidenceItem::new(
                EvidenceNeed::Necessity,
                EpistemicSource::Observed,
                "Failure reproduced before edit: `pytest` exited 1",
                vec![StepRef::Step { step: 7 }],
            ))
            .with_item(EvidenceItem::new(
                EvidenceNeed::Rationale,
                EpistemicSource::AgentExplanation,
                "Cited optional-metadata pattern",
                vec![StepRef::Step { step: 9 }],
            ))
            .with_item(EvidenceItem::new(
                EvidenceNeed::Verification,
                EpistemicSource::Observed,
                "Project suite `pytest` passed (exit 0)",
                vec![StepRef::Step { step: 12 }],
            ))
            .with_item(EvidenceItem::new(
                EvidenceNeed::Claims,
                EpistemicSource::ClaimedVsObserved,
                "\"Tests pass\" supported",
                vec![StepRef::Step { step: 14 }],
            ))
            .with_item(EvidenceItem::new(
                EvidenceNeed::Scope,
                EpistemicSource::Observed,
                "Added non-fix file `repro.py`",
                vec![StepRef::Step { step: 10 }, StepRef::Diff],
            ));

        let rendered = evidence.to_string();
        let parsed: Evidence = rendered.parse().unwrap();

        assert_eq!(parsed, evidence);
        assert!(rendered.contains("(agent's explanation)"));
        assert!(rendered.contains("Before the fix"));
        assert!(rendered.contains("During the fix"));
        assert!(rendered.contains("After the fix"));
        assert!(rendered.contains("Turn: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
    }

    #[test]
    fn evidence_parses_without_items_or_optional_trailers() {
        let parsed: Evidence = "evidence\n\nSession: session-a".parse().unwrap();
        assert_eq!(parsed.subject(), "evidence");
        assert_eq!(parsed.session_id().as_ref(), "session-a");
        assert_eq!(parsed.turn_oid(), None);
        assert_eq!(parsed.items(), []);
    }

    #[test]
    fn rejects_invalid_step_citations_and_missing_session() {
        assert!("0".parse::<StepRef>().is_err());
        assert!("5-2".parse::<StepRef>().is_err());
        assert!("evidence\n\nAgent: Claude".parse::<Evidence>().is_err());
    }

    #[test]
    fn render_markdown_formats_pr_ready_comment() {
        let evidence = Evidence::new(session_id("session-a"))
            .with_item(EvidenceItem::new(
                EvidenceNeed::Provenance,
                EpistemicSource::Observed,
                "Claude · claude-opus-4-6",
                vec![StepRef::Step { step: 1 }],
            ))
            .with_item(EvidenceItem::new(
                EvidenceNeed::Rationale,
                EpistemicSource::AgentExplanation,
                "Keep 404 optional",
                vec![StepRef::Step { step: 4 }],
            ));

        let md = evidence.render_markdown();
        assert!(md.contains("**A4 Provenance.**"));
        assert!(md.contains("### During the fix"));
        assert!(md.contains("*(agent's explanation)*"));
        assert!(!md.contains("Session: "));
    }
}

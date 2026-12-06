use std::{fmt::Display, str::FromStr};

use pest::{Parser as _, iterators::Pair};
use pest_derive::Parser;
use serde::{Deserialize, Serialize};

use crate::{
    AGENT_TRAILER_PREFIX, Error, MODEL_TRAILER_PREFIX, Result, SESSION_TRAILER_PREFIX, SessionId,
    validate_trailer_value,
};

const DEFAULT_TURN_SUBJECT: &str = "turn";

#[derive(Parser)]
#[grammar = "turn.pest"]
struct TurnParser;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Turn {
    subject: String,
    session_id: SessionId,
    agent_name: Option<String>,
    model: Option<String>,
    entries: Vec<TurnEntry>,
}

impl Turn {
    #[must_use]
    pub fn new(session_id: SessionId) -> Self {
        Self {
            subject: DEFAULT_TURN_SUBJECT.to_string(),
            session_id,
            agent_name: None,
            model: None,
            entries: Vec::new(),
        }
    }

    /// Return a new turn message with one more entry.
    #[must_use]
    pub fn with_entry(mut self, entry: TurnEntry) -> Self {
        self.entries.push(entry);
        self
    }

    /// Return a new turn message with an explicit subject.
    ///
    /// # Errors
    ///
    /// Returns an error if the subject is empty or contains newline characters.
    pub fn with_subject(mut self, subject: impl Into<String>) -> Result<Self> {
        let subject = subject.into();
        validate_trailer_value("subject", &subject)?;
        self.subject = subject;
        Ok(self)
    }

    /// Return a new turn message with an explicit agent name.
    ///
    /// # Errors
    ///
    /// Returns an error if the agent name is empty or contains newline characters.
    pub fn with_agent_name(mut self, agent_name: impl Into<String>) -> Result<Self> {
        let agent_name = agent_name.into();
        validate_trailer_value("agent name", &agent_name)?;
        self.agent_name = Some(agent_name);
        Ok(self)
    }

    /// Return a new turn message with an explicit model identifier.
    ///
    /// # Errors
    ///
    /// Returns an error if the model is empty or contains newline characters.
    pub fn with_model(mut self, model: impl Into<String>) -> Result<Self> {
        let model = model.into();
        validate_trailer_value("model", &model)?;
        self.model = Some(model);
        Ok(self)
    }

    #[must_use]
    pub fn session_id(&self) -> &SessionId {
        &self.session_id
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
    pub fn entries(&self) -> &[TurnEntry] {
        &self.entries
    }

    #[must_use]
    pub fn subject(&self) -> &str {
        &self.subject
    }

    #[must_use]
    pub fn suggest_subject(&self) -> Option<String> {
        let summary = self
            .entries
            .iter()
            .map(TurnEntry::summary)
            .find(|summary| !summary.is_empty())?;

        if summary.chars().count() <= 60 {
            return Some(summary);
        }

        let window = match summary.char_indices().nth(60) {
            Some((index, _)) => &summary[..index],
            None => &summary,
        };
        if let Some(pos) = window.rfind(['.', '!', '?'])
            && window[..pos].chars().count() >= 10
        {
            return Some(window[..=pos].to_string());
        }
        if let Some(pos) = window.rfind(' ') {
            Some(format!("{}...", &window[..pos]))
        } else {
            Some(format!("{window}..."))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    Read,
    Edit,
    Create,
    Delete,
    Move,
    Search,
    Execute,
    Revert,
    Fetch,
    SwitchMode,
    Other,
}

impl ToolKind {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Edit => "edit",
            Self::Create => "create",
            Self::Delete => "delete",
            Self::Move => "move",
            Self::Search => "search",
            Self::Execute => "execute",
            Self::Revert => "revert",
            Self::Fetch => "fetch",
            Self::SwitchMode => "switch_mode",
            Self::Other => "other",
        }
    }
}

impl Display for ToolKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ToolKind {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "read" => Ok(Self::Read),
            "edit" => Ok(Self::Edit),
            "create" => Ok(Self::Create),
            "delete" => Ok(Self::Delete),
            "move" => Ok(Self::Move),
            "search" => Ok(Self::Search),
            "execute" => Ok(Self::Execute),
            "revert" => Ok(Self::Revert),
            "fetch" => Ok(Self::Fetch),
            "switch_mode" => Ok(Self::SwitchMode),
            "other" => Ok(Self::Other),
            _ => Err(Error(format!("unsupported tool kind: {value}"))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    Ok,
    Error,
}

impl ToolStatus {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Error => "error",
        }
    }
}

impl Display for ToolStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ToolStatus {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "ok" => Ok(Self::Ok),
            "error" => Ok(Self::Error),
            _ => Err(Error(format!("unsupported tool status: {value}"))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub kind: ToolKind,
    pub name: Option<String>,
    pub target: Option<String>,
    pub exit_code: Option<i32>,
    pub status: Option<ToolStatus>,
    pub summary: Option<String>,
}

impl ToolCall {
    #[must_use]
    pub fn new(kind: ToolKind) -> Self {
        Self {
            kind,
            name: None,
            target: None,
            exit_code: None,
            status: None,
            summary: None,
        }
    }

    #[must_use]
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        let name = name.into();
        if !name.is_empty() {
            self.name = Some(name);
        }
        self
    }

    #[must_use]
    pub fn with_target(mut self, target: impl Into<String>) -> Self {
        let target = target.into();
        if !target.is_empty() {
            self.target = Some(target);
        }
        self
    }

    #[must_use]
    pub fn with_exit_code(mut self, exit_code: i32) -> Self {
        self.exit_code = Some(exit_code);
        self
    }

    #[must_use]
    pub fn with_status(mut self, status: ToolStatus) -> Self {
        self.status = Some(status);
        self
    }

    #[must_use]
    pub fn with_summary(mut self, summary: impl Into<String>) -> Self {
        let summary = summary.into();
        if !summary.is_empty() {
            self.summary = Some(summary);
        }
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnEntry {
    pub kind: TurnEntryKind,
}

impl TurnEntry {
    #[must_use]
    pub fn prompt_now(text: impl Into<String>) -> Self {
        Self {
            kind: TurnEntryKind::Prompt { text: text.into() },
        }
    }

    #[must_use]
    pub fn thought_now(text: impl Into<String>) -> Self {
        Self {
            kind: TurnEntryKind::Thought { text: text.into() },
        }
    }

    #[must_use]
    pub fn tool_call_now(call: ToolCall) -> Self {
        Self {
            kind: TurnEntryKind::ToolCall(call),
        }
    }

    #[must_use]
    pub fn response_now(text: impl Into<String>) -> Self {
        Self {
            kind: TurnEntryKind::Response { text: text.into() },
        }
    }

    fn summary(&self) -> String {
        self.kind.summary()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnEntryKind {
    Prompt { text: String },
    Thought { text: String },
    ToolCall(ToolCall),
    Response { text: String },
}

impl TurnEntryKind {
    fn summary(&self) -> String {
        match self {
            Self::Prompt { text } | Self::Response { text } | Self::Thought { text } => {
                text.split_whitespace().collect::<Vec<_>>().join(" ")
            }
            Self::ToolCall(call) => call
                .target
                .as_deref()
                .map_or_else(|| call.kind.to_string(), |t| format!("{} {t}", call.kind)),
        }
    }
}

impl FromStr for Turn {
    type Err = Error;

    fn from_str(input: &str) -> Result<Self> {
        let mut pairs = TurnParser::parse(Rule::commit_message, input)
            .map_err(|error| Error(format!("invalid turn commit message: {error}")))?;
        let commit_message = pairs
            .next()
            .ok_or_else(|| Error("invalid turn commit message".into()))?;

        let mut subject = None;
        let mut entries = Vec::new();
        let mut trailers = ParsedTrailers::default();

        for pair in commit_message.into_inner() {
            match pair.as_rule() {
                Rule::subject => subject = Some(pair.as_str().to_string()),
                Rule::transcript => {
                    for entry in pair.into_inner() {
                        entries.push(parse_entry(entry)?);
                    }
                }
                Rule::trailers => parse_trailers(pair, &mut trailers)?,
                Rule::EOI => {}
                _ => unreachable!("unexpected turn message rule: {:?}", pair.as_rule()),
            }
        }

        let subject = subject.ok_or_else(|| Error("turn subject is required".into()))?;
        let session_id = trailers
            .session_id
            .ok_or_else(|| Error("turn Session trailer is required".into()))?;
        validate_trailer_value("subject", &subject)?;
        if let Some(agent_name) = &trailers.agent_name {
            validate_trailer_value("agent name", agent_name)?;
        }
        if let Some(model) = &trailers.model {
            validate_trailer_value("model", model)?;
        }

        Ok(Self {
            subject,
            session_id,
            agent_name: trailers.agent_name,
            model: trailers.model,
            entries,
        })
    }
}

#[derive(Default)]
struct ParsedTrailers {
    session_id: Option<SessionId>,
    agent_name: Option<String>,
    model: Option<String>,
}

fn parse_trailers(pair: Pair<'_, Rule>, out: &mut ParsedTrailers) -> Result<()> {
    for trailer in pair.into_inner() {
        let value = trailer
            .clone()
            .into_inner()
            .next()
            .map_or("", |v| v.as_str());
        match trailer.as_rule() {
            Rule::session => {
                if out.session_id.replace(value.parse()?).is_some() {
                    return Err(Error("turn has multiple Session trailers".into()));
                }
            }
            Rule::agent => out.agent_name = Some(value.to_string()),
            Rule::model => out.model = Some(value.to_string()),
            _ => unreachable!("unexpected trailer rule: {:?}", trailer.as_rule()),
        }
    }
    Ok(())
}

impl Display for Turn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.subject)?;
        f.write_str("\n\n")?;

        for (index, entry) in self.entries.iter().enumerate() {
            if index > 0 {
                f.write_str("\n")?;
            }
            format_entry(f, entry)?;
        }

        if !self.entries.is_empty() {
            f.write_str("\n\n")?;
        }

        f.write_str(SESSION_TRAILER_PREFIX)?;
        f.write_str(self.session_id.as_ref())?;
        if let Some(agent_name) = &self.agent_name {
            write!(f, "\n{AGENT_TRAILER_PREFIX}{agent_name}")?;
        }
        if let Some(model) = &self.model {
            write!(f, "\n{MODEL_TRAILER_PREFIX}{model}")?;
        }
        Ok(())
    }
}

fn format_entry(f: &mut std::fmt::Formatter<'_>, entry: &TurnEntry) -> std::fmt::Result {
    match &entry.kind {
        TurnEntryKind::Prompt { text } => write!(f, "<prompt>{}</prompt>", escape_text(text)),
        TurnEntryKind::Thought { text } => write!(f, "<thought>{}</thought>", escape_text(text)),
        TurnEntryKind::Response { text } => {
            write!(f, "<response>{}</response>", escape_text(text))
        }
        TurnEntryKind::ToolCall(call) => format_tool_call(f, call),
    }
}

fn format_tool_call(f: &mut std::fmt::Formatter<'_>, call: &ToolCall) -> std::fmt::Result {
    write!(f, "<tool kind=\"{}\"", call.kind.as_str())?;
    if let Some(name) = &call.name {
        write!(f, " name=\"{}\"", escape_attr(name))?;
    }
    if let Some(target) = &call.target {
        write!(f, " target=\"{}\"", escape_attr(target))?;
    }
    if let Some(exit_code) = call.exit_code {
        write!(f, " exit=\"{exit_code}\"")?;
    }
    if let Some(status) = call.status {
        write!(f, " status=\"{}\"", status.as_str())?;
    }
    match call.summary.as_deref().filter(|s| !s.is_empty()) {
        Some(summary) => write!(f, ">{}</tool>", escape_text(summary)),
        None => f.write_str(" />"),
    }
}

fn parse_entry(pair: Pair<'_, Rule>) -> Result<TurnEntry> {
    match pair.as_rule() {
        Rule::prompt => {
            let text = pair.into_inner().next().map_or("", |t| t.as_str());
            Ok(TurnEntry::prompt_now(unescape_entities(text)?))
        }
        Rule::thought => {
            let text = pair.into_inner().next().map_or("", |t| t.as_str());
            Ok(TurnEntry::thought_now(unescape_entities(text)?))
        }
        Rule::response => {
            let text = pair.into_inner().next().map_or("", |t| t.as_str());
            Ok(TurnEntry::response_now(unescape_entities(text)?))
        }
        Rule::tool => parse_tool_entry(pair),
        _ => unreachable!("unexpected turn entry rule: {:?}", pair.as_rule()),
    }
}

fn parse_tool_entry(pair: Pair<'_, Rule>) -> Result<TurnEntry> {
    let inner = pair
        .into_inner()
        .next()
        .ok_or_else(|| Error("invalid tool entry".into()))?;
    let mut kind = None;
    let mut name = None;
    let mut target = None;
    let mut exit_code = None;
    let mut status = None;
    let mut summary = None;

    for part in inner.into_inner() {
        match part.as_rule() {
            Rule::attr => {
                let mut attr_parts = part.into_inner();
                let key = attr_parts.next().map_or("", |p| p.as_str());
                let raw_val = attr_parts.next().map_or("", |p| p.as_str());
                let value = unescape_entities(raw_val)?;
                match key {
                    "kind" => kind = Some(value.parse()?),
                    "name" => name = Some(value),
                    "target" => target = Some(value),
                    "exit" => {
                        exit_code = Some(
                            value
                                .parse::<i32>()
                                .map_err(|_| Error(format!("invalid tool exit code: {value}")))?,
                        );
                    }
                    "status" => status = Some(value.parse()?),
                    _ => return Err(Error(format!("unsupported tool attribute: {key}"))),
                }
            }
            Rule::body => {
                let text = unescape_entities(part.as_str())?;
                if !text.is_empty() {
                    summary = Some(text);
                }
            }
            _ => unreachable!("unexpected tool rule: {:?}", part.as_rule()),
        }
    }

    let kind = kind.ok_or_else(|| Error("tool entry requires kind attribute".into()))?;
    Ok(TurnEntry::tool_call_now(ToolCall {
        kind,
        name,
        target,
        exit_code,
        status,
        summary,
    }))
}

fn escape_text(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn escape_attr(text: &str) -> String {
    escape_text(text)
        .replace('"', "&quot;")
        .replace('\n', "&#10;")
        .replace('\r', "&#13;")
}

fn unescape_entities(value: &str) -> Result<String> {
    let mut decoded = String::with_capacity(value.len());
    let mut remaining = value;

    while let Some((prefix, rest)) = remaining.split_once('&') {
        decoded.push_str(prefix);
        if let Some(rest) = rest.strip_prefix("amp;") {
            decoded.push('&');
            remaining = rest;
        } else if let Some(rest) = rest.strip_prefix("lt;") {
            decoded.push('<');
            remaining = rest;
        } else if let Some(rest) = rest.strip_prefix("gt;") {
            decoded.push('>');
            remaining = rest;
        } else if let Some(rest) = rest.strip_prefix("quot;") {
            decoded.push('"');
            remaining = rest;
        } else if let Some(rest) = rest.strip_prefix("#10;") {
            decoded.push('\n');
            remaining = rest;
        } else if let Some(rest) = rest.strip_prefix("#13;") {
            decoded.push('\r');
            remaining = rest;
        } else {
            return Err(Error("turn body contains invalid escape".into()));
        }
    }

    decoded.push_str(remaining);
    Ok(decoded)
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, clippy::cognitive_complexity)]
mod tests {
    use super::*;

    fn session_id(value: &str) -> SessionId {
        value.parse().unwrap()
    }

    #[test]
    fn new_message_defaults_subject_agent_and_entries() {
        let message = Turn::new(session_id("session-a"));

        assert_eq!(message.subject(), "turn");
        assert_eq!(message.session_id().as_ref(), "session-a");
        assert_eq!(message.agent_name(), None);
        assert_eq!(message.model(), None);
        assert_eq!(message.entries(), []);
    }

    #[test]
    fn message_operations_are_copy_on_write() {
        let base = Turn::new(session_id("session-a"));
        let with_subject = base.clone().with_subject("custom").unwrap();
        let with_agent = with_subject.clone().with_agent_name("Claude").unwrap();
        let with_model = with_agent.clone().with_model("claude-opus-4-6").unwrap();
        let with_entry = with_model
            .clone()
            .with_entry(TurnEntry::prompt_now("hello"));

        assert_eq!(base.subject(), "turn");
        assert_eq!(with_model.model(), Some("claude-opus-4-6"));
        assert_eq!(with_entry.entries(), &[TurnEntry::prompt_now("hello")]);
    }

    #[test]
    fn display_omits_optional_trailers_when_unset() {
        let message = Turn::new(session_id("session-a")).with_entry(TurnEntry::prompt_now("hello"));

        assert_eq!(
            message.to_string(),
            "turn\n\n<prompt>hello</prompt>\n\nSession: session-a"
        );
    }

    #[test]
    fn message_round_trip_preserves_full_trajectory() {
        let message = Turn::new(session_id("session-a"))
            .with_subject("fix 404 handling")
            .unwrap()
            .with_agent_name("Claude")
            .unwrap()
            .with_model("claude-opus-4-6")
            .unwrap()
            .with_entry(TurnEntry::prompt_now("handle 404"))
            .with_entry(TurnEntry::thought_now("Check optional-metadata pattern"))
            .with_entry(TurnEntry::tool_call_now(
                ToolCall::new(ToolKind::Read)
                    .with_name("Read")
                    .with_target("README.md")
                    .with_status(ToolStatus::Ok),
            ))
            .with_entry(TurnEntry::tool_call_now(
                ToolCall::new(ToolKind::Execute)
                    .with_name("Bash")
                    .with_target("pytest -k \"404\"\necho done")
                    .with_exit_code(1)
                    .with_status(ToolStatus::Error)
                    .with_summary("FAILED test_404: HTTPError <404>"),
            ))
            .with_entry(TurnEntry::response_now("Fixed & verified"));

        let serialized = message.to_string();
        let parsed: Turn = serialized.parse().unwrap();

        assert_eq!(parsed, message);
    }

    #[test]
    fn parsed_message_allows_missing_optional_trailers() {
        let parsed: Turn = "custom subject\n\nSession: session-a".parse().unwrap();

        assert_eq!(parsed.subject(), "custom subject");
        assert_eq!(parsed.session_id().as_ref(), "session-a");
        assert_eq!(parsed.agent_name(), None);
        assert_eq!(parsed.model(), None);
        assert_eq!(parsed.entries(), []);
    }

    #[test]
    fn suggest_subject_uses_first_non_empty_entry() {
        let message = Turn::new(session_id("session-a"))
            .with_entry(TurnEntry::prompt_now("  hello \n world  "))
            .with_entry(TurnEntry::response_now("done"));

        assert_eq!(message.suggest_subject().as_deref(), Some("hello world"));
    }

    #[test]
    fn suggest_subject_truncates_to_readable_summary() {
        let message = Turn::new(session_id("session-a")).with_entry(TurnEntry::prompt_now(
            "this is a deliberately long summary sentence that should truncate cleanly before the sixty character window closes",
        ));

        assert_eq!(
            message.suggest_subject().as_deref(),
            Some("this is a deliberately long summary sentence that should...")
        );
    }

    #[test]
    fn rejects_invalid_tool_kind_and_newlines() {
        let bad_kind = "turn\n\n<tool kind=\"bogus\" />\n\nSession: s"
            .parse::<Turn>()
            .unwrap_err();
        assert!(bad_kind.to_string().contains("unsupported tool kind"));

        let bad_model = Turn::new(session_id("s"))
            .with_model("bad\nmodel")
            .unwrap_err();
        assert!(
            bad_model
                .to_string()
                .contains("model cannot contain newline")
        );
    }
}

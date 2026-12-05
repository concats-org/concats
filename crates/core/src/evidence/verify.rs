use concats_message::{
    EpistemicSource, Evidence, EvidenceNeed, StepRef, Turn, TurnEntry, TurnEntryKind,
};

use super::extract::flatten_steps;

/// A single fidelity problem found while checking evidence against transcripts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerificationIssue {
    pub need: EvidenceNeed,
    pub message: String,
}

/// Outcome of verifying evidence citations against a session's turns.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct VerificationReport {
    pub issues: Vec<VerificationIssue>,
}

/// Deterministically verify CAFE(S) fidelity of `evidence` against `turns`:
///
/// 1. Every cited step index or range exists within `1..=total_steps`.
/// 2. Every quoted command, path, or excerpt appears in at least one cited step.
/// 3. Every `Rationale` item is labeled as `AgentExplanation`, never observed fact.
#[must_use]
pub fn verify(evidence: &Evidence, turns: &[Turn]) -> VerificationReport {
    let steps = flatten_steps(turns);
    let total = steps.len();
    let mut issues = Vec::new();

    for item in evidence.items() {
        if item.need == EvidenceNeed::Rationale
            && item.epistemic != EpistemicSource::AgentExplanation
        {
            issues.push(VerificationIssue {
                need: item.need,
                message: "rationale item must be tagged as agent's explanation".into(),
            });
        }

        let mut cited_indices = Vec::new();
        for citation in &item.citations {
            match *citation {
                StepRef::Step { step } => {
                    if step == 0 || step > total {
                        issues.push(VerificationIssue {
                            need: item.need,
                            message: format!(
                                "cited step [{step}] out of bounds (trajectory has {total} steps)"
                            ),
                        });
                    } else {
                        cited_indices.push(step);
                    }
                }
                StepRef::Range { start, end } => {
                    if start == 0 || start > end || end > total {
                        issues.push(VerificationIssue {
                            need: item.need,
                            message: format!(
                                "cited range [{start}-{end}] out of bounds (trajectory has {total} steps)"
                            ),
                        });
                    } else {
                        cited_indices.extend(start..=end);
                    }
                }
                StepRef::Diff => {}
            }
        }

        for quote in &item.quoted {
            if cited_indices.is_empty() {
                continue;
            }
            let needle = normalize_for_match(quote);
            let found = cited_indices.iter().any(|&step_idx| {
                let haystack = step_searchable_text(steps[step_idx - 1].entry);
                haystack.contains(&needle)
            });
            if !found {
                issues.push(VerificationIssue {
                    need: item.need,
                    message: format!("quoted content \"{quote}\" not found in cited steps"),
                });
            }
        }
    }

    VerificationReport { issues }
}

fn step_searchable_text(entry: &TurnEntry) -> String {
    let raw = match &entry.kind {
        TurnEntryKind::Prompt { text }
        | TurnEntryKind::Thought { text }
        | TurnEntryKind::Response { text } => text.clone(),
        TurnEntryKind::ToolCall(call) => {
            let mut parts = vec![call.kind.as_str().to_string()];
            if let Some(name) = &call.name {
                parts.push(name.clone());
            }
            if let Some(target) = &call.target {
                parts.push(target.clone());
            }
            if let Some(summary) = &call.summary {
                parts.push(summary.clone());
            }
            parts.join(" ")
        }
    };
    normalize_for_match(&raw)
}

fn normalize_for_match(text: &str) -> String {
    let trimmed = text.trim_end_matches("...");
    trimmed
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use concats_message::{EvidenceItem, SessionId, ToolCall, ToolKind};

    use super::*;
    use crate::evidence::extract::extract;

    fn sid() -> SessionId {
        "session-a".parse().unwrap()
    }

    #[test]
    fn extracted_evidence_passes_verification() {
        let turn = Turn::new(sid())
            .with_agent_name("Claude")
            .unwrap()
            .with_entry(TurnEntry::prompt_now("fix bug"))
            .with_entry(TurnEntry::tool_call_now(
                ToolCall::new(ToolKind::Read).with_target("README.md"),
            ))
            .with_entry(TurnEntry::thought_now("Handle empty input safely"))
            .with_entry(TurnEntry::tool_call_now(
                ToolCall::new(ToolKind::Edit).with_target("src/lib.rs"),
            ))
            .with_entry(TurnEntry::tool_call_now(
                ToolCall::new(ToolKind::Execute)
                    .with_target("cargo test")
                    .with_exit_code(0),
            ));

        let evidence = extract(std::slice::from_ref(&turn), None, None)
            .unwrap()
            .unwrap();
        let report = verify(&evidence, &[turn]);
        assert!(
            report.issues.is_empty(),
            "unexpected issues: {:?}",
            report.issues
        );
    }

    #[test]
    fn rejects_out_of_bounds_step_and_misquoted_content_and_unlabeled_rationale() {
        let turn = Turn::new(sid()).with_entry(TurnEntry::prompt_now("hello"));

        let bogus = Evidence::new(sid())
            .with_item(EvidenceItem::new(
                EvidenceNeed::Verification,
                EpistemicSource::Observed,
                "Claimed step 99",
                vec![StepRef::Step { step: 99 }],
            ))
            .with_item(
                EvidenceItem::new(
                    EvidenceNeed::Context,
                    EpistemicSource::Observed,
                    "Read secret.txt",
                    vec![StepRef::Step { step: 1 }],
                )
                .with_quoted(["secret.txt".into()]),
            )
            .with_item(EvidenceItem::new(
                EvidenceNeed::Rationale,
                EpistemicSource::Observed,
                "Unlabeled rationale",
                vec![StepRef::Step { step: 1 }],
            ));

        let report = verify(&bogus, &[turn]);
        assert_eq!(report.issues.len(), 3);
    }
}

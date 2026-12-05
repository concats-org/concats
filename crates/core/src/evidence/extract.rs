use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use concats_message::{
    EpistemicSource, Evidence, EvidenceItem, EvidenceNeed, StepRef, ToolCall, ToolKind, ToolStatus,
    Turn, TurnEntry, TurnEntryKind,
};

use crate::error::Result;

/// Test runners and linters, matched against the leading words of each
/// command in a shell line.
const CHECK_COMMANDS: &[&[&str]] = &[
    &["cargo", "test"],
    &["cargo", "nextest"],
    &["cargo", "clippy"],
    &["cargo", "check"],
    &["pytest"],
    &["unittest"],
    &["npm", "test"],
    &["npm", "run", "test"],
    &["pnpm", "test"],
    &["yarn", "test"],
    &["bun", "test"],
    &["vitest"],
    &["jest"],
    &["mocha"],
    &["go", "test"],
    &["rspec"],
    &["make", "test"],
    &["mvn", "test"],
    &["gradle", "test"],
    &["dotnet", "test"],
    &["phpunit"],
    &["tox"],
    &["nox"],
];

/// Leading words that run the command after them.
const COMMAND_WRAPPERS: &[&[&str]] = &[
    &["bash", "-c"],
    &["bash", "-lc"],
    &["sh", "-c"],
    &["zsh", "-c"],
    &["zsh", "-lc"],
    &["env"],
    &["time"],
    &["npx"],
    &["uv", "run"],
    &["poetry", "run"],
    &["python", "-m"],
    &["python3", "-m"],
];

/// Interpreters whose first file argument is the script being run.
const SCRIPT_INTERPRETERS: &[&str] = &["python", "python3", "node", "sh", "bash", "ruby", "perl"];

/// Most recent post-edit checks listed under A1 Verification.
const MAX_LISTED_CHECKS: usize = 3;

/// A flattened 1-based step across a session's chronological turns.
#[derive(Debug, Clone, Copy)]
pub struct IndexedStep<'a> {
    pub index: usize,
    pub entry: &'a TurnEntry,
}

/// Flatten all entries across `turns` into 1-based global step indices.
#[must_use]
pub fn flatten_steps(turns: &[Turn]) -> Vec<IndexedStep<'_>> {
    turns
        .iter()
        .flat_map(|turn| turn.entries().iter())
        .enumerate()
        .map(|(idx, entry)| IndexedStep {
            index: idx + 1,
            entry,
        })
        .collect()
}

/// Deterministically extract CAFE(S) review evidence from a session's turns
/// per Estes et al. (arXiv:2611.40622).
///
/// Returns `Ok(None)` when there are no turns.
///
/// # Errors
///
/// Returns an error if a header value derived from the turns fails validation.
pub fn extract(
    turns: &[Turn],
    diff_paths: Option<&[String]>,
    turn_oid: Option<&str>,
) -> Result<Option<Evidence>> {
    let Some(first) = turns.first() else {
        return Ok(None);
    };
    let steps = flatten_steps(turns);
    let agent = turns.iter().rev().find_map(Turn::agent_name);
    let model = turns.iter().rev().find_map(Turn::model);
    let evidence = build_header(first, turn_oid, agent, model)?;

    let state = TrajectoryState::analyze(&steps, diff_paths);
    let non_fix = non_fix_files(&state);
    let claims_item = extract_claims(&steps, &state, !non_fix.is_empty(), diff_paths);

    let mut items = Vec::new();
    items.extend(extract_provenance(agent, model, &steps));
    items.extend(extract_context(&steps, &state));
    items.extend(extract_necessity(&steps, &state));
    items.extend(extract_rationale(&steps, &state));
    items.extend(extract_alternatives(&steps, &state));
    items.extend(extract_check_modified(&steps, &state));
    items.extend(extract_verification(&steps, &state));
    items.extend(extract_impact(&steps));
    items.extend(claims_item);
    items.extend(extract_scope(&steps, &state, &non_fix, diff_paths));

    Ok(Some(evidence.with_items(items)))
}

fn build_header(
    first: &Turn,
    turn_oid: Option<&str>,
    agent: Option<&str>,
    model: Option<&str>,
) -> Result<Evidence> {
    let mut evidence = Evidence::new(first.session_id().clone())
        .with_subject(format!("evidence: {}", first.subject()))?;
    if let Some(oid) = turn_oid {
        evidence = evidence.with_turn_oid(oid)?;
    }
    if let Some(agent_name) = agent {
        evidence = evidence.with_agent_name(agent_name)?;
    }
    if let Some(model_id) = model {
        evidence = evidence.with_model(model_id)?;
    }
    Ok(evidence)
}

struct TrajectoryState {
    first_edit_step: Option<usize>,
    last_edit_step: Option<usize>,
    last_code_edit_step: Option<usize>,
    edited_paths: HashSet<String>,
    created_paths: HashMap<String, usize>,
    agent_written_paths: HashSet<String>,
    check_steps: BTreeSet<usize>,
    diff_set: Option<HashSet<String>>,
}

impl TrajectoryState {
    fn analyze(steps: &[IndexedStep<'_>], diff_paths: Option<&[String]>) -> Self {
        let mut first_edit_step = None;
        let mut last_edit_step = None;
        let mut last_code_edit_step = None;
        let mut edited_paths = HashSet::new();
        let mut created_paths = HashMap::new();
        let mut agent_written_paths = HashSet::new();

        for step in steps {
            let TurnEntryKind::ToolCall(call) = &step.entry.kind else {
                continue;
            };
            if !is_mutation_kind(call.kind) {
                continue;
            }
            first_edit_step.get_or_insert(step.index);
            last_edit_step = Some(step.index);

            if let Some(target) = call.target.as_deref() {
                let norm = normalize_path(target);
                if !is_test_path(&norm) {
                    last_code_edit_step = Some(step.index);
                }
                if call.kind == ToolKind::Create {
                    created_paths.entry(norm.clone()).or_insert(step.index);
                }
                if matches!(call.kind, ToolKind::Create | ToolKind::Edit) {
                    agent_written_paths.insert(norm.clone());
                }
                if call.kind == ToolKind::Delete {
                    edited_paths.remove(&norm);
                } else {
                    edited_paths.insert(norm);
                }
            }
        }

        let check_steps = steps
            .iter()
            .filter_map(|step| match &step.entry.kind {
                TurnEntryKind::ToolCall(call)
                    if call.kind == ToolKind::Execute
                        && call
                            .target
                            .as_deref()
                            .is_some_and(|cmd| is_check_command(cmd, &agent_written_paths)) =>
                {
                    Some(step.index)
                }
                _ => None,
            })
            .collect();

        let diff_set = diff_paths.map(|paths| {
            paths
                .iter()
                .map(|p| normalize_path(p))
                .collect::<HashSet<_>>()
        });

        Self {
            first_edit_step,
            last_edit_step,
            last_code_edit_step,
            edited_paths,
            created_paths,
            agent_written_paths,
            check_steps,
            diff_set,
        }
    }

    fn is_check(&self, step: &IndexedStep<'_>) -> bool {
        self.check_steps.contains(&step.index)
    }

    fn is_changed(&self, path: &str) -> bool {
        let norm = normalize_path(path);
        match &self.diff_set {
            Some(diff) => diff.contains(&norm),
            None => self.edited_paths.contains(&norm),
        }
    }
}

fn extract_provenance(
    agent: Option<&str>,
    model: Option<&str>,
    steps: &[IndexedStep<'_>],
) -> Option<EvidenceItem> {
    let first_prompt = steps.iter().find_map(|step| match &step.entry.kind {
        TurnEntryKind::Prompt { text } if !text.trim().is_empty() => {
            Some((step.index, truncate(text, 80)))
        }
        _ => None,
    });

    let mut parts = Vec::new();
    if let Some(agent_name) = agent {
        parts.push(agent_name.to_string());
    }
    if let Some(model_id) = model {
        parts.push(model_id.to_string());
    }
    let mut citations = Vec::new();
    let mut quoted = Vec::new();
    if let Some((step_idx, prompt_summary)) = first_prompt {
        citations.push(StepRef::Step { step: step_idx });
        quoted.push(prompt_summary.clone());
        parts.push(format!("task \"{prompt_summary}\""));
    }

    if parts.is_empty() {
        return None;
    }

    Some(
        EvidenceItem::new(
            EvidenceNeed::Provenance,
            EpistemicSource::Observed,
            parts.join(" · "),
            citations,
        )
        .with_quoted(quoted),
    )
}

fn extract_context(steps: &[IndexedStep<'_>], state: &TrajectoryState) -> Option<EvidenceItem> {
    let scan = collect_reads_and_searches(steps, state);
    let (unopened, unopened_steps) = filter_unopened_hits(scan.search_hits, &scan.read_all, state);

    let mut clauses = Vec::new();
    let mut all_steps = Vec::new();
    let mut quoted = Vec::new();
    if !scan.read_unchanged.is_empty() {
        let listed = format_path_list(&scan.read_unchanged, 5);
        quoted.extend(scan.read_unchanged.iter().take(5).cloned());
        clauses.push(format!("Read unchanged {listed}"));
        all_steps.extend(scan.read_steps);
    }
    if !unopened.is_empty() {
        clauses.push(format!(
            "{} search hit(s) never opened ({})",
            unopened.len(),
            format_path_list(&unopened, 3)
        ));
        all_steps.extend(unopened_steps);
    }

    (!clauses.is_empty()).then(|| {
        EvidenceItem::new(
            EvidenceNeed::Context,
            EpistemicSource::Observed,
            clauses.join("; "),
            compact_steps(&all_steps),
        )
        .with_quoted(quoted)
    })
}

struct ContextScan {
    read_unchanged: BTreeSet<String>,
    read_steps: Vec<usize>,
    read_all: HashSet<String>,
    search_hits: Vec<(String, usize)>,
}

fn collect_reads_and_searches(steps: &[IndexedStep<'_>], state: &TrajectoryState) -> ContextScan {
    let mut read_unchanged = BTreeSet::new();
    let mut read_steps = Vec::new();
    let mut read_all = HashSet::new();
    let mut search_hits = Vec::new();

    for step in steps {
        let TurnEntryKind::ToolCall(call) = &step.entry.kind else {
            continue;
        };
        if call.kind == ToolKind::Read
            && let Some(target) = call.target.as_deref()
        {
            let norm = normalize_path(target);
            read_all.insert(norm.clone());
            if !state.is_changed(&norm) {
                read_unchanged.insert(norm);
                read_steps.push(step.index);
            }
        } else if call.kind == ToolKind::Search
            && let Some(summary) = call.summary.as_deref()
        {
            search_hits.extend(
                parse_search_paths(summary)
                    .into_iter()
                    .map(|h| (h, step.index)),
            );
        }
    }

    ContextScan {
        read_unchanged,
        read_steps,
        read_all,
        search_hits,
    }
}

fn filter_unopened_hits(
    search_hits: Vec<(String, usize)>,
    read_all: &HashSet<String>,
    state: &TrajectoryState,
) -> (BTreeSet<String>, Vec<usize>) {
    let mut unopened = BTreeSet::new();
    let mut unopened_steps = Vec::new();
    for (hit, step_idx) in search_hits {
        if !read_all.contains(&hit) && !state.is_changed(&hit) {
            unopened.insert(hit);
            unopened_steps.push(step_idx);
        }
    }
    (unopened, unopened_steps)
}

fn extract_necessity(steps: &[IndexedStep<'_>], state: &TrajectoryState) -> Option<EvidenceItem> {
    let first_edit = state.first_edit_step?;
    let failure = steps
        .iter()
        .take_while(|step| step.index < first_edit)
        .find_map(|step| match &step.entry.kind {
            TurnEntryKind::ToolCall(call)
                if call.kind == ToolKind::Execute && is_failed_call(call) =>
            {
                Some((step.index, call))
            }
            _ => None,
        })?;

    let (step_idx, call) = failure;
    let cmd = call.target.as_deref().unwrap_or("command");
    let detail = call
        .summary
        .as_deref()
        .map(|s| format!(": {}", truncate(s, 80)))
        .unwrap_or_default();
    let code = call
        .exit_code
        .map(|c| format!(" (exit {c})"))
        .unwrap_or_default();

    Some(
        EvidenceItem::new(
            EvidenceNeed::Necessity,
            EpistemicSource::Observed,
            format!(
                "Failure reproduced before edit: `{}`{code}{detail}",
                truncate(cmd, 60)
            ),
            vec![StepRef::Step { step: step_idx }],
        )
        .with_quoted([cmd.to_string()]),
    )
}

fn extract_rationale(steps: &[IndexedStep<'_>], state: &TrajectoryState) -> Vec<EvidenceItem> {
    let mut items = Vec::new();
    let mut seen_thoughts = HashSet::new();

    for (pos, step) in steps.iter().enumerate() {
        let TurnEntryKind::ToolCall(call) = &step.entry.kind else {
            continue;
        };
        if !matches!(call.kind, ToolKind::Edit | ToolKind::Create) {
            continue;
        }
        let Some(target) = call.target.as_deref() else {
            continue;
        };
        if !state.is_changed(target) {
            continue;
        }

        // Find the most recent Thought before this edit, stopping at the previous prompt.
        let thought = steps[..pos]
            .iter()
            .rev()
            .take_while(|prev| !matches!(prev.entry.kind, TurnEntryKind::Prompt { .. }))
            .find_map(|prev| match &prev.entry.kind {
                TurnEntryKind::Thought { text } if !text.trim().is_empty() => {
                    Some((prev.index, truncate(text, 100)))
                }
                _ => None,
            });

        if let Some((thought_step, summary)) = thought
            && seen_thoughts.insert(thought_step)
        {
            items.push(
                EvidenceItem::new(
                    EvidenceNeed::Rationale,
                    EpistemicSource::AgentExplanation,
                    summary.clone(),
                    compact_steps(&[thought_step, step.index]),
                )
                .with_quoted([summary]),
            );
        }
    }

    items.truncate(3);
    items
}

#[derive(Default)]
struct AlternativesTracker {
    alt_steps: Vec<usize>,
    notes: Vec<String>,
    quoted: Vec<String>,
    edits_by_path: HashMap<String, Vec<usize>>,
    created_paths: HashSet<String>,
    failed_checks_since_edit: HashSet<String>,
}

impl AlternativesTracker {
    fn observe(&mut self, step_idx: usize, call: &ToolCall, is_check: bool) {
        match call.kind {
            ToolKind::Revert => {
                let target = call.target.as_deref().unwrap_or("changes");
                self.notes.push(format!("Reverted `{target}`"));
                self.alt_steps.push(step_idx);
                if let Some(t) = &call.target {
                    self.quoted.push(t.clone());
                }
            }
            ToolKind::Execute => self.observe_execute(step_idx, call, is_check),
            ToolKind::Create => self.observe_create(step_idx, call),
            ToolKind::Edit => self.observe_edit(step_idx, call),
            ToolKind::Delete => self.observe_delete(step_idx, call),
            _ => {}
        }
    }

    fn observe_execute(&mut self, step_idx: usize, call: &ToolCall, is_check: bool) {
        let Some(cmd) = call.target.as_deref() else {
            return;
        };
        if is_revert_command(cmd) {
            self.notes
                .push(format!("Ran revert `{}`", truncate(cmd, 50)));
            self.alt_steps.push(step_idx);
            self.quoted.push(cmd.to_string());
        } else if is_failed_call(call) && is_check {
            self.failed_checks_since_edit
                .extend(self.edits_by_path.keys().cloned());
        }
    }

    fn observe_create(&mut self, step_idx: usize, call: &ToolCall) {
        if let Some(target) = call.target.as_deref() {
            let norm = normalize_path(target);
            self.created_paths.insert(norm.clone());
            self.edits_by_path.entry(norm).or_default().push(step_idx);
        }
    }

    fn observe_edit(&mut self, step_idx: usize, call: &ToolCall) {
        let Some(target) = call.target.as_deref() else {
            return;
        };
        let norm = normalize_path(target);
        if self.failed_checks_since_edit.remove(&norm)
            && let Some(prev) = self
                .edits_by_path
                .get(&norm)
                .and_then(|v| v.last().copied())
        {
            self.notes
                .push(format!("Revised `{norm}` after failed check"));
            self.alt_steps.extend([prev, step_idx]);
            self.quoted.push(norm.clone());
        }
        self.edits_by_path.entry(norm).or_default().push(step_idx);
    }

    fn observe_delete(&mut self, step_idx: usize, call: &ToolCall) {
        if let Some(target) = call.target.as_deref() {
            let norm = normalize_path(target);
            if self.created_paths.remove(&norm) {
                self.notes.push(format!("Discarded `{norm}`"));
                self.alt_steps.push(step_idx);
                self.quoted.push(norm);
            }
        }
    }
}

fn extract_alternatives(
    steps: &[IndexedStep<'_>],
    state: &TrajectoryState,
) -> Option<EvidenceItem> {
    let mut tracker = AlternativesTracker::default();
    for step in steps {
        if let TurnEntryKind::ToolCall(call) = &step.entry.kind {
            tracker.observe(step.index, call, state.is_check(step));
        }
    }

    if tracker.notes.is_empty() {
        return None;
    }

    tracker.notes.dedup();
    tracker.notes.truncate(3);
    Some(
        EvidenceItem::new(
            EvidenceNeed::Alternatives,
            EpistemicSource::Observed,
            tracker.notes.join("; "),
            compact_steps(&tracker.alt_steps),
        )
        .with_quoted(tracker.quoted),
    )
}

fn extract_check_modified(
    steps: &[IndexedStep<'_>],
    state: &TrajectoryState,
) -> Option<EvidenceItem> {
    let first_check = *state.check_steps.first()?;
    let last_check = *state.check_steps.last()?;
    if first_check == last_check {
        return None;
    }
    let mut modified_paths = BTreeSet::new();
    let mut edit_steps = Vec::new();

    for step in steps {
        if step.index <= first_check || step.index >= last_check {
            continue;
        }
        let TurnEntryKind::ToolCall(call) = &step.entry.kind else {
            continue;
        };
        if !matches!(call.kind, ToolKind::Edit | ToolKind::Create) {
            continue;
        }
        let Some(target) = call.target.as_deref() else {
            continue;
        };
        let norm = normalize_path(target);
        if is_test_path(&norm) || state.created_paths.contains_key(&norm) {
            modified_paths.insert(norm);
            edit_steps.push(step.index);
        }
    }

    if modified_paths.is_empty() {
        return None;
    }

    let listed = format_path_list(&modified_paths, 4);
    Some(
        EvidenceItem::new(
            EvidenceNeed::CheckModified,
            EpistemicSource::Observed,
            format!("Agent edited check/test {listed} between check runs"),
            compact_steps(&edit_steps),
        )
        .with_quoted(modified_paths.into_iter().take(4)),
    )
}

fn extract_verification(
    steps: &[IndexedStep<'_>],
    state: &TrajectoryState,
) -> Option<EvidenceItem> {
    let threshold = state.last_code_edit_step.or(state.last_edit_step);
    let post_checks: Vec<(usize, &ToolCall)> = steps
        .iter()
        .filter(|step| threshold.is_none_or(|t| step.index > t) && state.is_check(step))
        .filter_map(|step| match &step.entry.kind {
            TurnEntryKind::ToolCall(call) => Some((step.index, call)),
            _ => None,
        })
        .collect();

    if post_checks.is_empty() {
        let edit_step = state.last_edit_step?;
        return Some(EvidenceItem::new(
            EvidenceNeed::Verification,
            EpistemicSource::Observed,
            "No check or test run observed after the last edit",
            vec![StepRef::Step { step: edit_step }],
        ));
    }

    let mut summaries = Vec::new();
    let mut citations = Vec::new();
    let mut quoted = Vec::new();

    let earlier = post_checks.len().saturating_sub(MAX_LISTED_CHECKS);
    for &(step_idx, call) in &post_checks[earlier..] {
        let cmd = call.target.as_deref().unwrap_or("check");
        let origin = classify_check_origin(cmd, &state.agent_written_paths);
        let outcome = match (check_outcome(call), call.exit_code) {
            (CheckOutcome::Failed, Some(code)) => format!("failed (exit {code})"),
            (CheckOutcome::Failed, None) => "failed".to_string(),
            (CheckOutcome::Passed, Some(code)) => format!("passed (exit {code})"),
            (CheckOutcome::Passed, None) => "passed".to_string(),
            (CheckOutcome::Unobserved, _) => "result not observed".to_string(),
        };
        summaries.push(format!("{origin} `{}` {outcome}", truncate(cmd, 48)));
        citations.push(step_idx);
        quoted.push(cmd.to_string());
    }
    if earlier > 0 {
        summaries.push(format!("(+{earlier} earlier)"));
    }

    Some(
        EvidenceItem::new(
            EvidenceNeed::Verification,
            EpistemicSource::Observed,
            summaries.join("; "),
            compact_steps(&citations),
        )
        .with_quoted(quoted),
    )
}

fn extract_impact(steps: &[IndexedStep<'_>]) -> Option<EvidenceItem> {
    let mut search_steps = Vec::new();
    let mut matched_paths = HashSet::new();
    let mut opened_paths = HashSet::new();

    for step in steps {
        let TurnEntryKind::ToolCall(call) = &step.entry.kind else {
            continue;
        };
        match call.kind {
            ToolKind::Search => {
                search_steps.push(step.index);
                if let Some(summary) = call.summary.as_deref() {
                    for path in parse_search_paths(summary) {
                        matched_paths.insert(path);
                    }
                }
            }
            ToolKind::Read => {
                if let Some(target) = call.target.as_deref() {
                    opened_paths.insert(normalize_path(target));
                }
            }
            _ => {}
        }
    }

    if search_steps.is_empty() {
        return None;
    }
    let opened_hits = matched_paths
        .iter()
        .filter(|path| opened_paths.contains(*path))
        .count();
    let text = if matched_paths.is_empty() {
        format!("Ran {} reference search(es)", search_steps.len())
    } else {
        format!(
            "Searched references ({} hit(s), opened {opened_hits})",
            matched_paths.len()
        )
    };

    Some(EvidenceItem::new(
        EvidenceNeed::Impact,
        EpistemicSource::Observed,
        text,
        compact_steps(&search_steps),
    ))
}

/// Scratch, repro, and note files the agent created that are part of the
/// change, with the step that created each.
fn non_fix_files(state: &TrajectoryState) -> BTreeMap<String, usize> {
    state
        .created_paths
        .iter()
        .filter(|(path, _)| is_scratch_or_non_fix_path(path) && state.is_changed(path))
        .map(|(path, step)| (path.clone(), *step))
        .collect()
}

fn extract_scope(
    steps: &[IndexedStep<'_>],
    state: &TrajectoryState,
    non_fix: &BTreeMap<String, usize>,
    diff_paths: Option<&[String]>,
) -> Option<EvidenceItem> {
    let mut parts = Vec::new();
    let mut citations: Vec<usize> = non_fix.values().copied().collect();
    if !non_fix.is_empty() {
        let paths: BTreeSet<String> = non_fix.keys().cloned().collect();
        parts.push(format!(
            "Patch mixes fix with non-fix file(s): {}",
            format_path_list(&paths, 4)
        ));
    }

    let cycle_checks = disjoint_cycle_checks(steps, state);
    if cycle_checks.len() >= 2 {
        parts.push(format!(
            "Contains {} edit-verify cycles on disjoint files (check splittability)",
            cycle_checks.len()
        ));
        citations.extend(cycle_checks);
    }

    if parts.is_empty() {
        return None;
    }

    let mut refs = compact_steps(&citations);
    if !non_fix.is_empty() && diff_paths.is_some() {
        refs.push(StepRef::Diff);
    }
    Some(
        EvidenceItem::new(
            EvidenceNeed::Scope,
            EpistemicSource::Observed,
            parts.join("; "),
            refs,
        )
        .with_quoted(non_fix.keys().cloned()),
    )
}

fn extract_claims(
    steps: &[IndexedStep<'_>],
    state: &TrajectoryState,
    has_non_fix_files: bool,
    diff_paths: Option<&[String]>,
) -> Option<EvidenceItem> {
    let (response_step, response_text) =
        steps.iter().rev().find_map(|step| match &step.entry.kind {
            TurnEntryKind::Response { text } if !text.trim().is_empty() => {
                Some((step.index, text.as_str()))
            }
            _ => None,
        })?;

    let lower = response_text.to_ascii_lowercase();
    let mut findings = Vec::new();
    let mut citations = vec![response_step];
    let mut quoted = Vec::new();

    if claims_tests_pass(&lower) {
        let last_check = steps
            .iter()
            .rev()
            .filter(|s| state.last_code_edit_step.is_none_or(|t| s.index > t) && state.is_check(s))
            .find_map(|s| match &s.entry.kind {
                TurnEntryKind::ToolCall(call) => Some((s.index, call)),
                _ => None,
            });

        let finding = match last_check.map(|(step, call)| (step, check_outcome(call))) {
            Some((step, outcome)) => {
                citations.push(step);
                match outcome {
                    CheckOutcome::Passed => "\"Tests pass\" supported",
                    CheckOutcome::Failed => {
                        "\"Tests pass\" NOT supported (last post-edit check failed)"
                    }
                    CheckOutcome::Unobserved => {
                        "\"Tests pass\" NOT supported (last post-edit check result not observed)"
                    }
                }
            }
            None => "\"Tests pass\" NOT supported (no post-edit check recorded)",
        };
        findings.push(finding.to_string());
    }

    if claims_focused_fix(&lower) && has_non_fix_files {
        findings.push("\"Focused fix\" not supported (see N7)".to_string());
    }

    if let Some(diff) = diff_paths {
        let diff_set: HashSet<String> = diff.iter().map(|p| normalize_path(p)).collect();
        let phantom: Vec<String> = extract_backticked_paths(response_text)
            .into_iter()
            .filter(|path| !diff_set.contains(path) && !state.edited_paths.contains(path))
            .take(3)
            .collect();
        if !phantom.is_empty() {
            findings.push(format!(
                "Response mentions path(s) absent from diff: {}",
                phantom.join(", ")
            ));
            quoted.extend(phantom);
        }
    }

    if findings.is_empty() {
        return None;
    }

    Some(
        EvidenceItem::new(
            EvidenceNeed::Claims,
            EpistemicSource::ClaimedVsObserved,
            findings.join("; "),
            compact_steps(&citations),
        )
        .with_quoted(quoted),
    )
}

/// Collapse sorted/unsorted step numbers into deduplicated single steps and
/// inclusive ranges (e.g. `[3, 4, 5, 9]` -> `[3-5, 9]`).
#[must_use]
pub fn compact_steps(indices: &[usize]) -> Vec<StepRef> {
    let unique: BTreeSet<usize> = indices.iter().copied().filter(|&i| i > 0).collect();
    let mut out = Vec::new();
    let mut iter = unique.into_iter();
    let Some(mut start) = iter.next() else {
        return out;
    };
    let mut end = start;
    for step in iter {
        if step == end + 1 {
            end = step;
        } else {
            out.push(make_step_ref(start, end));
            start = step;
            end = step;
        }
    }
    out.push(make_step_ref(start, end));
    out
}

fn make_step_ref(start: usize, end: usize) -> StepRef {
    if start == end {
        StepRef::Step { step: start }
    } else {
        StepRef::Range { start, end }
    }
}

fn is_mutation_kind(kind: ToolKind) -> bool {
    matches!(
        kind,
        ToolKind::Edit | ToolKind::Create | ToolKind::Delete | ToolKind::Move
    )
}

fn is_failed_call(call: &ToolCall) -> bool {
    call.status == Some(ToolStatus::Error) || call.exit_code.is_some_and(|code| code != 0)
}

enum CheckOutcome {
    Passed,
    Failed,
    Unobserved,
}

/// A command still running, backgrounded, or without a result carries neither
/// an exit code nor a status, so it neither passed nor failed.
fn check_outcome(call: &ToolCall) -> CheckOutcome {
    if is_failed_call(call) {
        CheckOutcome::Failed
    } else if call.exit_code == Some(0) || call.status == Some(ToolStatus::Ok) {
        CheckOutcome::Passed
    } else {
        CheckOutcome::Unobserved
    }
}

/// A test runner or linter, or a script that is a test file or that the agent
/// wrote itself, anywhere in a shell line.
fn is_check_command(cmd: &str, agent_written: &HashSet<String>) -> bool {
    command_segments(cmd).any(|words| {
        CHECK_COMMANDS
            .iter()
            .any(|pattern| words.starts_with(pattern))
            || executed_script(&words).is_some_and(|script| {
                let path = normalize_path(script);
                is_test_path(&path) || agent_written.contains(&path)
            })
    })
}

fn classify_check_origin(cmd: &str, agent_written: &HashSet<String>) -> &'static str {
    let agent_wrote = |token: &str| agent_written.contains(&normalize_path(token));
    let segments: Vec<Vec<&str>> = command_segments(cmd).collect();
    if segments
        .iter()
        .filter_map(|words| executed_script(words))
        .any(agent_wrote)
    {
        "Agent-written script"
    } else if segments.iter().flatten().any(|token| agent_wrote(token)) {
        "Agent-written check"
    } else {
        "Project check"
    }
}

/// The words of each command in a shell line (split on `;`, `|`, `&`, and
/// newlines), without leading variable assignments and wrappers such as
/// `bash -lc` or `npx`.
fn command_segments(cmd: &str) -> impl Iterator<Item = Vec<&str>> {
    cmd.split(['\n', ';', '|', '&']).map(|segment| {
        let tokens: Vec<&str> = segment
            .split_whitespace()
            .map(|token| token.trim_matches(|c| matches!(c, '"' | '\'' | '(' | ')')))
            // NOTE: drops rustup toolchain selectors like `cargo +nightly test`.
            .filter(|token| !token.is_empty() && !token.starts_with('+'))
            .collect();
        let mut words = tokens.as_slice();
        loop {
            if let Some((first, rest)) = words.split_first()
                && first.contains('=')
            {
                words = rest;
            } else if let Some(wrapper) = COMMAND_WRAPPERS.iter().find(|w| words.starts_with(w)) {
                words = &words[wrapper.len()..];
            } else {
                break;
            }
        }
        words.to_vec()
    })
}

fn executed_script<'a>(words: &[&'a str]) -> Option<&'a str> {
    let (&first, rest) = words.split_first()?;
    if first.starts_with("./") {
        return Some(first);
    }
    if !SCRIPT_INTERPRETERS.contains(&first) {
        return None;
    }
    rest.iter()
        .copied()
        .find(|token| !token.starts_with('-') && looks_like_file_path(token))
}

fn is_revert_command(cmd: &str) -> bool {
    let lower = cmd.to_ascii_lowercase();
    lower.contains("git checkout --")
        || lower.contains("git restore ")
        || lower.contains("git reset --hard")
        || lower.contains("git stash")
}

fn is_test_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let (dirs, file_name) = lower.rsplit_once('/').unwrap_or(("", &lower));
    let stem = file_name.split('.').next().unwrap_or(file_name);
    dirs.split('/')
        .any(|dir| matches!(dir, "test" | "tests" | "__tests__" | "spec"))
        || stem.starts_with("test_")
        || stem.ends_with("_test")
        || stem.starts_with("repro")
        || file_name.contains(".test.")
        || file_name.contains(".spec.")
}

fn is_scratch_or_non_fix_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let file_name = lower.rsplit('/').next().unwrap_or(&lower);
    file_name.starts_with("repro")
        || file_name.starts_with("scratch")
        || file_name.starts_with("tmp")
        || file_name.starts_with("temp_")
        || file_name.starts_with("debug_")
        || file_name.starts_with("notes")
        || file_name == "todo.md"
        || file_name == "plan.md"
}

/// The closing check step of each edit-verify cycle whose edited files share
/// nothing with earlier cycles. Re-editing the same files after a failed check
/// is iteration on one change, not a second change.
fn disjoint_cycle_checks(steps: &[IndexedStep<'_>], state: &TrajectoryState) -> Vec<usize> {
    let mut checks = Vec::new();
    let mut seen = HashSet::new();
    let mut cycle = HashSet::new();
    for step in steps {
        let TurnEntryKind::ToolCall(call) = &step.entry.kind else {
            continue;
        };
        if is_mutation_kind(call.kind) {
            cycle.extend(call.target.as_deref().map(normalize_path));
        } else if state.is_check(step) && !cycle.is_empty() {
            if cycle.is_disjoint(&seen) {
                checks.push(step.index);
            }
            seen.extend(cycle.drain());
        }
    }
    checks
}

fn claims_tests_pass(lower_response: &str) -> bool {
    const PHRASES: &[&str] = &[
        "tests pass",
        "test pass",
        "tests passed",
        "all tests pass",
        "all checks pass",
        "checks pass",
        "test suite passes",
        "test suite passed",
    ];
    PHRASES.iter().any(|phrase| lower_response.contains(phrase))
}

fn claims_focused_fix(lower_response: &str) -> bool {
    const PHRASES: &[&str] = &[
        "focused fix",
        "minimal fix",
        "minimal change",
        "only changed",
        "only modified",
        "scoped fix",
    ];
    PHRASES.iter().any(|phrase| lower_response.contains(phrase))
}

fn parse_search_paths(summary: &str) -> Vec<String> {
    summary
        .lines()
        .filter_map(|line| {
            let candidate = line.split(':').next()?.trim();
            looks_like_file_path(candidate).then(|| normalize_path(candidate))
        })
        .collect()
}

fn extract_backticked_paths(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some((_, after_open)) = rest.split_once('`') {
        let Some((inside, after_close)) = after_open.split_once('`') else {
            break;
        };
        if !inside.contains(char::is_whitespace) && looks_like_file_path(inside) {
            out.push(normalize_path(inside));
        }
        rest = after_close;
    }
    out
}

fn looks_like_file_path(token: &str) -> bool {
    if token.is_empty() || token.starts_with("http://") || token.starts_with("https://") {
        return false;
    }
    let Some((_, ext)) = token.rsplit_once('.') else {
        return false;
    };
    !ext.is_empty()
        && ext.len() <= 6
        && ext.chars().all(|c| c.is_ascii_alphanumeric())
        && token
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | '+'))
}

pub(crate) fn normalize_path(path: &str) -> String {
    path.trim().trim_start_matches("./").replace('\\', "/")
}

fn format_path_list(paths: &BTreeSet<String>, limit: usize) -> String {
    let shown: Vec<&str> = paths.iter().take(limit).map(String::as_str).collect();
    if paths.len() > limit {
        format!("{} (+{} more)", shown.join(", "), paths.len() - limit)
    } else {
        shown.join(", ")
    }
}

fn truncate(text: &str, max_chars: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    let cut = collapsed
        .char_indices()
        .nth(max_chars)
        .map_or(collapsed.len(), |(idx, _)| idx);
    format!("{}...", &collapsed[..cut])
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, clippy::cognitive_complexity)]
mod tests {
    use concats_message::SessionId;

    use super::*;

    fn sid() -> SessionId {
        "session-a".parse().unwrap()
    }

    #[test]
    fn figure_one_ec2_metadata_scenario_extracts_all_needs() {
        let turn = Turn::new(sid())
            .with_subject("handle 404 metadata")
            .unwrap()
            .with_agent_name("Claude")
            .unwrap()
            .with_model("claude-opus-4-6")
            .unwrap()
            .with_entry(TurnEntry::prompt_now(
                "Make 404 return None for optional metadata",
            ))
            .with_entry(TurnEntry::tool_call_now(
                ToolCall::new(ToolKind::Read)
                    .with_target("README.md")
                    .with_status(ToolStatus::Ok),
            ))
            .with_entry(TurnEntry::tool_call_now(
                ToolCall::new(ToolKind::Read)
                    .with_target("tests/test_meta.py")
                    .with_status(ToolStatus::Ok),
            ))
            .with_entry(TurnEntry::tool_call_now(
                ToolCall::new(ToolKind::Search)
                    .with_target("get_metadata")
                    .with_summary("src/meta.py:10\nsrc/caller.py:22"),
            ))
            .with_entry(TurnEntry::tool_call_now(
                ToolCall::new(ToolKind::Execute)
                    .with_target("pytest tests/test_meta.py")
                    .with_exit_code(1)
                    .with_status(ToolStatus::Error)
                    .with_summary("mocked 404 raised HTTPError"),
            ))
            .with_entry(TurnEntry::thought_now(
                "Follow the optional-metadata pattern to return None on 404",
            ))
            .with_entry(TurnEntry::tool_call_now(
                ToolCall::new(ToolKind::Edit)
                    .with_target("src/meta.py")
                    .with_status(ToolStatus::Ok),
            ))
            .with_entry(TurnEntry::tool_call_now(
                ToolCall::new(ToolKind::Create)
                    .with_target("repro_404.py")
                    .with_status(ToolStatus::Ok),
            ))
            .with_entry(TurnEntry::tool_call_now(
                ToolCall::new(ToolKind::Execute)
                    .with_target("python3 repro_404.py")
                    .with_exit_code(1)
                    .with_status(ToolStatus::Error),
            ))
            .with_entry(TurnEntry::tool_call_now(
                ToolCall::new(ToolKind::Edit)
                    .with_target("repro_404.py")
                    .with_status(ToolStatus::Ok),
            ))
            .with_entry(TurnEntry::tool_call_now(
                ToolCall::new(ToolKind::Execute)
                    .with_target("pytest")
                    .with_exit_code(0)
                    .with_status(ToolStatus::Ok),
            ))
            .with_entry(TurnEntry::tool_call_now(
                ToolCall::new(ToolKind::Execute)
                    .with_target("python3 repro_404.py")
                    .with_exit_code(0)
                    .with_status(ToolStatus::Ok),
            ))
            .with_entry(TurnEntry::response_now(
                "All tests pass and this is a focused fix for 404 metadata.",
            ));

        let diff = vec!["src/meta.py".to_string(), "repro_404.py".to_string()];
        let evidence = extract(&[turn], Some(&diff), Some("abc1234"))
            .unwrap()
            .unwrap();
        let rendered = evidence.to_string();

        assert!(rendered.contains("A4 Provenance:"));
        assert!(rendered.contains("N4 Context:"));
        assert!(rendered.contains("README.md"));
        assert!(rendered.contains("N5 Necessity:"));
        assert!(rendered.contains("N2, N3 Rationale:"));
        assert!(rendered.contains("(agent's explanation)"));
        assert!(rendered.contains("A1 Check modified:"));
        assert!(rendered.contains("repro_404.py"));
        assert!(rendered.contains("Project check `pytest` passed (exit 0)"));
        assert!(rendered.contains("Agent-written script `python3 repro_404.py` passed (exit 0)"));
        assert!(rendered.contains("A2 Impact:"));
        assert!(rendered.contains("\"Tests pass\" supported"));
        assert!(rendered.contains("\"Focused fix\" not supported"));
        assert!(rendered.contains("N7 Scope:"));
    }

    #[test]
    fn flags_unsupported_test_pass_claim_and_unverified_edits() {
        let turn = Turn::new(sid())
            .with_entry(TurnEntry::prompt_now("fix bug"))
            .with_entry(TurnEntry::tool_call_now(
                ToolCall::new(ToolKind::Edit).with_target("src/lib.rs"),
            ))
            .with_entry(TurnEntry::response_now("Done, all tests pass!"));

        let evidence = extract(&[turn], None, None).unwrap().unwrap();
        let rendered = evidence.to_string();

        assert!(rendered.contains("No check or test run observed after the last edit"));
        assert!(rendered.contains("\"Tests pass\" NOT supported"));
    }

    #[test]
    fn detects_alternatives_from_revert_and_retry_cycles() {
        let turn = Turn::new(sid())
            .with_entry(TurnEntry::prompt_now("fix parser"))
            .with_entry(TurnEntry::tool_call_now(
                ToolCall::new(ToolKind::Edit).with_target("src/parser.rs"),
            ))
            .with_entry(TurnEntry::tool_call_now(
                ToolCall::new(ToolKind::Execute)
                    .with_target("cargo test")
                    .with_exit_code(1)
                    .with_status(ToolStatus::Error),
            ))
            .with_entry(TurnEntry::tool_call_now(
                ToolCall::new(ToolKind::Edit).with_target("src/parser.rs"),
            ))
            .with_entry(TurnEntry::tool_call_now(
                ToolCall::new(ToolKind::Execute)
                    .with_target("cargo test")
                    .with_exit_code(0)
                    .with_status(ToolStatus::Ok),
            ));

        let evidence = extract(&[turn], None, None).unwrap().unwrap();
        assert!(evidence.to_string().contains("N1 Alternatives:"));
    }

    fn exec(cmd: &str, exit_code: i32) -> TurnEntry {
        let status = if exit_code == 0 {
            ToolStatus::Ok
        } else {
            ToolStatus::Error
        };
        TurnEntry::tool_call_now(
            ToolCall::new(ToolKind::Execute)
                .with_target(cmd)
                .with_exit_code(exit_code)
                .with_status(status),
        )
    }

    fn edit(path: &str) -> TurnEntry {
        TurnEntry::tool_call_now(ToolCall::new(ToolKind::Edit).with_target(path))
    }

    #[test]
    fn iterating_on_one_file_is_not_a_scope_issue() {
        let turn = Turn::new(sid())
            .with_entry(TurnEntry::prompt_now("fix parser"))
            .with_entry(edit("src/parser.rs"))
            .with_entry(exec("cargo test", 1))
            .with_entry(edit("src/parser.rs"))
            .with_entry(exec("cargo test", 0))
            .with_entry(TurnEntry::response_now("Minimal fix; all tests pass."));

        let rendered = extract(&[turn], None, None).unwrap().unwrap().to_string();

        assert!(!rendered.contains("N7 Scope"), "{rendered}");
        assert!(
            !rendered.contains("\"Focused fix\" not supported"),
            "{rendered}"
        );
        assert!(rendered.contains("\"Tests pass\" supported"), "{rendered}");
    }

    #[test]
    fn disjoint_edit_verify_cycles_cite_their_checks() {
        let turn = Turn::new(sid())
            .with_entry(TurnEntry::prompt_now("fix both"))
            .with_entry(edit("src/a.rs"))
            .with_entry(exec("cargo test", 0))
            .with_entry(edit("src/b.rs"))
            .with_entry(exec("cargo test", 0));

        let evidence = extract(&[turn], None, None).unwrap().unwrap();
        let scope = evidence
            .items()
            .iter()
            .find(|item| item.need == EvidenceNeed::Scope)
            .unwrap();

        assert!(
            scope
                .text
                .contains("2 edit-verify cycles on disjoint files")
        );
        assert_eq!(
            scope.citations,
            vec![StepRef::Step { step: 3 }, StepRef::Step { step: 5 }]
        );
    }

    #[test]
    fn recognises_checks_by_leading_command_words() {
        let none = HashSet::new();
        for cmd in [
            "cargo test",
            "cd crates/core && cargo +nightly test -p concats-core",
            "bash -lc 'cargo test'",
            "RUST_LOG=debug cargo nextest run",
            "python -m pytest tests",
            "npx jest src",
            "python3 tests/check_meta.py",
            "./repro.sh",
        ] {
            assert!(is_check_command(cmd, &none), "{cmd}");
        }
        for cmd in [
            "cat docs/detox.md",
            "grep -rn pytest .",
            "rg \"cargo test\" docs",
            "./configure",
            "python setup.py install",
            "node scripts/build.js",
        ] {
            assert!(!is_check_command(cmd, &none), "{cmd}");
        }
        let written = HashSet::from(["scripts/verify.py".to_string()]);
        assert!(is_check_command("python3 scripts/verify.py", &written));
    }

    #[test]
    fn test_paths_match_whole_name_parts() {
        for path in [
            "tests/meta.py",
            "src/__tests__/a.ts",
            "test_meta.py",
            "pkg/meta_test.go",
            "src/a.test.ts",
            "repro_404.py",
        ] {
            assert!(is_test_path(path), "{path}");
        }
        for path in [
            "src/latest_build.rs",
            "src/contest_entry.py",
            "attestation.rs",
        ] {
            assert!(!is_test_path(path), "{path}");
        }
    }

    #[test]
    fn verification_lists_recent_checks_and_unobserved_results() {
        let turn = Turn::new(sid())
            .with_entry(TurnEntry::prompt_now("fix"))
            .with_entry(edit("src/lib.rs"))
            .with_entry(exec("cargo test", 1))
            .with_entry(exec("cargo test", 1))
            .with_entry(exec("cargo test", 0))
            .with_entry(exec("cargo clippy", 0))
            .with_entry(TurnEntry::tool_call_now(
                ToolCall::new(ToolKind::Execute).with_target("cargo test --release"),
            ))
            .with_entry(TurnEntry::response_now("All tests pass."));

        let rendered = extract(&[turn], None, None).unwrap().unwrap().to_string();

        assert!(
            rendered.contains("`cargo test --release` result not observed; (+2 earlier) [5-7]"),
            "{rendered}"
        );
        assert!(
            rendered.contains(
                "\"Tests pass\" NOT supported (last post-edit check result not observed)"
            ),
            "{rendered}"
        );
    }
}

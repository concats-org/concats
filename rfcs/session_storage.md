# Agent Session and Evidence Storage

This RFC defines how Concats records interactive agent sessions and extracted
CAFE(S) code-review evidence in Git using two parallel, independently pushable
histories: step-indexed transcripts and redacted review evidence.

## Motivation

We want to preserve more than a final branch narrative. A recorded session
should keep the prompts, reasoning, tool calls, and responses that led to the
result, while also producing concise, traceable review evidence organized around
reviewer information needs (Estes et al., arXiv:2611.40622).

The storage model keeps branch history untouched and keeps raw transcripts
separable from redacted review evidence:

- Concats never writes commits onto the user's branch or stages files for them.
- Pushing `refs/agent/evidence/<session-id>` transfers only redacted review
  evidence and the branch commits it anchors to — never the full transcript.
  Evidence does quote short, redacted excerpts of the transcript (prompt,
  reasoning, commands and their output).
- Pushing `refs/agent/sessions/<session-id>` transfers the full trajectory
  independently.

## Data Model

A recorded session consists of:

- a session identifier (`<session-id>`)
- a session ref under `refs/agent/sessions/<session-id>` holding zero or more
  turn commits
- an evidence ref under `refs/agent/evidence/<session-id>` holding zero or more
  cumulative evidence commits

A turn commit contains:

- an empty tree
- a structured step-indexed trajectory payload stored in the commit message
- one or two parents connecting the turn to prior session history and to
  ordinary branch history

An evidence commit contains:

- an empty tree
- a human-readable, PR-pasteable CAFE(S) review summary in the commit message
  with `[step]` citations and `Session:` / `Turn:` trailers
- one or two parents connecting the evidence commit to prior evidence commits
  and to ordinary branch history — **never** to turn commits

Worktree snapshots (`refs/agent/snapshots/*`) are no longer written.

## Ref Namespace

```text
refs/agent/sessions/<session-id>   # full step-indexed transcript / trajectory
refs/agent/evidence/<session-id>   # redacted, verified CAFE(S) review evidence
```

## Turn Commit Format

```text
{summary}

<prompt>{...}</prompt>
<thought>{...}</thought>
<tool kind="{kind}" [name="..."] [target="..."] [exit="..."] [status="..."]>[summary]</tool>
<response>{...}</response>

Session: {session-id}
[Agent: {agent-name}]
[Model: {model-id}]
```

Requirements:

- The subject line MUST be present and is informational only.
- Entries are assigned deterministic 1-based global step indices `[1..N]` across
  a session's chronological turns.
- `Session: <session-id>` MUST appear as a trailer and match the ref name.
- `Agent` and `Model` MAY appear as trailers.

## Evidence Commit Format

```text
evidence: {summary}

A4 Provenance: {agent} · {model} · task "{prompt}" [1]

Before the fix
- N4 Context: Read unchanged README.md [2]
- N5 Necessity: Failure reproduced before edit: `pytest` (exit 1) [3]

During the fix
- N2, N3 Rationale: {stated reasoning} [4-5] (agent's explanation)
- N1 Alternatives: Revised `src/meta.py` after failed check [5, 7]
- A1 Check modified: Agent edited check/test `repro.py` between check runs [6]

After the fix
- A1 Verification: Project check `pytest` passed (exit 0) [8]
- A2 Impact: Searched references (4 hit(s), opened 2) [2]
- A3 Claims: "Tests pass" supported [8-9]
- N7 Scope: Patch mixes fix with non-fix file(s): repro.py [6, diff]

Session: {session-id}
Turn: {turn-oid}
[Agent: {agent-name}]
[Model: {model-id}]
```

Requirements:

- Every factual item cites 1-based trajectory step indices (`[k]` or `[a-b]`)
  and/or `diff`.
- Agent reasoning (`N2, N3 Rationale`) MUST carry the `(agent's explanation)`
  epistemic label to distinguish stated rationale from observed tool evidence.
- Verification items (`A1 Verification`) MUST distinguish project checks from
  agent-written scripts/checks.
- Secrets, private/internal URLs, local filesystem path prefixes, and the
  configured `evidence.redact_patterns` MUST be redacted before writing to
  `refs/agent/evidence/<session-id>`. Redaction runs over the full transcript
  text before extraction, so truncated excerpts never cut a secret short of
  its pattern.
- Evidence MUST be verified against the redacted transcript before it is
  written: every cited step exists and every quoted command, path, or excerpt
  appears in a cited step.

## Parent Structure

Both chains anchor independently to branch commits:

```text
refs/heads/main:                  A  <--  B  <--  C
                                  ^       ^       ^
refs/agent/sessions/<session-id>: t1 <-- t2 <-- t3

refs/heads/main:                  A  <--  B  <--  C
                                  ^       ^       ^
refs/agent/evidence/<session-id>: e1 <-- e2 <-- e3
```

- Turn parent 0 is the previous turn (or base `HEAD`/forked turn on the first
  turn). Turn parent 1, when different from parent 0, is current branch `HEAD`.
- Evidence parent 0 is the previous evidence commit (or current branch `HEAD` on
  the first evidence commit). Evidence parent 1, when different from parent 0,
  is current branch `HEAD`.

## Rebase and Commit Rewriting

When branch history is rewritten (`git rebase`, `git commit --amend`), a
managed `post-rewrite` git hook invokes `concats rewrite`, which mirrors the
old-to-new OID map bottom-up onto both `refs/agent/sessions/*` and
`refs/agent/evidence/*`. Evidence commits also refresh their `Turn:` trailer
when the referenced turn commit was rewritten in the same pass. Dropped anchors
are preserved as orphans and reported as warnings.

## Git Tooling and Transport Implications

Because both chains anchor to branch commits with native Git parent pointers:

- `git for-each-ref --contains <commit>` finds both session and evidence refs.
- `concats evidence <base>..HEAD` gathers all evidence anchored to a branch diff.
- `git push <remote> 'refs/agent/evidence/<session-id>'` publishes redacted
  review evidence without transferring raw transcripts.
- `git push <remote> 'refs/agent/sessions/<session-id>'` publishes full
  transcripts independently.

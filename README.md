# Concats

> [!WARNING]
> This is a proof of concept and not yet production ready! Expect missing security features, rough edges, lack of tests, and breaking changes.

When you pair with a coworker — whiteboarding an approach, talking through tradeoffs, or debug an issue — the solution isn't the only thing that comes out of it. It also builds understanding: about a problem-space, the decision for one solution over another, about different approaches and concepts. That knowledge compounds across a team, and it's one of the ways to grow individually and together.

An increasing share of that work now happens in conversations with AI. One describes a problem, iterates on an approach, arrives at a solution but then the conversation goes into the void. The code lands in a commit, but the thinking behind it is lost. But it belongs to the code, not the chat log.

Software engineering was always more than syntax. In a world where more of the writing-code part is handled by AI, the thinking matters *more*, not less — and right now, we're losing most of it. This is an attempt to fix that. Concats records agent sessions — prompts, reasoning, tool calls, and responses — and stores them as part of the project's history, where they can be reviewed, learned from, and built upon.

Alongside each session, Concats extracts redacted **CAFE(S) review evidence** (per [arXiv:2611.40622](https://arxiv.org/abs/2611.40622)) onto a separate ref that can be pushed without the full transcript.

## Getting Started

### The `concats` command

The app ships the `concats` command inside its bundle. Put it on your PATH
with **Concats › Install concats Command**, which links
`/usr/local/bin/concats` to the copy in the app (asking for an
administrator's password when that directory isn't yours), or link it by
hand:

```sh
ln -sf /Applications/Concats.app/Contents/MacOS/concats /usr/local/bin/concats
```

The link follows the app, so the command and the app it talks to never
drift apart. `cargo install --path crates/cli --features review` is for
working on Concats itself.

### Agent Hooks

Initialize Concats in a Git repository to install hooks for detected coding agents and the `post-rewrite` Git hook (so rebases and amends keep session and evidence refs anchored):

```sh
concats init
```

Or manage individual agents explicitly:

```sh
concats hooks install claude codex
concats hooks status
```

### Codex Hooks

```sh
concats hooks install codex --global
```

This installs two lifecycle hooks in `$CODEX_HOME/config.toml`
(default: `~/.codex/config.toml`): `UserPromptSubmit` records the prompt and
`Stop` records the turn's reasoning, tool calls, and response, then writes its
evidence. Sessions use Codex's session ID, so separate agents keep separate
conversations even when they share a worktree.
Existing hooks and notification commands, including Computer Use's `notify`, are
preserved. Older Concats notification entries are removed when installing.
Unless you have picked one, it also sets `[tui] notification_method = "osc9"`:
Codex's `auto` only sends its message to terminals it recognises, and a Concats
terminal would otherwise get a bare bell.

Restart Codex after installing and review and trust the new definitions in
`/hooks`, as described in the [Codex hook documentation](https://learn.chatgpt.com/docs/hooks#review-and-trust-hooks).

In the app, the Sessions tab shows the turns recorded with one of the range's
commits checked out, each followed by that commit. The CLI lists them with
`concats turns --base <BASE> --head <HEAD>` when built with `--features review`.

## How Recording Works

Concats writes two parallel, empty-tree Git histories anchored to your branch commits and **never touches your working branch**:

- **`refs/agent/sessions/<session-id>`** — the full step-indexed trajectory (`<prompt>`, `<thought>`, `<tool>`, `<response>`, plus `Agent`/`Model` trailers).
- **`refs/agent/evidence/<session-id>`** — cumulative, redacted CAFE(S) review evidence citing exact `[step]` indices (`A4 Provenance`, `N4 Context`, `N5 Necessity`, `N2/N3 Rationale`, `N1 Alternatives`, `A1 Check modified` & `A1 Verification`, `A2 Impact`, `A3 Claims`, `N7 Scope`).

Because `refs/agent/evidence/*` has no Git parent edge to `refs/agent/sessions/*`, you can push review evidence without the full transcript. Evidence still quotes short excerpts of it (the first prompt, the agent's reasoning, commands and their output), redacted for secrets, private URLs, local paths, and any `evidence.redact_patterns` in `~/.config/concats/config.toml`. Redaction is pattern-based, so read the evidence before you push it:

```sh
# Push redacted review evidence (not the full transcript)
git push origin 'refs/agent/evidence/<session-id>'

# Push full transcripts separately
git push origin 'refs/agent/sessions/<session-id>'
```

## Inspecting Sessions and Evidence

```sh
# List sessions (optionally filtered to those reaching a commit/branch)
concats sessions
concats sessions HEAD

# View step-indexed turn history
concats log <session-id>

# View, verify, or export CAFE(S) review evidence
concats evidence <session-id> --verify
concats evidence <session-id> --markdown
concats evidence main..HEAD --markdown
concats evidence <session-id> --rebuild --base main
```

Standard Git tooling also works directly:

```sh
git show refs/agent/evidence/<session-id>
git for-each-ref --contains HEAD
```

### Cleaning Up Old Snapshot Refs

Concats no longer takes worktree snapshots (`refs/agent/snapshots/*`). If you have snapshot refs from an earlier version, remove them and reclaim disk space with:

```sh
git for-each-ref --format='delete %(refname)' refs/agent/snapshots/ | git update-ref --stdin
git gc --prune=now
```

## Status

This is early. There are basically no tests, some parts were _generated_ into existence from clear descriptions rather than carefully engineered, and there are critical security relevant features still missing. Check the [Issues](https://github.com/concats-org/concats/issues) to get a sense of direction.

That said; active development continues, and if you believe this is a problem worth solving, you're more then welcome to join me in this effort. 

Let's see where this goes.

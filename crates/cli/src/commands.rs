use std::{
    collections::HashMap,
    io::{self, BufRead},
    path::{Path, PathBuf},
    process::ExitCode,
    rc::Rc,
};

use concats_core::{
    Repository, evidence, rewrite,
    session::{self, Session},
    turn::{self, Turn, TurnEntryKind},
};
use concats_hooks::{InstallScope, all_agents, find_agent, git_hook};

use crate::cli::{Cli, Commands, HooksAction};

type HookAgent = &'static dyn concats_hooks::Agent;

/// Run the CLI command selected by the parsed arguments, and answer with the
/// code to exit on.
///
/// Most commands are 0-or-error; the review half distinguishes *findings* (1)
/// from *bad input* (2), which is what makes it usable from a hook or CI.
///
/// # Errors
///
/// Returns an error if the selected subcommand fails.
pub fn run(cli: Cli) -> miette::Result<ExitCode> {
    #[cfg(feature = "review")]
    if let Some(Commands::Review(command)) = cli.command {
        return Ok(crate::review::run(command));
    }
    session_command(cli).map(|()| ExitCode::SUCCESS)
}

fn session_command(cli: Cli) -> miette::Result<()> {
    match cli.command {
        Some(Commands::Init { path }) => run_init(path.as_deref()),
        Some(Commands::Hook {
            agent,
            event,
            payload,
        }) => run_hook_command(&agent, event.as_deref(), payload),
        Some(Commands::Hooks { action }) => run_hooks_action(action),
        Some(Commands::Log {
            session_ref,
            count,
            workspace,
        }) => run_log(&session_ref, count, workspace),
        Some(Commands::Sessions {
            session_ref,
            workspace,
        }) => run_sessions_list(session_ref.as_deref(), workspace),
        Some(Commands::Evidence {
            target,
            rebuild,
            base,
            verify,
            markdown,
            json,
            workspace,
        }) => {
            let repo = open_repo(workspace)?;
            let commits =
                resolve_evidence_targets(&repo, target.as_deref(), rebuild, base.as_deref())?;
            if verify && !commits.is_empty() {
                verify_evidence_commits(&repo, &commits)?;
            }
            let format = if json {
                EvidenceFormat::Json
            } else if markdown {
                EvidenceFormat::Markdown
            } else {
                EvidenceFormat::Plain
            };
            print_evidence(&commits, format)
        }
        Some(Commands::Rewrite { kind, workspace }) => run_rewrite(kind.as_deref(), workspace),
        #[cfg(feature = "review")]
        Some(Commands::Review(_)) => unreachable!("handled in run"),
        None => {
            use clap::CommandFactory;
            Cli::command()
                .print_help()
                .map_err(|e| miette::miette!("{e}"))
        }
    }
}

/// Read an agent hook payload and dispatch it to the matching handler.
///
/// # Errors
///
/// Returns an error if the payload cannot be read, the agent or event is
/// unknown, or hook dispatch fails.
pub fn run_hook_command(
    agent: &str,
    event: Option<&str>,
    payload: Option<String>,
) -> miette::Result<()> {
    let payload_json = match payload {
        Some(p) => p,
        None => io::read_to_string(io::stdin())
            .map_err(|error| miette::miette!("failed to read stdin: {error}"))?,
    };

    let agent = resolve_agent(agent)?;
    agent
        .dispatch(event, &payload_json)
        .map_err(|error| miette::miette!("{error}"))
}

/// Execute a hook-management subcommand.
///
/// # Errors
///
/// Returns an error if the project root cannot be resolved or the hook
/// settings cannot be installed/removed.
pub fn run_hooks_action(action: HooksAction) -> miette::Result<()> {
    match action {
        HooksAction::Install {
            agents,
            path,
            global,
        } => run_hooks_install(&agents, &resolve_scope(path, global)?),
        HooksAction::Uninstall {
            agents,
            path,
            global,
        } => run_hooks_uninstall(&agents, &resolve_scope(path, global)?),
        HooksAction::Status { path, global } => {
            run_hooks_status(&resolve_scope(path, global)?);
            Ok(())
        }
    }
}

fn run_init(path: Option<&Path>) -> miette::Result<()> {
    let root = concats_hooks::find_worktree_root(path)
        .map_err(|error| miette::miette!("not inside a git repository: {error}"))?;
    let binary = std::env::current_exe().map_err(concats_core::error::Error::from)?;

    let detected: Vec<HookAgent> = all_agents()
        .iter()
        .copied()
        .filter(|agent| agent.is_detected())
        .collect();

    if detected.is_empty() {
        return Err(miette::miette!(
            "no coding agents detected. Install an agent (claude, codex, cursor, ...) \
             or use `concats hooks install <agent>` to wire up hooks explicitly."
        ));
    }

    install_hooks(
        &detected,
        &InstallScope::Project { root: root.clone() },
        &binary,
    )?;
    install_post_rewrite_hook(&root, &binary);
    Ok(())
}

fn install_post_rewrite_hook(worktree_root: &Path, binary: &Path) {
    let Ok(repo) = gix::discover(worktree_root) else {
        eprintln!("warning: could not locate git directory for post-rewrite hook");
        return;
    };
    // NOTE: For linked worktrees, repo.git_dir() returns .git/worktrees/<name>/,
    // but git executes hooks from the common gitdir.
    match git_hook::install(repo.common_dir(), binary) {
        Ok(git_hook::HookStatus::Managed) => {
            eprintln!("post-rewrite hook installed");
        }
        Ok(git_hook::HookStatus::Foreign) => {
            eprintln!(
                "warning: .git/hooks/post-rewrite exists and is not managed by concats;\n  \
                 add `exec {} rewrite \"$@\"` to it so rebases update session refs",
                binary.display()
            );
        }
        Ok(git_hook::HookStatus::Missing) => {}
        Err(error) => eprintln!("warning: failed to install post-rewrite hook: {error}"),
    }
}

// NOTE: one function per `hooks` subcommand, like run_hooks_uninstall.
// coland-ignore: @coland/single_caller_private_function
fn run_hooks_install(agents: &[String], scope: &InstallScope) -> miette::Result<()> {
    let binary = std::env::current_exe().map_err(concats_core::error::Error::from)?;
    let targets = agents
        .iter()
        .map(|name| resolve_agent(name))
        .collect::<miette::Result<Vec<_>>>()?;
    install_hooks(&targets, scope, &binary)
}

fn install_hooks(targets: &[HookAgent], scope: &InstallScope, binary: &Path) -> miette::Result<()> {
    let mut installed = Vec::new();
    let mut failed = Vec::new();
    for &agent in targets {
        match agent.install(binary, scope) {
            Ok(()) => installed.push(agent.name()),
            Err(error) => failed.push(format!("{agent}: {error}")),
        }
    }

    if installed.is_empty() {
        eprintln!("no agents were installed");
    } else {
        eprintln!("hooks installed for: {}", installed.join(", "));
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(miette::miette!(
            "failed to install hooks: {}",
            failed.join("; ")
        ))
    }
}

fn run_hooks_uninstall(agents: &[String], scope: &InstallScope) -> miette::Result<()> {
    let targets: Vec<HookAgent> = if agents.is_empty() {
        all_agents().to_vec()
    } else {
        agents
            .iter()
            .map(|name| resolve_agent(name))
            .collect::<miette::Result<Vec<_>>>()?
    };

    let mut removed = Vec::new();
    for agent in targets {
        match agent.uninstall(scope) {
            Ok(()) => removed.push(agent.name()),
            Err(error) => eprintln!("warning: failed to uninstall hooks for {agent}: {error}"),
        }
    }

    if removed.is_empty() {
        eprintln!("no hooks were removed");
    } else {
        eprintln!("hooks removed for: {}", removed.join(", "));
    }
    Ok(())
}

// NOTE: one function per `hooks` subcommand, like run_hooks_uninstall.
// coland-ignore: @coland/single_caller_private_function
fn run_hooks_status(scope: &InstallScope) {
    eprintln!("{:<12} {:<10} Installed", "Agent", "Detected");
    eprintln!("{:<12} {:<10} ---------", "-----", "--------");

    for &agent in all_agents() {
        let detected_str = if agent.is_detected() { "yes" } else { "no" };
        let installed_str = if agent.is_installed(scope) {
            "yes"
        } else {
            "no"
        };
        eprintln!("{:<12} {detected_str:<10} {installed_str}", agent.name());
    }
}

// NOTE: all three `hooks` subcommands read --path and --global this one way.
// coland-ignore: @coland/single_caller_private_function
fn resolve_scope(path: Option<PathBuf>, global: bool) -> miette::Result<InstallScope> {
    if global {
        return Ok(InstallScope::User);
    }
    let root = path
        .map_or_else(std::env::current_dir, Ok)
        .map_err(|error| miette::miette!("cannot determine cwd: {error}"))?;
    Ok(InstallScope::Project { root })
}

fn resolve_agent(name: &str) -> miette::Result<HookAgent> {
    find_agent(name).ok_or_else(|| {
        let names: Vec<_> = all_agents().iter().map(|agent| agent.name()).collect();
        miette::miette!(
            "unknown agent: {name}. Expected one of: {}",
            names.join(", ")
        )
    })
}

fn run_sessions_list(filter_ref: Option<&str>, workspace: Option<PathBuf>) -> miette::Result<()> {
    let repo = open_repo(workspace)?;
    let sessions = match filter_ref {
        Some(input) => {
            let oid = revparse_oid(&repo, input)?;
            session::containing(&repo, oid).map_err(|e| miette::miette!("{e}"))?
        }
        None => session::list(&repo).map_err(|e| miette::miette!("{e}"))?,
    };

    if sessions.is_empty() {
        if filter_ref.is_some() {
            println!("no sessions reaching the given ref");
        } else {
            println!("no sessions");
        }
        return Ok(());
    }

    for session in &sessions {
        let turns = turn::list(session).map_err(|e| miette::miette!("{e}"))?;
        let modified = session::modified_at(session)
            .ok()
            .map(|t| {
                t.format(&time::format_description::well_known::Rfc3339)
                    .unwrap_or_else(|_| t.unix_timestamp().to_string())
            })
            .unwrap_or_default();
        println!(
            "{:<40} {:>3} turns  {modified}",
            session.id.as_ref(),
            turns.len(),
        );
    }
    // Sessions travel over plain git; concats deliberately ships no push of
    // its own. Said here because refs/agent/* are not in default refspecs, so
    // a bare `git push` never carries them.
    println!(
        "\npush with git:\n  \
         git push <remote> 'refs/agent/evidence/<id>'   (redacted review evidence only)\n  \
         git push <remote> 'refs/agent/sessions/<id>'   (full transcript)"
    );

    Ok(())
}

// ---------------------------------------------------------------------------
// concats rewrite (post-rewrite hook)
// ---------------------------------------------------------------------------

fn run_rewrite(_kind: Option<&str>, workspace: Option<PathBuf>) -> miette::Result<()> {
    let rewrites = parse_rewrite_pairs(io::stdin().lock())?;
    if rewrites.is_empty() {
        return Ok(());
    }

    let repo = open_repo(workspace)?;
    let report = rewrite::apply(&repo, &rewrites).map_err(|e| miette::miette!("{e}"))?;

    for update in &report.sessions {
        eprintln!(
            "rewrote {} ({} -> {})",
            update.name,
            update.old_tip.to_hex_with_len(7),
            update.new_tip.to_hex_with_len(7),
        );
    }
    for update in &report.evidence {
        eprintln!(
            "rewrote {} ({} -> {})",
            update.name,
            update.old_tip.to_hex_with_len(7),
            update.new_tip.to_hex_with_len(7),
        );
    }
    for dropped in &report.dropped_anchors {
        eprintln!(
            "warning: {} still anchors on orphaned commit {}",
            dropped.commit.to_hex_with_len(7),
            dropped.parent.to_hex_with_len(7),
        );
    }
    Ok(())
}

fn parse_rewrite_pairs<R: BufRead>(
    reader: R,
) -> miette::Result<HashMap<gix::ObjectId, gix::ObjectId>> {
    let mut pairs = HashMap::new();
    for line in reader.lines() {
        let line = line.map_err(|e| miette::miette!("failed to read post-rewrite stdin: {e}"))?;
        let mut parts = line.split_whitespace();
        let (Some(old), Some(new)) = (parts.next(), parts.next()) else {
            continue;
        };
        let old_oid = gix::ObjectId::from_hex(old.as_bytes())
            .map_err(|e| miette::miette!("invalid old OID '{old}': {e}"))?;
        let new_oid = gix::ObjectId::from_hex(new.as_bytes())
            .map_err(|e| miette::miette!("invalid new OID '{new}': {e}"))?;
        pairs.insert(old_oid, new_oid);
    }
    Ok(pairs)
}

// ---------------------------------------------------------------------------
// concats log
// ---------------------------------------------------------------------------

fn run_log(
    session_ref: &str,
    count: Option<usize>,
    workspace: Option<PathBuf>,
) -> miette::Result<()> {
    let repo = open_repo(workspace)?;
    let resolved = resolve_session_ref(&repo, session_ref)?;
    let turns = turn::list(&resolved.session).map_err(|e| miette::miette!("{e}"))?;

    // Slice: up to the resolved turn (inclusive), then optionally tail by -n.
    let end = turns.len() - resolved.offset_from_tip;
    let visible = &turns[..end];
    let skip = match count {
        Some(n) => visible.len().saturating_sub(n),
        None => 0,
    };
    let mut step_offset: usize = visible[..skip].iter().map(|t| t.entries().len()).sum();

    println!("session {} ({} turns)\n", resolved.session.id, turns.len());

    for turn in &visible[skip..] {
        print_turn(turn, &mut step_offset);
    }

    Ok(())
}

fn print_turn(turn: &Turn, step_offset: &mut usize) {
    let ts = turn
        .created_at
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| turn.created_at.unix_timestamp().to_string());
    println!("turn {} {ts}", turn.oid.to_hex_with_len(7));

    for entry in turn.entries() {
        *step_offset += 1;
        let step = *step_offset;
        match &entry.kind {
            TurnEntryKind::Prompt { text } => {
                println!("  [{step}] > {text}");
            }
            TurnEntryKind::Thought { text } => {
                println!("  [{step}] ~ {text}");
            }
            TurnEntryKind::ToolCall(call) => {
                let target = call.target.as_deref().unwrap_or("");
                match call.exit_code {
                    Some(code) => println!("  [{step}] [{}] {target} (exit {code})", call.kind),
                    None if target.is_empty() => println!("  [{step}] [{}]", call.kind),
                    None => println!("  [{step}] [{}] {target}", call.kind),
                }
            }
            TurnEntryKind::Response { text } => {
                for (i, line) in text.lines().enumerate() {
                    if i == 0 {
                        println!("  [{step}] {line}");
                    } else {
                        println!("      {line}");
                    }
                }
            }
        }
    }

    println!();
}

// ---------------------------------------------------------------------------
// concats evidence
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum EvidenceFormat {
    Plain,
    Markdown,
    Json,
}

fn print_evidence(
    commits: &[evidence::EvidenceCommit],
    format: EvidenceFormat,
) -> miette::Result<()> {
    if commits.is_empty() {
        println!("no evidence found (record a session, or pass --rebuild)");
        return Ok(());
    }

    if matches!(format, EvidenceFormat::Json) {
        let messages: Vec<_> = commits
            .iter()
            .map(evidence::EvidenceCommit::message)
            .collect();
        let rendered = serde_json::to_string_pretty(&messages)
            .map_err(|e| miette::miette!("failed to serialize evidence: {e}"))?;
        println!("{rendered}");
        return Ok(());
    }

    for (index, commit) in commits.iter().enumerate() {
        if index > 0 {
            println!("\n---\n");
        }
        match format {
            EvidenceFormat::Markdown => println!("{}", commit.message().render_markdown()),
            EvidenceFormat::Plain => println!("{}", commit.message()),
            EvidenceFormat::Json => unreachable!("handled above"),
        }
    }

    Ok(())
}

fn resolve_evidence_targets(
    repo: &Rc<Repository>,
    target: Option<&str>,
    rebuild: bool,
    base: Option<&str>,
) -> miette::Result<Vec<evidence::EvidenceCommit>> {
    let target = target.unwrap_or("HEAD");
    let redact_patterns = concats_config::load_config()?.evidence.redact_patterns;
    let explicit_base = base.map(|b| revparse_oid(repo, b)).transpose()?;
    let diff_to_head = explicit_base
        .map(|base| revparse_oid(repo, "HEAD").map(|head| base..head))
        .transpose()?;

    if let Some((base_spec, head_spec)) = target.split_once("..") {
        let base_oid = revparse_oid(
            repo,
            if base_spec.is_empty() {
                "HEAD"
            } else {
                base_spec
            },
        )?;
        let range_head = revparse_oid(
            repo,
            if head_spec.is_empty() {
                "HEAD"
            } else {
                head_spec
            },
        )?;
        if rebuild {
            let sessions = session::for_range(repo, base_oid, range_head)
                .map_err(|e| miette::miette!("{e}"))?;
            let diff = explicit_base.unwrap_or(base_oid)..range_head;
            return rebuild_sessions(&sessions, Some(&diff), &redact_patterns);
        }
        return evidence::for_range(repo, base_oid, range_head).map_err(|e| miette::miette!("{e}"));
    }

    if let Ok(session_id) = target.parse::<concats_core::SessionId>() {
        if rebuild && let Ok(session) = session::open(Rc::clone(repo), session_id.as_ref()) {
            return rebuild_sessions(&[session], diff_to_head.as_ref(), &redact_patterns);
        }
        // NOTE: Showing evidence never writes it; a session without evidence
        // yet needs an explicit --rebuild.
        if let Some(ev) = evidence::latest(repo, &session_id).map_err(|e| miette::miette!("{e}"))? {
            return Ok(vec![ev]);
        }
        if session::open(Rc::clone(repo), session_id.as_ref()).is_ok() {
            return Ok(Vec::new());
        }
    }

    let oid = revparse_oid(repo, target)?;
    if rebuild {
        let sessions = session::containing(repo, oid).map_err(|e| miette::miette!("{e}"))?;
        return rebuild_sessions(&sessions, diff_to_head.as_ref(), &redact_patterns);
    }
    evidence::containing(repo, oid).map_err(|e| miette::miette!("{e}"))
}

fn rebuild_sessions(
    sessions: &[Session],
    diff: Option<&std::ops::Range<gix::ObjectId>>,
    redact_patterns: &[String],
) -> miette::Result<Vec<evidence::EvidenceCommit>> {
    let mut rebuilt = Vec::new();
    for session in sessions {
        if let Some(ev) = evidence::build_and_write(session, diff.cloned(), redact_patterns)
            .map_err(|e| miette::miette!("{e}"))?
        {
            rebuilt.push(ev);
        }
    }
    Ok(rebuilt)
}

fn verify_evidence_commits(
    repo: &Rc<Repository>,
    commits: &[evidence::EvidenceCommit],
) -> miette::Result<()> {
    let mut failures = Vec::new();
    for ev in commits {
        let session = session::open(Rc::clone(repo), ev.session_id().as_ref()).map_err(|e| {
            miette::miette!(
                "cannot verify evidence for {}: local transcript ref missing ({e})",
                ev.session_id()
            )
        })?;
        let turns: Vec<_> = turn::list(&session)
            .map_err(|e| miette::miette!("{e}"))?
            .into_iter()
            .map(|t| t.message().clone())
            .collect();
        let report = evidence::verify(ev.message(), &turns);
        for issue in report.issues {
            failures.push(format!(
                "{} [{}]: {}",
                ev.session_id(),
                issue.need.label(),
                issue.message
            ));
        }
    }

    if !failures.is_empty() {
        return Err(miette::miette!(
            "evidence verification failed:\n  {}",
            failures.join("\n  ")
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// session ref resolution
// ---------------------------------------------------------------------------

struct ResolvedRef {
    session: Session,
    offset_from_tip: usize,
}

fn resolve_session_ref(repo: &Rc<Repository>, input: &str) -> miette::Result<ResolvedRef> {
    let (name, offset) = parse_tilde_suffix(input);

    // Try session-name resolution first.
    if let Ok(session) = session::open(Rc::clone(repo), name) {
        let turns = turn::list(&session).map_err(|e| miette::miette!("{e}"))?;
        if turns.is_empty() {
            return Err(miette::miette!("session '{name}' has no turns"));
        }
        if offset >= turns.len() {
            return Err(miette::miette!(
                "offset ~{offset} out of range; session '{name}' has {} turns",
                turns.len()
            ));
        }
        return Ok(ResolvedRef {
            session,
            offset_from_tip: offset,
        });
    }

    // Bare SHA prefix — search across all sessions.
    if offset > 0 {
        return Err(miette::miette!(
            "session '{name}' not found (tilde suffix only works with session names)"
        ));
    }

    let sessions = session::list(repo).map_err(|e| miette::miette!("{e}"))?;
    for session in sessions {
        let Ok(turns) = turn::list(&session) else {
            continue;
        };
        let count = turns.len();
        if let Some(i) = turns
            .iter()
            .position(|turn| turn.oid.to_string().starts_with(input))
        {
            return Ok(ResolvedRef {
                session,
                offset_from_tip: count - 1 - i,
            });
        }
    }

    if let Ok(oid) = revparse_oid(repo, input)
        && let Ok(sessions) = session::containing(repo, oid)
        && let Some(session) = sessions.into_iter().next()
        && let Ok(turns) = turn::list(&session)
        && !turns.is_empty()
    {
        return Ok(ResolvedRef {
            session,
            offset_from_tip: 0,
        });
    }

    Err(miette::miette!("no session or turn matching '{input}'"))
}

fn revparse_oid(repo: &Repository, input: &str) -> miette::Result<gix::ObjectId> {
    let spec = repo
        .rev_parse_single(input)
        .map_err(|e| miette::miette!("cannot resolve '{input}': {e}"))?;
    let commit = spec
        .object()
        .map_err(|e| miette::miette!("cannot load '{input}': {e}"))?
        .peel_to_commit()
        .map_err(|e| miette::miette!("'{input}' does not resolve to a commit: {e}"))?;
    Ok(commit.id)
}

/// Parse "session-a~3" → ("session-a", 3), "session-a~2~1" → ("session-a", 3).
// NOTE: git's `~N` grammar, named and documented apart from the lookup that reads it.
// coland-ignore: @coland/single_caller_private_function
fn parse_tilde_suffix(input: &str) -> (&str, usize) {
    let mut total_offset = 0usize;
    let mut name = input;
    while let Some(pos) = name.rfind('~') {
        let suffix = &name[pos + 1..];
        let n: usize = suffix.parse().unwrap_or(1);
        total_offset += n;
        name = &name[..pos];
    }
    (name, total_offset)
}

fn open_repo(workspace: Option<PathBuf>) -> miette::Result<Rc<Repository>> {
    let root = workspace
        .map_or_else(std::env::current_dir, Ok)
        .map_err(|e| miette::miette!("cannot determine cwd: {e}"))?;
    let repo = gix::open(&root).map_err(|e| miette::miette!("{e}"))?;
    Ok(Rc::new(repo))
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    #[test]
    fn resolve_agent_uses_registry_case_insensitively() {
        assert_eq!(resolve_agent("ClAuDe").unwrap().name(), "claude");
    }

    #[test]
    fn parse_rewrite_pairs_accepts_amend_and_rebase_lines() {
        let input = "\
            aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\n\
            cccccccccccccccccccccccccccccccccccccccc dddddddddddddddddddddddddddddddddddddddd extra\n\
        ";
        let pairs = parse_rewrite_pairs(input.as_bytes()).unwrap();
        assert_eq!(pairs.len(), 2);
        assert!(pairs.contains_key(
            &gix::ObjectId::from_hex(b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").unwrap()
        ));
        assert!(pairs.contains_key(
            &gix::ObjectId::from_hex(b"cccccccccccccccccccccccccccccccccccccccc").unwrap()
        ));
    }

    #[test]
    fn parse_rewrite_pairs_ignores_blank_and_incomplete_lines() {
        let input = "\n   \nonlyone\n\
            aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\n\
            ";
        let pairs = parse_rewrite_pairs(input.as_bytes()).unwrap();
        assert_eq!(pairs.len(), 1);
    }

    #[test]
    fn parse_rewrite_pairs_rejects_malformed_oids() {
        let input = "not-an-oid also-not-an-oid\n";
        assert!(parse_rewrite_pairs(input.as_bytes()).is_err());
    }
}

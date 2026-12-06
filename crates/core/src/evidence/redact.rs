use std::path::PathBuf;

use concats_message::{ToolCall, Turn, TurnEntry, TurnEntryKind};

use crate::error::Result;

const REDACTED_SECRET: &str = "[REDACTED:secret]";
const REDACTED_URL: &str = "[REDACTED:url]";

/// Configuration for CAFE(S) security redaction before persisting evidence.
#[derive(Debug, Default, Clone)]
pub struct RedactOptions {
    /// Repository worktree root to strip into repo-relative paths.
    pub worktree_root: Option<PathBuf>,
    /// User home directory to scrub from absolute paths.
    pub home_dir: Option<PathBuf>,
    /// Extra literal prefixes/substrings to redact as secrets.
    pub extra_patterns: Vec<String>,
}

/// Redact a turn's subject and every entry's text before evidence is
/// extracted from it.
///
/// NOTE: Redacting the full transcript text, not the extracted evidence, keeps
/// secrets whole: extraction truncates, and a cut-off token no longer matches
/// any secret pattern.
///
/// # Errors
///
/// Returns an error if the redacted subject or trailers fail validation.
pub fn redact_turn(turn: &Turn, options: &RedactOptions) -> Result<Turn> {
    let mut redacted =
        Turn::new(turn.session_id().clone()).with_subject(redact_text(turn.subject(), options))?;
    if let Some(agent_name) = turn.agent_name() {
        redacted = redacted.with_agent_name(agent_name)?;
    }
    if let Some(model) = turn.model() {
        redacted = redacted.with_model(model)?;
    }
    Ok(turn
        .entries()
        .iter()
        .map(|entry| redact_entry(entry, options))
        .fold(redacted, Turn::with_entry))
}

fn redact_entry(entry: &TurnEntry, options: &RedactOptions) -> TurnEntry {
    let redact = |text: &str| redact_text(text, options);
    match &entry.kind {
        TurnEntryKind::Prompt { text } => TurnEntry::prompt_now(redact(text)),
        TurnEntryKind::Thought { text } => TurnEntry::thought_now(redact(text)),
        TurnEntryKind::Response { text } => TurnEntry::response_now(redact(text)),
        TurnEntryKind::ToolCall(call) => TurnEntry::tool_call_now(ToolCall {
            target: call.target.as_deref().map(redact),
            summary: call.summary.as_deref().map(redact),
            ..call.clone()
        }),
    }
}

/// Redact secrets, private/internal URLs, and absolute local path prefixes from
/// a single string.
#[must_use]
pub fn redact_text(input: &str, options: &RedactOptions) -> String {
    let mut text = strip_path_prefixes(input, options);
    text = redact_pem_blocks(&text);
    text = redact_auth_headers(&text);
    text = redact_tokens(&text, &options.extra_patterns);
    text
}

fn strip_path_prefixes(input: &str, options: &RedactOptions) -> String {
    let mut out = input.to_string();
    if let Some(root) = &options.worktree_root {
        let prefix = format!("{}/", root.to_string_lossy().trim_end_matches('/'));
        if prefix.len() > 1 {
            out = out.replace(&prefix, "");
        }
    }
    if let Some(home) = &options.home_dir {
        let prefix = format!("{}/", home.to_string_lossy().trim_end_matches('/'));
        if prefix.len() > 1 {
            out = out.replace(&prefix, "~/");
        }
    }
    out
}

fn redact_pem_blocks(input: &str) -> String {
    let mut out = input.to_string();
    while let Some(start) = out.find("-----BEGIN ") {
        if let Some(rel_end) = out[start..].find("PRIVATE KEY-----") {
            let end = start + rel_end + "PRIVATE KEY-----".len();
            let final_end = out[end..]
                .find("-----END ")
                .and_then(|e| {
                    out[end + e..].find("-----").and_then(|_| {
                        out[end + e + 9..]
                            .find("-----")
                            .map(|k| end + e + 9 + k + 5)
                    })
                })
                .unwrap_or(end);
            out.replace_range(start..final_end, REDACTED_SECRET);
        } else {
            break;
        }
    }
    out
}

fn redact_auth_headers(input: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let mut tokens = input.split_inclusive(char::is_whitespace).peekable();
    while let Some(piece) = tokens.next() {
        let (_, core, _) = split_wrappers(piece);
        if core.eq_ignore_ascii_case("bearer") || core.eq_ignore_ascii_case("basic") {
            result.push_str(piece);
            if let Some(next_piece) = tokens.next() {
                let (leading, _, trailing) = split_wrappers(next_piece);
                result.push_str(leading);
                result.push_str(REDACTED_SECRET);
                result.push_str(trailing);
            }
        } else {
            result.push_str(piece);
        }
    }
    result
}

fn redact_tokens(input: &str, extra_patterns: &[String]) -> String {
    let mut out = String::with_capacity(input.len());
    for piece in input.split_inclusive(char::is_whitespace) {
        let (leading, core, trailing) = split_wrappers(piece);
        out.push_str(leading);
        out.push_str(&redact_single_token(core, extra_patterns));
        out.push_str(trailing);
    }
    out
}

fn split_wrappers(piece: &str) -> (&str, &str, &str) {
    let start = piece
        .find(|c: char| !c.is_whitespace() && !matches!(c, '"' | '\'' | '`' | '(' | '[' | '{'))
        .unwrap_or(piece.len());
    let rest = &piece[start..];
    let end = rest
        .rfind(|c: char| {
            !c.is_whitespace()
                && !matches!(
                    c,
                    '"' | '\'' | '`' | ')' | ']' | '}' | ',' | ';' | '.' | ':' | '!' | '?'
                )
        })
        .map_or(0, |idx| {
            idx + rest[idx..].chars().next().map_or(0, char::len_utf8)
        });
    (&piece[..start], &rest[..end], &rest[end..])
}

fn redact_single_token(token: &str, extra_patterns: &[String]) -> String {
    if token.is_empty() {
        return String::new();
    }

    for pattern in extra_patterns {
        if !pattern.is_empty() && token.contains(pattern.as_str()) {
            return REDACTED_SECRET.to_string();
        }
    }

    if is_url_to_redact(token) {
        return REDACTED_URL.to_string();
    }

    if let Some((key, value)) = token.split_once('=')
        && is_secret_key(key)
        && !value.is_empty()
    {
        return format!("{key}={REDACTED_SECRET}");
    }

    if looks_like_known_secret(token) {
        return REDACTED_SECRET.to_string();
    }

    token.to_string()
}

fn looks_like_known_secret(token: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "sk-",
        "sk-ant-",
        "sk-proj-",
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "github_pat_",
        "AKIA",
        "ASIA",
        "xoxb-",
        "xoxp-",
        "glpat-",
        "npm_",
        "pypi-",
    ];
    PREFIXES.iter().any(|prefix| {
        token.strip_prefix(prefix).is_some_and(|rest| {
            rest.len() >= 8
                && rest
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        })
    })
}

fn is_secret_key(key: &str) -> bool {
    const NAMES: &[&str] = &[
        "password",
        "passwd",
        "secret",
        "api_key",
        "apikey",
        "access_token",
        "auth_token",
        "token",
        "private_key",
    ];
    let lower = key.to_ascii_lowercase();
    NAMES.iter().any(|name| lower.ends_with(name))
}

fn is_url_to_redact(token: &str) -> bool {
    let Some(rest) = token
        .strip_prefix("http://")
        .or_else(|| token.strip_prefix("https://"))
    else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or(rest);
    // Credentialed URL: user:pass@host
    if let Some((userinfo, _)) = authority.split_once('@')
        && userinfo.contains(':')
    {
        return true;
    }
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, h)| h)
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();

    let private_tld = host
        .rsplit_once('.')
        .is_some_and(|(_, tld)| matches!(tld, "internal" | "local" | "corp"));
    host == "localhost"
        || host == "127.0.0.1"
        || host.starts_with("10.")
        || host.starts_with("192.168.")
        || is_rfc1918_172(&host)
        || private_tld
}

fn is_rfc1918_172(host: &str) -> bool {
    let Some(rest) = host.strip_prefix("172.") else {
        return false;
    };
    let Some((second, _)) = rest.split_once('.') else {
        return false;
    };
    second
        .parse::<u8>()
        .is_ok_and(|octet| (16..=31).contains(&octet))
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, clippy::cognitive_complexity)]
mod tests {
    use concats_message::{ToolKind, ToolStatus};

    use super::*;
    use crate::evidence::extract::extract;

    #[test]
    fn scrubs_secrets_bearer_tokens_private_urls_and_local_paths() {
        let opts = RedactOptions {
            worktree_root: Some(PathBuf::from("/Users/alice/work/repo")),
            home_dir: Some(PathBuf::from("/Users/alice")),
            extra_patterns: vec!["CORP_INTERNAL_TOKEN".into()],
        };

        let text = "Ran curl -H 'Bearer tok_abc12345' https://admin:pw@git.corp/api \
                    https://10.0.1.5:8080/health with sk-ant-1234567890abcdef \
                    API_KEY=supersecret /Users/alice/work/repo/src/lib.rs \
                    /Users/alice/.config/tool CORP_INTERNAL_TOKEN_99";
        let redacted = redact_text(text, &opts);

        assert!(!redacted.contains("tok_abc12345"));
        assert!(!redacted.contains("admin:pw"));
        assert!(!redacted.contains("10.0.1.5"));
        assert!(!redacted.contains("sk-ant-1234567890abcdef"));
        assert!(!redacted.contains("supersecret"));
        assert!(!redacted.contains("/Users/alice/work/repo/"));
        assert!(!redacted.contains("/Users/alice/"));
        assert!(!redacted.contains("CORP_INTERNAL_TOKEN"));
        assert!(redacted.contains("src/lib.rs"));
        assert!(redacted.contains("~/.config/tool"));
        assert!(redacted.contains(REDACTED_SECRET));
        assert!(redacted.contains(REDACTED_URL));
    }

    #[test]
    fn preserves_public_urls_and_normal_code_paths() {
        let opts = RedactOptions::default();
        let text = "Checked https://github.com/concats-org/concats and src/main.rs";
        assert_eq!(redact_text(text, &opts), text);
    }

    #[test]
    fn redacts_tokens_followed_by_sentence_punctuation() {
        let redacted = redact_text(
            "Logged in with ghp_1234567890abcdef. Then sk-ant-1234567890abcdef!",
            &RedactOptions::default(),
        );
        assert!(!redacted.contains("ghp_1234567890abcdef"));
        assert!(!redacted.contains("sk-ant-1234567890abcdef"));
        assert!(redacted.contains(&format!("{REDACTED_SECRET}.")));
    }

    #[test]
    fn redacts_turn_before_extraction_truncates_tokens() {
        let token = "ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
        let turn = Turn::new("session-a".parse().unwrap())
            .with_subject(format!("debug {token}"))
            .unwrap()
            .with_entry(TurnEntry::prompt_now("log in"))
            .with_entry(TurnEntry::tool_call_now(
                ToolCall::new(ToolKind::Execute)
                    .with_target(format!("gh auth login --with-token {token}"))
                    .with_exit_code(1)
                    .with_status(ToolStatus::Error),
            ))
            .with_entry(TurnEntry::tool_call_now(
                ToolCall::new(ToolKind::Edit).with_target("src/auth.rs"),
            ));

        let redacted = redact_turn(&turn, &RedactOptions::default()).unwrap();
        let rendered = extract(&[redacted], None, None)
            .unwrap()
            .unwrap()
            .to_string();

        assert!(rendered.contains("N5 Necessity:"));
        assert!(!rendered.contains("ghp_ABC"), "{rendered}");
    }

    #[test]
    fn redact_turn_strips_worktree_root_from_targets() {
        let opts = RedactOptions {
            worktree_root: Some(PathBuf::from("/Users/alice/work/repo")),
            ..RedactOptions::default()
        };
        let turn = Turn::new("session-a".parse().unwrap()).with_entry(TurnEntry::tool_call_now(
            ToolCall::new(ToolKind::Edit).with_target("/Users/alice/work/repo/src/lib.rs"),
        ));

        let redacted = redact_turn(&turn, &opts).unwrap();

        assert_eq!(
            redacted.entries(),
            &[TurnEntry::tool_call_now(
                ToolCall::new(ToolKind::Edit).with_target("src/lib.rs")
            )]
        );
    }
}

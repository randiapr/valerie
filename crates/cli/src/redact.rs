// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Best-effort credential and URL secret redaction at CLI rendering and error-upload boundaries.

const REDACTED: &str = "[REDACTED]";

/// Known secret token prefixes ordered longest-first where prefixes overlap.
const SECRET_PREFIXES: &[&str] = &[
    "github_pat_",
    "sk-ant-",
    "sk-or-",
    "xoxb-",
    "xoxp-",
    "vlr_",
    "vlc_",
    "ghp_",
    "gho_",
    "ghu_",
    "AIza",
    "sk-",
];

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':')
}

/// Masks known bearer/API token prefixes and removes credentials or query/fragment suffixes from
/// HTTP(S) URLs embedded in diagnostic messages.
pub fn scrub_secrets(input: &str) -> String {
    let url_scrubbed = scrub_url_credentials(input);
    scrub_prefixes(&url_scrubbed)
}

fn scrub_prefixes(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if let Some(prefix) = SECRET_PREFIXES
            .iter()
            .copied()
            .find(|p| input[i..].starts_with(p))
        {
            let before_ok = i == 0 || !is_token_char(bytes[i - 1]);
            let mut end = i + prefix.len();
            while end < bytes.len() && is_token_char(bytes[end]) {
                end += 1;
            }
            // Only redact when there is actual secret payload after the prefix.
            if before_ok && end >= i + prefix.len() + 6 {
                out.push_str(REDACTED);
                i = end;
                continue;
            }
        }
        let ch = input[i..].chars().next().expect("valid UTF-8");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn scrub_url_credentials(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0;

    while cursor < input.len() {
        let rest_lower = &lower[cursor..];
        let next = match (rest_lower.find("http://"), rest_lower.find("https://")) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        };
        let Some(rel_start) = next else {
            out.push_str(&input[cursor..]);
            break;
        };
        let url_start = cursor + rel_start;
        out.push_str(&input[cursor..url_start]);

        let tail = &input[url_start..];
        let url_end = url_start
            + tail
                .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ')' | '>' | ']'))
                .unwrap_or(tail.len());
        let url = &input[url_start..url_end];
        let cut = [url.find('?'), url.find('#')].into_iter().flatten().min();
        let base = cut.map_or(url, |idx| &url[..idx]);
        let scheme_end = base.find("://").map_or(0, |idx| idx + 3);
        let auth_end = base[scheme_end..]
            .find('/')
            .map_or(base.len(), |idx| scheme_end + idx);
        let authority = &base[scheme_end..auth_end];
        if let Some(at) = authority.rfind('@') {
            out.push_str(&base[..scheme_end]);
            out.push_str(REDACTED);
            out.push('@');
            out.push_str(&base[scheme_end + at + 1..]);
        } else {
            out.push_str(base);
        }
        cursor = url_end;
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_known_tokens_and_url_credentials() {
        assert_eq!(
            scrub_secrets("rejected token vlr_0123456789abcdef on backend"),
            "rejected token [REDACTED] on backend"
        );
        assert_eq!(
            scrub_secrets("provider error sk-ant-api03-secretvalue1234"),
            "provider error [REDACTED]"
        );
        assert_eq!(
            scrub_secrets("failed https://alice:s3cret@api.example.com/v1?key=abc#frag"),
            "failed https://[REDACTED]@api.example.com/v1"
        );
        assert_eq!(
            scrub_secrets("plain error message with http://127.0.0.1:8787/healthz"),
            "plain error message with http://127.0.0.1:8787/healthz"
        );
    }

    #[test]
    fn leaves_short_non_secret_prefixes_alone() {
        assert_eq!(scrub_secrets("run sk-1 failed"), "run sk-1 failed");
    }
}

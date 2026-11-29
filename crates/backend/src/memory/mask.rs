// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Masks recognizable secrets before text goes into shared memory, where it would otherwise
//! be replayed to teammates' sessions. Best effort: it knows common key and token shapes,
//! private-key blocks, credentials in URLs and `password=`-style assignments, not every
//! secret a person can paste.

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::{Captures, Regex};

pub const REDACTED: &str = "[secret removed]";

struct Rule {
    re: Regex,
    /// Replacement; `$name` refers to capture groups that are kept.
    with: &'static str,
}

fn rule(re: &str, with: &'static str) -> Rule {
    Rule {
        re: Regex::new(re).expect("valid secret pattern"),
        with,
    }
}

static RULES: LazyLock<Vec<Rule>> = LazyLock::new(|| {
    vec![
        rule(
            r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?(?:-----END [A-Z0-9 ]*PRIVATE KEY-----|\z)",
            "[private key removed]",
        ),
        // `scheme://user:password@host`
        rule(
            r"(?i)\b(?P<scheme>[a-z][a-z0-9+.\-]*://)[^/\s:@]+:[^/\s@]+@",
            "${scheme}[credentials removed]@",
        ),
        // Provider and forge token shapes.
        rule(r"\bsk-ant-[A-Za-z0-9_\-]{16,}", REDACTED),
        rule(r"\bsk-(?:proj-|svcacct-)?[A-Za-z0-9_\-]{20,}", REDACTED),
        rule(r"\bgh[pousr]_[A-Za-z0-9]{20,}", REDACTED),
        rule(r"\bgithub_pat_[A-Za-z0-9_]{20,}", REDACTED),
        rule(r"\bglpat-[A-Za-z0-9_\-]{20,}", REDACTED),
        rule(r"\bxox[abposr]-[A-Za-z0-9\-]{10,}", REDACTED),
        rule(r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b", REDACTED),
        rule(r"\bAIza[0-9A-Za-z_\-]{35}", REDACTED),
        rule(r"\bvl[rc]_[A-Za-z0-9_\-]{20,}", REDACTED),
        rule(
            r"\beyJ[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}",
            REDACTED,
        ),
        rule(
            r"(?i)\b(?P<scheme>bearer|basic)\s+[A-Za-z0-9._~+/=\-]{16,}",
            "${scheme} [secret removed]",
        ),
    ]
});

/// `password = …`, `API_KEY: "…"`, `client_secret=…`. Values that are only digits (counts like
/// `max_tokens = 64000`) or shorter than 6 characters are left alone.
static ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)\b(?P<name>[a-z0-9_.\-]*(?:password|passwd|pwd|secret|token|api[_\-]?key|access[_\-]?key|private[_\-]?key|credentials?)[a-z0-9_.\-]*)(?P<sep>"?\s*[:=]\s*)(?P<value>"[^"\n]*"|'[^'\n]*'|[^\s,;"'`]+)"#,
    )
    .expect("valid assignment pattern")
});

fn secret_like(value: &str) -> bool {
    let v = value.trim_matches(['"', '\'']);
    v.chars().count() >= 6
        && !v.chars().all(|c| c.is_ascii_digit())
        && v != REDACTED
        && !v.starts_with("[secret")
        && !v.starts_with('$')
}

/// `text` with recognizable secrets replaced.
pub fn mask(text: &str) -> String {
    let mut out: Cow<'_, str> = Cow::Borrowed(text);
    for r in RULES.iter() {
        if r.re.is_match(&out) {
            out = Cow::Owned(r.re.replace_all(&out, r.with).into_owned());
        }
    }
    ASSIGNMENT
        .replace_all(&out, |c: &Captures<'_>| {
            if secret_like(&c["value"]) {
                format!("{}{}{REDACTED}", &c["name"], &c["sep"])
            } else {
                c[0].to_owned()
            }
        })
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_secret_shapes() {
        // Built at run time so this file itself holds no secret-shaped literals.
        let ant = format!("sk-ant-api03-{}", "a1B2".repeat(10));
        let gh = format!("ghp_{}", "Z9y8".repeat(9));
        let gl = format!("glpat-{}", "x7".repeat(12));
        let aws = format!("AKIA{}", "ABCD2345EFGH6789");
        let vlr = format!("vlr_{}", "q".repeat(43));
        let jwt = format!(
            "eyJ{}.{}.{}",
            "h".repeat(12),
            "p".repeat(20),
            "s".repeat(20)
        );
        for secret in [&ant, &gh, &gl, &aws, &vlr, &jwt] {
            let masked = mask(&format!("use {secret} for the deploy"));
            assert_eq!(masked, format!("use {REDACTED} for the deploy"), "{secret}");
        }
        let key = "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXk\nAAAA\n-----END OPENSSH PRIVATE KEY-----";
        assert_eq!(
            mask(&format!("key:\n{key}\nthanks")),
            "key:\n[private key removed]\nthanks"
        );
        assert_eq!(
            mask("clone https://alice:hunter22@git.example.com/o/r.git"),
            "clone https://[credentials removed]@git.example.com/o/r.git"
        );
        assert_eq!(
            mask(&format!(
                "curl -H 'Authorization: Bearer {}'",
                "t0k3n".repeat(5)
            )),
            "curl -H 'Authorization: Bearer [secret removed]'"
        );
    }

    #[test]
    fn masks_assignments_but_not_counts_or_references() {
        assert_eq!(
            mask("DB_PASSWORD=correct-horse-9"),
            format!("DB_PASSWORD={REDACTED}")
        );
        assert_eq!(
            mask(r#"{"api_key": "abcd1234efgh"}"#),
            format!(r#"{{"api_key": {REDACTED}}}"#)
        );
        assert_eq!(
            mask("password: 'swordfish'"),
            format!("password: {REDACTED}")
        );
        for kept in [
            "max_tokens = 64000",
            "input_tokens: 1200, output_tokens: 300",
            "token: abc",
            "password: $DB_PASSWORD",
            "set ANTHROPIC_API_KEY in .env",
            "our staging DB is on port 6543",
            "the tokens were saved by rtk",
        ] {
            assert_eq!(mask(kept), kept);
        }
    }
}

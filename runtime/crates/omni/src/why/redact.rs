//! Stripping secrets out of what a failed command printed.
//!
//! Error output is where secrets leak: a curl with a bearer token in its
//! arguments, a database URL with a password in it, an `env` dump. Everything a
//! model sees passes through here first, the local model included. That way the
//! rule does not depend on which model answered, and a prompt logged for
//! debugging is already clean.
//!
//! This errs towards removing too much. A redacted value costs the explanation
//! a detail; a leaked one costs a credential.

use std::sync::OnceLock;

use regex_lite::Regex;

const MASK: &str = "[redacted]";

struct Rule {
    pattern: Regex,
    /// Which capture group is the secret. 0 replaces the whole match.
    group: usize,
    /// Values this rule leaves alone: in `Authorization: Bearer x` the named
    /// value is the scheme, and the credential after it has its own rule.
    keep: &'static [&'static str],
}

fn rules() -> &'static [Rule] {
    static RULES: OnceLock<Vec<Rule>> = OnceLock::new();
    RULES.get_or_init(|| {
        let rule = |pattern: &str, group: usize| Rule {
            pattern: Regex::new(pattern).expect("redaction patterns are valid"),
            group,
            keep: &[],
        };
        vec![
            // A whole private key, however it was printed.
            rule(
                r"-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?(-----END [A-Z ]*PRIVATE KEY-----|\z)",
                0,
            ),
            // Authorization headers: the scheme stays, the credential goes.
            rule(r"(?i)\b(?:bearer|basic|token)\s+([A-Za-z0-9._~+/=-]{8,})", 1),
            // Vendor key shapes that are unmistakable on their own.
            rule(r"\bsk-[A-Za-z0-9_-]{16,}", 0),
            rule(r"\bgh[pousr]_[A-Za-z0-9]{20,}", 0),
            rule(r"\bgithub_pat_[A-Za-z0-9_]{20,}", 0),
            rule(r"\bxox[abprs]-[A-Za-z0-9-]{10,}", 0),
            rule(r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b", 0),
            rule(r"\bAIza[0-9A-Za-z_-]{30,}", 0),
            rule(r"\bglpat-[A-Za-z0-9_-]{16,}", 0),
            // JSON Web Tokens.
            rule(r"\beyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}", 0),
            // Credentials inside a URL: scheme://user:password@host
            rule(r"([a-z][a-z0-9+.-]*://[^\s:/@]+):([^\s@/]+)@", 2),
            // name=value and name: value, for names that mean "secret".
            Rule {
                keep: &["bearer", "basic", "token", "digest", "negotiate"],
                ..rule(
                    r#"(?i)\b[A-Za-z0-9_.-]*(?:password|passwd|passphrase|secret|token|api[_-]?key|access[_-]?key|private[_-]?key|credential|auth)[A-Za-z0-9_.-]*["']?\s*[:=]\s*["']?([^\s"',;&]+)"#,
                    1,
                )
            },
            // Command-line flags that carry one: --password x, -p=x is too
            // ambiguous to touch, so only the long spellings.
            rule(
                r"(?i)--(?:password|passwd|token|api-key|apikey|secret|auth)(?:=|\s+)(\S+)",
                1,
            ),
        ]
    })
}

/// `text` with every secret this recognises replaced by `[redacted]`.
pub fn redact(text: &str) -> String {
    let mut out = text.to_string();
    for rule in rules() {
        out = replace_group(&out, rule);
    }
    out
}

fn replace_group(text: &str, rule: &Rule) -> String {
    let mut result = String::with_capacity(text.len());
    let mut last = 0;
    for captures in rule.pattern.captures_iter(text) {
        let Some(secret) = captures.get(rule.group) else {
            continue;
        };
        // Already masked by an earlier rule: leave it, or the mask itself
        // would be counted as a value and the text would never settle.
        if secret.as_str() == MASK
            || rule
                .keep
                .iter()
                .any(|keep| secret.as_str().eq_ignore_ascii_case(keep))
        {
            continue;
        }
        result.push_str(&text[last..secret.start()]);
        result.push_str(MASK);
        last = secret.end();
    }
    result.push_str(&text[last..]);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gone(input: &str, secret: &str) {
        let out = redact(input);
        assert!(!out.contains(secret), "{secret} survived in: {out}");
        assert!(out.contains(MASK), "nothing was masked in: {out}");
    }

    #[test]
    fn authorization_headers_lose_the_credential_but_keep_the_scheme() {
        let out = redact("curl -H 'Authorization: Bearer abcdef1234567890xyz' https://api");
        assert!(out.contains("Bearer [redacted]"), "{out}");
        assert!(!out.contains("abcdef1234567890xyz"));
    }

    #[test]
    fn vendor_keys_are_recognised_on_their_own() {
        gone(
            "error: key sk-ant-api03-AbCdEfGhIjKlMnOpQrSt rejected",
            "AbCdEfGhIjKlMnOpQrSt",
        );
        gone(
            "token ghp_0123456789abcdefghij0123456789abcdef",
            "0123456789abcdefghij",
        );
        gone(
            "AWS AKIAIOSFODNN7EXAMPLE is not authorised",
            "AKIAIOSFODNN7EXAMPLE",
        );
        gone("xoxb-1234567890-abcdefghij", "1234567890-abcdefghij");
    }

    #[test]
    fn passwords_in_urls_are_masked_and_the_rest_of_the_url_kept() {
        let out = redact("psql: could not connect to postgres://app:hunter2secret@db:5432/main");
        assert!(!out.contains("hunter2secret"), "{out}");
        assert!(
            out.contains("postgres://app:[redacted]@db:5432/main"),
            "{out}"
        );
    }

    #[test]
    fn named_secrets_are_masked_in_both_spellings() {
        gone("DB_PASSWORD=correcthorse batterystaple", "correcthorse");
        gone("api_key: \"abc123def456\"", "abc123def456");
        gone("export GITHUB_TOKEN=t0ps3cr3t", "t0ps3cr3t");
        gone("mysql --password=s3cr3t -u root", "s3cr3t");
    }

    #[test]
    fn a_private_key_is_removed_whole() {
        let key = "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAA\nmore\n-----END OPENSSH PRIVATE KEY-----";
        let out = redact(&format!("cat id_ed25519\n{key}\ndone"));
        assert!(!out.contains("b3BlbnNzaC1rZXktdjEAAAA"), "{out}");
        assert!(out.contains("done"));
    }

    #[test]
    fn a_jwt_is_masked() {
        gone(
            "Invalid token eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U",
            "dozjgNryP4J3jVmNHl0w5N",
        );
    }

    #[test]
    fn ordinary_errors_pass_through_untouched() {
        for text in [
            "cp: cannot create regular file '/etc/hosts': Permission denied",
            "E: Could not get lock /var/lib/dpkg/lock-frontend. It is held by process 1234 (apt)",
            "error: failed to push some refs to 'origin'",
            "No space left on device",
        ] {
            assert_eq!(redact(text), text);
        }
    }

    #[test]
    fn masking_twice_changes_nothing() {
        let once = redact("password=abc123 token=def456");
        assert_eq!(redact(&once), once);
    }
}

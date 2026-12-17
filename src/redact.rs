//! Masks secrets before anything reaches the index. The original chat files are never changed.
use regex::Regex;
use std::sync::LazyLock;

static RULES: LazyLock<Vec<(&'static str, Regex)>> = LazyLock::new(|| {
    [
        // bounded, so a match in a binary file (Cursor's databases) stays inside one key
        ("private-key", r"-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]{0,8000}?-----END [A-Z ]*PRIVATE KEY-----"),
        ("age-secret-key", r"AGE-SECRET-KEY-1[0-9A-Z]{58}"),
        ("age-plugin-identity", r"AGE-PLUGIN-[A-Z0-9][A-Z0-9-]*-1[0-9A-Z]{20,}"),
        // OpenBao / Vault service, batch and recovery tokens (not the bare "s." form: too common in code)
        ("openbao-token", r"\bhv[sbr]\.[0-9A-Za-z_\-]{24,}"),
        ("tailscale-key", r"\btskey-[a-z]+-[0-9A-Za-z]{6,}-[0-9A-Za-z]{16,}"),
        ("google-api-key", r"\bAIza[0-9A-Za-z_\-]{35}\b"),
        ("github-token", r"\b(?:github_pat_[0-9A-Za-z_]{40,}|gh[pousr]_[0-9A-Za-z]{30,})\b"),
        ("anthropic-key", r"\bsk-ant-[0-9A-Za-z_\-]{20,}"),
        ("openrouter-key", r"\bsk-or-v1-[0-9a-f]{64}"),
        ("openai-key", r"\bsk-(?:proj-|svcacct-|admin-)?[0-9A-Za-z_\-]{32,}"),
        ("cursor-key", r"\bkey_[0-9a-f]{64}\b"),
        ("aws-access-key", r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b"),
        // 07/12/2026: formats the chat secret scan found that sb did not know
        ("npm-token", r"\bnpm_[0-9A-Za-z]{36}\b"),
        ("google-oauth-secret", r"\bGOCSPX-[0-9A-Za-z_\-]{24,40}"),
        ("sentry-token", r"\bsntry[su]_[0-9A-Za-z+/=_\-]{40,}"),
        // Google OAuth refresh tokens (gcloud application-default credentials)
        ("google-refresh-token", r"\b1//0[0-9A-Za-z_\-]{40,}"),
        ("slack-token", r"\bxox[abpors]-[0-9A-Za-z\-]{10,}"),
        ("jwt", r"\beyJ[0-9A-Za-z_\-]{10,}\.eyJ[0-9A-Za-z_\-]{10,}\.[0-9A-Za-z_\-]{10,}"),
        ("bearer", r"(?i)\b(?:authorization:\s*bearer|bearer)\s+[0-9A-Za-z_\-\.=]{20,}"),
        ("url-password", r"\b[a-z][a-z0-9+\-.]*://[^\s:/@]+:[^\s@/]{3,}@"),
        ("wifi-psk", r#"(?i)\b(?:psk|wpa[_-]?passphrase|wifi[_-]?pass(?:word)?|WIFI_PASSWORD)\b\s*[:=]\s*"?[^\s"]{8,}"#),
        ("c-password", r#"const char\* *PASS\w* *= *"[^"]{6,}""#),
        // 17/12/2026: a Wi-Fi password typed into nmcli, and a value after --password (not $VAR, not -stdin).
        // In chat files quotes are \" and newlines \n: the span stays inside one command.
        (
            "nmcli-password",
            r#"nmcli\b(?:[^\\\n]|\\"){0,200}?\b(?:password|wifi-sec\.psk|802-11-wireless-security\.psk)\s+\\?["']?[^\s"'\\$<]{8,}"#,
        ),
        (
            "cli-password-flag",
            r#"--password\s+\\?["']?[^\s"'\\$<\-][^\s"'\\]{7,}"#,
        ),
        (
            "assignment",
            r#"(?i)\b(?:password|passwd|secret|api[_-]?key|token|access[_-]?key)\b\s*[:=]\s*["']?[^\s"'<>]{8,}"#,
        ),
    ]
    .into_iter()
    .map(|(n, r)| (n, Regex::new(r).expect("redaction regex")))
    .collect()
});

/// Rules whose hits are almost surely real secrets (the secret alarm watches these).
const ALARM_RULES: &[&str] = &[
    "private-key",
    "age-secret-key",
    "age-plugin-identity",
    "openbao-token",
    "tailscale-key",
    "google-api-key",
    "github-token",
    "anthropic-key",
    "openrouter-key",
    "openai-key",
    "cursor-key",
    "aws-access-key",
    "npm-token",
    "google-oauth-secret",
    "sentry-token",
    "google-refresh-token",
    "nmcli-password",
    "cli-password-flag",
];

/// A high-confidence secret found in a text: the rule, a short fingerprint (12 hex of SHA-256, to
/// tell new from known ones), the first 4 characters and the length. Never the value itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub rule: &'static str,
    pub tag: String,
    pub prefix: String,
    pub len: usize,
}

pub fn alarming(text: &str) -> Vec<Hit> {
    let mut out: Vec<Hit> = Vec::new();
    for (name, re) in RULES.iter().filter(|(n, _)| ALARM_RULES.contains(n)) {
        for m in re.find_iter(text) {
            let v = m.as_str();
            let tag = fnv(v);
            if out.iter().any(|h| h.tag == tag) {
                continue;
            }
            out.push(Hit {
                rule: name,
                tag,
                prefix: v.chars().take(4).collect(),
                len: v.chars().count(),
            });
        }
    }
    out
}

/// FNV-1a 64 twice with different seeds = 128 bits, hex; only to recognise a value seen before.
fn fnv(s: &str) -> String {
    let h = |seed: u64| {
        let mut h = seed;
        for b in s.bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        h
    };
    format!(
        "{:016x}{:016x}",
        h(0xcbf29ce484222325),
        h(0x84222325cbf29ce4)
    )
}

/// Byte ranges of the high-confidence secrets (the alarm rules) in `text`, without overlaps.
pub fn secret_spans(text: &str) -> Vec<(&'static str, std::ops::Range<usize>)> {
    let mut out: Vec<(&'static str, std::ops::Range<usize>)> = Vec::new();
    for (name, re) in RULES.iter().filter(|(n, _)| ALARM_RULES.contains(n)) {
        for m in re.find_iter(text) {
            if !out
                .iter()
                .any(|(_, r)| r.start < m.end() && m.start() < r.end)
            {
                out.push((name, m.range()));
            }
        }
    }
    out.sort_by_key(|(_, r)| r.start);
    out
}

/// The high-confidence rules again, for bytes (binary files such as Cursor's SQLite databases).
static BYTE_RULES: LazyLock<Vec<(&'static str, regex::bytes::Regex)>> = LazyLock::new(|| {
    RULES
        .iter()
        .filter(|(n, _)| ALARM_RULES.contains(n))
        .map(|(n, r)| {
            (
                *n,
                regex::bytes::Regex::new(r.as_str()).expect("byte regex"),
            )
        })
        .collect()
});

/// `secret_spans` on raw bytes: works on any file, UTF-8 or not.
pub fn secret_spans_bytes(b: &[u8]) -> Vec<(&'static str, std::ops::Range<usize>)> {
    let mut out: Vec<(&'static str, std::ops::Range<usize>)> = Vec::new();
    for (name, re) in BYTE_RULES.iter() {
        for m in re.find_iter(b) {
            if !out
                .iter()
                .any(|(_, r)| r.start < m.end() && m.start() < r.end)
            {
                out.push((name, m.range()));
            }
        }
    }
    out.sort_by_key(|(_, r)| r.start);
    out
}

/// Returns the text with every match replaced by `[redacted:<rule>]`, and how many were masked.
pub fn redact(text: &str) -> (String, usize) {
    let mut out = text.to_string();
    let mut n = 0;
    for (name, re) in RULES.iter() {
        if re.is_match(&out) {
            let rep = format!("[redacted:{name}]");
            n += re.find_iter(&out).count();
            out = re.replace_all(&out, rep.as_str()).into_owned();
        }
    }
    // then personal data (emails, phones, public IPs, IBANs): [pii:<rule>]
    let (out, p) = crate::pii::redact(&out);
    (out, n + p)
}

#[cfg(test)]
mod tests {
    use super::{ALARM_RULES, alarming, redact};

    #[test]
    fn masks_common_secrets() {
        let gh = format!("github_pat_{}", "A1".repeat(30));
        let (t, n) = redact(&format!("token {gh} and AKIA{} ok", "B".repeat(16)));
        assert_eq!(n, 2, "{t}");
        assert!(!t.contains("github_pat_A1"));
        assert!(t.contains("[redacted:github-token]"));
        assert!(t.contains("[redacted:aws-access-key]"));
    }

    #[test]
    fn alarms_only_on_strong_rules() {
        let gh = format!("ghp_{}", "Ab3".repeat(12));
        let hits = alarming(&format!("token {gh} twice {gh}, password=hunter2hunter2"));
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(
            (hits[0].rule, hits[0].prefix.as_str(), hits[0].len),
            ("github-token", "ghp_", 40)
        );
        assert!(!hits[0].tag.contains("Ab3"));
        let ck = format!("key_{}", "0a".repeat(32));
        assert_eq!(alarming(&ck)[0].rule, "cursor-key");
        assert!(redact(&ck).0.contains("[redacted:cursor-key]"));
        assert!(alarming("nothing to see").is_empty());
    }

    #[test]
    fn masks_the_other_secret_types() {
        let cases = [
            (format!("hvs.{}", "Ab1_".repeat(7)), "openbao-token"),
            (
                format!("tskey-auth-{}-{}", "kQ3x9Z", "Rt5".repeat(8)),
                "tailscale-key",
            ),
            (format!("sk-or-v1-{}", "0f".repeat(32)), "openrouter-key"),
            (format!("key_{}", "9c".repeat(32)), "cursor-key"),
            (format!("AIza{}", "Sy_".repeat(11) + "Qw"), "google-api-key"),
            (format!("gho_{}", "Z9".repeat(18)), "github-token"),
            (format!("ghs_{}", "a1".repeat(18)), "github-token"),
            (
                format!("AGE-PLUGIN-FIDO2-HMAC-1{}", "QW3".repeat(10)),
                "age-plugin-identity",
            ),
            (
                format!("WIFI_PASSWORD=\"{}\"", "Lk9-".repeat(3)),
                "wifi-psk",
            ),
            (format!("psk: {}", "x7Y".repeat(4)), "wifi-psk"),
            (
                format!(
                    "nmcli device wifi connect \"Home Net\" password \"{}\"",
                    "Tq8z".repeat(3)
                ),
                "nmcli-password",
            ),
            (
                format!("nmcli con modify home wifi-sec.psk {}", "Rr4p".repeat(3)),
                "nmcli-password",
            ),
            (
                format!("tool login --password {}", "Mn3k".repeat(3)),
                "cli-password-flag",
            ),
            (
                format!("const char* PASSWORD = \"{}\";", "Qq1!".repeat(2)),
                "c-password",
            ),
        ];
        for (secret, rule) in cases {
            let (t, n) = redact(&format!("value {secret} end"));
            assert!(
                n >= 1 && t.contains(&format!("[redacted:{rule}]")),
                "{rule}: {t}"
            );
            assert!(!t.contains(&secret), "{rule}: {t}");
        }
        // not the bare s. form, nor ordinary code
        assert_eq!(redact("let s.len = x; cfg.hvs = 1; key_name").1, 0);
        for strong in [
            "openbao-token",
            "tailscale-key",
            "google-api-key",
            "age-plugin-identity",
        ] {
            assert!(ALARM_RULES.contains(&strong));
        }
    }

    #[test]
    fn masks_the_new_formats_also_in_bytes() {
        let npm = format!("npm_{}", "aB3".repeat(12));
        let goc = format!("GOCSPX-{}", "x_Y-".repeat(7));
        let sen = format!("sntrys_{}", "eyJp".repeat(12));
        for (v, rule) in [
            (&npm, "npm-token"),
            (&goc, "google-oauth-secret"),
            (&sen, "sentry-token"),
        ] {
            let (t, n) = redact(&format!("use {v} now"));
            assert!(
                n >= 1 && t.contains(&format!("[redacted:{rule}]")),
                "{rule}: {t}"
            );
            assert_eq!(alarming(v)[0].rule, rule);
        }
        // a binary file: the key between non-UTF-8 bytes is found, the bytes around it are not
        let mut b = vec![0xffu8, 0x00, 0x13];
        b.extend_from_slice(npm.as_bytes());
        b.extend_from_slice(&[0x00, 0xfe]);
        let s = super::secret_spans_bytes(&b);
        assert_eq!(s, vec![("npm-token", 3..3 + npm.len())]);
    }

    #[test]
    fn leaves_normal_text() {
        let (t, n) = redact("the password prompt appeared; use keyhole get NAME");
        assert_eq!(n, 0);
        assert_eq!(t, "the password prompt appeared; use keyhole get NAME");
    }

    #[test]
    fn nmcli_password_in_a_raw_chat_line_and_no_false_hits() {
        let v = "Zx9w".repeat(3);
        let line = format!(
            r#"nmcli device wifi list\nnmcli device wifi connect \"Net\" password \"{v}\"\nnext"#
        );
        let spans = super::secret_spans_bytes(line.as_bytes());
        assert_eq!(spans.len(), 1, "{spans:?}");
        let (_, r) = &spans[0];
        assert!(
            line[r.clone()].starts_with("nmcli device wifi connect"),
            "{}",
            &line[r.clone()]
        );
        assert!(line[r.clone()].ends_with(&v));
        for ok in [
            "nmcli device wifi connect \"Net\" --ask",
            "keyhole get x | ttcli login --email E --password-stdin",
            "ttcli login --password \"$PW\"",
            "the password prompt appeared",
        ] {
            assert!(super::secret_spans(ok).is_empty(), "false hit: {ok}");
        }
    }

    #[test]
    fn masks_assignments_and_urls() {
        let (t, n) = redact("export API_KEY=abcd1234efgh5678 and https://user:hunter22@host/x"); // gitleaks:allow (fake test value)
        assert_eq!(n, 2, "{t}");
    }
}

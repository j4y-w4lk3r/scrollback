//! Personal data (PII) in chat text: email addresses, phone numbers with a country code, public
//! IPv4 addresses and IBANs. Works on bytes, so the same offsets serve the index (UTF-8 text) and
//! `sb scrub --pii` on any file (also binary ones such as Cursor's store.db).
//! Each rule is checked after the regex (domain keep-list, IP ranges, IBAN mod 97), because many
//! things in chats only look like PII: Go module versions (x@v0.1.2), version paths (lib/1.2.3.4),
//! hex dumps and coordinates.
use regex::bytes::Regex;
use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::ops::Range;
use std::sync::LazyLock;

// all patterns are ASCII-only ((?-u)): much faster on bytes, and the PII here is ASCII anyway
static DOMAIN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?-u)^[A-Za-z0-9-]{1,63}(?:\.[A-Za-z0-9-]{1,63})*\.[A-Za-z]{2,24}").unwrap()
});
static PHONE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?-u)(?:\+|0048)[1-9]\d{0,2}[ -]?\(?\d{2,3}\)?[ -]?\d{3}[ -]?\d{2,3}[ -]?\d{0,3}")
        .unwrap()
});
static IPV4: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?-u)(?:\d{1,3}\.){3}\d{1,3}\b").unwrap());
static IPV6: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?-u)[0-9A-Fa-f]{1,4}(?::[0-9A-Fa-f]{0,4}){2,7}").unwrap());
static IBAN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?-u)\b[A-Z]{2}\d{2}(?: ?[A-Z0-9]{4}){3,7}(?: ?[A-Z0-9]{1,3})?\b").unwrap()
});

/// Domains that are technical, not a person's mailbox: kept as they are.
const KEEP_DOMAINS: &[&str] = &[
    "github.com",
    "users.noreply.github.com",
    "noreply.github.com",
    "anthropic.com",
    "openssh.com",
    "cgsecurity.org",
    "archlinux.org",
    "example.com",
    "example.org",
    "example.net",
    "cursor.com",
    "openai.com",
    "bitbucket.com",
    "bitbucket.org",
    "gitlab.com",
    "golang.org",
    "kernel.org",
];
/// Last labels that are file types or code, not top-level domains.
const NOT_TLD: &[&str] = &[
    "count",
    "dex",
    "service",
    "socket",
    "timer",
    "tga",
    "png",
    "jpg",
    "jpeg",
    "svg",
    "gif",
    "webp",
    "js",
    "ts",
    "go",
    "rs",
    "py",
    "json",
    "lock",
    "so",
    "xw",
    "allowablevalues",
    "localdomain",
    "localdomai",
    "local",
    "lan",
    "internal",
    "txt",
    "md",
    "log",
    "toml",
    "yaml",
    "yml",
    "sh",
    "conf",
    "mount",
    "target",
    "slice",
    "home",
    "arpa",
    "test",
    "invalid",
    "localhost",
];

fn keep_domain(dom: &str) -> bool {
    let d = dom.to_ascii_lowercase();
    let tld = d.rsplit('.').next().unwrap_or("");
    NOT_TLD.contains(&tld)
        || KEEP_DOMAINS.iter().any(|k| d == *k || d.ends_with(&format!(".{k}")))
        // tailnet host names (user@host.tail…/ts.net) are machines, not mailboxes
        || d.contains(".tail") || d.ends_with(".ts.net")
        // version strings: x@v0.0.1-go1.26.3.linux
        || d.split('.').any(|l| l.starts_with(|c: char| c.is_ascii_digit()) || l.starts_with('v') && l[1..].starts_with(|c: char| c.is_ascii_digit()))
}

pub fn ip_is_public_v4(a: Ipv4Addr) -> bool {
    let o = a.octets();
    !(a.is_private() || a.is_loopback() || a.is_link_local() || a.is_broadcast() || a.is_multicast() || a.is_unspecified()
        || o[0] == 0 || o[0] >= 240
        || (o[0] == 100 && (64..128).contains(&o[1])) // CGNAT / tailscale
        || (o[0], o[1], o[2]) == (192, 0, 2) || (o[0], o[1], o[2]) == (198, 51, 100) || (o[0], o[1], o[2]) == (203, 0, 113)
        || (o[0] == 198 && (o[1] == 18 || o[1] == 19))
        // public resolvers are not about anyone
        || [[1, 1, 1, 1], [1, 0, 0, 1], [8, 8, 8, 8], [8, 8, 4, 4], [9, 9, 9, 9], [149, 112, 112, 112]].contains(&o))
}

fn iban_ok(s: &[u8]) -> bool {
    let c: Vec<u8> = s.iter().copied().filter(|b| *b != b' ').collect();
    if !(15..=34).contains(&c.len()) {
        return false;
    }
    let mut r: u64 = 0;
    for &b in c[4..].iter().chain(c[..4].iter()) {
        let v = if b.is_ascii_digit() {
            (b - b'0') as u64
        } else {
            (b.to_ascii_uppercase() - b'A') as u64 + 10
        };
        r = if v >= 10 {
            (r * 100 + v) % 97
        } else {
            (r * 10 + v) % 97
        };
    }
    r == 1
}

/// Length of a JSON/string escape (\n, \t, \uXXXX…) that ends right before `i`, else 0.
/// Text in chat files is JSON, so "\nanna@x.pl" is a line break and then the address.
fn escape_before(t: &[u8], i: usize) -> usize {
    if i >= 2 && t[i - 2] == b'\\' && b"nrtbf/".contains(&t[i - 1]) && (i < 3 || t[i - 3] != b'\\')
    {
        return 2;
    }
    if i >= 6
        && t[i - 6] == b'\\'
        && t[i - 5] == b'u'
        && t[i - 4..i].iter().all(|b| b.is_ascii_hexdigit())
        && (i < 7 || t[i - 7] != b'\\')
    {
        return 6;
    }
    0
}

fn before(t: &[u8], i: usize) -> u8 {
    if i == 0 || escape_before(t, i) > 0 {
        b' '
    } else {
        t[i - 1]
    }
}
fn after(t: &[u8], i: usize) -> u8 {
    *t.get(i).unwrap_or(&b' ')
}

/// Your own public addresses (crate::known_ips), always masked. Empty in tests.
fn known() -> &'static HashSet<IpAddr> {
    #[cfg(test)]
    {
        static NONE: LazyLock<HashSet<IpAddr>> = LazyLock::new(HashSet::new);
        &NONE
    }
    #[cfg(not(test))]
    {
        &crate::known_ips::KNOWN
    }
}

/// Byte ranges of personal data in `t`, sorted, without overlaps.
pub fn spans(t: &[u8]) -> Vec<(&'static str, Range<usize>)> {
    spans_with(t, known())
}

/// `spans` with a given set of known addresses.
pub fn spans_with(t: &[u8], known: &HashSet<IpAddr>) -> Vec<(&'static str, Range<usize>)> {
    let mut out: Vec<(&'static str, Range<usize>)> = Vec::new();
    // emails: start from each '@', walk left over the local part, match the domain to the right
    let local = |b: u8| b.is_ascii_alphanumeric() || b"._%+-".contains(&b);
    let mut last_end = 0;
    for at in t
        .iter()
        .enumerate()
        .filter(|(_, b)| **b == b'@')
        .map(|(i, _)| i)
    {
        if at < last_end {
            continue;
        }
        let mut s = at;
        // walk left over the local part; an escape (\n, \u003c) right before it is a boundary
        while s > 0 && at - s < 64 && local(t[s - 1]) && escape_before(t, s) == 0 {
            s -= 1;
        }
        if s == at || (s > 0 && escape_before(t, s) == 0 && local(t[s - 1])) {
            continue;
        }
        let Some(d) = DOMAIN.find(&t[at + 1..]) else {
            continue;
        };
        let end = at + 1 + d.end();
        if after(t, end).is_ascii_alphanumeric()
            || keep_domain(&String::from_utf8_lossy(d.as_bytes()))
        {
            continue;
        }
        out.push(("email", s..end));
        last_end = end;
    }
    for m in PHONE.find_iter(t) {
        let digits = m.as_bytes().iter().filter(|b| b.is_ascii_digit()).count();
        let b = before(t, m.start());
        let a = after(t, m.end());
        // 10-15 digits in all, not glued to other digits/words, not inside a version or path
        if !(10..=15).contains(&digits)
            || b.is_ascii_alphanumeric()
            || a.is_ascii_digit()
            || a == b'/'
            || a == b':'
            || (a == b'.' && after(t, m.end() + 1).is_ascii_digit())
            || b == b'/'
        {
            continue;
        }
        let r = m.start()
            ..m.end()
                - m.as_bytes()
                    .iter()
                    .rev()
                    .take_while(|c| **c == b' ' || **c == b'-')
                    .count();
        out.push(("phone", r));
    }
    for m in IPV4.find_iter(t) {
        let (b, a) = (before(t, m.start()), after(t, m.end()));
        // your own addresses: always, whatever the context
        if !known.is_empty() && !b.is_ascii_digit() && !a.is_ascii_digit() {
            if let Ok(ip) = std::str::from_utf8(m.as_bytes())
                .unwrap_or("")
                .parse::<Ipv4Addr>()
            {
                if known.contains(&IpAddr::V4(ip)) {
                    out.push(("ip", m.range()));
                    continue;
                }
            }
        }
        // lib/1.2.3.4, Chrome/120.0.1.2, v1.2.3.4, 1.2.3.4.5 are versions, not addresses
        if b == b'/'
            || b == b'.'
            || b == b'-'
            || b == b'_'
            || b.is_ascii_alphanumeric()
            || a == b'/'
            || (a == b'.' && after(t, m.end() + 1).is_ascii_digit())
        {
            continue;
        }
        // product versions: Chrome 142.0.0.0, kfxgen=3.0.1.0, version 1.2.3.4
        let pre = String::from_utf8_lossy(&t[m.start().saturating_sub(10)..m.start()])
            .to_ascii_lowercase();
        if [
            "chrome ", "firefox ", "safari ", "edge ", "kfxgen=", "version ", "version=", "ver ",
        ]
        .iter()
        .any(|v| pre.ends_with(v))
        {
            continue;
        }
        let Ok(ip) = std::str::from_utf8(m.as_bytes())
            .unwrap_or("")
            .parse::<Ipv4Addr>()
        else {
            continue;
        };
        // x.y.0.0 and x.y.z.0 are networks or versions, not someone's address
        if ip.octets()[3] == 0 {
            continue;
        }
        if ip_is_public_v4(ip) {
            out.push(("ip", m.range()));
        }
    }
    // IPv6: only your own known addresses (the general rule is IPv4 only)
    if known.iter().any(|a| a.is_ipv6()) {
        for m in IPV6.find_iter(t) {
            let (b, a) = (before(t, m.start()), after(t, m.end()));
            if b.is_ascii_hexdigit() || b == b':' || a.is_ascii_hexdigit() {
                continue;
            }
            if let Ok(ip) = std::str::from_utf8(m.as_bytes())
                .unwrap_or("")
                .parse::<Ipv6Addr>()
            {
                if known.contains(&IpAddr::V6(ip)) {
                    out.push(("ip", m.range()));
                }
            }
        }
    }
    for m in IBAN.find_iter(t) {
        if iban_ok(m.as_bytes()) {
            out.push(("iban", m.range()));
        }
    }
    out.sort_by_key(|(_, r)| (r.start, std::cmp::Reverse(r.end)));
    let mut clean: Vec<(&'static str, Range<usize>)> = Vec::new();
    for (k, r) in out {
        if clean.last().is_some_and(|(_, l)| r.start < l.end) {
            continue;
        }
        clean.push((k, r));
    }
    clean
}

static AROUND_AT: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"[A-Za-z0-9._%+-]*@[A-Za-z0-9.-]*").unwrap());

/// For `--explain`: what is around each hit, digits as '#', the value itself replaced by `[rule]`
/// and any neighbouring address by `…@…`. Never the value.
pub fn contexts(t: &[u8]) -> Vec<String> {
    let mask = |b: &[u8]| -> String {
        String::from_utf8_lossy(b)
            .chars()
            .map(|c| {
                if c.is_ascii_digit() {
                    '#'
                } else if c.is_control() {
                    ' '
                } else {
                    c
                }
            })
            .collect()
    };
    spans(t)
        .into_iter()
        .map(|(k, r)| {
            let a = r.start.saturating_sub(24);
            let z = (r.end + 12).min(t.len());
            let ctx = format!("{}\u{1}{}", mask(&t[a..r.start]), mask(&t[r.end..z]));
            AROUND_AT
                .replace_all(&ctx, "…@…")
                .replace('\u{1}', &format!("[{k}]"))
        })
        .collect()
}

/// The text with each personal value replaced by `[pii:<rule>]`, and how many.
pub fn redact(text: &str) -> (String, usize) {
    let sp = spans(text.as_bytes());
    if sp.is_empty() {
        return (text.to_string(), 0);
    }
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for (k, r) in &sp {
        // spans come from ASCII patterns, so they sit on char boundaries
        out.push_str(&text[at..r.start]);
        out.push_str(&format!("[pii:{k}]"));
        at = r.end;
    }
    out.push_str(&text[at..]);
    (out, sp.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(t: &str) -> Vec<&'static str> {
        spans(t.as_bytes()).into_iter().map(|(k, _)| k).collect()
    }

    #[test]
    fn finds_real_personal_data() {
        assert_eq!(
            kinds("mail jan.kowalski@gmail.com or jan@uni.example.ac.uk"),
            vec!["email", "email"]
        );
        assert_eq!(kinds("call +48 500 000 001 now"), vec!["phone"]);
        assert_eq!(kinds("send_sms(ser, '+48500000001')"), vec!["phone"]);
        assert_eq!(kinds("ssh root@81.2.69.160 -p 22"), vec!["ip"]);
        assert_eq!(kinds("HostName 81.2.69.160"), vec!["ip"]);
        assert_eq!(kinds("IBAN GB82 WEST 1234 5698 7654 32 ok"), vec!["iban"]);
        assert_eq!(kinds("GB82WEST12345698765432"), vec!["iban"]);
    }

    #[test]
    fn leaves_things_that_only_look_like_it() {
        for t in [
            "golang.org/x/sys@v0.0.1-go1.26.3.linux-amd64",
            "git@github.com:me/x.git, noreply@anthropic.com, user@example.com",
            "me@server.tail.abcd.dev and you@laptop.ts.net",
            "logo@2x.tga, icon@3x.png, x@odata.count",
            "lua-cjson/2.1.0.10 and Chrome/120.0.6099.71 and openjdk/21.0.2.1",
            "addresses 10.0.0.1 192.168.1.10 100.64.0.99 127.0.0.1 8.8.8.8 1.1.1.1",
            "version 1.2.3.4.5 here",
            "xxd: 4111 1111 1111 1111 and swipe 1000 1500 1000 500",
            "GB82 WEST 1234 5698 7654 33",
            "uuid 0123456789abcdef01234567 and +1.5 and 2026-12-07",
            "2026-11-05 12:27:45.123456789 +0100 1234567 /boot/EFI",
            "\"device\":\"Chrome 142.0.0.0\", kfxgen=3.0.1.5, version 2.1.0.13, net 81.2.69.0/24",
        ] {
            assert!(kinds(t).is_empty(), "{t}: {:?}", kinds(t));
        }
    }

    #[test]
    fn redacts_with_markers_and_keeps_the_rest() {
        let (t, n) = redact("to a.b@gmail.com from 81.2.69.160, tel +48 500 000 001.");
        assert_eq!(n, 3, "{t}");
        assert_eq!(t, "to [pii:email] from [pii:ip], tel [pii:phone].");
    }

    #[test]
    fn json_escapes_stay_outside_the_match() {
        for t in [
            r#"{"t":"line\nanna@gmail.com x"}"#,
            r#"{"t":"\u003canna@gmail.com\u003e"}"#,
            r#"{"t":"a\tanna@gmail.com"}"#,
        ] {
            let sp = spans(t.as_bytes());
            assert_eq!(sp.len(), 1, "{t}");
            assert_eq!(&t[sp[0].1.clone()], "anna@gmail.com", "{t}");
            let mut b = t.as_bytes().to_vec();
            for i in sp[0].1.clone() {
                b[i] = b'*';
            }
            assert!(
                serde_json::from_slice::<serde_json::Value>(&b).is_ok(),
                "{}",
                String::from_utf8_lossy(&b)
            );
        }
        assert_eq!(kinds(r#"{"t":"call\n+48 500 000 001"}"#), vec!["phone"]);
        assert_eq!(kinds(r#"{"t":"host\n81.2.69.160"}"#), vec!["ip"]);
    }

    #[test]
    fn known_addresses_are_masked_everywhere() {
        let known: HashSet<IpAddr> = ["81.2.69.0", "2a02:1234::5"]
            .iter()
            .map(|s| s.parse().unwrap())
            .collect();
        let k = |t: &str| {
            spans_with(t.as_bytes(), &known)
                .into_iter()
                .map(|(k, _)| k)
                .collect::<Vec<_>>()
        };
        // x.x.x.0 and after '/' the general rule leaves alone; known ones are masked anyway
        assert_eq!(k("net/81.2.69.0 here"), vec!["ip"]);
        assert_eq!(k("home [2a02:1234::5]:41641 and 2a02:1234::6"), vec!["ip"]);
        assert_eq!(k("281.2.69.0 and 2a02:1234::55"), Vec::<&str>::new());
        // without the list, as before
        assert!(spans("net/81.2.69.0 here".as_bytes()).is_empty());
    }

    #[test]
    fn spans_are_on_bytes_in_binary_data() {
        let mut b = vec![0u8, 159, 146, 150];
        b.extend_from_slice(b" a.b@gmail.com ");
        b.push(255);
        let sp = spans(&b);
        assert_eq!(sp.len(), 1);
        assert_eq!(&b[sp[0].1.clone()], b"a.b@gmail.com");
    }
}

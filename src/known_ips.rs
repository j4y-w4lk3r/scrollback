//! Your own public addresses, known exactly: this machine's public IPv4/IPv6 (`tailscale netcheck`)
//! and the public address of every peer it talks to directly (`tailscale status`: CurAddr, Addrs).
//! Built once per run, in memory only (never written anywhere). The PII rules always mask these,
//! also where the general IP rule would leave a number alone, and also as IPv6.
//! SB_KNOWN_IPS=off turns it off (tests, or a machine without tailscale).
use std::collections::HashSet;
use std::net::IpAddr;
use std::process::{Command, Stdio};
use std::sync::LazyLock;
use std::time::Duration;

pub static KNOWN: LazyLock<HashSet<IpAddr>> = LazyLock::new(|| {
    if std::env::var("SB_KNOWN_IPS").is_ok_and(|v| v == "off") {
        return HashSet::new();
    }
    let mut out = HashSet::new();
    for json in [
        run(&["status", "--json"]),
        run(&["netcheck", "--format", "json"]),
    ]
    .into_iter()
    .flatten()
    {
        collect(&json, &mut out);
    }
    out
});

/// The tailscale CLI: on the PATH, or inside the macOS app.
fn tailscale() -> &'static str {
    const MAC: &str = "/Applications/Tailscale.app/Contents/MacOS/Tailscale";
    if std::path::Path::new(MAC).exists()
        && Command::new("tailscale")
            .arg("version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_err()
    {
        MAC
    } else {
        "tailscale"
    }
}

/// Run tailscale with a 5 s limit; None when it is missing, slow or fails.
fn run(args: &[&str]) -> Option<serde_json::Value> {
    let mut child = Command::new(tailscale())
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .stdin(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut s = String::new();
        let _ = std::io::Read::read_to_string(&mut stdout, &mut s);
        let _ = tx.send(s);
    });
    match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(s) => {
            let _ = child.wait();
            serde_json::from_str(&s).ok()
        }
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            None
        }
    }
}

/// "1.2.3.4:41641", "[2a01::1]:41641" or a bare address -> the address.
fn parse_addr(s: &str) -> Option<IpAddr> {
    let s = s.trim();
    if let Ok(a) = s.parse::<IpAddr>() {
        return Some(a);
    }
    if let Ok(sa) = s.parse::<std::net::SocketAddr>() {
        return Some(sa.ip());
    }
    None
}

pub fn is_public(a: &IpAddr) -> bool {
    match a {
        IpAddr::V4(v) => crate::pii::ip_is_public_v4(*v),
        // global unicast 2000::/3, not documentation 2001:db8::/32
        IpAddr::V6(v) => {
            (v.segments()[0] & 0xe000) == 0x2000
                && !(v.segments()[0] == 0x2001 && v.segments()[1] == 0x0db8)
        }
    }
}

/// Public addresses from tailscale's JSON (status or netcheck), into `out`.
pub fn collect(v: &serde_json::Value, out: &mut HashSet<IpAddr>) {
    let mut add = |s: &str| {
        if let Some(a) = parse_addr(s).filter(is_public) {
            out.insert(a);
        }
    };
    // netcheck: GlobalV4 / GlobalV6
    for k in ["GlobalV4", "GlobalV6"] {
        if let Some(s) = v.get(k).and_then(|x| x.as_str()) {
            add(s);
        }
    }
    // status: Self and every Peer: CurAddr and Addrs (endpoints)
    let mut nodes: Vec<&serde_json::Value> = Vec::new();
    if let Some(s) = v.get("Self") {
        nodes.push(s);
    }
    if let Some(p) = v.get("Peer").and_then(|p| p.as_object()) {
        nodes.extend(p.values());
    }
    for n in nodes {
        if let Some(s) = n.get("CurAddr").and_then(|x| x.as_str()) {
            add(s);
        }
        for a in n
            .get("Addrs")
            .and_then(|x| x.as_array())
            .into_iter()
            .flatten()
        {
            if let Some(s) = a.as_str() {
                add(s);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_public_endpoints_only() {
        let status = serde_json::json!({
            "Self": {"Addrs": ["192.168.1.5:41641", "81.2.69.160:41641", "[2a02:1234::5]:41641"], "CurAddr": ""},
            "Peer": {"k1": {"CurAddr": "203.0.113.9:41641", "Addrs": null}, "k2": {"CurAddr": "81.2.69.142:41641"}, "k3": {"CurAddr": "100.64.0.3:1"}}
        });
        let netcheck =
            serde_json::json!({"GlobalV4": "81.2.69.161:3478", "GlobalV6": "[2a02:1234::7]:3478"});
        let mut s = HashSet::new();
        collect(&status, &mut s);
        collect(&netcheck, &mut s);
        let mut got: Vec<String> = s.iter().map(|a| a.to_string()).collect();
        got.sort();
        assert_eq!(
            got,
            vec![
                "2a02:1234::5",
                "2a02:1234::7",
                "81.2.69.142",
                "81.2.69.160",
                "81.2.69.161"
            ]
        );
    }
}

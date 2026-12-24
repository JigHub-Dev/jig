//! E-mail addresses, public IP addresses and home folders written inside a text. One engine for `land`
//! and `push`.

use std::net::Ipv4Addr;
use std::sync::LazyLock;

use regex::bytes::Regex;

fn fixed(expr: &str) -> Regex {
    Regex::new(expr).expect("a fixed expression compiles")
}

static MAIL: LazyLock<Regex> =
    LazyLock::new(|| fixed(r"[A-Za-z0-9._%+-]+@([A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*\.[A-Za-z]{2,})"));
/// Domains that name nobody.
static SAFE_DOMAIN: LazyLock<Regex> = LazyLock::new(|| {
    fixed(concat!(
        r"(?i)(?:(^|\.)(example|test|invalid|localhost)(\.[a-z]{2,})?$",
        r"|(^|\.)(ejemplo\.com|example\.(com|org|net))$|\.(service|zip|rev)$)",
    ))
});
static IPV4: LazyLock<Regex> = LazyLock::new(|| fixed(r"[0-9]{1,3}(?:\.[0-9]{1,3}){3}"));
static HOMES: LazyLock<Regex> = LazyLock::new(|| fixed(r"/(?:Users|home)/[A-Za-z][\w.-]+"));

fn word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn public(address: &[u8]) -> bool {
    let Some(ip) = std::str::from_utf8(address)
        .ok()
        .and_then(|a| a.parse::<Ipv4Addr>().ok())
    else {
        return false;
    };
    let [a, b, c, _] = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_documentation()
        || ip.is_multicast()
        || a == 0
        || a >= 240
        || (a == 100 && (64..128).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 198 && (18..20).contains(&b)))
}

/// The e-mail addresses of a text, but for those of example domains.
pub fn mails(text: &[u8]) -> impl Iterator<Item = &[u8]> {
    MAIL.captures_iter(text)
        .filter(|c| !SAFE_DOMAIN.is_match(&c[1]))
        .filter_map(|c| c.get(0))
        .map(|m| m.as_bytes())
}

/// The public IPv4 addresses of a text.
pub fn public_ips(text: &[u8]) -> impl Iterator<Item = &[u8]> {
    IPV4.find_iter(text)
        .filter(move |m| {
            let joined = |b: Option<&u8>| b.is_some_and(|b| word(*b) || *b == b'.');
            !joined(text[..m.start()].last()) && !joined(text.get(m.end())) && public(m.as_bytes())
        })
        .map(|m| m.as_bytes())
}

/// The paths of a text that start at the home folder of an account.
pub fn homes(text: &[u8]) -> impl Iterator<Item = &[u8]> {
    HOMES
        .find_iter(text)
        .filter(move |m| {
            !text[..m.start()]
                .last()
                .is_some_and(|b| word(*b) || b"}./-".contains(b))
        })
        .map(|m| m.as_bytes())
}

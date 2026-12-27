//! The request guards of the board (contract F5 §2.3): who may talk to it and who may decide.

// lang:file

use crate::http::{Request, Response, constant_time_eq};
use jig_types::msg;

/// Why a request was refused.
#[derive(Debug, PartialEq, Eq)]
pub enum Rejection {
    /// `Host` is not this machine on this port (DNS rebinding).
    Host,
    /// The request comes from another site.
    Origin,
    /// A decision without a valid token.
    Token,
    /// A decision that is not JSON.
    ContentType,
}

impl Rejection {
    /// The response for the refusal.
    pub fn response(&self) -> Response {
        match self {
            Rejection::Host => Response::text(
                403,
                msg!(es: "Host no permitido", en: "host not allowed").get(),
            ),
            Rejection::Origin => Response::text(
                403,
                msg!(es: "origen no permitido", en: "origin not allowed").get(),
            ),
            Rejection::Token => Response::text(
                401,
                msg!(es: "falta el token o no es válido", en: "the token is missing or not valid")
                    .get(),
            ),
            Rejection::ContentType => Response::text(
                415,
                msg!(es: "se espera application/json", en: "application/json expected").get(),
            ),
        }
    }
}

fn own_hosts(port: u16) -> [String; 2] {
    [format!("127.0.0.1:{port}"), format!("localhost:{port}")]
}

/// Checks that apply to every request: `Host`, `Sec-Fetch-Site` and `Origin`.
pub fn check_headers(request: &Request, port: u16) -> Result<(), Rejection> {
    let hosts = own_hosts(port);
    match request.header("host") {
        Some(host) if hosts.iter().any(|h| h.eq_ignore_ascii_case(host)) => {}
        _ => return Err(Rejection::Host),
    }
    if let Some(site) = request.header("sec-fetch-site")
        && site != "same-origin"
        && site != "none"
    {
        return Err(Rejection::Origin);
    }
    if let Some(origin) = request.header("origin")
        && !origin_is_own(origin, port)
    {
        return Err(Rejection::Origin);
    }
    Ok(())
}

fn origin_is_own(origin: &str, port: u16) -> bool {
    own_hosts(port)
        .iter()
        .any(|h| origin.eq_ignore_ascii_case(&format!("http://{h}")))
}

/// Extra checks for a decision: `Origin` present, JSON body and the token.
pub fn check_post(request: &Request, port: u16, token: &str) -> Result<(), Rejection> {
    match request.header("origin") {
        Some(origin) if origin_is_own(origin, port) => {}
        _ => return Err(Rejection::Origin),
    }
    let json = request.header("content-type").is_some_and(|c| {
        c.split(';')
            .next()
            .is_some_and(|m| m.trim().eq_ignore_ascii_case("application/json"))
    });
    if !json {
        return Err(Rejection::ContentType);
    }
    match request.header("x-jig-token") {
        Some(given) if !token.is_empty() && constant_time_eq(given, token) => Ok(()),
        _ => Err(Rejection::Token),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn request(headers: &[(&str, &str)]) -> Request {
        Request {
            method: "POST".into(),
            path: "/api/approve".into(),
            query: Vec::new(),
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<HashMap<_, _>>(),
            body: Vec::new(),
        }
    }

    #[test]
    fn only_this_machine_and_port_may_be_the_host() {
        for ok in ["127.0.0.1:9000", "localhost:9000", "LOCALHOST:9000"] {
            assert_eq!(
                check_headers(&request(&[("host", ok)]), 9000),
                Ok(()),
                "{ok}"
            );
        }
        for bad in [
            "evil.com",
            "127.0.0.1",
            "127.0.0.1:9001",
            "127.0.0.1.evil.com:9000",
            "0.0.0.0:9000",
        ] {
            assert_eq!(
                check_headers(&request(&[("host", bad)]), 9000),
                Err(Rejection::Host),
                "{bad}"
            );
        }
        assert_eq!(check_headers(&request(&[]), 9000), Err(Rejection::Host));
    }

    #[test]
    fn other_sites_are_refused() {
        let host = ("host", "127.0.0.1:9000");
        assert_eq!(
            check_headers(&request(&[host, ("sec-fetch-site", "cross-site")]), 9000),
            Err(Rejection::Origin)
        );
        assert_eq!(
            check_headers(&request(&[host, ("sec-fetch-site", "same-origin")]), 9000),
            Ok(())
        );
        assert_eq!(
            check_headers(&request(&[host, ("origin", "http://evil.com")]), 9000),
            Err(Rejection::Origin)
        );
        assert_eq!(
            check_headers(&request(&[host, ("origin", "http://127.0.0.1:9000")]), 9000),
            Ok(())
        );
    }

    #[test]
    fn a_decision_needs_origin_json_and_token() {
        let good = [
            ("origin", "http://127.0.0.1:9000"),
            ("content-type", "application/json; charset=utf-8"),
            ("x-jig-token", "secret"),
        ];
        assert_eq!(check_post(&request(&good), 9000, "secret"), Ok(()));
        assert_eq!(
            check_post(&request(&good), 9000, "other"),
            Err(Rejection::Token)
        );
        assert_eq!(check_post(&request(&good), 9000, ""), Err(Rejection::Token));
        assert_eq!(
            check_post(&request(&good[..2]), 9000, "secret"),
            Err(Rejection::Token)
        );
        assert_eq!(
            check_post(&request(&good[1..]), 9000, "secret"),
            Err(Rejection::Origin)
        );
        let form = [good[0], ("content-type", "text/plain"), good[2]];
        assert_eq!(
            check_post(&request(&form), 9000, "secret"),
            Err(Rejection::ContentType)
        );
    }
}

//! What `jigd` allows, fixed when the server opens its home: there is no moment, not even during
//! recovery, when a project is served with a more permissive value than the configured one.

use crate::hooks::Hooks;
use crate::usage::Intake;

/// The effective `host_only` and where it comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostOnly {
    configured: Option<bool>,
    /// The `[net]` settings that say the server is reached from outside.
    exposed: Vec<String>,
    /// Why the first of them does.
    why_exposed: Option<&'static str>,
}

impl HostOnly {
    pub(crate) fn decide(configured: Option<bool>, signs: Vec<(&'static str, String)>) -> HostOnly {
        HostOnly {
            configured,
            why_exposed: signs.first().map(|(why, _)| *why),
            exposed: signs.into_iter().map(|(_, setting)| setting).collect(),
        }
    }

    pub fn on(&self) -> bool {
        self.configured.unwrap_or(!self.exposed.is_empty())
    }

    /// What `health` shows.
    pub fn why(&self) -> &'static str {
        match self.configured {
            Some(true) => "on: set in jigd.toml",
            Some(false) => "off: set in jigd.toml",
            None => self.why_exposed.unwrap_or("off: loopback only"),
        }
    }

    /// What to warn about: the signs of exposure of a server that was told to run commands.
    pub fn exposed_and_off(&self) -> Option<&[String]> {
        (!self.on() && !self.exposed.is_empty()).then_some(self.exposed.as_slice())
    }
}

/// The security settings of a server. [`crate::Server::open_with`] takes them and nothing changes them
/// afterwards.
#[derive(Debug, Clone)]
pub struct ServerPolicy {
    /// `[server] host_only` (P16 §3): no command of any project runs in this server.
    pub host_only: bool,
    /// `[server] projects_widen_filter`: whether a project's `[land]` may accept more than the
    /// server's filter does (`host_only` says no whatever this says).
    pub projects_widen_filter: bool,
    /// `[intake]`: how much new content may come in, and from where.
    pub intake: Intake,
    /// `[delegates] allow`: system users that may declare the author of a change on someone else's
    /// behalf (P3 §3.1).
    pub delegates: Vec<String>,
    /// `[server] trust_own_org_runners`: two runners of one organisation (same `responsible` within
    /// one issuer) with different keys may confirm each other. Off unless the administrator says so.
    pub trust_own_org_runners: bool,
    /// `[projects.<name>.sandbox] unconfined`: the projects whose `jig.toml` may run the resolver
    /// and the repairer with `sandbox = false`. For any other it is ignored.
    pub unconfined: std::collections::BTreeSet<String>,
}

/// What the trunk engine is told about the program around it, one name per rule.
#[derive(Debug, Clone, Copy)]
pub(crate) struct EnginePolicy {
    /// Whether a project's `[land]` may accept more than the server's filter does.
    pub widens_filter: bool,
    /// A `land` with its files inside is made in the store: no working folder, not even for a moment.
    pub lands_in_store: bool,
    /// Only a verified person accepts new rules of green; the absence of an agent is not enough.
    pub rules_need_person: bool,
}

impl Default for EnginePolicy {
    fn default() -> EnginePolicy {
        ServerPolicy::default().engine()
    }
}

impl ServerPolicy {
    /// The rules of the engine under these settings.
    pub(crate) fn engine(&self) -> EnginePolicy {
        EnginePolicy {
            widens_filter: self.projects_widen_filter && !self.host_only,
            lands_in_store: self.host_only,
            rules_need_person: self.host_only,
        }
    }

    /// The hooks of the projects under these settings.
    pub(crate) fn hooks(&self) -> Hooks {
        #[cfg(feature = "person")]
        return if self.host_only {
            Hooks::local_without_exec()
        } else {
            Hooks::local()
        };
        #[cfg(not(feature = "person"))]
        Hooks::hosting_only()
    }
}

impl Default for ServerPolicy {
    fn default() -> ServerPolicy {
        ServerPolicy {
            host_only: false,
            projects_widen_filter: true,
            intake: Intake::default(),
            delegates: Vec::new(),
            trust_own_org_runners: false,
            unconfined: Default::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::load_host_only;

    fn decide(toml: &str) -> (bool, &'static str, Option<Vec<String>>) {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("jigd.toml"), toml).unwrap();
        let got = load_host_only(home.path(), None).unwrap();
        let warned = got.exposed_and_off().map(<[String]>::to_vec);
        (got.on(), got.why(), warned)
    }

    const EXPOSED: [&str; 6] = [
        "listen = \"0.0.0.0:7443\"",
        "listen = \"[::]:7443\"",
        "listen = \"192.168.1.10:7443\"",
        "listen_http = \"0.0.0.0:7080\"",
        "listen_http = \"[2001:db8::1]:7080\"",
        "listen = \"127.0.0.1:7443\"\nlisten_http = \"10.0.0.2:7080\"",
    ];

    const LOCAL: [&str; 3] = [
        "listen = \"127.0.0.1:7443\"",
        "listen = \"127.9.9.9:7443\"",
        "listen = \"[::1]:7443\"\nlisten_http = \"127.0.0.1:7080\"",
    ];

    #[test]
    fn host_only_is_on_by_default_with_a_non_local_listener() {
        for net in EXPOSED {
            let got = decide(&format!("[net]\n{net}"));
            assert_eq!(got, (true, "on: non-local listener", None), "{net}");
        }
    }

    #[test]
    fn host_only_false_is_honoured_and_warned_about_with_a_non_local_listener() {
        for net in EXPOSED {
            let (on, why, warned) = decide(&format!("[server]\nhost_only = false\n[net]\n{net}"));
            assert_eq!((on, why), (false, "off: set in jigd.toml"), "{net}");
            assert_eq!(warned.map(|w| w.len()), Some(1), "{net}");
        }
    }

    const PROXIED: [&str; 3] = [
        "listen_http = \"127.0.0.1:7080\"\nbehind_proxy = true",
        "listen_http = \"127.0.0.1:7080\"\ntrusted_proxies = [\"127.0.0.1/32\"]",
        "listen = \"[::1]:7443\"\nbehind_proxy = true\npublic_url = \"http://localhost\"",
    ];

    const PUBLISHED: [&str; 5] = [
        "https://jigd.example.com",
        "https://203.0.113.7:7443/jig",
        "https://[2001:db8::1]",
        "https://localhost.example.com",
        "https://localhost@jigd.example.com",
    ];

    fn published(url: &str) -> String {
        format!("listen_http = \"127.0.0.1:7080\"\npublic_url = \"{url}\"")
    }

    #[test]
    fn host_only_is_on_behind_a_proxy_and_false_is_honoured() {
        for net in PROXIED {
            let got = decide(&format!("[net]\n{net}"));
            assert_eq!(got, (true, "on: behind a proxy", None), "{net}");
            let (on, why, warned) = decide(&format!("[server]\nhost_only = false\n[net]\n{net}"));
            assert_eq!((on, why), (false, "off: set in jigd.toml"), "{net}");
            assert!(warned.is_some(), "{net}");
        }
    }

    #[test]
    fn host_only_is_on_with_a_public_url_of_another_host_and_false_is_honoured() {
        for url in PUBLISHED {
            let net = published(url);
            let got = decide(&format!("[net]\n{net}"));
            assert_eq!(got, (true, "on: public url", None), "{url}");
            let (on, why, warned) = decide(&format!("[server]\nhost_only = false\n[net]\n{net}"));
            assert_eq!((on, why), (false, "off: set in jigd.toml"), "{url}");
            assert!(warned.is_some(), "{url}");
        }
    }

    #[test]
    fn host_only_stays_off_with_a_local_public_url_and_no_proxy() {
        for url in [
            "http://localhost",
            "https://LocalHost:7443/jig",
            "http://127.0.0.1:7080",
            "https://[::1]:7443",
        ] {
            let got = decide(&format!("[net]\n{}\nbehind_proxy = false", published(url)));
            assert_eq!(got, (false, "off: loopback only", None), "{url}");
        }
    }

    #[test]
    fn host_only_stays_off_on_loopback_or_without_network() {
        for net in LOCAL {
            let got = decide(&format!("[net]\n{net}"));
            assert_eq!(got, (false, "off: loopback only", None), "{net}");
        }
        assert_eq!(decide(""), (false, "off: loopback only", None));
    }

    #[test]
    fn host_only_true_is_on_anywhere() {
        for net in EXPOSED.iter().chain(&LOCAL) {
            let got = decide(&format!("[server]\nhost_only = true\n[net]\n{net}"));
            assert_eq!(got, (true, "on: set in jigd.toml", None), "{net}");
        }
        let got = decide("[server]\nhost_only = true");
        assert_eq!(got, (true, "on: set in jigd.toml", None));
    }
}

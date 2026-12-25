//! Which registries the client tools answer for: a token, a refresh or a sign-in goes to no other host (SPEC §3.1).

use reqwest::Url;

use crate::Error;

/// The domains PrivateCrates serves registries under.
pub const DOMAINS: &[&str] = &["privatecrates.dev", "dev.privatecrates.dev"];

/// Why a registry is trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trust {
    /// Served by PrivateCrates: `https://<name>.<domain>`, or a domain of [`DOMAINS`] itself, which is where
    /// `cargo privatecrates login` keeps the token every registry under it shares.
    Served,
    /// On this machine (`localhost`, `*.localhost` or a loopback address), over http or https and on any port: local
    /// development and tests. Reaching one already takes code running on the developer's machine.
    Loopback,
}

/// How far a registry's base URL (`https://acme.privatecrates.dev`) is trusted; `None` for any other URL.
pub fn registry(base: &str) -> Option<Trust> {
    let url = Url::parse(base).ok()?;
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let loopback = match url.domain() {
        Some(host) => host == "localhost" || host.ends_with(".localhost"),
        // An IP address, which `host_str` gives in its URL form: IPv6 in brackets.
        None => url
            .host_str()?
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback()),
    };
    if loopback && matches!(url.scheme(), "http" | "https") {
        return Some(Trust::Loopback);
    }
    let served = url.scheme() == "https"
        && url.port().is_none()
        && matches!(url.path(), "" | "/")
        && url.query().is_none()
        && url.fragment().is_none()
        && url.domain().is_some_and(served_host);
    served.then_some(Trust::Served)
}

/// [`registry`], or the error to show for a registry it does not trust: call it before any request to the registry.
pub fn require(base: &str) -> Result<Trust, Error> {
    registry(base).ok_or_else(|| Error::UntrustedRegistry {
        base: base.to_owned(),
    })
}

/// A domain of [`DOMAINS`], or one non-empty label under one.
fn served_host(host: &str) -> bool {
    DOMAINS.iter().any(|domain| {
        host == *domain
            || host
                .strip_suffix(domain)
                .and_then(|rest| rest.strip_suffix('.'))
                .is_some_and(|label| !label.is_empty() && !label.contains('.'))
    })
}

#[cfg(test)]
mod tests {
    use super::{Trust, registry};

    #[test]
    fn registry_trust_by_host() {
        let table: &[(&str, Option<Trust>)] = &[
            ("https://acme.privatecrates.dev", Some(Trust::Served)),
            ("https://acme.privatecrates.dev/", Some(Trust::Served)),
            ("https://privatecrates.dev", Some(Trust::Served)),
            ("https://acme.dev.privatecrates.dev", Some(Trust::Served)),
            ("https://dev.privatecrates.dev", Some(Trust::Served)),
            ("http://acme.localhost:8080", Some(Trust::Loopback)),
            ("http://localhost:3000", Some(Trust::Loopback)),
            ("http://127.0.0.1:9", Some(Trust::Loopback)),
            ("http://[::1]:9", Some(Trust::Loopback)),
            ("http://acme.privatecrates.dev", None),
            ("https://example.com", None),
            ("https://privatecrates.dev.example.com", None),
            ("https://evilprivatecrates.dev", None),
            ("https://a.b.privatecrates.dev", None),
            ("https://user@acme.privatecrates.dev", None),
            ("https://acme.privatecrates.dev:8443", None),
            ("https://acme.privatecrates.dev/x", None),
            ("https://acme.privatecrates.dev/?x", None),
            ("https://localhost.example.com", None),
            ("http://user@localhost:3000", None),
            ("ftp://localhost", None),
            ("not a url", None),
        ];
        for (base, trust) in table {
            assert_eq!(registry(base), *trust, "{base}");
        }
    }
}

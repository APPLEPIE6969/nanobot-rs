//! Outgoing-request policy: the SSRF guard.
//!
//! The threat is an agent that fetches a URL on the user's instruction. A
//! URL that resolves to `127.0.0.1` reaches a service on the user's own
//! machine; one that resolves to `169.254.169.254` reaches the cloud metadata
//! service and, with it, the instance's credentials. Neither looks like an
//! internal address when it is written down.
//!
//! So the check is on the *resolved address*, not the URL text. Three steps:
//!
//! 1. The scheme must be `http` or `https`. `file://` and `gopher://` are not
//!    fetched over HTTP and have no business being here.
//! 2. The hostname is resolved, and **every** address it resolves to is
//!    checked. One address being public does not make the hostname safe —
//!    DNS can answer with a public address and a private one.
//! 3. The address is compared against the blocked ranges, with the
//!    configured allow-list taking precedence.
//!
//! The check happens *before* the request, and the addresses that passed are
//! pinned for it, so a name that resolves differently on the second lookup
//! cannot slip through between the check and the fetch.

use std::net::IpAddr;
use std::sync::OnceLock;

use ipnet::IpNet;
use url::Url;

/// How many redirects a fetch may follow.
///
/// Bounded because each redirect is another request to an unvalidated host,
/// and an unbounded chain is a denial-of-service vector against ourselves.
pub const MAX_REDIRECTS: usize = 5;

/// The ranges an outgoing request may not reach.
///
/// The comments say why each one is here, because "private" is not a reason
/// a reader can check.
fn blocked_networks() -> &'static [IpNet] {
    static NETWORKS: OnceLock<Vec<IpNet>> = OnceLock::new();
    NETWORKS.get_or_init(|| {
        [
            // "This network" / unspecified. May route to the local host.
            ("0.0.0.0", 8),
            // RFC1918 private ranges.
            ("10.0.0.0", 8),
            // Carrier-grade NAT. Shared address space, and Tailscale's range.
            ("100.64.0.0", 10),
            // Loopback.
            ("127.0.0.0", 8),
            // Link-local, and the cloud metadata address.
            ("169.254.0.0", 16),
            ("172.16.0.0", 12),
            ("192.168.0.0", 16),
            // IPv6 unspecified and loopback.
            ("::", 128),
            ("::1", 128),
            // Unique local.
            ("fc00::", 7),
            // Link-local.
            ("fe80::", 10),
        ]
        .into_iter()
        .filter_map(|(addr, prefix)| {
            let ip: IpAddr = addr.parse().ok()?;
            IpNet::new(ip, prefix).ok()
        })
        .collect()
    })
}

/// Why a URL was refused.
///
/// The wording is a contract: these strings reach the model as tool errors,
/// and upstream Python nanobot produces the same text for the same condition.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum NetworkError {
    /// The URL's scheme is not one this agent fetches.
    #[error("Only http/https allowed, got '{0}'")]
    UnsupportedScheme(String),
    /// The URL has no authority component.
    #[error("Missing domain")]
    MissingDomain,
    /// The URL has no host.
    #[error("Missing hostname")]
    MissingHostname,
    /// The hostname could not be resolved.
    #[error("Cannot resolve hostname: {0}")]
    CannotResolve(String),
    /// The hostname names the local machine.
    #[error("Blocked local/internal hostname: {0}")]
    BlockedHostname(String),
    /// The address is inside a blocked range.
    #[error("Blocked private/internal address: {0}")]
    BlockedAddress(String),
    /// The hostname resolved to a blocked address.
    #[error("Blocked: {0} resolves to private/internal address {1}")]
    BlockedResolution(String, String),
    /// A redirect pointed at a blocked address.
    #[error("Redirect target is a private address: {0}")]
    RedirectPrivateAddress(String),
    /// A redirect pointed at a hostname that resolves to a blocked address.
    #[error("Redirect target {0} resolves to private address {1}")]
    RedirectPrivateResolution(String, String),
    /// The URL could not be parsed.
    #[error("invalid URL: {0}")]
    InvalidUrl(String),
    /// The redirect chain was longer than [`MAX_REDIRECTS`].
    #[error("Too many redirects: exceeded limit of {MAX_REDIRECTS}")]
    TooManyRedirects,
}

/// A URL that passed the policy, and the addresses it resolved to.
#[derive(Debug, Clone)]
pub struct AllowedTarget {
    /// The parsed URL.
    pub url: Url,
    /// The hostname, as written.
    pub host: String,
    /// The addresses the hostname resolved to, already normalised.
    ///
    /// Empty when resolution was delegated to a trusted proxy.
    pub addresses: Vec<IpAddr>,
}

/// The policy applied to outgoing requests.
#[derive(Debug, Clone, Default)]
pub struct NetworkPolicy {
    /// Whether literal loopback targets are allowed.
    ///
    /// Narrow on purpose: only `localhost` and loopback literals, and only
    /// when *every* resolved address is loopback. A public DNS name that
    /// happens to resolve to `127.0.0.1` is still refused.
    allow_loopback: bool,
    /// Ranges exempt from the block list.
    allowed_cidrs: Vec<IpNet>,
    /// Whether an unresolvable hostname may be handed to a trusted proxy.
    ///
    /// Only safe when a proxy the user configured owns the final resolution
    /// and the egress. Localhost names and private literals stay blocked
    /// either way.
    trust_remote_dns: bool,
}

impl NetworkPolicy {
    /// A policy that blocks every private and internal address.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether literal loopback targets are allowed.
    pub fn with_loopback(mut self, allow: bool) -> Self {
        self.allow_loopback = allow;
        self
    }

    /// Exempts CIDR ranges from the block list.
    ///
    /// An unparseable range is skipped rather than fatal: the list comes from
    /// a config file, and one bad entry should not stop the agent from
    /// fetching anything at all. It is logged, though, because a range that
    /// silently does nothing is a range the user thinks is in effect.
    pub fn with_allowed_cidrs<I, S>(mut self, cidrs: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        for cidr in cidrs {
            let cidr = cidr.as_ref().trim();
            if cidr.is_empty() {
                continue;
            }
            match cidr.parse::<IpNet>() {
                Ok(net) => self.allowed_cidrs.push(net),
                Err(err) => {
                    tracing::warn!(cidr, %err, "ignoring unparseable SSRF allow-list entry");
                }
            }
        }
        self
    }

    /// Whether unresolvable hostnames may be delegated to a trusted proxy.
    pub fn with_trust_remote_dns(mut self, trust: bool) -> Self {
        self.trust_remote_dns = trust;
        self
    }

    /// Whether an address the process actually connected to is acceptable.
    ///
    /// The second line of defence, checked after the connection rather than
    /// before it: the hostname was resolved once for the check and again when
    /// the socket opened, and the two answers can differ.
    ///
    /// The loopback exemption applies here too. A target that was permitted
    /// because it is loopback has to stay permitted once the peer address is
    /// known — otherwise the check refuses a request it just allowed, and the
    /// message names an address the caller never asked for.
    pub fn allows_peer(&self, address: &IpAddr) -> bool {
        if self.allow_loopback && normalize(*address).is_loopback() {
            return true;
        }
        !self.is_blocked(address)
    }

    /// Whether an address is inside a blocked range.
    ///
    /// The allow-list is checked first: a range the user named explicitly
    /// beats the built-in list.
    pub fn is_blocked(&self, address: &IpAddr) -> bool {
        let normalized = normalize(*address);
        if self
            .allowed_cidrs
            .iter()
            .any(|net| net.contains(&normalized))
        {
            return false;
        }
        blocked_networks()
            .iter()
            .any(|net| net.contains(&normalized))
    }

    /// Checks a URL and resolves it to the addresses a request may use.
    ///
    /// # Errors
    ///
    /// Returns the reason the URL was refused. The message matches upstream
    /// Python nanobot, because the model reads it.
    pub async fn resolve_url_target(&self, raw_url: &str) -> Result<AllowedTarget, NetworkError> {
        let trimmed = raw_url.trim();
        let url = Url::parse(trimmed).map_err(|err| match err {
            url::ParseError::EmptyHost => NetworkError::MissingDomain,
            other => NetworkError::InvalidUrl(other.to_string()),
        })?;
        // The scheme is checked first, the way upstream checks it: a
        // `file://` URL has no domain either, and "only http/https" is the
        // more useful of the two messages.
        match url.scheme() {
            "http" | "https" => {}
            other => return Err(NetworkError::UnsupportedScheme(other.to_string())),
        }
        // The authority is checked on the raw text. The `url` crate normalises
        // `http:///path` into a host of "path", which is a different URL from
        // the one the user wrote, and upstream reports it as a missing domain.
        if authority_of(trimmed).is_empty() {
            return Err(NetworkError::MissingDomain);
        }
        if !url.has_host() {
            return Err(NetworkError::MissingDomain);
        }
        let host = url
            .host_str()
            .ok_or(NetworkError::MissingHostname)?
            .trim_matches(['[', ']'])
            .to_string();
        if host.is_empty() {
            return Err(NetworkError::MissingHostname);
        }

        // A literal address needs no DNS, but it is checked by exactly the same
        // rule as a resolved one: a private literal is private whether it was
        // written down or looked up.
        if let Ok(literal) = host.parse::<IpAddr>() {
            let normalized = normalize(literal);
            if self.allow_loopback && is_loopback_literal(&host) && normalized.is_loopback() {
                return Ok(AllowedTarget {
                    url,
                    host,
                    addresses: vec![normalized],
                });
            }
            if self.is_blocked(&normalized) {
                return Err(NetworkError::BlockedResolution(
                    host.clone(),
                    normalized.to_string(),
                ));
            }
            return Ok(AllowedTarget {
                url,
                host,
                addresses: vec![normalized],
            });
        }

        let resolved = lookup(&host).await;
        let addresses: Vec<IpAddr> = match resolved {
            Some(addrs) => addrs,
            None => {
                if !self.trust_remote_dns {
                    return Err(NetworkError::CannotResolve(host.clone()));
                }
                // A trusted proxy owns the resolution, but a name that says
                // "localhost" is still a local target and a private literal is
                // still private.
                let normalized_host = host.trim_end_matches('.').to_lowercase();
                if normalized_host == "localhost" || normalized_host.ends_with(".localhost") {
                    return Err(NetworkError::BlockedHostname(host.clone()));
                }
                return Ok(AllowedTarget {
                    url,
                    host,
                    addresses: Vec::new(),
                });
            }
        };

        if addresses.is_empty() {
            if !self.trust_remote_dns {
                return Err(NetworkError::CannotResolve(host.clone()));
            }
            return Ok(AllowedTarget {
                url,
                host,
                addresses: Vec::new(),
            });
        }

        let normalized: Vec<IpAddr> = addresses.iter().copied().map(normalize).collect();
        if self.allow_loopback && is_allowed_loopback_target(&host, &normalized) {
            return Ok(AllowedTarget {
                url,
                host,
                addresses: dedup(normalized),
            });
        }

        for address in &normalized {
            if self.is_blocked(address) {
                return Err(NetworkError::BlockedResolution(
                    host.clone(),
                    address.to_string(),
                ));
            }
        }

        Ok(AllowedTarget {
            url,
            host,
            addresses: dedup(normalized),
        })
    }

    /// Checks a redirect target.
    ///
    /// Separate from [`NetworkPolicy::resolve_url_target`] because the message
    /// differs: a redirect to a private address is a different failure from a
    /// URL the user typed, and the model needs to know which one happened.
    ///
    /// # Errors
    ///
    /// Returns the reason the redirect was refused.
    pub async fn validate_redirect(&self, raw_url: &str) -> Result<AllowedTarget, NetworkError> {
        let target = self
            .resolve_url_target(raw_url)
            .await
            .map_err(|err| match err {
                NetworkError::BlockedResolution(host, address) => {
                    NetworkError::RedirectPrivateResolution(host, address)
                }
                NetworkError::BlockedAddress(address) => {
                    NetworkError::RedirectPrivateAddress(address)
                }
                other => other,
            })?;
        Ok(target)
    }

    /// Whether a block of text contains a URL that this policy would refuse.
    ///
    /// Used for shell commands: `curl http://10.0.0.1/` is an SSRF attempt
    /// whether or not it went through the fetch tool.
    pub async fn contains_internal_url(&self, text: &str) -> bool {
        for url in extract_urls(text) {
            if self.resolve_url_target(&url).await.is_err() {
                return true;
            }
        }
        false
    }
}

/// The authority component of a URL, as written.
///
/// Everything between `://` and the first `/`, `?` or `#`. Empty when there is
/// no authority, which is what "Missing domain" means.
fn authority_of(raw_url: &str) -> &str {
    let Some((_, rest)) = raw_url.split_once("://") else {
        return "";
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    rest[..end].trim()
}

/// Normalises an IPv4-mapped IPv6 address to its IPv4 form.
///
/// `::ffff:127.0.0.1` is the same address as `127.0.0.1`, but it does not
/// match the IPv4 loopback range unless it is converted first. Without this,
/// a mapped address is a way past the block list.
pub fn normalize(address: IpAddr) -> IpAddr {
    match address {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        other => other,
    }
}

/// Whether a hostname is a literal loopback address.
fn is_loopback_literal(host: &str) -> bool {
    let trimmed = host.trim_matches(['[', ']']);
    match trimmed.parse::<IpAddr>() {
        Ok(address) => normalize(address).is_loopback(),
        Err(_) => false,
    }
}

/// Whether a hostname and its resolved addresses are all loopback.
///
/// Narrow by design: a name that resolves to loopback is refused unless the
/// name itself says "localhost" or is a loopback literal. A public DNS name
/// pointing at `127.0.0.1` is a redirection technique, not a local service.
fn is_allowed_loopback_target(host: &str, addresses: &[IpAddr]) -> bool {
    if addresses.is_empty() || !addresses.iter().all(|a| normalize(*a).is_loopback()) {
        return false;
    }
    let normalized_host = host.trim_end_matches('.').to_lowercase();
    if normalized_host == "localhost" {
        return true;
    }
    is_loopback_literal(&normalized_host)
}

/// Removes duplicates while keeping the original order.
fn dedup(addresses: Vec<IpAddr>) -> Vec<IpAddr> {
    let mut out: Vec<IpAddr> = Vec::with_capacity(addresses.len());
    for address in addresses {
        if !out.contains(&address) {
            out.push(address);
        }
    }
    out
}

/// Resolves a hostname to its addresses.
async fn lookup(host: &str) -> Option<Vec<IpAddr>> {
    // Port 0 is never connected to; `lookup_host` only wants a service hint.
    match tokio::net::lookup_host((host, 0)).await {
        Ok(iter) => {
            let addresses: Vec<IpAddr> = iter.map(|addr| addr.ip()).collect();
            if addresses.is_empty() {
                None
            } else {
                Some(addresses)
            }
        }
        Err(_) => None,
    }
}

/// Extracts the URLs in a block of text.
///
/// The terminator set matches upstream's: whitespace, quotes, backticks,
/// semicolons and the angle brackets that end an HTML attribute. A semicolon
/// is included because some shells accept it as a command separator.
pub fn extract_urls(text: &str) -> Vec<String> {
    let mut urls = Vec::new();
    let bytes = text.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        let rest = &text[index..];
        let lowered = rest.to_ascii_lowercase();
        // The earliest of the two schemes wins. Looking for "http://" first
        // and only then for "https://" finds a *later* http URL and skips the
        // https one before it.
        let found = match (lowered.find("http://"), lowered.find("https://")) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let Some(found) = found else { break };
        let start = index + found;
        let end = text[start..]
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '"' | '\'' | '`' | ';' | '|' | '<' | '>')
            })
            .map(|offset| start + offset)
            .unwrap_or(text.len());
        let url = text[start..end].trim_end_matches(['.', ',', ':', ';']);
        if !url.is_empty() {
            urls.push(url.to_string());
        }
        index = end.max(start + 1);
    }
    urls
}

#[cfg(test)]
mod tests {
    use super::{AllowedTarget, NetworkError, NetworkPolicy, extract_urls, normalize};
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    fn policy() -> NetworkPolicy {
        NetworkPolicy::new()
    }

    #[test]
    fn private_addresses_are_blocked() {
        let p = policy();
        for address in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "::1",
            "fc00::1",
            "fe80::1",
        ] {
            let parsed: IpAddr = address.parse().expect("address");
            assert!(p.is_blocked(&parsed), "{address} should be blocked");
        }
    }

    #[test]
    fn public_addresses_are_not_blocked() {
        let p = policy();
        for address in ["1.1.1.1", "8.8.8.8", "93.184.216.34", "2606:4700::1111"] {
            let parsed: IpAddr = address.parse().expect("address");
            assert!(!p.is_blocked(&parsed), "{address} should be allowed");
        }
    }

    #[test]
    fn an_ipv4_mapped_ipv6_address_is_treated_as_ipv4() {
        // ::ffff:127.0.0.1 is the same address as 127.0.0.1. Without the
        // conversion it misses every IPv4 range and is a way past the block.
        let mapped: IpAddr = "::ffff:127.0.0.1".parse().expect("address");
        assert_eq!(normalize(mapped), IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)));
        assert!(policy().is_blocked(&mapped));
    }

    #[test]
    fn a_mapped_public_address_is_not_blocked() {
        let mapped: IpAddr = "::ffff:8.8.8.8".parse().expect("address");
        assert!(!policy().is_blocked(&mapped));
    }

    #[test]
    fn a_loopback_peer_is_allowed_when_loopback_is_enabled() {
        // The peer check is the second line of defence, and it has to have the
        // same exemptions as the first. A target permitted because it is
        // loopback must stay permitted once the peer address is known.
        let p = NetworkPolicy::new().with_loopback(true);
        let peer: IpAddr = "127.0.0.1".parse().expect("address");
        assert!(p.allows_peer(&peer));

        let strict = NetworkPolicy::new();
        assert!(!strict.allows_peer(&peer));
    }

    #[test]
    fn a_private_peer_is_refused_even_when_loopback_is_enabled() {
        let p = NetworkPolicy::new().with_loopback(true);
        let peer: IpAddr = "10.1.2.3".parse().expect("address");
        assert!(!p.allows_peer(&peer));
    }

    #[test]
    fn an_allow_listed_range_bypasses_the_block() {
        let p = NetworkPolicy::new().with_allowed_cidrs(["100.64.0.0/10"]);
        let address: IpAddr = "100.100.1.1".parse().expect("address");
        assert!(!p.is_blocked(&address));
        // Other private ranges are still blocked.
        let other: IpAddr = "192.168.1.1".parse().expect("address");
        assert!(p.is_blocked(&other));
    }

    #[test]
    fn an_unparseable_allow_list_entry_is_skipped_rather_than_fatal() {
        let p = NetworkPolicy::new().with_allowed_cidrs(["not-a-cidr", "10.0.0.0/8"]);
        let address: IpAddr = "10.1.1.1".parse().expect("address");
        assert!(!p.is_blocked(&address));
    }

    #[tokio::test]
    async fn a_literal_loopback_address_is_refused_by_default() {
        let error = policy()
            .resolve_url_target("http://127.0.0.1:8080/admin")
            .await
            .unwrap_err();
        assert_eq!(
            error,
            NetworkError::BlockedResolution("127.0.0.1".to_string(), "127.0.0.1".to_string())
        );
    }

    #[tokio::test]
    async fn a_literal_loopback_address_is_allowed_when_loopback_is_enabled() {
        let target = NetworkPolicy::new()
            .with_loopback(true)
            .resolve_url_target("http://127.0.0.1:8080/admin")
            .await
            .expect("allowed");
        assert_eq!(target.addresses.len(), 1);
    }

    #[tokio::test]
    async fn a_non_http_scheme_is_refused() {
        let error = policy()
            .resolve_url_target("file:///etc/passwd")
            .await
            .unwrap_err();
        assert_eq!(error, NetworkError::UnsupportedScheme("file".to_string()));
    }

    #[tokio::test]
    async fn a_url_with_no_host_is_refused() {
        let error = policy()
            .resolve_url_target("http:///path")
            .await
            .unwrap_err();
        assert_eq!(error, NetworkError::MissingDomain);
    }

    #[tokio::test]
    async fn a_url_with_an_empty_authority_is_refused() {
        let error = policy().resolve_url_target("http://").await.unwrap_err();
        assert_eq!(error, NetworkError::MissingDomain);
    }

    #[tokio::test]
    async fn a_localhost_name_is_refused() {
        let error = policy()
            .resolve_url_target("http://localhost:3000/")
            .await
            .unwrap_err();
        // Either it resolved to a loopback address, or it did not resolve and
        // was refused for that. Both are refusals; the message differs.
        assert!(
            matches!(
                error,
                NetworkError::BlockedResolution(..)
                    | NetworkError::BlockedAddress(..)
                    | NetworkError::CannotResolve(..)
                    | NetworkError::BlockedHostname(..)
            ),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn a_redirect_to_a_private_address_is_reported_as_a_redirect() {
        let error = policy()
            .validate_redirect("http://10.0.0.5/")
            .await
            .unwrap_err();
        assert_eq!(
            error,
            NetworkError::RedirectPrivateResolution("10.0.0.5".to_string(), "10.0.0.5".to_string())
        );
    }

    #[tokio::test]
    async fn an_unresolvable_hostname_is_refused_when_dns_is_not_trusted() {
        let error = policy()
            .resolve_url_target("http://this-name-does-not-exist.invalid/")
            .await
            .unwrap_err();
        assert!(matches!(error, NetworkError::CannotResolve(_)), "{error:?}");
    }

    #[tokio::test]
    async fn an_unresolvable_hostname_is_allowed_when_a_trusted_proxy_owns_dns() {
        let target = NetworkPolicy::new()
            .with_trust_remote_dns(true)
            .resolve_url_target("http://some-internal-service.corp/")
            .await
            .expect("allowed");
        assert!(target.addresses.is_empty());
    }

    #[tokio::test]
    async fn a_localhost_name_is_refused_even_when_dns_is_trusted() {
        let error = NetworkPolicy::new()
            .with_trust_remote_dns(true)
            .resolve_url_target("http://localhost/")
            .await
            .unwrap_err();
        // Either it resolved to a loopback address, or it did not resolve and
        // was refused for that. Both are refusals; the message differs.
        assert!(
            matches!(
                error,
                NetworkError::BlockedResolution(..)
                    | NetworkError::BlockedAddress(..)
                    | NetworkError::BlockedHostname(..)
            ),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn a_localhost_name_is_refused_by_name_when_it_cannot_be_resolved() {
        // The name check exists for the trusted-proxy path, where the name is
        // handed to a proxy that would otherwise resolve it locally.
        let error = NetworkPolicy::new()
            .with_trust_remote_dns(true)
            .resolve_url_target("http://localhost./")
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                NetworkError::BlockedHostname(..)
                    | NetworkError::BlockedResolution(..)
                    | NetworkError::BlockedAddress(..)
            ),
            "{error:?}"
        );
    }

    #[test]
    fn urls_are_extracted_from_a_block_of_text() {
        let text = "curl http://example.com/a && wget https://other.test/b 'http://third.test/c'";
        let urls = extract_urls(text);
        assert_eq!(
            urls,
            vec![
                "http://example.com/a".to_string(),
                "https://other.test/b".to_string(),
                "http://third.test/c".to_string(),
            ]
        );
    }

    #[test]
    fn a_url_inside_markup_is_extracted_without_the_markup() {
        let urls = extract_urls("<a href=\"http://example.com/x\">link</a>");
        assert_eq!(urls, vec!["http://example.com/x".to_string()]);
    }

    #[test]
    fn text_with_no_urls_yields_nothing() {
        assert!(extract_urls("just some words").is_empty());
    }

    #[tokio::test]
    async fn a_command_carrying_a_private_url_is_detected() {
        assert!(
            NetworkPolicy::new()
                .contains_internal_url("curl http://10.0.0.1/secret")
                .await
        );
        assert!(
            !NetworkPolicy::new()
                .contains_internal_url("curl https://example.com/")
                .await
        );
    }

    #[test]
    fn an_allowed_target_reports_the_addresses_it_resolved_to() {
        let target = AllowedTarget {
            url: url::Url::parse("https://example.com/").expect("url"),
            host: "example.com".to_string(),
            addresses: Vec::new(),
        };
        assert!(target.addresses.is_empty());
    }

    #[test]
    fn an_ipv6_loopback_is_blocked() {
        let address = IpAddr::V6(Ipv6Addr::LOCALHOST);
        assert!(policy().is_blocked(&address));
    }
}

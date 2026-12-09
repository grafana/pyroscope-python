//! Blocking HTTP client for profile uploads, built on ureq.
//!
//! It keeps the behaviour of reqwest, which it replaced, where ureq differs:
//! - credentials in the server URL become a Basic `Authorization` header;
//! - the proxy comes from the environment, read once when the client is
//!   created: `HTTP_PROXY` or `HTTPS_PROXY` by the request's scheme, else
//!   `ALL_PROXY`, with curl's `NO_PROXY` rules and no proxy in a CGI process;
//! - 307 and 308 redirects re-send the POST with its body, and drop
//!   credentials when they leave the origin;
//! - ports are checked as the url crate did: `http::Uri` accepts any port
//!   text and ureq then connects to the scheme's default port.

use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use percent_encoding::percent_decode_str;
use ureq::http::header::{self, HeaderMap, HeaderName};
use ureq::http::uri::Scheme;
use ureq::http::{Method, Request, Response, StatusCode, Uri};
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
use ureq::{Agent, Body, Proxy, Timeout};

use crate::error::{PyroscopeError, Result};

const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_REDIRECTS: usize = 10;
/// Headers reqwest removes when a redirect changes scheme, host or port.
static CROSS_ORIGIN_REMOVED: [HeaderName; 5] = [
    header::AUTHORIZATION,
    header::COOKIE,
    HeaderName::from_static("cookie2"),
    header::PROXY_AUTHORIZATION,
    header::WWW_AUTHENTICATE,
];

/// One route per proxy, each with an agent that has the proxy and the upload
/// timeout in its own config. ureq builds and caches an agent's TLS connector
/// only for requests that use the agent's config. A request with a
/// request-level config reuses that connector, but builds its own, and reloads
/// the CA certificates, while the agent has none.
pub struct Client {
    no_proxy: String,
    direct: Route,
    http_proxy: Option<Route>,
    https_proxy: Option<Route>,
}

struct Route {
    agent: Agent,
    /// Set once a request with the agent's config has reached an `https` URL,
    /// which leaves the agent with a cached TLS connector.
    tls_cached: AtomicBool,
}

impl Route {
    fn new(proxy: Option<Proxy>) -> Self {
        Self {
            agent: agent(proxy),
            tls_cached: AtomicBool::new(false),
        }
    }
}

impl Client {
    /// Creates the client. The proxy environment is read here, on the calling
    /// thread, and not later on the upload thread.
    pub fn new() -> Self {
        Self::with_proxies(Proxies::from_env())
    }

    fn with_proxies(proxies: Proxies) -> Self {
        Self {
            no_proxy: proxies.no_proxy,
            direct: Route::new(None),
            http_proxy: proxies.http.map(|p| Route::new(Some(p))),
            https_proxy: proxies.https.map(|p| Route::new(Some(p))),
        }
    }

    fn route_for(&self, uri: &Uri) -> &Route {
        let proxied = match uri.scheme_str() {
            Some("http") => self.http_proxy.as_ref(),
            Some("https") => self.https_proxy.as_ref(),
            _ => None,
        };
        match (proxied, uri.host()) {
            (Some(route), Some(host)) if !no_proxy_matches(&self.no_proxy, host) => route,
            _ => &self.direct,
        }
    }

    /// POSTs `body` to `url` with `headers`, within 10 seconds including
    /// redirects. The exception is the first redirect to `https` on each
    /// route, which has the full 10 seconds to cache the TLS connector.
    pub fn post(
        &self,
        mut url: Uri,
        mut headers: HeaderMap,
        body: &[u8],
    ) -> Result<Response<Body>> {
        let deadline = Instant::now() + TIMEOUT;
        for hop in 0..=MAX_REDIRECTS {
            let route = self.route_for(&url);
            let https = url.scheme() == Some(&Scheme::HTTPS);
            let mut request = Request::new(body);
            *request.method_mut() = Method::POST;
            *request.uri_mut() = url.clone();
            *request.headers_mut() = headers.clone();
            if hop > 0 {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(ureq::Error::Timeout(Timeout::Global).into());
                }
                // Only redirects need a request-level config, for the time left.
                // To `https`, they first use the agent's config until it has
                // cached the TLS connector.
                if !https || route.tls_cached.load(Ordering::Relaxed) {
                    request = route
                        .agent
                        .configure_request(request)
                        .timeout_global(Some(left))
                        .build();
                }
            }
            let response = route.agent.run(request)?;
            if https {
                route.tls_cached.store(true, Ordering::Relaxed);
            }
            if !matches!(
                response.status(),
                StatusCode::TEMPORARY_REDIRECT | StatusCode::PERMANENT_REDIRECT
            ) {
                return Ok(response);
            }
            let Some(next) = response
                .headers()
                .get(header::LOCATION)
                .and_then(|location| location.to_str().ok())
                .and_then(|location| resolve_location(&url, location))
            else {
                return Ok(response);
            };
            if !same_origin(&url, &next) {
                for name in &CROSS_ORIGIN_REMOVED {
                    headers.remove(name);
                }
            }
            url = next;
        }
        Err(PyroscopeError::new("too many redirects"))
    }
}

fn agent(proxy: Option<Proxy>) -> Agent {
    let tls_config = TlsConfig::builder()
        .provider(TlsProvider::NativeTls)
        .root_certs(RootCerts::PlatformVerifier)
        .build();
    let config = Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .proxy(proxy)
        .timeout_global(Some(TIMEOUT))
        .tls_config(tls_config)
        .build();
    Agent::new_with_config(config)
}

/// The Push endpoint under the server URL, and a Basic `Authorization` header
/// for the credentials in its userinfo.
pub fn push_url(server: &str) -> Result<(Uri, Option<String>)> {
    let server: Uri = server.parse()?;
    let (Some(scheme), Some(authority)) = (server.scheme_str(), server.authority()) else {
        return Err(PyroscopeError::new(
            "server address needs a scheme and a host",
        ));
    };
    let (auth, host) = match authority.as_str().rsplit_once('@') {
        Some((userinfo, host)) => (userinfo_auth(userinfo), host),
        None => (None, authority.as_str()),
    };
    if !valid_port(host) {
        return Err(PyroscopeError::new(&format!(
            "server address {scheme}://{host} has an invalid port"
        )));
    }
    let path = server.path().trim_end_matches('/');
    let query = server.query().map(|q| format!("?{q}")).unwrap_or_default();
    let url = format!("{scheme}://{host}{path}/push.v1.PusherService/Push{query}").parse()?;
    Ok((url, auth))
}

pub fn basic_auth(username: &str, password: Option<&str>) -> String {
    let credentials = format!("{username}:{}", password.unwrap_or_default());
    format!("Basic {}", STANDARD.encode(credentials))
}

fn userinfo_auth(userinfo: &str) -> Option<String> {
    let (username, password) = match userinfo.split_once(':') {
        Some((username, password)) => (username, Some(password)),
        None => (userinfo, None),
    };
    let username = percent_decode_str(username).decode_utf8().ok()?;
    let password = password.and_then(|p| percent_decode_str(p).decode_utf8().ok());
    if username.is_empty() && password.is_none() {
        return None;
    }
    Some(basic_auth(&username, password.as_deref()))
}

/// Whether the port of `host` (an authority without userinfo) is one the url
/// crate accepted: decimal digits up to 65535, or empty for the default port.
fn valid_port(host: &str) -> bool {
    let port = match host.strip_prefix('[') {
        Some(rest) => match rest.split_once(']') {
            Some((_, "")) => return true,
            Some((_, after)) => match after.strip_prefix(':') {
                Some(port) => port,
                None => return false,
            },
            None => return false,
        },
        None => match host.split_once(':') {
            Some((_, port)) => port,
            None => return true,
        },
    };
    port.is_empty() || (port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u16>().is_ok())
}

/// The URL a 307 or 308 `Location` header points to, if it is an http or
/// https URL with a valid port.
fn resolve_location(base: &Uri, location: &str) -> Option<Uri> {
    let uri: Uri = resolve_reference(base, location)?.parse().ok()?;
    let host = uri.authority()?.as_str();
    let host = host.rsplit_once('@').map_or(host, |(_, host)| host);
    (matches!(uri.scheme_str(), Some("http" | "https")) && valid_port(host)).then_some(uri)
}

/// Resolves a URI reference against `base` as RFC 3986 section 5.2 does, dot
/// segments removed. The fragment is dropped: it is not sent in requests.
fn resolve_reference(base: &Uri, reference: &str) -> Option<String> {
    let reference = reference.split_once('#').map_or(reference, |(r, _)| r);
    let (scheme, rest) = match reference.find([':', '/', '?']) {
        Some(i) if i > 0 && reference.as_bytes()[i] == b':' => {
            (Some(&reference[..i]), &reference[i + 1..])
        }
        _ => (None, reference),
    };
    let (authority, rest) = match rest.strip_prefix("//") {
        Some(rest) => {
            let end = rest.find(['/', '?']).unwrap_or(rest.len());
            (Some(&rest[..end]), &rest[end..])
        }
        None => (None, rest),
    };
    let (path, query) = match rest.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (rest, None),
    };

    let (scheme, authority, path, query) = match (scheme, authority) {
        (Some(scheme), _) => (scheme, authority, remove_dot_segments(path), query),
        (None, Some(authority)) => (
            base.scheme_str()?,
            Some(authority),
            remove_dot_segments(path),
            query,
        ),
        (None, None) => {
            let base_authority = base.authority().map(|a| a.as_str());
            let (path, query) = if path.is_empty() {
                (base.path().to_string(), query.or(base.query()))
            } else if path.starts_with('/') {
                (remove_dot_segments(path), query)
            } else {
                let base_path = base.path();
                let merged = match base_path.rfind('/') {
                    _ if base_authority.is_some() && base_path.is_empty() => format!("/{path}"),
                    Some(i) => format!("{}{path}", &base_path[..=i]),
                    None => path.to_string(),
                };
                (remove_dot_segments(&merged), query)
            };
            (base.scheme_str()?, base_authority, path, query)
        }
    };

    let mut resolved = format!("{scheme}:");
    if let Some(authority) = authority {
        resolved.push_str("//");
        resolved.push_str(authority);
    }
    resolved.push_str(&path);
    if let Some(query) = query {
        resolved.push('?');
        resolved.push_str(query);
    }
    Some(resolved)
}

/// RFC 3986 section 5.2.4.
fn remove_dot_segments(path: &str) -> String {
    fn pop_segment(output: &mut String) {
        let end = output.rfind('/').unwrap_or(0);
        output.truncate(end);
    }
    let mut input = path;
    let mut output = String::with_capacity(path.len());
    while !input.is_empty() {
        if let Some(rest) = input
            .strip_prefix("../")
            .or_else(|| input.strip_prefix("./"))
        {
            input = rest;
        } else if input.starts_with("/./") {
            input = &input[2..];
        } else if input == "/." {
            input = "/";
        } else if input.starts_with("/../") {
            input = &input[3..];
            pop_segment(&mut output);
        } else if input == "/.." {
            input = "/";
            pop_segment(&mut output);
        } else if input == "." || input == ".." {
            input = "";
        } else {
            let start = usize::from(input.starts_with('/'));
            let end = input[start..].find('/').map_or(input.len(), |i| start + i);
            output.push_str(&input[..end]);
            input = &input[end..];
        }
    }
    output
}

fn same_origin(a: &Uri, b: &Uri) -> bool {
    fn port(uri: &Uri) -> Option<u16> {
        uri.port_u16().or(match uri.scheme_str() {
            Some("http") => Some(80),
            Some("https") => Some(443),
            _ => None,
        })
    }
    a.scheme_str() == b.scheme_str()
        && a.host().map(str::to_ascii_lowercase) == b.host().map(str::to_ascii_lowercase)
        && port(a) == port(b)
}

/// The proxies reqwest took from the environment.
struct Proxies {
    http: Option<Proxy>,
    https: Option<Proxy>,
    no_proxy: String,
}

impl Proxies {
    fn from_env() -> Self {
        Self::from_vars(std::env::var_os("REQUEST_METHOD").is_some(), |name| {
            std::env::var(name).ok()
        })
    }

    fn from_vars(is_cgi: bool, var: impl Fn(&str) -> Option<String>) -> Self {
        if is_cgi {
            return Self {
                http: None,
                https: None,
                no_proxy: String::new(),
            };
        }
        let first = |names: [&str; 2]| names.into_iter().find_map(&var).unwrap_or_default();
        let all = parse_proxy(&first(["ALL_PROXY", "all_proxy"]));
        Self {
            http: parse_proxy(&first(["HTTP_PROXY", "http_proxy"])).or_else(|| all.clone()),
            https: parse_proxy(&first(["HTTPS_PROXY", "https_proxy"])).or(all),
            no_proxy: first(["NO_PROXY", "no_proxy"]),
        }
    }
}

/// HTTP proxies use `CONNECT`; SOCKS proxies need ureq's `socks-proxy`
/// feature, without which ureq panics on them.
fn parse_proxy(value: &str) -> Option<Proxy> {
    let uri: Uri = value.parse().ok()?;
    uri.authority()?;
    match uri.scheme_str() {
        None | Some("http" | "https" | "socks4" | "socks4a" | "socks5" | "socks5h") => {
            Proxy::new(value).ok()
        }
        Some(_) => None,
    }
}

/// curl's `NO_PROXY` rules as reqwest applies them: IP hosts match IP and
/// CIDR entries, other hosts match domain entries and their subdomains, and
/// `*` matches every non-IP host.
fn no_proxy_matches(no_proxy: &str, host: &str) -> bool {
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    let entries = no_proxy.split(',').map(str::trim);
    match host.parse::<IpAddr>() {
        Ok(ip) => entries
            .filter_map(parse_ip_entry)
            .any(|(network, len)| in_network(ip, network, len)),
        Err(_) => entries
            .filter(|entry| !entry.is_empty() && parse_ip_entry(entry).is_none())
            .any(|entry| domain_matches(entry, host)),
    }
}

fn parse_ip_entry(entry: &str) -> Option<(IpAddr, u32)> {
    let (addr, len) = match entry.split_once('/') {
        Some((addr, len)) => (addr.parse::<IpAddr>().ok()?, Some(len.parse().ok()?)),
        None => (entry.parse::<IpAddr>().ok()?, None),
    };
    let max = if addr.is_ipv4() { 32 } else { 128 };
    let len = len.unwrap_or(max);
    (len <= max).then_some((addr, len))
}

fn in_network(ip: IpAddr, network: IpAddr, len: u32) -> bool {
    match (ip, network) {
        (IpAddr::V4(ip), IpAddr::V4(network)) => {
            let mask = u32::MAX.checked_shl(32 - len).unwrap_or(0);
            u32::from(ip) & mask == u32::from(network) & mask
        }
        (IpAddr::V6(ip), IpAddr::V6(network)) => {
            let mask = u128::MAX.checked_shl(128 - len).unwrap_or(0);
            u128::from(ip) & mask == u128::from(network) & mask
        }
        _ => false,
    }
}

fn domain_matches(entry: &str, host: &str) -> bool {
    if entry.eq_ignore_ascii_case(host)
        || entry
            .strip_prefix('.')
            .is_some_and(|e| e.eq_ignore_ascii_case(host))
    {
        return true;
    }
    if host.len() > entry.len()
        && host
            .get(host.len() - entry.len()..)
            .is_some_and(|suffix| suffix.eq_ignore_ascii_case(entry))
    {
        return entry.starts_with('.') || host.as_bytes()[host.len() - entry.len() - 1] == b'.';
    }
    entry == "*"
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{Ipv4Addr, TcpListener, TcpStream};
    use std::sync::mpsc;
    use std::thread;
    use ureq::http::HeaderValue;

    fn client_with(vars: &[(&str, &str)]) -> Client {
        let vars: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Client::with_proxies(Proxies::from_vars(false, |name| vars.get(name).cloned()))
    }

    fn proxy_for(client: &Client, url: &str) -> Option<String> {
        let route = client.route_for(&url.parse().unwrap());
        route
            .agent
            .config()
            .proxy()
            .map(|p| format!("{}:{}", p.host(), p.port()))
    }

    #[test]
    fn push_url_appends_the_endpoint_to_the_server_path() {
        let cases = [
            (
                "http://localhost:4040",
                "http://localhost:4040/push.v1.PusherService/Push",
            ),
            (
                "http://localhost:4040/",
                "http://localhost:4040/push.v1.PusherService/Push",
            ),
            (
                "https://h/prefix",
                "https://h/prefix/push.v1.PusherService/Push",
            ),
            (
                "https://h/prefix/",
                "https://h/prefix/push.v1.PusherService/Push",
            ),
            ("http://h?x=1", "http://h/push.v1.PusherService/Push?x=1"),
            (
                "http://h/p?x=1&y=2",
                "http://h/p/push.v1.PusherService/Push?x=1&y=2",
            ),
            ("http://h:/", "http://h:/push.v1.PusherService/Push"),
            (
                "http://[::1]:65535",
                "http://[::1]:65535/push.v1.PusherService/Push",
            ),
        ];
        for (server, expected) in cases {
            let (url, auth) = push_url(server).unwrap();
            assert_eq!(url.to_string(), expected, "{server}");
            assert_eq!(auth, None, "{server}");
        }
    }

    #[test]
    fn push_url_moves_userinfo_into_basic_auth() {
        let (url, auth) = push_url("https://user:p%40ss@h:8443/p").unwrap();
        assert_eq!(
            url.to_string(),
            "https://h:8443/p/push.v1.PusherService/Push"
        );
        assert_eq!(auth, Some(basic_auth("user", Some("p@ss"))));

        let (_, auth) = push_url("https://user@h").unwrap();
        assert_eq!(auth, Some(basic_auth("user", None)));
    }

    #[test]
    fn push_url_rejects_addresses_without_scheme_or_host() {
        for server in ["localhost:4040", "/push", "not a url", ""] {
            assert!(push_url(server).is_err(), "{server}");
        }
    }

    #[test]
    fn push_url_rejects_invalid_ports_without_showing_credentials() {
        for server in [
            "http://localhost:65536/",
            "http://localhost:typo/",
            "http://localhost:+80/",
            "http://user:secret@localhost:80x/",
            "http://[::1]:99999/",
        ] {
            let err = push_url(server).unwrap_err().to_string();
            assert!(err.contains("invalid port"), "{server}: {err}");
            assert!(!err.contains("secret"), "{server}: {err}");
        }
    }

    #[test]
    fn ports_follow_the_url_crate() {
        for valid in [
            "h",
            "h:",
            "h:0",
            "h:080",
            "h:65535",
            "[::1]",
            "[::1]:",
            "[::1]:443",
        ] {
            assert!(valid_port(valid), "{valid}");
        }
        for invalid in [
            "h:65536", "h:typo", "h:+80", "h:-1", "h:1:2", "[::1]:x", "[::1]x", "[::1",
        ] {
            assert!(!valid_port(invalid), "{invalid}");
        }
    }

    #[test]
    fn basic_auth_matches_rfc_7617() {
        assert_eq!(
            basic_auth("Aladdin", Some("open sesame")),
            "Basic QWxhZGRpbjpvcGVuIHNlc2FtZQ=="
        );
        assert_eq!(basic_auth("user", None), "Basic dXNlcjo=");
    }

    #[test]
    fn proxy_is_picked_by_scheme_with_all_proxy_as_fallback() {
        let c = client_with(&[
            ("HTTP_PROXY", "http://h:1"),
            ("HTTPS_PROXY", "http://s:2"),
            ("ALL_PROXY", "http://a:3"),
        ]);
        assert_eq!(proxy_for(&c, "http://x/"), Some("h:1".into()));
        assert_eq!(proxy_for(&c, "https://x/"), Some("s:2".into()));

        let c = client_with(&[("https_proxy", "s:2"), ("all_proxy", "http://a:3")]);
        assert_eq!(proxy_for(&c, "http://x/"), Some("a:3".into()));
        assert_eq!(proxy_for(&c, "https://x/"), Some("s:2".into()));

        let c = client_with(&[("HTTPS_PROXY", "http://s:2")]);
        assert_eq!(proxy_for(&c, "http://x/"), None);

        let c = client_with(&[("ALL_PROXY", "socks5h://s")]);
        assert_eq!(proxy_for(&c, "https://x/"), Some("s:1080".into()));
    }

    #[test]
    fn proxy_variables_follow_reqwest_precedence() {
        // The uppercase variable wins when set, even when empty or invalid.
        let c = client_with(&[
            ("HTTPS_PROXY", ""),
            ("https_proxy", "http://s:2"),
            ("ALL_PROXY", "http://a:3"),
        ]);
        assert_eq!(proxy_for(&c, "https://x/"), Some("a:3".into()));

        let c = client_with(&[("HTTPS_PROXY", "ftp://s:2"), ("ALL_PROXY", "http://a:3")]);
        assert_eq!(proxy_for(&c, "https://x/"), Some("a:3".into()));

        let c = Client::with_proxies(Proxies::from_vars(true, |_| Some("http://s:2".into())));
        assert_eq!(proxy_for(&c, "https://x/"), None);
    }

    #[test]
    fn no_proxy_follows_curl_rules() {
        let c = client_with(&[
            ("HTTPS_PROXY", "http://s:2"),
            (
                "NO_PROXY",
                " example.com, .internal ,10.0.0.0/8, ::1, 192.168.1.7",
            ),
        ]);
        for bypassed in [
            "https://example.com/",
            "https://EXAMPLE.com/",
            "https://api.example.com/",
            "https://internal/",
            "https://a.internal/",
            "https://10.1.2.3/",
            "https://[::1]:8443/",
            "https://192.168.1.7/",
        ] {
            assert_eq!(proxy_for(&c, bypassed), None, "{bypassed}");
        }
        for proxied in [
            "https://notexample.com/",
            "https://example.com.evil/",
            "https://11.0.0.1/",
            "https://192.168.1.8/",
            "https://[::2]/",
        ] {
            assert_eq!(proxy_for(&c, proxied), Some("s:2".into()), "{proxied}");
        }

        let c = client_with(&[("HTTPS_PROXY", "http://s:2"), ("NO_PROXY", "*")]);
        assert_eq!(proxy_for(&c, "https://example.com/"), None);
        // Like reqwest, `*` is a domain entry and does not cover IP hosts.
        assert_eq!(proxy_for(&c, "https://10.0.0.1/"), Some("s:2".into()));
    }

    #[test]
    fn references_resolve_as_in_rfc_3986() {
        // RFC 3986 sections 5.4.1 and 5.4.2, without fragments in the results.
        let base: Uri = "http://a/b/c/d;p?q".parse().unwrap();
        let cases = [
            ("g:h", "g:h"),
            ("g", "http://a/b/c/g"),
            ("./g", "http://a/b/c/g"),
            ("g/", "http://a/b/c/g/"),
            ("/g", "http://a/g"),
            ("//g", "http://g"),
            ("?y", "http://a/b/c/d;p?y"),
            ("g?y", "http://a/b/c/g?y"),
            ("#s", "http://a/b/c/d;p?q"),
            ("g#s", "http://a/b/c/g"),
            ("g?y#s", "http://a/b/c/g?y"),
            (";x", "http://a/b/c/;x"),
            ("g;x", "http://a/b/c/g;x"),
            ("g;x?y#s", "http://a/b/c/g;x?y"),
            ("", "http://a/b/c/d;p?q"),
            (".", "http://a/b/c/"),
            ("./", "http://a/b/c/"),
            ("..", "http://a/b/"),
            ("../", "http://a/b/"),
            ("../g", "http://a/b/g"),
            ("../..", "http://a/"),
            ("../../", "http://a/"),
            ("../../g", "http://a/g"),
            ("../../../g", "http://a/g"),
            ("../../../../g", "http://a/g"),
            ("/./g", "http://a/g"),
            ("/../g", "http://a/g"),
            ("g.", "http://a/b/c/g."),
            (".g", "http://a/b/c/.g"),
            ("g..", "http://a/b/c/g.."),
            ("..g", "http://a/b/c/..g"),
            ("./../g", "http://a/b/g"),
            ("./g/.", "http://a/b/c/g/"),
            ("g/./h", "http://a/b/c/g/h"),
            ("g/../h", "http://a/b/c/h"),
            ("g;x=1/./y", "http://a/b/c/g;x=1/y"),
            ("g;x=1/../y", "http://a/b/c/y"),
            ("g?y/./x", "http://a/b/c/g?y/./x"),
            ("g?y/../x", "http://a/b/c/g?y/../x"),
            ("g#s/./x", "http://a/b/c/g"),
            ("g#s/../x", "http://a/b/c/g"),
            ("http:g", "http:g"),
            ("http://o/a/./b/../c", "http://o/a/c"),
        ];
        for (reference, expected) in cases {
            assert_eq!(
                resolve_reference(&base, reference).as_deref(),
                Some(expected),
                "{reference}"
            );
        }
    }

    #[test]
    fn locations_resolve_against_the_request_url() {
        let base: Uri = "http://h:1/prefix/push.v1.PusherService/Push?x=1"
            .parse()
            .unwrap();
        let cases = [
            ("https://o/p", "https://o/p"),
            ("//o:2/p", "http://o:2/p"),
            ("/p?q=1", "http://h:1/p?q=1"),
            ("next", "http://h:1/prefix/push.v1.PusherService/next"),
            ("../collector", "http://h:1/prefix/collector"),
            ("?y=2", "http://h:1/prefix/push.v1.PusherService/Push?y=2"),
        ];
        for (location, expected) in cases {
            let resolved = resolve_location(&base, location).unwrap();
            assert_eq!(resolved.to_string(), expected, "{location}");
        }
        for unfollowed in [
            "http://o:65536/p",
            "//o:typo/p",
            "ftp://o/p",
            "http:g",
            "http://o/ p",
        ] {
            assert_eq!(resolve_location(&base, unfollowed), None, "{unfollowed}");
        }
    }

    #[test]
    fn origin_is_scheme_host_and_port() {
        let origin = |a: &str, b: &str| same_origin(&a.parse().unwrap(), &b.parse().unwrap());
        assert!(origin("http://h/a", "http://H:80/b"));
        assert!(origin("https://h:443/a", "https://h/b"));
        assert!(!origin("http://h/a", "https://h/a"));
        assert!(!origin("http://h/a", "http://h:8080/a"));
        assert!(!origin("http://h/a", "http://g/a"));
    }

    struct Received {
        request_line: String,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl Received {
        fn header(&self, name: &str) -> Vec<&str> {
            self.headers
                .iter()
                .filter(|(n, _)| n.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
                .collect()
        }
    }

    /// Serves one canned response per connection, in order, and reports each
    /// request it received.
    fn serve(responses: Vec<String>) -> (u16, mpsc::Receiver<Received>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for response in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                reader.read_line(&mut request_line).unwrap();
                let mut headers = Vec::new();
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    let line = line.trim_end();
                    if line.is_empty() {
                        break;
                    }
                    let (name, value) = line.split_once(':').unwrap();
                    headers.push((name.to_string(), value.trim().to_string()));
                }
                let len = headers
                    .iter()
                    .find(|(n, _)| n.eq_ignore_ascii_case("content-length"))
                    .map_or(0, |(_, v)| v.parse().unwrap());
                let mut body = vec![0; len];
                reader.read_exact(&mut body).unwrap();
                stream.write_all(response.as_bytes()).unwrap();
                tx.send(Received {
                    request_line: request_line.trim_end().to_string(),
                    headers,
                    body,
                })
                .unwrap();
            }
        });
        (port, rx)
    }

    /// A SOCKS5 proxy without authentication. It relays one connection and
    /// reports the destination it was asked for.
    fn socks5() -> (u16, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let (mut client, _) = listener.accept().unwrap();
            let mut greeting = [0; 2];
            client.read_exact(&mut greeting).unwrap();
            let mut methods = vec![0; usize::from(greeting[1])];
            client.read_exact(&mut methods).unwrap();
            assert!(methods.contains(&0), "{methods:?}");
            client.write_all(&[5, 0]).unwrap();
            let mut request = [0; 4];
            client.read_exact(&mut request).unwrap();
            assert_eq!(request[..3], [5, 1, 0], "CONNECT");
            let host = match request[3] {
                1 => {
                    let mut ip = [0; 4];
                    client.read_exact(&mut ip).unwrap();
                    Ipv4Addr::from(ip).to_string()
                }
                3 => {
                    let mut len = [0; 1];
                    client.read_exact(&mut len).unwrap();
                    let mut name = vec![0; usize::from(len[0])];
                    client.read_exact(&mut name).unwrap();
                    String::from_utf8(name).unwrap()
                }
                address_type => panic!("address type {address_type}"),
            };
            let mut port = [0; 2];
            client.read_exact(&mut port).unwrap();
            let port = u16::from_be_bytes(port);
            let mut upstream = TcpStream::connect((host.as_str(), port)).unwrap();
            client.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).unwrap();
            tx.send(format!("{host}:{port}")).unwrap();
            let mut from_upstream = upstream.try_clone().unwrap();
            let mut to_client = client.try_clone().unwrap();
            thread::spawn(move || std::io::copy(&mut from_upstream, &mut to_client));
            let _ = std::io::copy(&mut client, &mut upstream);
        });
        (port, rx)
    }

    fn redirect(status: &str, location: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
    }

    fn ok(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn upload_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in [
            ("authorization", "Basic dXNlcjpwYXNz"),
            ("x-scope-orgid", "tenant"),
            ("content-encoding", "gzip"),
            ("x-extra", "1"),
            ("x-extra", "2"),
        ] {
            headers.append(
                HeaderName::from_static(name),
                HeaderValue::from_static(value),
            );
        }
        headers
    }

    fn client() -> Client {
        client_with(&[])
    }

    #[test]
    #[cfg_attr(miri, ignore = "opens sockets")]
    fn post_sends_headers_and_body() {
        let (port, rx) = serve(vec![ok("done")]);
        let url = format!("http://127.0.0.1:{port}/push").parse().unwrap();
        let mut response = client().post(url, upload_headers(), b"payload").unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.body_mut().read_to_string().unwrap(), "done");

        let got = rx.recv().unwrap();
        assert_eq!(got.request_line, "POST /push HTTP/1.1");
        assert_eq!(got.header("authorization"), ["Basic dXNlcjpwYXNz"]);
        assert_eq!(got.header("x-scope-orgid"), ["tenant"]);
        assert_eq!(got.header("content-encoding"), ["gzip"]);
        assert_eq!(got.header("x-extra"), ["1", "2"]);
        assert_eq!(got.header("content-length"), ["7"]);
        assert_eq!(got.body, b"payload");
    }

    #[test]
    #[cfg_attr(miri, ignore = "opens sockets")]
    fn post_follows_307_and_308_with_method_body_and_headers() {
        let (port, rx) = serve(vec![
            redirect("308 Permanent Redirect", "/moved"),
            redirect("307 Temporary Redirect", "again"),
            ok(""),
        ]);
        let url = format!("http://127.0.0.1:{port}/push").parse().unwrap();
        let response = client().post(url, upload_headers(), b"payload").unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let lines: Vec<String> = (0..3)
            .map(|_| rx.recv().unwrap())
            .map(|got| {
                assert_eq!(got.body, b"payload", "{}", got.request_line);
                assert_eq!(
                    got.header("authorization"),
                    ["Basic dXNlcjpwYXNz"],
                    "{}",
                    got.request_line
                );
                got.request_line
            })
            .collect();
        assert_eq!(
            lines,
            [
                "POST /push HTTP/1.1",
                "POST /moved HTTP/1.1",
                "POST /again HTTP/1.1"
            ]
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "opens sockets")]
    fn post_removes_dot_segments_from_redirect_targets() {
        let (port, rx) = serve(vec![
            redirect("307 Temporary Redirect", "../collector"),
            ok(""),
        ]);
        let url = format!("http://127.0.0.1:{port}/prefix/push.v1.PusherService/Push")
            .parse()
            .unwrap();
        let response = client().post(url, upload_headers(), b"payload").unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let lines: Vec<String> = rx.iter().take(2).map(|got| got.request_line).collect();
        assert_eq!(
            lines,
            [
                "POST /prefix/push.v1.PusherService/Push HTTP/1.1",
                "POST /prefix/collector HTTP/1.1"
            ]
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "opens sockets")]
    fn post_drops_credentials_on_a_cross_origin_redirect() {
        let (target_port, target_rx) = serve(vec![ok("")]);
        let (port, rx) = serve(vec![redirect(
            "307 Temporary Redirect",
            &format!("http://localhost:{target_port}/push"),
        )]);
        let url = format!("http://127.0.0.1:{port}/push").parse().unwrap();
        let response = client().post(url, upload_headers(), b"payload").unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        assert_eq!(rx.recv().unwrap().header("authorization").len(), 1);
        let got = target_rx.recv().unwrap();
        assert_eq!(got.request_line, "POST /push HTTP/1.1");
        assert!(got.header("authorization").is_empty());
        assert_eq!(got.header("x-scope-orgid"), ["tenant"]);
        assert_eq!(got.header("x-extra"), ["1", "2"]);
        assert_eq!(got.body, b"payload");
    }

    #[test]
    #[cfg_attr(miri, ignore = "opens sockets")]
    fn post_returns_other_redirects_unfollowed() {
        for (status, location) in [
            ("301 Moved Permanently", "/moved"),
            ("307 Temporary Redirect", "http://127.0.0.1:65536/push"),
        ] {
            let (port, rx) = serve(vec![redirect(status, location)]);
            let url = format!("http://127.0.0.1:{port}/push").parse().unwrap();
            let response = client().post(url, upload_headers(), b"payload").unwrap();
            assert_eq!(response.status().as_str(), &status[..3], "{status}");
            assert_eq!(rx.recv().unwrap().request_line, "POST /push HTTP/1.1");
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "opens sockets")]
    fn post_stops_after_ten_redirects() {
        let responses = (0..=MAX_REDIRECTS)
            .map(|_| redirect("307 Temporary Redirect", "/push"))
            .collect();
        let (port, rx) = serve(responses);
        let url = format!("http://127.0.0.1:{port}/push").parse().unwrap();
        assert!(client().post(url, upload_headers(), b"payload").is_err());
        assert_eq!(rx.iter().take(MAX_REDIRECTS + 1).count(), MAX_REDIRECTS + 1);
    }

    #[test]
    #[cfg_attr(miri, ignore = "opens sockets")]
    fn post_goes_through_a_socks5_proxy() {
        // socks5h sends the host name to the proxy, socks5 resolves it first.
        for (scheme, host) in [("socks5h", "localhost"), ("socks5", "127.0.0.1")] {
            let (origin, rx) = serve(vec![ok("")]);
            let (socks, socks_rx) = socks5();
            let proxy = format!("{scheme}://127.0.0.1:{socks}");
            let client = client_with(&[("ALL_PROXY", &proxy)]);
            let url = format!("http://{host}:{origin}/push").parse().unwrap();
            let response = client.post(url, upload_headers(), b"payload").unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{scheme}");

            assert_eq!(socks_rx.recv().unwrap(), format!("{host}:{origin}"));
            let got = rx.recv().unwrap();
            assert_eq!(got.request_line, "POST /push HTTP/1.1", "{scheme}");
            assert_eq!(got.body, b"payload", "{scheme}");
        }
    }
}

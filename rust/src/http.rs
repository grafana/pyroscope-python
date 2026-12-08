//! Blocking HTTP client for profile uploads, built on ureq.
//!
//! It keeps the behaviour of reqwest, which it replaced, where ureq differs:
//! - credentials in the server URL become a Basic `Authorization` header;
//! - the proxy comes from the environment, read once when the client is
//!   created: `HTTP_PROXY` or `HTTPS_PROXY` by the request's scheme, else
//!   `ALL_PROXY`, with curl's `NO_PROXY` rules and no proxy in a CGI process;
//! - 307 and 308 redirects re-send the POST with its body, and drop
//!   credentials when they leave the origin.

use std::net::IpAddr;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use percent_encoding::percent_decode_str;
use ureq::http::{Response, StatusCode, Uri, header};
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
use ureq::{Agent, Body, Proxy};

use crate::error::{PyroscopeError, Result};

const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_REDIRECTS: usize = 10;
/// Headers reqwest removes when a redirect changes scheme, host or port.
const CROSS_ORIGIN_REMOVED: [&str; 5] = [
    "authorization",
    "cookie",
    "cookie2",
    "proxy-authorization",
    "www-authenticate",
];

pub struct Client {
    agent: Agent,
    proxies: Proxies,
}

impl Client {
    /// Creates the client. The proxy environment is read here, on the calling
    /// thread, and not later on the upload thread.
    pub fn new() -> Self {
        Self::with_proxies(Proxies::from_env())
    }

    fn with_proxies(proxies: Proxies) -> Self {
        let tls_config = TlsConfig::builder()
            .provider(TlsProvider::NativeTls)
            .root_certs(RootCerts::PlatformVerifier)
            .build();
        let config = Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .proxy(None)
            .tls_config(tls_config)
            .build();
        Self {
            agent: Agent::new_with_config(config),
            proxies,
        }
    }

    /// POSTs `body` to `url` with `headers`, within 10 seconds including
    /// redirects.
    pub fn post(
        &self,
        mut url: Uri,
        mut headers: Vec<(String, String)>,
        body: &[u8],
    ) -> Result<Response<Body>> {
        let deadline = Instant::now() + TIMEOUT;
        for _ in 0..=MAX_REDIRECTS {
            let mut request = self
                .agent
                .post(url.clone())
                .config()
                .proxy(self.proxies.for_uri(&url))
                .timeout_global(Some(deadline.saturating_duration_since(Instant::now())))
                .build();
            for (name, value) in &headers {
                request = request.header(name, value);
            }
            let response = request.send(body)?;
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
                headers.retain(|(name, _)| {
                    !CROSS_ORIGIN_REMOVED
                        .iter()
                        .any(|removed| name.eq_ignore_ascii_case(removed))
                });
            }
            url = next;
        }
        Err(PyroscopeError::new("too many redirects"))
    }
}

/// The Push endpoint under the server URL, and a Basic `Authorization` header
/// for the credentials in its userinfo.
pub fn push_url(server: &str) -> Result<(Uri, Option<String>)> {
    let server: Uri = server.parse()?;
    let (Some(scheme), Some(authority)) = (server.scheme_str(), server.authority()) else {
        return Err(PyroscopeError::new(&format!(
            "server address {server} needs a scheme and a host"
        )));
    };
    let (auth, host) = match authority.as_str().rsplit_once('@') {
        Some((userinfo, host)) => (userinfo_auth(userinfo), host),
        None => (None, authority.as_str()),
    };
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

/// Resolves a `Location` header against the request URL: absolute,
/// scheme-relative, absolute-path and relative-path references.
fn resolve_location(base: &Uri, location: &str) -> Option<Uri> {
    if let Ok(uri) = location.parse::<Uri>()
        && uri.scheme().is_some()
    {
        return Some(uri);
    }
    let scheme = base.scheme_str()?;
    let authority = base.authority()?;
    let resolved = if location.starts_with("//") {
        format!("{scheme}:{location}")
    } else if location.starts_with('/') {
        format!("{scheme}://{authority}{location}")
    } else if location.starts_with('?') {
        format!("{scheme}://{authority}{}{location}", base.path())
    } else {
        let path = base.path();
        let dir = &path[..=path.rfind('/')?];
        format!("{scheme}://{authority}{dir}{location}")
    };
    resolved.parse().ok()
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

    fn for_uri(&self, uri: &Uri) -> Option<Proxy> {
        if no_proxy_matches(&self.no_proxy, uri.host()?) {
            return None;
        }
        match uri.scheme_str() {
            Some("http") => self.http.clone(),
            Some("https") => self.https.clone(),
            _ => None,
        }
    }
}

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
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;

    fn proxies(vars: &[(&str, &str)]) -> Proxies {
        let vars: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Proxies::from_vars(false, |name| vars.get(name).cloned())
    }

    fn proxy_for(proxies: &Proxies, url: &str) -> Option<String> {
        proxies
            .for_uri(&url.parse().unwrap())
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
    fn basic_auth_matches_rfc_7617() {
        assert_eq!(
            basic_auth("Aladdin", Some("open sesame")),
            "Basic QWxhZGRpbjpvcGVuIHNlc2FtZQ=="
        );
        assert_eq!(basic_auth("user", None), "Basic dXNlcjo=");
    }

    #[test]
    fn proxy_is_picked_by_scheme_with_all_proxy_as_fallback() {
        let p = proxies(&[
            ("HTTP_PROXY", "http://h:1"),
            ("HTTPS_PROXY", "http://s:2"),
            ("ALL_PROXY", "http://a:3"),
        ]);
        assert_eq!(proxy_for(&p, "http://x/"), Some("h:1".into()));
        assert_eq!(proxy_for(&p, "https://x/"), Some("s:2".into()));

        let p = proxies(&[("https_proxy", "s:2"), ("all_proxy", "http://a:3")]);
        assert_eq!(proxy_for(&p, "http://x/"), Some("a:3".into()));
        assert_eq!(proxy_for(&p, "https://x/"), Some("s:2".into()));

        let p = proxies(&[("HTTPS_PROXY", "http://s:2")]);
        assert_eq!(proxy_for(&p, "http://x/"), None);
    }

    #[test]
    fn proxy_variables_follow_reqwest_precedence() {
        // The uppercase variable wins when set, even when empty or invalid.
        let p = proxies(&[
            ("HTTPS_PROXY", ""),
            ("https_proxy", "http://s:2"),
            ("ALL_PROXY", "http://a:3"),
        ]);
        assert_eq!(proxy_for(&p, "https://x/"), Some("a:3".into()));

        let p = proxies(&[("HTTPS_PROXY", "ftp://s:2"), ("ALL_PROXY", "http://a:3")]);
        assert_eq!(proxy_for(&p, "https://x/"), Some("a:3".into()));

        let p = Proxies::from_vars(true, |_| Some("http://s:2".into()));
        assert_eq!(proxy_for(&p, "https://x/"), None);
    }

    #[test]
    fn no_proxy_follows_curl_rules() {
        let p = proxies(&[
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
            assert_eq!(proxy_for(&p, bypassed), None, "{bypassed}");
        }
        for proxied in [
            "https://notexample.com/",
            "https://example.com.evil/",
            "https://11.0.0.1/",
            "https://192.168.1.8/",
            "https://[::2]/",
        ] {
            assert_eq!(proxy_for(&p, proxied), Some("s:2".into()), "{proxied}");
        }

        let p = proxies(&[("HTTPS_PROXY", "http://s:2"), ("NO_PROXY", "*")]);
        assert_eq!(proxy_for(&p, "https://example.com/"), None);
        // Like reqwest, `*` is a domain entry and does not cover IP hosts.
        assert_eq!(proxy_for(&p, "https://10.0.0.1/"), Some("s:2".into()));
    }

    #[test]
    fn locations_resolve_against_the_request_url() {
        let base: Uri = "http://h:1/a/b/push?x=1".parse().unwrap();
        let cases = [
            ("https://o/p", "https://o/p"),
            ("//o:2/p", "http://o:2/p"),
            ("/p?q=1", "http://h:1/p?q=1"),
            ("next", "http://h:1/a/b/next"),
            ("?y=2", "http://h:1/a/b/push?y=2"),
        ];
        for (location, expected) in cases {
            let resolved = resolve_location(&base, location).unwrap();
            assert_eq!(resolved.to_string(), expected, "{location}");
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

    fn upload_headers() -> Vec<(String, String)> {
        [
            ("Authorization", "Basic dXNlcjpwYXNz"),
            ("X-Scope-OrgID", "tenant"),
            ("Content-Encoding", "gzip"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
    }

    fn client() -> Client {
        Client::with_proxies(proxies(&[]))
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
        assert_eq!(got.body, b"payload");
    }

    #[test]
    #[cfg_attr(miri, ignore = "opens sockets")]
    fn post_returns_other_redirects_unfollowed() {
        let (port, rx) = serve(vec![redirect("301 Moved Permanently", "/moved")]);
        let url = format!("http://127.0.0.1:{port}/push").parse().unwrap();
        let response = client().post(url, upload_headers(), b"payload").unwrap();
        assert_eq!(response.status(), StatusCode::MOVED_PERMANENTLY);
        assert_eq!(rx.recv().unwrap().request_line, "POST /push HTTP/1.1");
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
}

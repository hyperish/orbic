//! HTTP settings, provided at the app's root (`.provide(HttpConfig::default()
//! .cors_origin("https://app.example"))`) so servers and `TestClient` read
//! the same ones.

use std::net::IpAddr;
use std::time::Duration;

/// The session cookie name unless [`HttpConfig::session_cookie`] sets one.
pub const DEFAULT_SESSION_COOKIE: &str = "hyperish_session";

/// Request bodies larger than this are `413` unless
/// [`HttpConfig::max_body`] sets another limit: 1 MiB.
pub const DEFAULT_MAX_BODY: usize = 1 << 20;

/// [`HttpConfig::header_read_timeout`] unless set: 75 s, above the 60 s
/// upstream idle timeout of common proxies (AWS ALB, nginx), since it also
/// closes idle kept-alive connections.
pub const DEFAULT_HEADER_READ_TIMEOUT: Duration = Duration::from_secs(75);

/// [`HttpConfig::body_read_timeout`] unless set: 60 s for the whole body,
/// which takes a 1 MiB body ([`DEFAULT_MAX_BODY`]) at 18 KB/s or more.
pub const DEFAULT_BODY_READ_TIMEOUT: Duration = Duration::from_secs(60);

/// [`HttpConfig::request_timeout`] unless set: 30 s, the default
/// [`shutdown_grace`](HttpConfig::shutdown_grace), so a draining server
/// never has to cancel a request that is within its time.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// [`HttpConfig::max_connections`] unless set. With the 1 MiB
/// [`DEFAULT_MAX_BODY`] it bounds buffered request bodies to 1 GiB, and it is
/// the common default limit of open files.
pub const DEFAULT_MAX_CONNECTIONS: usize = 1024;

/// [`HttpConfig::ready_timeout`] unless set: 800 ms, so the answer names the
/// cause before a Kubernetes probe gives up (1 s unless configured).
pub const DEFAULT_READY_TIMEOUT: Duration = Duration::from_millis(800);

/// HTTP adapter settings.
#[derive(Debug, Clone)]
pub struct HttpConfig {
    pub(crate) max_body: usize,
    pub(crate) cors_origins: Vec<String>,
    pub(crate) trusted_proxies: Vec<String>,
    pub(crate) metrics_from: Vec<String>,
    pub(crate) session_cookie: String,
    pub(crate) shutdown_grace: Duration,
    pub(crate) header_read_timeout: Option<Duration>,
    pub(crate) body_read_timeout: Option<Duration>,
    pub(crate) request_timeout: Option<Duration>,
    pub(crate) max_connections: usize,
    pub(crate) ready_timeout: Duration,
}

impl Default for HttpConfig {
    fn default() -> Self {
        HttpConfig {
            max_body: DEFAULT_MAX_BODY,
            cors_origins: Vec::new(),
            trusted_proxies: Vec::new(),
            metrics_from: vec!["127.0.0.0/8".into(), "::1/128".into()],
            session_cookie: DEFAULT_SESSION_COOKIE.into(),
            shutdown_grace: Duration::from_secs(30),
            header_read_timeout: Some(DEFAULT_HEADER_READ_TIMEOUT),
            body_read_timeout: Some(DEFAULT_BODY_READ_TIMEOUT),
            request_timeout: Some(DEFAULT_REQUEST_TIMEOUT),
            max_connections: DEFAULT_MAX_CONNECTIONS,
            ready_timeout: DEFAULT_READY_TIMEOUT,
        }
    }
}

impl HttpConfig {
    /// The largest request body accepted (`413 payload_too_large` above).
    pub fn max_body(mut self, bytes: usize) -> Self {
        self.max_body = bytes;
        self
    }

    /// Allows cross-origin requests, with credentials, from exactly this
    /// origin (`https://app.example`); `*` is refused.
    pub fn cors_origin(mut self, origin: &str) -> Self {
        self.cors_origins.push(origin.to_owned());
        self
    }

    /// Trusts `X-Forwarded-For` and `X-Forwarded-Proto` from peers in this
    /// address range (`10.0.0.0/8`, or one address).
    pub fn trusted_proxy(mut self, cidr: &str) -> Self {
        self.trusted_proxies.push(cidr.to_owned());
        self
    }

    /// Who may read `/metrics` (replaces the default, loopback only).
    pub fn metrics_from(mut self, cidrs: &[&str]) -> Self {
        self.metrics_from = cidrs.iter().map(|c| (*c).to_owned()).collect();
        self
    }

    /// The session cookie's name.
    pub fn session_cookie(mut self, name: &str) -> Self {
        self.session_cookie = name.to_owned();
        self
    }

    /// How long a shutting-down server waits for running requests before
    /// cancelling them (30 s).
    pub fn shutdown_grace(mut self, grace: Duration) -> Self {
        self.shutdown_grace = grace;
        self
    }

    /// How long a connection may take to send a complete request head
    /// (request line and headers), counted from when it is ready for one: on
    /// connecting, and after each response on a kept-alive connection. Past
    /// it the connection is closed without an answer, so this is also the
    /// idle timeout of kept-alive connections: keep it above the upstream
    /// idle timeout of the proxy in front, or the proxy may reuse a
    /// connection as it closes. `None` turns it off.
    /// [`DEFAULT_HEADER_READ_TIMEOUT`] unless set.
    pub fn header_read_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.header_read_timeout = timeout;
        self
    }

    /// How long the whole request body may take to arrive once the head
    /// has. Past it the answer is `400 invalid_request` and the connection
    /// closes. `None` turns it off. [`DEFAULT_BODY_READ_TIMEOUT`] unless set.
    pub fn body_read_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.body_read_timeout = timeout;
        self
    }

    /// How long a request may run once its body has arrived: the handler,
    /// and for a page the time to its first byte (the rest streams). Past it
    /// the request is cancelled and the answer is `503 timeout`, without
    /// `Retry-After` since the work may have partly happened. `None` turns
    /// it off. [`DEFAULT_REQUEST_TIMEOUT`] unless set.
    pub fn request_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.request_timeout = timeout;
        self
    }

    /// How many connections a server holds open at once. At the limit it
    /// stops accepting and new connections wait in the listen backlog until
    /// one closes. At least 1; `usize::MAX` for no limit.
    /// [`DEFAULT_MAX_CONNECTIONS`] unless set.
    pub fn max_connections(mut self, limit: usize) -> Self {
        self.max_connections = limit;
        self
    }

    /// How long `/health/ready` waits for the database, a free connection
    /// included, before it answers `503`. [`DEFAULT_READY_TIMEOUT`] unless
    /// set.
    pub fn ready_timeout(mut self, timeout: Duration) -> Self {
        self.ready_timeout = timeout;
        self
    }
}

/// An address range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Cidr {
    net: IpAddr,
    bits: u8,
}

impl Cidr {
    pub(crate) fn parse(s: &str) -> Result<Cidr, String> {
        let bad = || format!("`{s}` is not an address range (`10.0.0.0/8`, `::1`)");
        let (ip, bits) = match s.split_once('/') {
            Some((ip, bits)) => (ip, Some(bits.parse::<u8>().map_err(|_| bad())?)),
            None => (s, None),
        };
        let net: IpAddr = ip.trim().parse().map_err(|_| bad())?;
        let max = if net.is_ipv4() { 32 } else { 128 };
        let bits = bits.unwrap_or(max);
        if bits > max {
            return Err(bad());
        }
        Ok(Cidr { net, bits })
    }

    pub(crate) fn contains(&self, ip: IpAddr) -> bool {
        match (self.net, ip.to_canonical()) {
            (IpAddr::V4(net), IpAddr::V4(ip)) => {
                let mask = u32::MAX.checked_shl(32 - u32::from(self.bits)).unwrap_or(0);
                u32::from(net) & mask == u32::from(ip) & mask
            }
            (IpAddr::V6(net), IpAddr::V6(ip)) => {
                let mask = u128::MAX
                    .checked_shl(128 - u32::from(self.bits))
                    .unwrap_or(0);
                u128::from(net) & mask == u128::from(ip) & mask
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        let ten = Cidr::parse("10.0.0.0/8").unwrap();
        assert!(ten.contains("10.1.2.3".parse().unwrap()));
        assert!(
            ten.contains("::ffff:10.1.2.3".parse().unwrap()),
            "IPv4-mapped"
        );
        assert!(!ten.contains("11.0.0.1".parse().unwrap()));
        let one = Cidr::parse("192.168.0.7").unwrap();
        assert!(one.contains("192.168.0.7".parse().unwrap()));
        assert!(!one.contains("192.168.0.8".parse().unwrap()));
        assert!(
            Cidr::parse("::1/128")
                .unwrap()
                .contains("::1".parse().unwrap())
        );
        assert!(
            Cidr::parse("0.0.0.0/0")
                .unwrap()
                .contains("8.8.8.8".parse().unwrap())
        );
        assert!(Cidr::parse("10.0.0.0/33").is_err());
        assert!(Cidr::parse("*").is_err());
    }
}

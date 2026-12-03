//! HTTP/1.1 client (kiln-http's) over hyper-rt TCP, with HTTPS from hyper-tls (hyper-raft's rustls fork):
//! GitHub's API, the Kubernetes API, and agent⇄server HTTP (enrollment, source archives,
//! artifacts). One connection per request: the volumes are small and it keeps failure handling
//! trivial (no pool to poison).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::{HeaderName, HeaderValue, header};
use http_body_util::BodyExt as _;
use hyper_timing::{
    BreakerRefusal, BreakerState, CircuitBreaker, CircuitBreakerConfig, RetryBudget,
    RetryBudgetConfig, RetryRefusal, backoff,
};
use kiln_http::Incoming;
use parking_lot::Mutex;

use super::server::{Body, channel_body, empty, full};

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum distinct origins (`scheme://host:port`) tracked per [`Client`] before LRU eviction.
const MAX_ORIGINS: usize = 256;

/// Default per-origin retry budget: 20% retry ratio with `reserve = 3` so single low-rate shed
/// requests (like file uploads and `g6_s4_*` flows) always retry cleanly while retry storms cap.
const HTTP_RETRY_BUDGET_CONFIG: RetryBudgetConfig = RetryBudgetConfig {
    ratio: (1, 5),
    reserve: 3,
    capacity: 10,
    window: Duration::from_secs(10),
};

/// Default per-origin circuit breaker: trips after 3 consecutive transport/timeout/5xx-outage
/// failures (never on a single `503 x-kiln-shed`), with jittered open backoff `[2s, 30s]`.
const HTTP_BREAKER_CONFIG: CircuitBreakerConfig = CircuitBreakerConfig {
    failure_threshold: 3,
    half_open_probes: 1,
    recovery_threshold: 1,
    open_base: Duration::from_secs(2),
    open_cap: Duration::from_secs(30),
};

static HTTP_RETRY_BUDGET_REFUSED: AtomicU64 = AtomicU64::new(0);
static HTTP_BREAKER_REFUSED: AtomicU64 = AtomicU64::new(0);
static HTTP_BREAKER_TRIPS: AtomicU64 = AtomicU64::new(0);

pub fn retry_budget_refused() -> u64 {
    HTTP_RETRY_BUDGET_REFUSED.load(Ordering::Relaxed)
}

pub fn circuit_breaker_refused() -> u64 {
    HTTP_BREAKER_REFUSED.load(Ordering::Relaxed)
}

pub fn circuit_breaker_trips() -> u64 {
    HTTP_BREAKER_TRIPS.load(Ordering::Relaxed)
}

/// Canonical `scheme://host:port` key for per-origin retry budgeting and circuit breaking.
fn origin_key(url: &str) -> Option<String> {
    let uri: http::Uri = url.parse().ok()?;
    let (scheme, default_port) = match uri.scheme_str()?.to_ascii_lowercase().as_str() {
        "http" => ("http", 80),
        "https" => ("https", 443),
        "ws" => ("ws", 80),
        "wss" => ("wss", 443),
        _ => return None,
    };
    let host = uri.host()?.to_ascii_lowercase();
    let port = uri.port_u16().unwrap_or(default_port);
    Some(format!("{scheme}://{host}:{port}"))
}

struct OriginState {
    retry_budget: RetryBudget,
    breaker: CircuitBreaker,
    last_used: u64,
}

struct OriginTable {
    entries: HashMap<String, OriginState>,
    clock: u64,
    max_origins: usize,
    retry_cfg: RetryBudgetConfig,
    retry_template: RetryBudget,
    breaker_template: CircuitBreaker,
}

impl OriginTable {
    fn new(
        max_origins: usize,
        retry_cfg: RetryBudgetConfig,
        breaker_cfg: CircuitBreakerConfig,
        now: Instant,
    ) -> anyhow::Result<Self> {
        let retry_template = RetryBudget::new(retry_cfg, now)
            .map_err(|e| anyhow::anyhow!("invalid HTTP retry budget config: {e}"))?;
        let breaker_template = CircuitBreaker::new(breaker_cfg)
            .map_err(|e| anyhow::anyhow!("invalid HTTP circuit breaker config: {e}"))?;
        Ok(Self {
            entries: HashMap::new(),
            clock: 0,
            max_origins: max_origins.max(1),
            retry_cfg,
            retry_template,
            breaker_template,
        })
    }

    fn get_or_insert_mut(&mut self, origin: &str, now: Instant) -> &mut OriginState {
        self.clock = self.clock.saturating_add(1);
        let tick = self.clock;
        if !self.entries.contains_key(origin) {
            if self.entries.len() >= self.max_origins
                && let Some(evict_key) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, st)| st.last_used)
                    .map(|(k, _)| k.clone())
            {
                self.entries.remove(&evict_key);
            }
            let retry_budget = RetryBudget::new(self.retry_cfg, now).unwrap_or(self.retry_template);
            self.entries.insert(
                origin.to_owned(),
                OriginState {
                    retry_budget,
                    breaker: self.breaker_template,
                    last_used: tick,
                },
            );
        }
        // Key is guaranteed present immediately after insertion above.
        let entry = self.entries.entry(origin.to_owned()).or_insert_with(|| OriginState {
            retry_budget: RetryBudget::new(self.retry_cfg, now).unwrap_or(self.retry_template),
            breaker: self.breaker_template,
            last_used: tick,
        });
        entry.last_used = tick;
        entry
    }
}

/// RAII probe guard for an in-flight HTTP/WebSocket request against an origin's [`CircuitBreaker`].
///
/// If the calling future is dropped or cancelled mid-flight (for example by an outer timeout or
/// `select!`), [`Drop`] invokes `cb.on_cancel()` so a `HalfOpen` probe slot never wedges in
/// `ProbeLimitReached`.
struct BreakerProbeGuard {
    origins: Arc<Mutex<OriginTable>>,
    origin: String,
    completed: bool,
}

impl BreakerProbeGuard {
    fn success(mut self) {
        self.completed = true;
        if let Some(st) = self.origins.lock().entries.get_mut(&self.origin) {
            st.breaker.on_success();
        }
    }

    fn failure(mut self, now: Instant) {
        self.completed = true;
        let mut table = self.origins.lock();
        if let Some(st) = table.entries.get_mut(&self.origin) {
            let was_open = matches!(st.breaker.state(now), BreakerState::Open { .. });
            st.breaker.on_failure_jittered(now, rand::random::<u64>());
            if !was_open && matches!(st.breaker.state(now), BreakerState::Open { .. }) {
                HTTP_BREAKER_TRIPS.fetch_add(1, Ordering::Relaxed);
                tracing::warn!(origin = %self.origin, "HTTP circuit breaker tripped open");
            }
        }
    }

    fn cancel(mut self) {
        self.completed = true;
        if let Some(st) = self.origins.lock().entries.get_mut(&self.origin) {
            st.breaker.on_cancel();
        }
    }
}

impl Drop for BreakerProbeGuard {
    fn drop(&mut self) {
        if !self.completed
            && let Some(st) = self.origins.lock().entries.get_mut(&self.origin)
        {
            st.breaker.on_cancel();
        }
    }
}

/// Compute a jittered `Retry-After` pause that always respects `wait` as a lower bound and never
/// exceeds `deadline` (leaving a small margin when a deadline is set). Returns `None` if `wait`
/// alone would already reach or pass `deadline`.
fn jittered_shed_wait(wait: Duration, deadline: Option<Instant>, now: Instant, random: u64) -> Option<Duration> {
    let spread = match deadline {
        Some(end) => {
            let min_next = now.checked_add(wait)?;
            if min_next >= end {
                return None;
            }
            let left_slack = end.saturating_duration_since(min_next).saturating_sub(Duration::from_millis(1));
            (wait / 4).min(left_slack)
        }
        None => wait / 4,
    };
    Some(backoff::jitter_retry_after(wait, spread, random))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Put,
    Patch,
    Delete,
    /// Whether something is there, without its body.
    Head,
}

impl Method {
    fn as_http(self) -> http::Method {
        match self {
            Self::Get => http::Method::GET,
            Self::Post => http::Method::POST,
            Self::Put => http::Method::PUT,
            Self::Patch => http::Method::PATCH,
            Self::Delete => http::Method::DELETE,
            Self::Head => http::Method::HEAD,
        }
    }
}

/// Which certificate authorities an HTTPS client trusts.
pub enum Roots {
    /// The Mozilla root set (webpki-roots), for public services such as GitHub.
    WebPki,
    /// A PEM bundle (e.g. a Kubernetes cluster CA or kiln's own CA).
    Pem(Vec<u8>),
    /// A kiln server's: the public roots plus its CA's certificate in DER (agents: kiln's CA; a peer: its own), under
    /// which a certificate answers only in the server's role, the server's own or a front door's, never a capacity
    /// holder's or a Slates fleet node's for the same name (`crate::pki::answers_as_server`, docs/agentic.md W10).
    WebPkiPlusDer(Vec<u8>),
    /// A kiln server's under the CA PEM given alone (a linked server's, the operator's CA: `crate::deploy::link`): a
    /// certificate it issued answers only in the server's role, as under [`Roots::WebPkiPlusDer`], and no public root is
    /// trusted beside it (docs/agentic.md W10).
    KilnServerPem(Vec<u8>),
}

/// A client certificate (PEM chain + PEM private key).
pub struct Identity {
    pub cert_pem: Vec<u8>,
    pub key_pem: Vec<u8>,
}

/// An HTTP(S) client. Cheap to share; holds the TLS configuration built once.
/// The process-wide client for GitHub's API (public roots), built once.
pub fn github() -> anyhow::Result<&'static Client> {
    static C: std::sync::OnceLock<Option<Client>> = std::sync::OnceLock::new();
    C.get_or_init(|| match Client::public() {
        Ok(c) => Some(c),
        Err(e) => {
            tracing::error!(error = %format!("{e:#}"), "cannot build the HTTPS client");
            None
        }
    })
    .as_ref()
    .ok_or_else(|| anyhow::anyhow!("HTTPS client unavailable"))
}

pub struct Client {
    tls: super::tls::ClientTls,
    user_agent: &'static str,
    origins: Arc<Mutex<OriginTable>>,
}

impl Client {
    pub fn new(roots: Roots, identity: Option<Identity>) -> anyhow::Result<Self> {
        Self::with_origin_policy(roots, identity, MAX_ORIGINS, HTTP_RETRY_BUDGET_CONFIG, HTTP_BREAKER_CONFIG)
    }

    fn with_origin_policy(
        roots: Roots,
        identity: Option<Identity>,
        max_origins: usize,
        retry_cfg: RetryBudgetConfig,
        breaker_cfg: CircuitBreakerConfig,
    ) -> anyhow::Result<Self> {
        let origins = OriginTable::new(max_origins, retry_cfg, breaker_cfg, Instant::now())?;
        Ok(Self {
            tls: super::tls::ClientTls::new(roots, identity)?,
            user_agent: "kiln",
            origins: Arc::new(Mutex::new(origins)),
        })
    }

    /// Trusts the public web roots; the right choice for GitHub and plain `http://` targets.
    pub fn public() -> anyhow::Result<Self> {
        Self::new(Roots::WebPki, None)
    }

    fn admit_origin(&self, origin: &str, fresh: bool, now: Instant) -> anyhow::Result<BreakerProbeGuard> {
        let mut table = self.origins.lock();
        let st = table.get_or_insert_mut(origin, now);
        match st.breaker.allow(now) {
            Ok(()) => {
                if fresh {
                    st.retry_budget.record_request(now);
                }
                Ok(BreakerProbeGuard {
                    origins: Arc::clone(&self.origins),
                    origin: origin.to_owned(),
                    completed: false,
                })
            }
            Err(BreakerRefusal::Open { retry_at, .. }) => {
                HTTP_BREAKER_REFUSED.fetch_add(1, Ordering::Relaxed);
                let retry_ms = retry_at.saturating_duration_since(now).as_millis();
                anyhow::bail!("HTTP circuit breaker open for {origin} (retry in {retry_ms}ms)")
            }
            Err(BreakerRefusal::ProbeLimitReached { .. }) => {
                HTTP_BREAKER_REFUSED.fetch_add(1, Ordering::Relaxed);
                anyhow::bail!("HTTP circuit breaker half-open probe already in flight for {origin}")
            }
        }
    }

    fn try_retry_origin(&self, origin: &str, now: Instant) -> Result<(), RetryRefusal> {
        let mut table = self.origins.lock();
        let st = table.get_or_insert_mut(origin, now);
        let res = st.retry_budget.try_retry(now);
        if res.is_err() {
            HTTP_RETRY_BUDGET_REFUSED.fetch_add(1, Ordering::Relaxed);
        }
        res
    }

    #[cfg(test)]
    fn origin_count(&self) -> usize {
        self.origins.lock().entries.len()
    }

    #[cfg(test)]
    fn origin_breaker_state(&self, url: &str, now: Instant) -> Option<BreakerState> {
        let key = origin_key(url)?;
        self.origins.lock().entries.get(&key).map(|st| st.breaker.state(now))
    }

    pub fn request(&self, method: Method, url: &str) -> RequestBuilder<'_> {
        RequestBuilder {
            client: self,
            method,
            url: url.to_owned(),
            headers: Vec::new(),
            body: Payload::None,
            timeout: Some(DEFAULT_TIMEOUT),
            reach: None,
            own_head: false,
        }
    }

    pub fn get(&self, url: &str) -> RequestBuilder<'_> {
        self.request(Method::Get, url)
    }

    pub fn post(&self, url: &str) -> RequestBuilder<'_> {
        self.request(Method::Post, url)
    }

    pub fn put(&self, url: &str) -> RequestBuilder<'_> {
        self.request(Method::Put, url)
    }

    /// Open a WebSocket (`ws(s)://`, or `http(s)://` for the same) trusting this client's roots;
    /// see [`super::ws::connect`].
    pub async fn websocket(&self, url: &str, max_message: usize) -> anyhow::Result<super::ws::ClientSocket> {
        self.websocket_with(url, &[], max_message).await
    }

    /// [`Self::websocket`], with `headers` on the handshake. An opening a kiln server shed did nothing (goal 6, plan
    /// 01a1a59c2abe step 4): it is opened again after the server's `Retry-After` (with positive jitter bounded by
    /// remaining deadline slack and the origin's retry budget), while that leaves time before the deadline (a runner's
    /// tunnel then opens once the server takes it, not on a path of its own choosing).
    #[allow(clippy::disallowed_methods)] // (b) retry backoff, jittered Retry-After
    pub async fn websocket_with(&self, url: &str, headers: &[(&str, &str)], max_message: usize) -> anyhow::Result<super::ws::ClientSocket> {
        let deadline = Instant::now().checked_add(DEFAULT_TIMEOUT);
        let origin = origin_key(url);
        let mut fresh = true;
        loop {
            let mut guard = match origin.as_deref() {
                Some(o) => Some(self.admit_origin(o, fresh, Instant::now())?),
                None => None,
            };
            let left = deadline.map_or(DEFAULT_TIMEOUT, |d| d.saturating_duration_since(Instant::now()));
            let opened = match crate::rt::timeout(left, super::ws::connect_with(&self.tls, url, headers, max_message)).await {
                Ok(r) => r,
                Err(_) => {
                    if let Some(g) = guard.take() {
                        g.failure(Instant::now());
                    }
                    anyhow::bail!("WebSocket to {url} timed out after {DEFAULT_TIMEOUT:?}");
                }
            };
            match opened {
                Ok(sock) => {
                    if let Some(g) = guard.take() {
                        g.success();
                    }
                    return Ok(sock);
                }
                Err(err) => {
                    if let Some(wait) = err.downcast_ref::<super::ws::Shed>().map(|s| s.wait) {
                        // A shed opening does not trip the circuit breaker (nor wedge HalfOpen).
                        if let Some(g) = guard.take() {
                            g.cancel();
                        }
                        let now = Instant::now();
                        if let Some(sleep_for) = jittered_shed_wait(wait, deadline, now, rand::random::<u64>()) {
                            let budget_ok = origin
                                .as_deref()
                                .map_or(Ok(()), |o| self.try_retry_origin(o, now))
                                .is_ok();
                            if budget_ok {
                                tracing::debug!(
                                    url,
                                    wait_ms = sleep_for.as_millis(),
                                    "the server shed the WebSocket's opening; opening it again after jittered Retry-After"
                                );
                                crate::rt::sleep(sleep_for).await;
                                fresh = false;
                                continue;
                            }
                            tracing::debug!(url, "WebSocket shed retry budget exhausted");
                        }
                        return Err(err);
                    }
                    if let Some(g) = guard.take() {
                        g.failure(Instant::now());
                    }
                    return Err(err);
                }
            }
        }
    }
}

enum Payload {
    None,
    Bytes(Bytes),
    Stream(Chunks),
    /// A stream made anew for each send ([`RequestBuilder::body_reopen`]).
    Reopen(Reopen),
}

/// A request's body as it streams: its chunks as they come, from whatever makes them (a lock-free queue of kiln's,
/// `crate::memory::queue`, a file read ahead, `crate::rt::file_source`; or a channel).
pub type Chunks = std::pin::Pin<Box<dyn futures::Stream<Item = Bytes> + Send + Sync>>;

/// What makes a request's streamed body anew for each send (a file read again from its start): a request a kiln
/// server shed is sent again whole (goal 6, plan 01a1a59c2abe step 4).
pub type Reopen = std::sync::Arc<dyn Fn() -> anyhow::Result<Chunks> + Send + Sync>;

pub struct RequestBuilder<'c> {
    client: &'c Client,
    method: Method,
    url: String,
    headers: Vec<(String, String)>,
    body: Payload,
    /// How long it waits to connect and receive its response's head; none where it follows its connection
    /// ([`RequestBuilder::followed`]).
    timeout: Option<Duration>,
    reach: Option<super::io::Reach>,
    /// Its headers are its whole head, in their order: no `host` or `user-agent` of the client's
    /// ([`RequestBuilder::own_head`]).
    own_head: bool,
}

impl RequestBuilder<'_> {
    /// Only to where `reach` lets a request go: for a URL someone supplied (docs/ci.md W22-AC07).
    pub fn reaching(mut self, reach: &super::io::Reach) -> Self {
        self.reach = Some(reach.clone());
        self
    }

    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }

    /// Its headers alone make its head, in the order they were added: the client puts no `host`
    /// or `user-agent` of its own before them (an Antigravity quota read's, agy-t3code A56).
    pub fn own_head(mut self) -> Self {
        self.own_head = true;
        self
    }

    pub fn bearer(self, token: &str) -> Self {
        let v = format!("Bearer {token}");
        self.header("Authorization", &v)
    }

    pub fn json<T: serde::Serialize>(self, value: &T) -> Self {
        let body = serde_json::to_vec(value).unwrap_or_default();
        self.header("Content-Type", "application/json").body(body)
    }

    pub fn body(mut self, bytes: impl Into<Bytes>) -> Self {
        self.body = Payload::Bytes(bytes.into());
        self
    }

    /// Stream the request body from a stream of chunks (sent chunked): a queue's or a channel's, ending when its
    /// senders drop. A request a kiln server sheds can't be sent again with it ([`Self::body_reopen`] can).
    pub fn body_stream(mut self, rx: impl futures::Stream<Item = Bytes> + Send + Sync + 'static) -> Self {
        self.body = Payload::Stream(Box::pin(rx));
        self
    }

    /// Stream the request body (sent chunked) from what `open` makes, made anew for each send: a request a kiln
    /// server shed is sent again after its `Retry-After` with its body whole (goal 6, plan 01a1a59c2abe step 4).
    pub fn body_reopen<S: futures::Stream<Item = Bytes> + Send + Sync + 'static>(mut self, open: impl Fn() -> anyhow::Result<S> + Send + Sync + 'static) -> Self {
        self.body = Payload::Reopen(std::sync::Arc::new(move || open().map(|s| -> Chunks { Box::pin(s) })));
        self
    }

    /// Stream the request body from the file at `path` (sent chunked), read from its start for each send
    /// ([`Self::body_reopen`]).
    pub fn body_file(self, path: impl Into<std::path::PathBuf>) -> Self {
        let path = path.into();
        self.body_reopen(move || crate::rt::file_source(path.clone()))
    }

    /// Time allowed to connect and receive the response head (bodies are read separately).
    pub fn timeout(mut self, d: Duration) -> Self {
        self.timeout = Some(d);
        self
    }

    /// No time of its own: it follows its connection, its answer waited for while the connection is there and
    /// refused when the connection's end says none comes (its name not found, the connection refused, reset or
    /// closed), so no clock judges a peer that is still answering (R03).
    pub fn followed(mut self) -> Self {
        self.timeout = None;
        self
    }

    #[allow(clippy::disallowed_methods)] // (b) retry backoff, jittered Retry-After
    pub async fn send(self) -> anyhow::Result<Response> {
        let client = self.client;
        let timeout = self.timeout;
        let deadline = timeout.and_then(|t| Instant::now().checked_add(t));
        let origin = origin_key(&self.url);
        let mut request = self;
        let mut fresh = true;
        loop {
            let mut guard = match origin.as_deref() {
                Some(o) => Some(client.admit_origin(o, fresh, Instant::now())?),
                None => None,
            };
            let again = request.again();
            let resp = match timeout {
                Some(timeout) => {
                    let left = deadline.map_or(timeout, |d| d.saturating_duration_since(Instant::now()));
                    match crate::rt::timeout(left, request.send_inner()).await {
                        Ok(Ok(r)) => r,
                        Ok(Err(e)) => {
                            if let Some(g) = guard.take() {
                                g.failure(Instant::now());
                            }
                            return Err(e);
                        }
                        Err(_) => {
                            if let Some(g) = guard.take() {
                                g.failure(Instant::now());
                            }
                            anyhow::bail!("request timed out after {timeout:?}");
                        }
                    }
                }
                None => match request.send_inner().await {
                    Ok(r) => r,
                    Err(e) => {
                        if let Some(g) = guard.take() {
                            g.failure(Instant::now());
                        }
                        return Err(e);
                    }
                },
            };
            // A kiln server that shed the request did nothing with it (goal 6, plan 01a1a59c2abe step 4):
            // it is sent again after jittered `Retry-After` (bounded by remaining deadline slack and
            // the origin's retry budget), without tripping the circuit breaker.
            if let Some(wait) = shed_wait(&resp) {
                if let Some(g) = guard.take() {
                    g.cancel();
                }
                let now = Instant::now();
                if let (Some(again), Some(sleep_for)) = (again, jittered_shed_wait(wait, deadline, now, rand::random::<u64>())) {
                    let budget_ok = origin
                        .as_deref()
                        .map_or(Ok(()), |o| client.try_retry_origin(o, now))
                        .is_ok();
                    if budget_ok {
                        tracing::debug!(
                            url = %again.url,
                            wait_ms = sleep_for.as_millis(),
                            "the server shed the request; sending it again after jittered Retry-After"
                        );
                        crate::rt::sleep(sleep_for).await;
                        request = again;
                        fresh = false;
                        continue;
                    }
                    tracing::debug!(url = %again.url, "HTTP retry budget exhausted; returning shed response");
                }
                return Ok(resp);
            }
            if matches!(resp.status(), 502..=504) {
                if let Some(g) = guard.take() {
                    g.failure(Instant::now());
                }
            } else if let Some(g) = guard.take() {
                g.success();
            }
            return Ok(resp);
        }
    }

    /// The same request again, when its body can be sent again (none, bytes held, or a stream made anew; a
    /// channel's stream can't).
    fn again(&self) -> Option<Self> {
        let body = match &self.body {
            Payload::None => Payload::None,
            Payload::Bytes(b) => Payload::Bytes(b.clone()),
            Payload::Reopen(open) => Payload::Reopen(std::sync::Arc::clone(open)),
            Payload::Stream(_) => return None,
        };
        Some(Self {
            client: self.client,
            method: self.method,
            url: self.url.clone(),
            headers: self.headers.clone(),
            body,
            timeout: self.timeout,
            reach: self.reach.clone(),
            own_head: self.own_head,
        })
    }

    async fn send_inner(self) -> anyhow::Result<Response> {
        let uri: http::Uri = self.url.parse().map_err(|e| anyhow::anyhow!("bad url {}: {e}", self.url))?;
        let https = match uri.scheme_str() {
            Some("https") => true,
            Some("http") => false,
            other => anyhow::bail!("unsupported scheme {other:?} in {}", self.url),
        };
        let host = uri.host().ok_or_else(|| anyhow::anyhow!("no host in {}", self.url))?.to_owned();
        let port = uri.port_u16().unwrap_or(if https { 443 } else { 80 });
        let authority = uri.authority().map(|a| a.as_str().to_owned()).unwrap_or_else(|| host.clone());
        let path = uri.path_and_query().map_or("/", http::uri::PathAndQuery::as_str).to_owned();

        let body: Body = match self.body {
            Payload::None => empty(),
            Payload::Bytes(b) => full(b),
            Payload::Stream(rx) => channel_body(rx),
            Payload::Reopen(open) => channel_body(open()?),
        };
        let mut req = http::Request::builder().method(self.method.as_http()).uri(path);
        if !self.own_head {
            req = req.header(header::HOST, authority).header(header::USER_AGENT, self.client.user_agent);
        }
        let mut req = req.body(body)?;
        for (k, v) in &self.headers {
            let (Ok(name), Ok(value)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(v)) else {
                anyhow::bail!("invalid header {k}");
            };
            req.headers_mut().append(name, value);
        }

        let resp = super::io::send_reaching(&self.client.tls, &host, port, https, req, self.reach.as_ref()).await?;
        Ok(Response { inner: resp })
    }
}

pub struct Response {
    inner: http::Response<Incoming>,
}

/// How long a kiln server asked a request it shed to wait (`x-kiln-shed`, `Retry-After` in seconds:
/// `crate::overload`); `None` for any other answer.
fn shed_wait(resp: &Response) -> Option<Duration> {
    if resp.status() != 503 || resp.header("x-kiln-shed").is_none() {
        return None;
    }
    resp.header("retry-after")?.trim().parse::<u64>().ok().map(Duration::from_secs)
}

impl Response {
    pub fn status(&self) -> u16 {
        self.inner.status().as_u16()
    }

    pub fn is_success(&self) -> bool {
        self.inner.status().is_success()
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.inner.headers().get(name).and_then(|v| v.to_str().ok())
    }

    /// Every header, names lowercase, values that aren't text left out.
    pub fn headers(&self) -> Vec<(String, String)> {
        self.inner.headers().iter().filter_map(|(k, v)| Some((k.as_str().to_owned(), v.to_str().ok()?.to_owned()))).collect()
    }

    /// The whole body, refusing more than `limit` bytes.
    pub async fn bytes(self, limit: usize) -> anyhow::Result<Bytes> {
        let collected = http_body_util::Limited::new(self.inner.into_body(), limit)
            .collect()
            .await
            .map_err(|e| anyhow::anyhow!("response body: {e}"))?;
        Ok(collected.to_bytes())
    }

    pub async fn json<T: serde::de::DeserializeOwned>(self, limit: usize) -> anyhow::Result<T> {
        let b = self.bytes(limit).await?;
        serde_json::from_slice(&b).map_err(|e| anyhow::anyhow!("decode response: {e}"))
    }

    /// Stream the body chunk by chunk (`None` at the end), e.g. for large downloads.
    pub async fn chunk(&mut self) -> anyhow::Result<Option<Bytes>> {
        super::server::next_chunk(self.inner.body_mut()).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Goal 6, plan 01a1a59c2abe step 4: a request a kiln server shed (503, `x-kiln-shed`, `Retry-After`) is sent
    /// again after the wait it was given, its body with it, and the answer that follows is the one returned; a 503
    /// without the mark is returned as it is, and a shed answer whose wait would pass the deadline is returned too.
    #[test]
    fn g6_s4_a_shed_request_is_sent_again_after_its_retry_after() -> anyhow::Result<()> {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        // Answers, one connection each: shed, then served (echoing the body it read), then a plain 503.
        let server = std::thread::spawn(move || -> anyhow::Result<Vec<String>> {
            let mut bodies = Vec::new();
            for answer in [
                "HTTP/1.1 503 Service Unavailable\r\nretry-after: 1\r\nx-kiln-shed: background\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
                "HTTP/1.1 503 Service Unavailable\r\nretry-after: 1\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            ] {
                let (mut s, _) = listener.accept()?;
                s.set_read_timeout(Some(std::time::Duration::from_secs(10)))?;
                let mut got = Vec::new();
                let mut buf = [0u8; 4096];
                while !got.windows(4).any(|w| w == b"\r\n\r\n") || !got.ends_with(b"hello") {
                    let n = s.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    got.extend_from_slice(buf.get(..n).unwrap_or_default());
                }
                bodies.push(String::from_utf8_lossy(&got).into_owned());
                s.write_all(answer.as_bytes())?;
            }
            Ok(bodies)
        });
        crate::rt::block_on(async move {
            let c = Client::public()?;
            let started = Instant::now();
            let r = c.post(&format!("http://{addr}/api/sync/blobs/x")).body("hello").send().await?;
            anyhow::ensure!(r.status() == 200, "served on the second send: {}", r.status());
            anyhow::ensure!(started.elapsed() >= Duration::from_secs(1), "after the Retry-After: {:?}", started.elapsed());
            let r = c.post(&format!("http://{addr}/api/sync/blobs/x")).body("hello").send().await?;
            anyhow::ensure!(r.status() == 503, "a 503 without kiln's mark is returned: {}", r.status());
            Ok(())
        })?;
        let bodies = server.join().map_err(|_| anyhow::anyhow!("the server thread panicked"))??;
        anyhow::ensure!(bodies.iter().take(2).all(|b| b.ends_with("hello")), "the body went again: {bodies:?}");
        Ok(())
    }

    /// The body of HTTP/1.1 request `raw` (its head, then its body chunked), unchunked.
    fn dechunk(raw: &[u8]) -> Vec<u8> {
        let Some(head) = raw.windows(4).position(|w| w == b"\r\n\r\n") else { return Vec::new() };
        let mut rest = raw.get(head + 4..).unwrap_or_default();
        let mut out = Vec::new();
        while let Some(eol) = rest.windows(2).position(|w| w == b"\r\n") {
            let size = std::str::from_utf8(rest.get(..eol).unwrap_or_default()).ok().and_then(|h| usize::from_str_radix(h.split(';').next().unwrap_or("").trim(), 16).ok()).unwrap_or(0);
            if size == 0 {
                break;
            }
            out.extend_from_slice(rest.get(eol + 2..eol + 2 + size).unwrap_or_default());
            rest = rest.get(eol + 4 + size..).unwrap_or_default();
        }
        out
    }

    /// Goal 6, plan 01a1a59c2abe step 4: a file's upload a kiln server shed (a runner's blob or bundle, a memo's file:
    /// `body_file`, `body_reopen`) is sent again after the wait it was given, the file read again from its start, so
    /// whole each time.
    #[test]
    fn g6_s4_a_shed_upload_of_a_file_is_sent_again_whole() -> anyhow::Result<()> {
        use std::io::{Read as _, Write as _};
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("blob");
        let content: Vec<u8> = (0..70_000u32).map(|i| u8::try_from(i % 251).unwrap_or(0)).collect();
        std::fs::write(&path, &content)?;
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let server = std::thread::spawn(move || -> anyhow::Result<Vec<Vec<u8>>> {
            let mut bodies = Vec::new();
            for answer in [
                "HTTP/1.1 503 Service Unavailable\r\nretry-after: 1\r\nx-kiln-shed: background\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
            ] {
                let (mut s, _) = listener.accept()?;
                s.set_read_timeout(Some(std::time::Duration::from_secs(10)))?;
                let (mut got, mut buf) = (Vec::new(), [0u8; 8192]);
                // A chunked body ends with its last chunk, of no bytes.
                while !got.ends_with(b"\r\n0\r\n\r\n") {
                    let n = s.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    got.extend_from_slice(buf.get(..n).unwrap_or_default());
                }
                bodies.push(dechunk(&got));
                s.write_all(answer.as_bytes())?;
            }
            Ok(bodies)
        });
        let upload = path.clone();
        crate::rt::block_on(async move {
            let started = Instant::now();
            let r = Client::public()?.put(&format!("http://{addr}/api/sync/blobs/x")).body_file(upload).send().await?;
            anyhow::ensure!(r.status() == 200, "served on the second send: {}", r.status());
            anyhow::ensure!(started.elapsed() >= Duration::from_secs(1), "after the Retry-After: {:?}", started.elapsed());
            Ok(())
        })?;
        let bodies = server.join().map_err(|_| anyhow::anyhow!("the server thread panicked"))??;
        anyhow::ensure!(bodies.len() == 2 && bodies.iter().all(|b| *b == content), "the file went whole each time: {:?} of {}", bodies.iter().map(Vec::len).collect::<Vec<_>>(), content.len());
        Ok(())
    }

    /// agy-t3code A56: a request with its own head goes out with its headers alone, in their order, nothing of the
    /// client's added: an Antigravity quota POST, byte for byte as Google reads it.
    #[test]
    fn agy_t3code_a56_a_request_with_its_own_head_carries_its_headers_alone_in_their_order() -> anyhow::Result<()> {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let server = std::thread::spawn(move || -> anyhow::Result<String> {
            let (mut s, _) = listener.accept()?;
            s.set_read_timeout(Some(std::time::Duration::from_secs(10)))?;
            let (mut got, mut buf) = (Vec::new(), [0u8; 4096]);
            while !got.ends_with(b"\r\n\r\n{}") {
                let n = s.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                got.extend_from_slice(buf.get(..n).unwrap_or_default());
            }
            s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}")?;
            Ok(String::from_utf8_lossy(&got).into_owned())
        });
        let trace = kiln_ci::agy::http::Trace { trace: "0af7651916cd43dd8448eb211c80319c".into(), parent: "c2fb0f5bdd8d4f4a".into(), span: "00f067aa0ba902b7".into() };
        let ua = kiln_ci::agy::http::user_agent("0.2.0", kiln_ci::agy::Os::Linux, kiln_ci::agy::Arch::X64);
        let head = kiln_ci::agy::http::headers(kiln_ci::agy::http::Request::Quota { token: "tok", body_len: 2 }, "cloudcode-pa.googleapis.com", &ua, &trace);
        crate::rt::block_on(async move {
            let c = Client::public()?;
            let mut req = c.post(&format!("http://{addr}/v1internal:retrieveUserQuotaSummary")).own_head();
            for (name, value) in &head {
                req = req.header(name, value);
            }
            let r = req.body("{}").send().await?;
            anyhow::ensure!(r.status() == 200, "answered {}", r.status());
            Ok(())
        })?;
        let got = server.join().map_err(|_| anyhow::anyhow!("the server thread panicked"))??;
        let want = "POST /v1internal:retrieveUserQuotaSummary HTTP/1.1\r\nhost: cloudcode-pa.googleapis.com\r\nconnection: keep-alive\r\nauthorization: Bearer tok\r\nuser-agent: kiln/0.2.0 (os_type=linux; arch=x64)\r\ncontent-type: application/json\r\nb3: 0af7651916cd43dd8448eb211c80319c-00f067aa0ba902b7-1-c2fb0f5bdd8d4f4a\r\ntraceparent: 00-0af7651916cd43dd8448eb211c80319c-00f067aa0ba902b7-01\r\naccept: */*\r\naccept-language: *\r\nsec-fetch-mode: cors\r\naccept-encoding: gzip, deflate\r\ncontent-length: 2\r\n\r\n{}";
        anyhow::ensure!(got == want, "sent {got:?}");
        Ok(())
    }

    /// HTTPS to real public endpoints through hyper-tls on hyper-rt (needs network; run with
    /// `cargo test -- --ignored https_public`).
    #[test]
    #[ignore]
    fn https_public_endpoints() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let c = github()?;
            let zen = c.get("https://api.github.com/zen").header("Accept", "application/vnd.github+json").send().await?;
            assert!(zen.is_success(), "github zen: HTTP {}", zen.status());
            let text = zen.bytes(4096).await?;
            assert!(!text.is_empty());
            let org: serde_json::Value = c.get("https://api.github.com/orgs/hyper-light").send().await?.json(1 << 20).await?;
            assert_eq!(org.get("login").and_then(|v| v.as_str()), Some("hyper-light"));
            // A large chunked download, streamed.
            let mut resp = c.get("https://codeload.github.com/hyper-light/cocoa/tar.gz/refs/heads/main").send().await?;
            assert!(resp.is_success(), "codeload: HTTP {}", resp.status());
            let mut n = 0usize;
            while let Some(chunk) = resp.chunk().await? {
                n += chunk.len();
            }
            assert!(n > 1000, "downloaded {n} bytes");
            Ok(())
        })
    }

    /// K2 deliverable 4 & 5(d): origin table normalizes `scheme://host:port`, enforces bounded
    /// capacity (`MAX_ORIGINS = 256`), and evicts the least-recently-used origin cleanly.
    #[test]
    fn k2_origin_table_lru_bounds_at_max_origins_and_evicts_oldest() -> anyhow::Result<()> {
        assert_eq!(origin_key("http://Example.COM/path").as_deref(), Some("http://example.com:80"));
        assert_eq!(origin_key("https://api.github.com/zen").as_deref(), Some("https://api.github.com:443"));
        assert_eq!(origin_key("ws://127.0.0.1:9000/ws").as_deref(), Some("ws://127.0.0.1:9000"));
        assert_eq!(origin_key("wss://relay.example.com/v1").as_deref(), Some("wss://relay.example.com:443"));
        assert_eq!(origin_key("ftp://files.example.com/a"), None);

        let now = Instant::now();
        let mut table = OriginTable::new(MAX_ORIGINS, HTTP_RETRY_BUDGET_CONFIG, HTTP_BREAKER_CONFIG, now)?;
        for i in 0..MAX_ORIGINS {
            table.get_or_insert_mut(&format!("http://origin-{i}.local:80"), now);
        }
        assert_eq!(table.entries.len(), MAX_ORIGINS);
        // Touch origin-0 so origin-1 becomes the least recently used entry.
        table.get_or_insert_mut("http://origin-0.local:80", now);
        table.get_or_insert_mut("http://origin-256.local:80", now);
        assert_eq!(table.entries.len(), MAX_ORIGINS);
        assert!(table.entries.contains_key("http://origin-0.local:80"), "touched origin must stay");
        assert!(!table.entries.contains_key("http://origin-1.local:80"), "LRU origin must be evicted");
        assert!(table.entries.contains_key("http://origin-256.local:80"));
        Ok(())
    }

    /// K2 deliverable 4 & 5(d): `jittered_shed_wait` always respects `Retry-After` as a lower
    /// bound, stays within `wait + min(wait/4, left_slack)`, and returns `None` when past deadline.
    #[test]
    fn k2_jittered_shed_wait_respects_retry_after_floor_and_deadline_slack() {
        let now = Instant::now();
        let wait = Duration::from_secs(2);
        let generous_deadline = Some(now + Duration::from_secs(10));
        let tight_deadline = Some(now + Duration::from_millis(2100));
        let missed_deadline = Some(now + Duration::from_secs(2));

        assert_eq!(jittered_shed_wait(wait, generous_deadline, now, 0), Some(wait));
        let max_gen = jittered_shed_wait(wait, generous_deadline, now, u64::MAX).unwrap_or(Duration::ZERO);
        assert!(max_gen >= wait && max_gen <= wait + wait / 4, "{max_gen:?}");

        let max_tight = jittered_shed_wait(wait, tight_deadline, now, u64::MAX).unwrap_or(Duration::ZERO);
        assert!(max_tight >= wait && max_tight < Duration::from_millis(2100), "{max_tight:?}");

        assert_eq!(jittered_shed_wait(wait, missed_deadline, now, 0), None);
        // Followed requests (no deadline) get `[wait, wait * 1.25]`.
        let max_followed = jittered_shed_wait(wait, None, now, u64::MAX).unwrap_or(Duration::ZERO);
        assert!(max_followed >= wait && max_followed <= wait + wait / 4, "{max_followed:?}");
    }

    /// K2 deliverable 4 & 5(d): per-origin `RetryBudget` caps shed amplification without tripping
    /// `CircuitBreaker`; 3 non-shed 503s trip `CircuitBreaker` to `Open` (failing fast); dropping
    /// a `HalfOpen` probe future mid-flight invokes `cb.on_cancel()` via RAII `Drop` so the
    /// breaker never wedges in `ProbeLimitReached` and recovers cleanly on the next 200 OK.
    #[test]
    fn k2_http_retry_budget_circuit_breaker_and_half_open_drop_cancel() -> anyhow::Result<()> {
        use std::io::{Read as _, Write as _};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AOrd};

        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);

        // Scripted server responses (one connection each):
        //   1..=3: 503 x-kiln-shed Retry-After: 0 (first attempt + 2 reserve retries -> 3rd returns 503 via budget)
        //   4..=6: plain 503 (3 consecutive failures -> trips breaker to Open; 4th client req never hits server!)
        //   7:     stalled HalfOpen probe (holds socket open until client cancels/drops future!)
        //   8:     200 OK (proves HalfOpen slot was freed by Drop::on_cancel and breaker closes!)
        let (hold_tx, hold_rx) = std::sync::mpsc::channel::<()>();
        let stalled = Arc::new(AtomicBool::new(false));
        let stalled_srv = Arc::clone(&stalled);
        let server = std::thread::spawn(move || -> anyhow::Result<()> {
            let responses = [
                "HTTP/1.1 503 Service Unavailable\r\nretry-after: 0\r\nx-kiln-shed: bg\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                "HTTP/1.1 503 Service Unavailable\r\nretry-after: 0\r\nx-kiln-shed: bg\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                "HTTP/1.1 503 Service Unavailable\r\nretry-after: 0\r\nx-kiln-shed: bg\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                "HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                "HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                "HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            ];
            for answer in responses {
                let (mut s, _) = listener.accept()?;
                hits_srv.fetch_add(1, AOrd::SeqCst);
                s.set_read_timeout(Some(Duration::from_secs(5)))?;
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf);
                s.write_all(answer.as_bytes())?;
            }
            // Connection 7: HalfOpen probe that client will cancel/drop mid-flight.
            let (mut s_stall, _) = listener.accept()?;
            hits_srv.fetch_add(1, AOrd::SeqCst);
            s_stall.set_read_timeout(Some(Duration::from_secs(5)))?;
            let mut buf = [0u8; 1024];
            let _ = s_stall.read(&mut buf);
            stalled_srv.store(true, AOrd::Release);
            // Connection 8: Recovery HalfOpen probe after cancellation.
            let (mut s_ok, _) = listener.accept()?;
            hits_srv.fetch_add(1, AOrd::SeqCst);
            s_ok.set_read_timeout(Some(Duration::from_secs(5)))?;
            let _ = s_ok.read(&mut buf);
            s_ok.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok")?;
            let _ = hold_rx.recv_timeout(Duration::from_secs(5));
            drop(s_stall);
            Ok(())
        });

        let url = format!("http://{addr}/test");
        crate::rt::block_on(async move {
            let client = Client::with_origin_policy(
                Roots::WebPki,
                None,
                MAX_ORIGINS,
                RetryBudgetConfig {
                    ratio: (0, 1),
                    reserve: 2,
                    capacity: 2,
                    window: Duration::ZERO,
                },
                CircuitBreakerConfig {
                    failure_threshold: 3,
                    half_open_probes: 1,
                    recovery_threshold: 1,
                    open_base: Duration::from_millis(60),
                    open_cap: Duration::from_millis(120),
                },
            )?;

            // 1. Shed request consumes reserve (2 retries) then stops when budget exhausted,
            //    without tripping the circuit breaker.
            let budget_refused_before = retry_budget_refused();
            let r_shed = client.get(&url).send().await?;
            anyhow::ensure!(r_shed.status() == 503);
            anyhow::ensure!(hits.load(AOrd::SeqCst) == 3, "1 fresh + 2 budgeted retries = 3 hits");
            anyhow::ensure!(retry_budget_refused() > budget_refused_before);
            anyhow::ensure!(
                matches!(client.origin_breaker_state(&url, Instant::now()), Some(BreakerState::Closed)),
                "503 x-kiln-shed must NEVER trip circuit breaker"
            );

            // 2. Three non-shed 503s trip the circuit breaker Open; 4th request fails fast locally.
            let trips_before = circuit_breaker_trips();
            let refused_before = circuit_breaker_refused();
            for _ in 0..3 {
                let r = client.get(&url).send().await?;
                anyhow::ensure!(r.status() == 503);
            }
            anyhow::ensure!(hits.load(AOrd::SeqCst) == 6);
            anyhow::ensure!(circuit_breaker_trips() > trips_before);
            anyhow::ensure!(matches!(
                client.origin_breaker_state(&url, Instant::now()),
                Some(BreakerState::Open { .. })
            ));
            let fast_fail = client.get(&url).send().await;
            anyhow::ensure!(fast_fail.is_err(), "open breaker must refuse request fast");
            anyhow::ensure!(circuit_breaker_refused() > refused_before);
            anyhow::ensure!(hits.load(AOrd::SeqCst) == 6, "fast-failed request must not hit server");

            // 3. Wait past open_cap so HalfOpen opens; start a probe and DROP/CANCEL it mid-flight!
            crate::rt::sleep(Duration::from_millis(150)).await;
            {
                let mut probe = Box::pin(client.get(&url).send());
                // Poll until the server accepted connection 7 and read the request.
                let cancelled = crate::rt::timeout(Duration::from_secs(2), async {
                    loop {
                        if stalled.load(AOrd::Acquire) {
                            return;
                        }
                        if futures::poll!(probe.as_mut()).is_ready() {
                            return;
                        }
                        crate::rt::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await;
                anyhow::ensure!(cancelled.is_ok(), "server did not accept HalfOpen probe");
                // Dropping `probe` here triggers `BreakerProbeGuard::drop` -> `cb.on_cancel()`.
            }

            // 4. Next request MUST be admitted as HalfOpen probe (not ProbeLimitReached) and close breaker!
            let recovered = client.get(&url).send().await?;
            anyhow::ensure!(recovered.status() == 200, "expected 200 OK after cancelled HalfOpen probe");
            anyhow::ensure!(client.origin_count() == 1);
            anyhow::ensure!(matches!(
                client.origin_breaker_state(&url, Instant::now()),
                Some(BreakerState::Closed)
            ));
            let _ = hold_tx.send(());
            Ok(())
        })?;
        server.join().map_err(|_| anyhow::anyhow!("server thread panicked"))??;
        Ok(())
    }
}

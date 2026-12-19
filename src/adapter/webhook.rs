//! HTTP webhook ingress adapter.
//!
//! The lowest-friction way to wire a sensor into the witness mesh: any device or script that can
//! make an HTTP `POST` becomes a witness source, with **no MQTT broker required**. A council or
//! hospital can register a sensor with a single `curl`:
//!
//! ```text
//! curl -X POST http://127.0.0.1:8800/sensors/garage/acoustic -d '{"confidence":0.8}'
//! ```
//!
//! The request *path* plays the role of the routing "topic"; the body is parsed exactly like the
//! generic MQTT sensor adapter (shared [`route_message`]). A tiny std-only HTTP/1.1 listener
//! ([`serve`]) accepts POST/PUT requests and forwards `(path, body)` into the adapter's channel;
//! the adapter drains and parses them in [`poll`](WebhookAdapter::poll), optionally inside the
//! seccomp sandbox. The listener is intentionally separate from the trusted read-only Event API,
//! so untrusted inbound bodies never touch that surface.
//!
//! Gated behind the `adapter-webhook` feature (which implies `adapter-mqtt-sensor` for the shared
//! routing types).

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::sync::mpsc::{channel, sync_channel, Receiver, Sender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::adapter::contract::{AdapterDescriptor, Claim, ClaimKind};
use crate::adapter::mqtt_sensor::{parse_messages, route_message, SensorMessage, SensorRoute};
use crate::adapter::{LockTolerant, SensorAdapter};
use crate::EventType;

/// Maximum accepted request body, in bytes. Webhook payloads are tiny status messages.
const MAX_BODY: usize = 64 * 1024;
/// Maximum bytes read for the request line or any single header line (anti-OOM).
const MAX_LINE: u64 = 1024;
/// Maximum total bytes across all header lines (anti-OOM).
const MAX_HEADER_BYTES: usize = 8 * 1024;
/// Per-connection read timeout so a slow/stuck client cannot tie up its handler forever.
const READ_TIMEOUT: Duration = Duration::from_secs(10);
/// Default size of the connection worker pool.
const DEFAULT_WORKERS: usize = 16;

/// A bidirectional stream a worker can serve over (plain `TcpStream` or a TLS session).
trait ReadWrite: Read + Write {}
impl<T: Read + Write> ReadWrite for T {}

/// Converts an accepted `TcpStream` into a served stream (identity for plaintext, a TLS handshake
/// wrapper when TLS is enabled). Run in the worker, not the accept loop, so handshakes don't block
/// `accept`.
/// Absolute wall-clock budget for one webhook connection, handshake through
/// response. The per-op `READ_TIMEOUT` alone let a sender that drips a byte
/// every few seconds hold a worker forever (sixteen such connections held
/// the whole pool); the budget ends the connection whatever it is doing.
const CONNECTION_BUDGET: Duration = Duration::from_secs(30);

type StreamWrap = Arc<
    dyn Fn(crate::api::DeadlineStream) -> std::io::Result<Box<dyn ReadWrite + Send>> + Send + Sync,
>;

/// Identity wrap: serve the TCP stream directly (no TLS).
fn plain_wrap() -> StreamWrap {
    Arc::new(|tcp| Ok(Box::new(tcp) as Box<dyn ReadWrite + Send>))
}

/// Authentication required of inbound webhook requests.
///
/// The webhook is the one untrusted, network-facing ingress, so on anything but loopback an
/// operator should require a secret. Both schemes are checked in constant time.
#[derive(Clone, Default)]
pub enum WebhookAuth {
    /// No authentication (suitable only for loopback / trusted-LAN deployments).
    #[default]
    None,
    /// Require `Authorization: Bearer <token>` matching this shared token.
    Bearer(String),
    /// Require `X-Signature: sha256=<hex>` HMAC of the request, keyed by `secret`.
    ///
    /// With `replay_window = None` the signature covers the body only (simplest scheme). The
    /// secret never crosses the wire, but the signature binds no time, no nonce and no route: a
    /// captured request verifies again at any later time, and on every route that shares the
    /// secret, where the route (not the body) picks the claim kind and zone. Anyone who can see
    /// one request can replay it, so `adapter_host` refuses this mode on a plain-HTTP non-loopback
    /// bind: there it needs TLS, or a replay window.
    ///
    /// With `replay_window = Some(w)` the request must also carry `X-Timestamp` (unix seconds,
    /// within `±w` of now) and a unique `X-Nonce`, and the signature covers
    /// `"<timestamp>.<nonce>.<path>.<body>"` (the path without its query string, which routing
    /// ignores too). That input has no length framing and the nonce is free text, so the same
    /// signed bytes can be split into another nonce, path and body under the same signature: the
    /// MAC alone does not pin the route. The listener therefore remembers the nonce and the MAC
    /// of every request it accepts, for as long as that request's timestamp can pass, and
    /// refuses a second use of either. A captured request is then refused as sent, sent to
    /// another route, and re-split (on its MAC), and after the window it fails on the timestamp.
    /// What it does not cover: that memory lives in this process, per listener, so a request
    /// whose timestamp still passes after a restart can be used once more after it (as sent or
    /// re-split), and one webhook adapter does not know what another has seen (give each its own
    /// secret); a party on the path who stops a signed request from arriving can deliver it
    /// re-split instead, onto another route on this listener whose path the signed bytes carry
    /// between two dots (`.<route>.`, for example inside a body field); and the timestamp is read
    /// on the wall clock while the memory ages on the monotonic one, so a backward step of the
    /// wall clock can let an aged-out request pass again.
    Hmac {
        secret: Vec<u8>,
        replay_window: Option<Duration>,
    },
}

/// A simple per-key token bucket: `capacity` burst, refilled at `refill_per_sec`.
#[derive(Clone, Copy)]
pub struct RateLimit {
    pub capacity: f64,
    pub refill_per_sec: f64,
}

/// Tuning for [`serve_with_options`] / [`serve_listener_with_options`].
#[derive(Clone, Default)]
pub struct WebhookOptions {
    /// Authentication scheme (default: none).
    pub auth: WebhookAuth,
    /// Optional per-path rate limit (default: unlimited).
    pub rate_limit: Option<RateLimit>,
    /// Worker pool size; `0` selects [`DEFAULT_WORKERS`].
    pub workers: usize,
}

/// Headers relevant to authentication, extracted from a request.
#[derive(Default)]
struct AuthHeaders {
    authorization: Option<String>,
    signature: Option<String>,
    timestamp: Option<String>,
    nonce: Option<String>,
}

/// Shared state for connection workers.
struct Shared {
    tx: Sender<SensorMessage>,
    auth: WebhookAuth,
    rate_limit: Option<RateLimit>,
    /// per-path token buckets: path -> (tokens, last_refill).
    buckets: Mutex<HashMap<String, (f64, Instant)>>,
    /// What the windowed HMAC has accepted, for replay rejection: each nonce and each MAC ->
    /// first-seen instant.
    seen: Mutex<HashMap<Seen, Instant>>,
}

/// What the windowed HMAC remembers of each request it accepts, so neither can be used twice
/// while that request's timestamp can still pass.
#[derive(PartialEq, Eq, Hash)]
enum Seen {
    /// The `X-Nonce`, trimmed as it was signed.
    Nonce(String),
    /// The MAC itself. The MAC input `"<timestamp>.<nonce>.<path>.<body>"` has no length framing
    /// and the nonce is free text, so the same signed bytes can be split into another nonce, path
    /// and body under the same `X-Signature`, and every such split carries this one MAC.
    Mac([u8; 32]),
}

impl Shared {
    /// Token-bucket admission for one request on `path`. Returns `true` if allowed.
    fn rate_ok(&self, path: &str) -> bool {
        let Some(rl) = self.rate_limit else {
            return true;
        };
        let now = Instant::now();
        let mut map = self.buckets.lock_tolerant();
        // Hard cap (docs/strategy/12, K6): paths are attacker-controlled, so
        // an unbounded per-path map is a memory leak on demand — the same
        // trap the API's RateLimiter already closes. A bucket idle for 60 s
        // has refilled to capacity anyway, so sweeping it loses nothing; if
        // rotation keeps everything fresh, evict the stalest bucket.
        const MAX_TRACKED_PATHS: usize = 1024;
        if !map.contains_key(path) && map.len() >= MAX_TRACKED_PATHS {
            map.retain(|_, (_, last)| {
                now.saturating_duration_since(*last) < Duration::from_secs(60)
            });
            while map.len() >= MAX_TRACKED_PATHS {
                let stalest = map
                    .iter()
                    .min_by_key(|(_, (_, last))| *last)
                    .map(|(path, _)| path.clone());
                match stalest {
                    Some(path) => map.remove(&path),
                    None => break,
                };
            }
        }
        let entry = map.entry(path.to_string()).or_insert((rl.capacity, now));
        let elapsed = now.saturating_duration_since(entry.1).as_secs_f64();
        entry.1 = now;
        entry.0 = (entry.0 + elapsed * rl.refill_per_sec).min(rl.capacity);
        if entry.0 >= 1.0 {
            entry.0 -= 1.0;
            true
        } else {
            false
        }
    }

    /// Verify the HMAC scheme for a request, including replay protection when configured.
    ///
    /// In the replay-protected mode the request `path` is signed with the body, and both the
    /// nonce and the MAC of every accepted request are remembered, so a signed request captured
    /// for one route is refused on that route and on any other, under any split of its signed
    /// bytes, while its timestamp can still pass ([`WebhookAuth::Hmac`] says what that leaves).
    fn verify_hmac(&self, h: &AuthHeaders, path: &str, body: &[u8]) -> bool {
        let WebhookAuth::Hmac {
            secret,
            replay_window,
        } = &self.auth
        else {
            return false;
        };
        let Some(provided) = h
            .signature
            .as_deref()
            .and_then(|s| s.trim().strip_prefix("sha256="))
            .map(str::trim)
        else {
            return false;
        };

        let Some(window) = replay_window else {
            // Body-only signature.
            let expected = hex::encode(hmac_sha256(secret, body));
            return ct_eq_str(provided, &expected);
        };

        // Replay-protected: require a fresh timestamp and an unused nonce, both bound into the MAC.
        let (Some(ts_raw), Some(nonce)) = (h.timestamp.as_deref(), h.nonce.as_deref()) else {
            return false;
        };
        let (ts_raw, nonce) = (ts_raw.trim(), nonce.trim());
        if nonce.is_empty() {
            return false;
        }
        let Ok(ts) = ts_raw.parse::<u64>() else {
            return false;
        };
        if now_epoch_s().abs_diff(ts) > window.as_secs() {
            return false;
        }

        // Sign "<timestamp>.<nonce>.<path>.<body>", binding the route with the body. The input
        // has no length framing, so these bytes alone do not fix the split: see `Seen::Mac`.
        let mut signed =
            Vec::with_capacity(ts_raw.len() + nonce.len() + path.len() + body.len() + 3);
        signed.extend_from_slice(ts_raw.as_bytes());
        signed.push(b'.');
        signed.extend_from_slice(nonce.as_bytes());
        signed.push(b'.');
        signed.extend_from_slice(path.as_bytes());
        signed.push(b'.');
        signed.extend_from_slice(body);
        let mac = hmac_sha256(secret, &signed);
        if !ct_eq_str(provided, &hex::encode(mac)) {
            return false;
        }

        // Signature is valid: reject if the nonce or the MAC was already seen while its timestamp
        // can still pass. Remembering the MAC refuses every re-split of signed bytes this
        // listener already accepted (a body that carried ".<other route>." moved onto that route
        // under a new-looking nonce; the tests hold that case). The check above compares whole
        // seconds, so one timestamp passes for 2*window + 1 s of real time, and its request is
        // first seen inside that span: remembering both for 2*window + 1 s outlasts each replay
        // the timestamp still admits (2*window alone let one through at the edge, and with window
        // 0 remembered nothing). The memory runs on the monotonic clock and lives in this process
        // only; `WebhookAuth::Hmac` says what that leaves.
        let keep = window
            .saturating_mul(2)
            .saturating_add(Duration::from_secs(1));
        let mut seen = self.seen.lock_tolerant();
        let now = Instant::now();
        seen.retain(|_, &mut t| now.saturating_duration_since(t) < keep);
        let (nonce, mac) = (Seen::Nonce(nonce.to_string()), Seen::Mac(mac));
        if seen.contains_key(&nonce) || seen.contains_key(&mac) {
            return false;
        }
        seen.insert(nonce, now);
        seen.insert(mac, now);
        true
    }
}

/// Current unix time in seconds (0 on clock error).
fn now_epoch_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Constant-time comparison of two equal-purpose strings (used for fixed-length hex digests).
fn ct_eq_str(a: &str, b: &str) -> bool {
    a.as_bytes().ct_eq(b.as_bytes()).into()
}

/// HMAC-SHA256 over `msg` keyed by `key` (RFC 2104), using the always-present `sha2` dependency.
fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut k = [0u8; BLOCK];
    if key.len() > BLOCK {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; BLOCK];
    let mut opad = [0x5cu8; BLOCK];
    for i in 0..BLOCK {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let inner = {
        let mut h = Sha256::new();
        h.update(ipad);
        h.update(msg);
        h.finalize()
    };
    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner);
    outer.finalize().into()
}

/// Stateless auth check for the schemes that don't need the body or shared state (None, Bearer).
/// HMAC is handled by [`Shared::verify_hmac`].
fn authorized(auth: &WebhookAuth, authorization: Option<&str>) -> bool {
    match auth {
        WebhookAuth::None => true,
        WebhookAuth::Bearer(expected) => {
            let token = authorization.and_then(|h| {
                let h = h.trim();
                h.strip_prefix("Bearer ")
                    .or_else(|| h.strip_prefix("bearer "))
            });
            match token {
                // Compare SHA-256 digests so the comparison is over fixed-length inputs and does
                // not leak the expected token's length via an early-out on a length mismatch.
                Some(t) => {
                    let got = Sha256::digest(t.trim().as_bytes());
                    let want = Sha256::digest(expected.as_bytes());
                    got.ct_eq(&want).into()
                }
                None => false,
            }
        }
        WebhookAuth::Hmac { .. } => false,
    }
}

static WEBHOOK_DESCRIPTOR: AdapterDescriptor = AdapterDescriptor {
    id: "webhook_adapter",
    allowed_claim_kinds: &[
        ClaimKind::LargeObjectBoundaryCrossing,
        ClaimKind::SmallObjectBoundaryCrossing,
        ClaimKind::AcousticImpulseInZone,
        ClaimKind::PresenceInRestrictedZone,
        ClaimKind::VehiclePresenceAfterHours,
        ClaimKind::ContactStateChange,
        ClaimKind::ObjectRemovedFromZone,
        ClaimKind::TamperDetected,
        ClaimKind::VehicleArrivalDeparture,
    ],
    allowed_event_types: &[
        EventType::BoundaryCrossingObjectLarge,
        EventType::BoundaryCrossingObjectSmall,
        EventType::AcousticImpulseInZone,
        EventType::PresenceInRestrictedZone,
        EventType::VehiclePresenceAfterHours,
        EventType::ContactStateChange,
        EventType::ObjectRemovedFromZone,
        EventType::TamperDetected,
        EventType::VehicleArrivalDeparture,
    ],
    requested_capabilities: &[],
};

/// HTTP webhook adapter. Construct with [`WebhookAdapter::new`], spawn [`serve`] with the returned
/// [`Sender`] on a background thread, and register the adapter with the host.
pub struct WebhookAdapter {
    rx: Receiver<SensorMessage>,
    routes: crate::adapter::mqtt_sensor::SharedRoutes,
    sandbox: bool,
}

impl WebhookAdapter {
    /// Build the adapter from a routing table (route `topic` is matched against the request path);
    /// returns the feeding [`Sender`].
    pub fn new(routes: Vec<SensorRoute>) -> (Self, Sender<SensorMessage>) {
        let (tx, rx) = channel();
        (
            Self {
                rx,
                routes: Arc::new(Mutex::new(routes)),
                sandbox: false,
            },
            tx,
        )
    }

    /// Opt in to running payload parsing inside the seccomp sandbox (requires the
    /// `adapter-sandbox` feature; no effect otherwise).
    pub fn with_sandbox(mut self, enabled: bool) -> Self {
        self.sandbox = enabled;
        self
    }

    /// Handle to the live routing table, for hot-reload by the host.
    pub fn routes_handle(&self) -> crate::adapter::mqtt_sensor::SharedRoutes {
        Arc::clone(&self.routes)
    }

    /// Pure transform: map one request `(path, body)` to at most one claim.
    pub fn message_to_claim(&self, path: &str, body: &[u8]) -> Option<Claim> {
        route_message(&self.routes.lock_tolerant(), path, body)
    }
}

impl SensorAdapter for WebhookAdapter {
    fn name(&self) -> &'static str {
        "webhook_adapter"
    }

    fn descriptor(&self) -> &'static AdapterDescriptor {
        &WEBHOOK_DESCRIPTOR
    }

    fn poll(&mut self) -> Result<Vec<Claim>> {
        let mut msgs = Vec::new();
        while let Ok(msg) = self.rx.try_recv() {
            msgs.push(msg);
        }
        if msgs.is_empty() {
            return Ok(Vec::new());
        }
        let routes = self.routes.lock_tolerant();
        parse_messages(&routes, &msgs, self.sandbox)
    }
}

/// Bind a TCP listener for the webhook (separate from [`serve_listener`] so callers/tests can
/// learn the bound address, e.g. when binding to port 0).
pub fn bind(addr: impl ToSocketAddrs) -> Result<TcpListener> {
    let listener = TcpListener::bind(addr)?;
    if let Ok(local) = listener.local_addr() {
        log::info!("webhook listener bound to {local}");
    }
    Ok(listener)
}

/// Run a blocking HTTP listener that forwards each `POST`/`PUT` request as `(path, body)` into
/// `tx`, with no authentication or rate limiting. Returns only on a fatal bind error.
pub fn serve(addr: impl ToSocketAddrs, tx: Sender<SensorMessage>) -> Result<()> {
    serve_with_options(addr, tx, WebhookOptions::default())
}

/// Like [`serve`], with authentication / rate-limit / worker-pool tuning.
pub fn serve_with_options(
    addr: impl ToSocketAddrs,
    tx: Sender<SensorMessage>,
    options: WebhookOptions,
) -> Result<()> {
    serve_listener_with_options(bind(addr)?, tx, options)
}

/// Serve an already-bound listener (see [`bind`]) with default options.
pub fn serve_listener(listener: TcpListener, tx: Sender<SensorMessage>) -> Result<()> {
    serve_listener_with_options(listener, tx, WebhookOptions::default())
}

/// Serve an already-bound listener with explicit [`WebhookOptions`].
///
/// Connections are dispatched to a fixed-size worker pool over a bounded queue, so a slow or
/// stuck client cannot block delivery of webhooks from other sensors (head-of-line blocking) and
/// a connection flood cannot spawn unbounded threads. When the queue is saturated the listener
/// fast-rejects with `503`. Per-connection reads are bounded (line/header/body limits + timeout),
/// and each request is authenticated and rate-limited per [`WebhookOptions`].
pub fn serve_listener_with_options(
    listener: TcpListener,
    tx: Sender<SensorMessage>,
    options: WebhookOptions,
) -> Result<()> {
    let shared = Arc::new(Shared {
        tx,
        auth: options.auth,
        rate_limit: options.rate_limit,
        buckets: Mutex::new(HashMap::new()),
        seen: Mutex::new(HashMap::new()),
    });
    run_pool(listener, shared, options.workers, plain_wrap())
}

/// Dispatch accepted connections to a fixed worker pool over a bounded queue. `wrap` adapts each
/// raw `TcpStream` into the served stream (plaintext or TLS).
fn run_pool(
    listener: TcpListener,
    shared: Arc<Shared>,
    workers: usize,
    wrap: StreamWrap,
) -> Result<()> {
    let workers = if workers == 0 {
        DEFAULT_WORKERS
    } else {
        workers
    };

    // Bounded hand-off queue: the accept loop is the producer, the pool are consumers.
    let (job_tx, job_rx) = sync_channel::<TcpStream>(workers.saturating_mul(2));
    let job_rx = Arc::new(Mutex::new(job_rx));
    for _ in 0..workers {
        let job_rx = Arc::clone(&job_rx);
        let shared = Arc::clone(&shared);
        let wrap = Arc::clone(&wrap);
        thread::spawn(move || loop {
            // Hold the lock only across recv; release before handling so peers can pick up work.
            let job = {
                let guard = job_rx.lock_tolerant();
                guard.recv()
            };
            let tcp = match job {
                Ok(tcp) => tcp,
                Err(_) => break, // listener dropped the sender
            };
            // Bound reads, writes, and the TLS handshake on the underlying socket so a client that
            // stalls mid-read or refuses to read the response cannot tie up a worker forever —
            // per operation AND for the connection as a whole (`DeadlineStream`).
            let tcp = crate::api::DeadlineStream::new(tcp, CONNECTION_BUDGET, READ_TIMEOUT);
            match wrap(tcp) {
                Ok(stream) => {
                    if let Err(e) = handle_connection(stream, &shared) {
                        log::debug!("webhook connection error: {e}");
                    }
                }
                Err(e) => log::debug!("webhook stream setup failed: {e}"),
            }
        });
    }

    for stream in listener.incoming() {
        match stream {
            Ok(s) => match job_tx.try_send(s) {
                Ok(()) => {}
                Err(TrySendError::Full(mut s)) => {
                    log::warn!("webhook overloaded; rejecting connection with 503");
                    let _ = write_response(&mut s, 503, "server busy");
                }
                Err(TrySendError::Disconnected(_)) => break,
            },
            Err(e) => log::warn!("webhook accept error: {e}"),
        }
    }
    Ok(())
}

fn handle_connection<S: Read + Write>(stream: S, shared: &Shared) -> Result<()> {
    let mut reader = BufReader::new(stream);

    // Request line: "METHOD SP PATH SP HTTP/1.1". Bounded read to prevent OOM from a client that
    // never sends a newline.
    let mut request_line = String::new();
    if reader
        .by_ref()
        .take(MAX_LINE)
        .read_line(&mut request_line)?
        == 0
    {
        return Ok(()); // client closed before sending anything
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let raw_path = parts.next().unwrap_or("/").to_string();

    // Headers. Match names case-insensitively but preserve values (tokens/signatures are
    // case-sensitive). Each line and the total header size are bounded.
    let mut content_length: usize = 0;
    let mut headers = AuthHeaders::default();
    let mut headers_read: usize = 0;
    loop {
        let mut line = String::new();
        let n = reader.by_ref().take(MAX_LINE).read_line(&mut line)?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        headers_read += n;
        if headers_read > MAX_HEADER_BYTES {
            return write_response(reader.get_mut(), 400, "headers too large");
        }
        if let Some((name, value)) = line.split_once(':') {
            let value = value.trim();
            match name.trim().to_ascii_lowercase().as_str() {
                "content-length" => content_length = value.parse().unwrap_or(0),
                "authorization" => headers.authorization = Some(value.to_string()),
                "x-signature" => headers.signature = Some(value.to_string()),
                "x-timestamp" => headers.timestamp = Some(value.to_string()),
                "x-nonce" => headers.nonce = Some(value.to_string()),
                _ => {}
            }
        }
    }

    if method != "POST" && method != "PUT" {
        return write_response(reader.get_mut(), 405, "method not allowed");
    }
    if content_length > MAX_BODY {
        return write_response(reader.get_mut(), 413, "payload too large");
    }

    // Bearer/None auth does not need the body, so reject before reading it: otherwise an
    // unauthenticated client could advertise a large body, drip it until READ_TIMEOUT, and tie up
    // a worker. HMAC must defer (it signs the body) and is checked after the read.
    let is_hmac = matches!(shared.auth, WebhookAuth::Hmac { .. });
    if !is_hmac && !authorized(&shared.auth, headers.authorization.as_deref()) {
        return write_response(reader.get_mut(), 401, "unauthorized");
    }

    let mut body = vec![0u8; content_length];
    reader.read_exact(&mut body)?;

    // Strip any query string so routing (and the replay-protected signature) keys on the bare path.
    let path = raw_path.split('?').next().unwrap_or(&raw_path).to_string();

    if is_hmac && !shared.verify_hmac(&headers, &path, &body) {
        return write_response(reader.get_mut(), 401, "unauthorized");
    }

    if !shared.rate_ok(&path) {
        return write_response(reader.get_mut(), 429, "too many requests");
    }

    // A full channel/dropped receiver is not fatal for the request.
    let _ = shared.tx.send((path, body));
    write_response(reader.get_mut(), 204, "")
}

/// Fuzz entry point (`fuzz/fuzz_targets/webhook_request.rs`): serve `bytes`
/// as one webhook connection — request line, headers, auth, body, routing —
/// exactly as a pool worker would, with the response discarded. Run twice:
/// with no authentication, where whatever is forwarded must respect the
/// listener's own bounds, and under replay-protected HMAC, where input that
/// carries no valid MAC must forward nothing.
///
/// Compiled only under `--cfg fuzzing` (cargo-fuzz sets it, nothing else
/// does), so `Shared` and `handle_connection` stay private in every shipped
/// build.
#[cfg(fuzzing)]
#[doc(hidden)]
pub fn fuzz_handle_connection(bytes: &[u8]) {
    /// One connection: reads yield the input, writes are swallowed.
    struct Peer<'a>(&'a [u8]);
    impl Read for Peer<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.0.read(buf)
        }
    }
    impl Write for Peer<'_> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let serve = |auth: WebhookAuth| -> Vec<SensorMessage> {
        let (tx, rx) = channel();
        let shared = Shared {
            tx,
            auth,
            rate_limit: None,
            buckets: Mutex::new(HashMap::new()),
            seen: Mutex::new(HashMap::new()),
        };
        let _ = handle_connection(Peer(bytes), &shared);
        drop(shared);
        rx.try_iter().collect()
    };

    for (path, body) in serve(WebhookAuth::None) {
        assert!(
            body.len() <= MAX_BODY,
            "forwarded a {}-byte body, past MAX_BODY",
            body.len()
        );
        assert!(
            !path.contains('?'),
            "forwarded a path with its query string"
        );
    }
    let forwarded = serve(WebhookAuth::Hmac {
        secret: b"fuzz-only-secret".to_vec(),
        replay_window: Some(Duration::from_secs(300)),
    });
    assert!(
        forwarded.is_empty(),
        "forwarded a request that carries no valid MAC"
    );
}

fn write_response<W: Write>(stream: &mut W, code: u16, body: &str) -> Result<()> {
    let reason = match code {
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        503 => "Service Unavailable",
        _ => "OK",
    };
    let response = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes())?;
    stream.flush()?;
    Ok(())
}

/// TLS support for the webhook listener (feature `adapter-webhook-tls`). Bearer tokens cross the
/// network in plaintext otherwise, so TLS is the natural complement to webhook authentication for
/// any non-loopback deployment.
#[cfg(feature = "adapter-webhook-tls")]
pub mod tls {
    use super::*;
    use std::fs::File;
    use std::io::BufReader as IoBufReader;
    use std::path::Path;
    use std::sync::Arc;

    use anyhow::Context;
    use rustls::pki_types::CertificateDer;
    use rustls::server::WebPkiClientVerifier;
    use rustls::{RootCertStore, ServerConfig};

    fn load_certs(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
        let mut rd = IoBufReader::new(
            File::open(path).with_context(|| format!("opening {}", path.display()))?,
        );
        let certs = rustls_pemfile::certs(&mut rd).collect::<std::result::Result<Vec<_>, _>>()?;
        if certs.is_empty() {
            anyhow::bail!("no certificates found in {}", path.display());
        }
        Ok(certs)
    }

    fn load_key(path: &Path) -> Result<rustls::pki_types::PrivateKeyDer<'static>> {
        let mut rd = IoBufReader::new(
            File::open(path).with_context(|| format!("opening TLS key {}", path.display()))?,
        );
        rustls_pemfile::private_key(&mut rd)?
            .ok_or_else(|| anyhow::anyhow!("no private key found in {}", path.display()))
    }

    /// Load a rustls [`ServerConfig`] from PEM cert-chain and private-key files (no client auth).
    pub fn load_server_config(cert_pem: &Path, key_pem: &Path) -> Result<Arc<ServerConfig>> {
        let config = ServerConfig::builder_with_provider(crate::transport::tls_crypto_provider())
            .with_safe_default_protocol_versions()
            .context("selecting TLS protocol versions")?
            .with_no_client_auth()
            .with_single_cert(load_certs(cert_pem)?, load_key(key_pem)?)
            .context("building TLS server config")?;
        Ok(Arc::new(config))
    }

    /// Load a mutual-TLS [`ServerConfig`]: clients must present a certificate chaining to one of the
    /// certs in `client_ca_pem`. This authenticates machine-to-machine senders by certificate, with
    /// no shared secret crossing the wire.
    pub fn load_server_config_mtls(
        cert_pem: &Path,
        key_pem: &Path,
        client_ca_pem: &Path,
    ) -> Result<Arc<ServerConfig>> {
        let mut roots = RootCertStore::empty();
        for ca in load_certs(client_ca_pem)? {
            roots
                .add(ca)
                .with_context(|| format!("adding client CA from {}", client_ca_pem.display()))?;
        }
        let provider = crate::transport::tls_crypto_provider();
        let verifier =
            WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider.clone())
                .build()
                .context("building client-certificate verifier")?;
        let config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .context("selecting TLS protocol versions")?
            .with_client_cert_verifier(verifier)
            .with_single_cert(load_certs(cert_pem)?, load_key(key_pem)?)
            .context("building mTLS server config")?;
        Ok(Arc::new(config))
    }

    /// Like [`serve_with_options`](super::serve_with_options) but over TLS.
    pub fn serve_tls(
        addr: impl ToSocketAddrs,
        tx: Sender<SensorMessage>,
        options: WebhookOptions,
        config: Arc<ServerConfig>,
    ) -> Result<()> {
        serve_listener_tls(super::bind(addr)?, tx, options, config)
    }

    /// Serve an already-bound listener over TLS. The handshake runs in the worker (not the accept
    /// loop) and is bounded by the per-connection read timeout.
    pub fn serve_listener_tls(
        listener: TcpListener,
        tx: Sender<SensorMessage>,
        options: WebhookOptions,
        config: Arc<ServerConfig>,
    ) -> Result<()> {
        let shared = Arc::new(Shared {
            tx,
            auth: options.auth,
            rate_limit: options.rate_limit,
            buckets: Mutex::new(HashMap::new()),
            seen: Mutex::new(HashMap::new()),
        });
        let wrap: StreamWrap = Arc::new(move |tcp: crate::api::DeadlineStream| {
            let conn = rustls::ServerConnection::new(Arc::clone(&config))
                .map_err(std::io::Error::other)?;
            Ok(Box::new(rustls::StreamOwned::new(conn, tcp)) as Box<dyn ReadWrite + Send>)
        });
        run_pool(listener, shared, options.workers, wrap)
    }
}

#[cfg(feature = "adapter-webhook-tls")]
pub use tls::{load_server_config, load_server_config_mtls, serve_listener_tls, serve_tls};

#[cfg(test)]
mod tests {
    use super::*;

    fn route() -> SensorRoute {
        SensorRoute::new(
            "/sensors/garage/acoustic",
            ClaimKind::AcousticImpulseInZone,
            "garage",
        )
    }

    #[test]
    fn post_body_maps_to_claim_by_path() {
        let (adapter, _tx) = WebhookAdapter::new(vec![route()]);
        let claim = adapter
            .message_to_claim("/sensors/garage/acoustic", br#"{"confidence":0.7}"#)
            .expect("claim");
        assert_eq!(claim.kind, ClaimKind::AcousticImpulseInZone);
        assert_eq!(claim.zone_label, "garage");
    }

    #[test]
    fn poll_drains_fed_requests() {
        let (mut adapter, tx) = WebhookAdapter::new(vec![route()]);
        tx.send((
            "/sensors/garage/acoustic".to_string(),
            br#"{"confidence":0.7}"#.to_vec(),
        ))
        .unwrap();
        let claims = adapter.poll().expect("poll");
        assert_eq!(claims.len(), 1);
        assert!(adapter.poll().expect("poll2").is_empty());
    }

    #[test]
    fn unrouted_path_yields_nothing() {
        let (adapter, _tx) = WebhookAdapter::new(vec![route()]);
        assert!(adapter.message_to_claim("/unknown", b"{}").is_none());
    }

    fn test_shared(auth: WebhookAuth, rate_limit: Option<RateLimit>) -> Shared {
        Shared {
            tx: channel().0,
            auth,
            rate_limit,
            buckets: Mutex::new(HashMap::new()),
            seen: Mutex::new(HashMap::new()),
        }
    }

    #[test]
    fn auth_none_allows_everything() {
        assert!(authorized(&WebhookAuth::None, None));
    }

    #[test]
    fn bearer_auth_requires_matching_token() {
        let auth = WebhookAuth::Bearer("s3cret".to_string());
        assert!(authorized(&auth, Some("Bearer s3cret")));
        assert!(authorized(&auth, Some("bearer s3cret"))); // case-insensitive scheme
        assert!(!authorized(&auth, Some("Bearer wrong")));
        assert!(!authorized(&auth, Some("s3cret"))); // missing scheme
        assert!(!authorized(&auth, None)); // missing header
    }

    #[test]
    fn hmac_auth_validates_body_signature() {
        let secret = b"shared-key".to_vec();
        let body = br#"{"confidence":0.8}"#;
        let sig = format!("sha256={}", hex::encode(hmac_sha256(&secret, body)));
        let shared = test_shared(
            WebhookAuth::Hmac {
                secret,
                replay_window: None,
            },
            None,
        );
        let headers = AuthHeaders {
            signature: Some(sig),
            ..Default::default()
        };
        // Body-only mode ignores the path argument (replayable and route-free; see
        // body_only_hmac_replays_at_any_time_and_on_any_route).
        assert!(shared.verify_hmac(&headers, "/p", body));
        // Tampered body invalidates the signature.
        assert!(!shared.verify_hmac(&headers, "/p", br#"{"confidence":0.9}"#));
        // Missing / malformed signature header.
        assert!(!shared.verify_hmac(&AuthHeaders::default(), "/p", body));
        assert!(!shared.verify_hmac(
            &AuthHeaders {
                signature: Some("deadbeef".to_string()),
                ..Default::default()
            },
            "/p",
            body
        ));
    }

    #[test]
    fn hmac_replay_protection() {
        let secret = b"shared-key".to_vec();
        let body = br#"{"confidence":0.8}"#;
        let window = Duration::from_secs(300);
        let shared = test_shared(
            WebhookAuth::Hmac {
                secret: secret.clone(),
                replay_window: Some(window),
            },
            None,
        );

        let now = now_epoch_s();
        let path = "/sensors/garage/acoustic";
        let signed = |ts: u64, nonce: &str, path: &str| {
            let mut m = Vec::new();
            m.extend_from_slice(ts.to_string().as_bytes());
            m.push(b'.');
            m.extend_from_slice(nonce.as_bytes());
            m.push(b'.');
            m.extend_from_slice(path.as_bytes());
            m.push(b'.');
            m.extend_from_slice(body);
            format!("sha256={}", hex::encode(hmac_sha256(&secret, &m)))
        };
        let headers = |ts: u64, nonce: &str, path: &str| AuthHeaders {
            signature: Some(signed(ts, nonce, path)),
            timestamp: Some(ts.to_string()),
            nonce: Some(nonce.to_string()),
            ..Default::default()
        };

        // Fresh, signed request with a unique nonce is accepted once.
        assert!(shared.verify_hmac(&headers(now, "nonce-1", path), path, body));
        // Replaying the exact same request (same nonce) is rejected.
        assert!(!shared.verify_hmac(&headers(now, "nonce-1", path), path, body));
        // A different nonce is accepted.
        assert!(shared.verify_hmac(&headers(now, "nonce-2", path), path, body));
        // Stale timestamp (outside the window) is rejected even with a fresh nonce.
        assert!(!shared.verify_hmac(&headers(now - 1000, "nonce-3", path), path, body));
        // A signature for one path replayed against a different path is rejected.
        assert!(!shared.verify_hmac(&headers(now, "nonce-x", path), "/other", body));
        // Missing timestamp/nonce is rejected.
        assert!(!shared.verify_hmac(
            &AuthHeaders {
                signature: Some(signed(now, "nonce-4", path)),
                ..Default::default()
            },
            path,
            body
        ));
        // Tampered body invalidates the signature.
        assert!(!shared.verify_hmac(
            &headers(now, "nonce-5", path),
            path,
            br#"{"confidence":0.9}"#
        ));
    }

    #[test]
    fn body_only_hmac_replays_at_any_time_and_on_any_route() {
        // The premise adapter_host's bind gate rests on (`webhook_bind_refusal`): a body-only
        // signature binds no time, no nonce and no route, so one captured request verifies again
        // and again, and on every route that shares the secret. If this mode ever binds the path
        // or a timestamp, this test fails and the gate's refusal of a plain-HTTP non-loopback
        // body-only HMAC is worth revisiting.
        let secret = b"shared-key".to_vec();
        let body = br#"{"confidence":0.8}"#;
        let captured = AuthHeaders {
            signature: Some(format!(
                "sha256={}",
                hex::encode(hmac_sha256(&secret, body))
            )),
            ..Default::default()
        };
        let shared = test_shared(
            WebhookAuth::Hmac {
                secret,
                replay_window: None,
            },
            None,
        );
        assert!(shared.verify_hmac(&captured, "/sensors/garage/acoustic", body));
        assert!(shared.verify_hmac(&captured, "/sensors/garage/acoustic", body));
        assert!(shared.verify_hmac(&captured, "/sensors/front/tamper", body));
    }

    #[test]
    fn hmac_nonce_is_remembered_while_its_timestamp_still_passes() {
        // The timestamp check compares whole seconds, so a timestamp passes for 2*window + 1 s of
        // real time. A nonce kept for only 2*window ages out while its request still passes; with
        // window 0 it was never kept at all, and a captured request replayed inside its second.
        let secret = b"shared-key".to_vec();
        let body = br#"{"confidence":0.8}"#;
        let path = "/sensors/garage/acoustic";
        let shared = test_shared(
            WebhookAuth::Hmac {
                secret: secret.clone(),
                replay_window: Some(Duration::ZERO),
            },
            None,
        );
        let headers = |ts: u64, nonce: &str| {
            let mut m = Vec::new();
            m.extend_from_slice(format!("{ts}.{nonce}.{path}.").as_bytes());
            m.extend_from_slice(body);
            AuthHeaders {
                signature: Some(format!("sha256={}", hex::encode(hmac_sha256(&secret, &m)))),
                timestamp: Some(ts.to_string()),
                nonce: Some(nonce.to_string()),
                ..Default::default()
            }
        };
        // Retry if the second turns over between reading the clock and verifying (the first
        // verify then refuses on the timestamp, which proves nothing either way).
        for attempt in 0..20 {
            let captured = headers(now_epoch_s(), &format!("nonce-{attempt}"));
            if !shared.verify_hmac(&captured, path, body) {
                continue;
            }
            assert!(
                !shared.verify_hmac(&captured, path, body),
                "a replay inside the second its timestamp passes must be refused"
            );
            return;
        }
        panic!("no attempt verified inside one wall-clock second");
    }

    #[test]
    fn windowed_hmac_refuses_a_re_split_of_signed_bytes_it_accepted() {
        // "<ts>.<nonce>.<path>.<body>" has no length framing and the nonce is free text, so a
        // signed body that carries ".<route>." splits again under the same X-Signature into a
        // new-looking nonce, that route and a suffix of the body. Remembering the accepted MAC
        // refuses every such split; remembering the nonce alone did not.
        let secret = b"shared-key".to_vec();
        let window = Duration::from_secs(300);
        let auth = WebhookAuth::Hmac {
            secret: secret.clone(),
            replay_window: Some(window),
        };
        let garage = "/sensors/garage/acoustic";
        let front = "/sensors/front/tamper";
        let ts = now_epoch_s().to_string();
        let sign = |nonce: &str, path: &str, body: &[u8]| {
            let mut m = format!("{ts}.{nonce}.{path}.").into_bytes();
            m.extend_from_slice(body);
            let sig = format!("sha256={}", hex::encode(hmac_sha256(&secret, &m)));
            (m, sig)
        };
        let headers = |sig: &str, nonce: &str| AuthHeaders {
            signature: Some(sig.to_string()),
            timestamp: Some(ts.clone()),
            nonce: Some(nonce.to_string()),
            ..Default::default()
        };
        // Split `signed` at the last ".<route>." (the one inside the body): the forged nonce is
        // what lies between it and the timestamp, the forged body what follows.
        let re_split = |signed: &[u8], route: &str| {
            let needle = format!(".{route}.").into_bytes();
            let at = signed[ts.len() + 1..]
                .windows(needle.len())
                .rposition(|w| w == needle.as_slice())
                .expect("the signed bytes carry the route between dots")
                + ts.len()
                + 1;
            let nonce = String::from_utf8(signed[ts.len() + 1..at].to_vec()).unwrap();
            let body = signed[at + needle.len()..].to_vec();
            // The forged request signs exactly the captured bytes.
            let mut again = format!("{ts}.{nonce}.{route}.").into_bytes();
            again.extend_from_slice(&body);
            assert_eq!(again, signed);
            (nonce, body)
        };

        for (row, route, body) in [
            (
                "to another route",
                front,
                &br#"{"confidence":0.8,"note":"see ../sensors/front/tamper.log"}"#[..],
            ),
            (
                "to the same route under a new nonce",
                garage,
                &br#"{"confidence":0.8,"note":"see ../sensors/garage/acoustic.log"}"#[..],
            ),
        ] {
            let nonce = "a1b2c3d4e5f60718";
            let (signed, sig) = sign(nonce, garage, body);
            let (forged_nonce, forged_body) = re_split(&signed, route);
            assert_ne!(forged_nonce, nonce, "{row}");

            let shared = test_shared(auth.clone(), None);
            assert!(
                shared.verify_hmac(&headers(&sig, nonce), garage, body),
                "{row}: the legit request verifies"
            );
            assert!(
                !shared.verify_hmac(&headers(&sig, &forged_nonce), route, &forged_body),
                "{row}: re-split accepted on {route}: nonce {forged_nonce:?}, body {:?}",
                String::from_utf8_lossy(&forged_body)
            );

            // What it leaves (WebhookAuth::Hmac says so): on a listener that has not seen the
            // signed bytes (a restart, or a party on the path that stopped the legit request),
            // the re-split verifies once, and then the request as sent is the replay.
            let fresh = test_shared(auth.clone(), None);
            assert!(
                fresh.verify_hmac(&headers(&sig, &forged_nonce), route, &forged_body),
                "{row}: the MAC alone does not pin the split"
            );
            assert!(
                !fresh.verify_hmac(&headers(&sig, nonce), garage, body),
                "{row}: the request as sent, after its re-split, is a replay"
            );
        }
    }

    #[cfg(feature = "adapter-webhook-tls")]
    #[test]
    fn tls_load_missing_files_errors() {
        use std::path::Path;
        // Fails closed when the cert/key are absent (never silently serves plaintext).
        assert!(super::tls::load_server_config(
            Path::new("/no/such.crt"),
            Path::new("/no/such.key")
        )
        .is_err());
        // mTLS likewise fails closed on a missing client CA.
        assert!(super::tls::load_server_config_mtls(
            Path::new("/no/such.crt"),
            Path::new("/no/such.key"),
            Path::new("/no/such.ca")
        )
        .is_err());
    }

    /// The TLS listener end to end: PEM files on disk, the two loaders, a real handshake. Until
    /// these the loaders had only the missing-file test above, so no test built a configuration,
    /// and none would have noticed one that cannot be built: rustls resolving its crypto provider
    /// from crate features panics once a dependency enables a second provider.
    #[cfg(feature = "adapter-webhook-tls")]
    mod tls_listener {
        use super::*;
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
        use std::net::SocketAddr;
        use std::path::{Path, PathBuf};

        type ClientIdentity = (CertificateDer<'static>, PrivateKeyDer<'static>);

        /// A self-signed identity for `localhost`, written as the PEM files the loaders read.
        /// Returns the two paths and the certificate PEM, which a client pins as its only root.
        fn listener_identity(dir: &Path) -> (PathBuf, PathBuf, Vec<u8>) {
            let rcgen::CertifiedKey { cert, signing_key } =
                rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
                    .expect("generate the listener's certificate");
            let (cert_path, key_path) = (dir.join("listener.crt"), dir.join("listener.key"));
            std::fs::write(&cert_path, cert.pem()).expect("write the certificate");
            std::fs::write(&key_path, signing_key.serialize_pem()).expect("write the key");
            (cert_path, key_path, cert.pem().into_bytes())
        }

        /// A sender CA (its certificate PEM, the listener's client-CA file) and one client
        /// identity that CA issued.
        fn sender_ca_and_identity() -> (String, ClientIdentity) {
            let mut ca_params =
                rcgen::CertificateParams::new(Vec::<String>::new()).expect("CA parameters");
            ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
            ca_params.key_usages = vec![rcgen::KeyUsagePurpose::KeyCertSign];
            let ca_key = rcgen::KeyPair::generate().expect("CA key");
            let ca_pem = ca_params
                .self_signed(&ca_key)
                .expect("CA certificate")
                .pem();
            let issuer = rcgen::Issuer::new(ca_params, ca_key);

            let mut params = rcgen::CertificateParams::new(vec!["sender".to_string()])
                .expect("sender parameters");
            params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ClientAuth];
            let key = rcgen::KeyPair::generate().expect("sender key");
            let cert = params.signed_by(&key, &issuer).expect("sender certificate");
            let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()));
            (ca_pem, (cert.der().clone(), key))
        }

        /// Serve `config` on a loopback port; what the listener forwards arrives on the receiver.
        fn serve(config: Arc<rustls::ServerConfig>) -> (SocketAddr, Receiver<SensorMessage>) {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            let addr = listener.local_addr().expect("local address");
            let (tx, rx) = channel();
            thread::spawn(move || {
                let _ = serve_listener_tls(listener, tx, WebhookOptions::default(), config);
            });
            (addr, rx)
        }

        /// POST one reading over TLS, trusting only the listener's own certificate and presenting
        /// `identity` when there is one. Returns whatever the listener answered, which is nothing
        /// when it refuses the handshake.
        fn post_over_tls(
            addr: SocketAddr,
            listener_cert_pem: &[u8],
            identity: Option<ClientIdentity>,
        ) -> String {
            let mut roots = rustls::RootCertStore::empty();
            for cert in rustls_pemfile::certs(&mut &listener_cert_pem[..]) {
                roots
                    .add(cert.expect("parse the listener's certificate"))
                    .expect("add root");
            }
            let builder = rustls::ClientConfig::builder_with_provider(
                crate::transport::tls_crypto_provider(),
            )
            .with_safe_default_protocol_versions()
            .expect("default protocol versions")
            .with_root_certificates(roots);
            let config = match identity {
                Some((cert, key)) => builder
                    .with_client_auth_cert(vec![cert], key)
                    .expect("client identity"),
                None => builder.with_no_client_auth(),
            };
            let name = ServerName::try_from("localhost").expect("server name");
            let conn = rustls::ClientConnection::new(Arc::new(config), name).expect("client");
            let tcp = TcpStream::connect(addr).expect("connect");
            tcp.set_read_timeout(Some(Duration::from_secs(10)))
                .expect("read timeout");
            let mut stream = rustls::StreamOwned::new(conn, tcp);
            // A listener that refuses the client's certificate closes during the handshake, so
            // the write can fail; what it answered, if anything, is read below either way.
            let body = br#"{"confidence":0.8}"#;
            let _ = write!(
                stream,
                "POST /sensors/garage HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n",
                body.len()
            )
            .and_then(|()| stream.write_all(body))
            .and_then(|()| stream.flush());
            let mut answer = Vec::new();
            let mut buf = [0u8; 2048];
            loop {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => answer.extend_from_slice(&buf[..n]),
                }
            }
            String::from_utf8_lossy(&answer).into_owned()
        }

        fn forwarded(rx: &Receiver<SensorMessage>) -> Option<SensorMessage> {
            rx.recv_timeout(Duration::from_secs(5)).ok()
        }

        #[test]
        fn listener_terminates_tls_and_forwards_the_post() {
            let dir = tempfile::tempdir().expect("tempdir");
            let (cert, key, cert_pem) = listener_identity(dir.path());
            let config = load_server_config(&cert, &key).expect("load the listener's identity");
            let (addr, rx) = serve(config);

            let answer = post_over_tls(addr, &cert_pem, None);
            assert!(answer.contains(" 204 "), "answer: {answer:?}");
            let (path, body) = forwarded(&rx).expect("the POST was forwarded");
            assert_eq!(path, "/sensors/garage");
            assert_eq!(body, br#"{"confidence":0.8}"#);

            // The same request in the clear gets no HTTP answer and forwards nothing: the
            // listener is a TLS endpoint, not a plaintext one that also speaks TLS.
            let mut plain = TcpStream::connect(addr).expect("connect");
            plain
                .set_read_timeout(Some(Duration::from_secs(10)))
                .expect("read timeout");
            let _ = plain.write_all(
                b"POST /sensors/garage HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n",
            );
            let mut answer = Vec::new();
            let _ = plain.read_to_end(&mut answer);
            let answer = String::from_utf8_lossy(&answer);
            assert!(
                !answer.contains("HTTP/1.1"),
                "plaintext was answered: {answer:?}"
            );
            assert!(
                rx.recv_timeout(Duration::from_millis(300)).is_err(),
                "a plaintext POST was forwarded"
            );
        }

        #[test]
        fn mtls_listener_admits_only_a_certificate_its_ca_issued() {
            let dir = tempfile::tempdir().expect("tempdir");
            let (cert, key, cert_pem) = listener_identity(dir.path());
            let (ca_pem, issued) = sender_ca_and_identity();
            let (_other_ca, stranger) = sender_ca_and_identity();
            let ca_path = dir.path().join("senders-ca.crt");
            std::fs::write(&ca_path, ca_pem).expect("write the client CA");
            let config =
                load_server_config_mtls(&cert, &key, &ca_path).expect("load the mTLS identity");
            let (addr, rx) = serve(config);

            let answer = post_over_tls(addr, &cert_pem, None);
            assert!(
                !answer.contains("HTTP/1.1"),
                "no certificate was answered: {answer:?}"
            );
            let answer = post_over_tls(addr, &cert_pem, Some(stranger));
            assert!(
                !answer.contains("HTTP/1.1"),
                "another CA's certificate: {answer:?}"
            );
            assert!(
                rx.recv_timeout(Duration::from_millis(300)).is_err(),
                "a sender without an issued certificate was forwarded"
            );

            let answer = post_over_tls(addr, &cert_pem, Some(issued));
            assert!(answer.contains(" 204 "), "answer: {answer:?}");
            let (path, _body) = forwarded(&rx).expect("the issued sender's POST was forwarded");
            assert_eq!(path, "/sensors/garage");
        }
    }

    #[test]
    fn rfc2104_hmac_test_vector() {
        // RFC 4231 test case 2: key="Jefe", data="what do ya want for nothing?".
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            hex::encode(mac),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn token_bucket_limits_then_refills() {
        let shared = test_shared(
            WebhookAuth::None,
            Some(RateLimit {
                capacity: 2.0,
                refill_per_sec: 1000.0,
            }),
        );
        // Burst capacity of 2 on a path, then throttled.
        assert!(shared.rate_ok("/a"));
        assert!(shared.rate_ok("/a"));
        assert!(!shared.rate_ok("/a"));
        // A different path has its own independent bucket.
        assert!(shared.rate_ok("/b"));
        // After enough wall-clock time, /a refills.
        std::thread::sleep(Duration::from_millis(5));
        assert!(shared.rate_ok("/a"));
    }
}

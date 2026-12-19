pub mod announce;
pub mod pairing;

use crate::fleet_peers::FleetRow;
use crate::storage_health::SharedStorageHealth;
use crate::verify_runner::VerifyReport;
use crate::{ApiCredential, ExportArtifact, ExportOptions, Kernel, KernelConfig, TimeBucket};
use anyhow::{anyhow, Result};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;
use subtle::ConstantTimeEq;

pub use pairing::PairingPaths;

const MAX_REQUEST_BYTES: usize = 8192;

/// A declared request body up to this size is read before any response is
/// written (`read_request`), so a refusal reaches the client as a response
/// instead of a connection reset. Larger declarations are never read; the
/// body-taking routes bound what they accept far below this
/// (`pairing::PAIR_REQUEST_MAX_BYTES`, `announce::SIGN_ANNOUNCE_MAX_BYTES`).
const REQUEST_BODY_DRAIN_MAX: usize = 64 * 1024;

/// Absolute wall-clock budget for one event-API connection: TLS handshake,
/// request read, handler, and response write together. Generous for the real
/// clients (the HA coordinator's poll and a `POST /verify` full pass finish in
/// seconds) while capping how long a hostile peer — dripping handshake or
/// request bytes, or draining a response one byte at a time — can hold the
/// single-threaded accept loop.
const API_CONNECTION_BUDGET: Duration = Duration::from_secs(30);

/// TLS material (PEM cert chain + private key) for the token-bearing HTTP
/// surfaces (event API, break-glass).
///
/// What configuring it *means* depends on the build:
/// - With the `api-tls` feature compiled in, the material is terminated
///   **in-process** by rustls — every accepted connection is served through a
///   TLS session, and a non-loopback bind becomes acceptable because the
///   capability token never crosses the network in cleartext.
/// - Without the feature, the break-glass server treats it as an *attestation*
///   that an external terminator fronts the socket (see
///   `break_glass::server::validate_exposure`), and the event API refuses it
///   outright at startup — material a build cannot terminate must not look
///   like protection.
///
/// Not `derive(Debug)`: the key bytes must never reach a log through a
/// formatted config, and clones (spawn hands one to the server thread) scrub
/// their PEM buffers on drop. rustls's parsed copy inside the running
/// `ServerConfig` is inherent to in-process termination; this keeps the raw
/// PEM from outliving its use anywhere else.
#[derive(Clone, Default, zeroize::Zeroize, zeroize::ZeroizeOnDrop)]
pub struct ApiTlsConfig {
    /// PEM-encoded certificate chain.
    pub cert_pem: Option<Vec<u8>>,
    /// PEM-encoded private key.
    pub key_pem: Option<Vec<u8>>,
}

impl std::fmt::Debug for ApiTlsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiTlsConfig")
            .field("cert_pem", &self.cert_pem.as_ref().map(|c| c.len()))
            .field("key_pem", &self.key_pem.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl ApiTlsConfig {
    /// Load TLS materials from file paths.
    pub fn load(cert_path: &Path, key_path: &Path) -> Result<Self> {
        let cert_pem = std::fs::read(cert_path).map_err(|e| {
            anyhow!(
                "failed to read API TLS cert '{}': {}",
                cert_path.display(),
                e
            )
        })?;
        let key_pem = std::fs::read(key_path)
            .map_err(|e| anyhow!("failed to read API TLS key '{}': {}", key_path.display(), e))?;
        Ok(Self {
            cert_pem: Some(cert_pem),
            key_pem: Some(key_pem),
        })
    }

    /// Load TLS materials from the `WITNESS_API_TLS_CERT` /
    /// `WITNESS_API_TLS_KEY` environment variables (paths to PEM files).
    /// Both-or-neither: a lone half is an error rather than a silent fall
    /// back to plaintext.
    pub fn from_env() -> Result<Self> {
        match (
            std::env::var_os(API_TLS_CERT_ENV),
            std::env::var_os(API_TLS_KEY_ENV),
        ) {
            (Some(cert), Some(key)) => Self::load(Path::new(&cert), Path::new(&key)),
            (None, None) => Ok(Self::default()),
            _ => Err(anyhow!(
                "{API_TLS_CERT_ENV} and {API_TLS_KEY_ENV} must be set together"
            )),
        }
    }

    pub fn is_configured(&self) -> bool {
        self.cert_pem.is_some() && self.key_pem.is_some()
    }
}

/// Environment variable naming a PEM certificate-chain file for the event API.
pub const API_TLS_CERT_ENV: &str = "WITNESS_API_TLS_CERT";
/// Environment variable naming a PEM private-key file for the event API.
pub const API_TLS_KEY_ENV: &str = "WITNESS_API_TLS_KEY";

/// A bidirectional stream a request can be served over (plain `TcpStream` or
/// an in-process TLS session).
pub(crate) trait ReadWrite: Read + Write {}
impl<T: Read + Write> ReadWrite for T {}

/// A `TcpStream` bounded by BOTH a per-operation inactivity timeout and an
/// absolute wall-clock budget for the whole connection.
///
/// A per-op `set_read_timeout` alone does not bound a connection: a peer that
/// drips one byte per interval resets the timer forever, monopolizing a
/// single-threaded accept loop (classic slowloris — and with in-process TLS
/// the handshake is one more drip-able phase). Every read/write here first
/// charges the remaining budget, so no connection — handshaking, sending a
/// request, or draining a response — outlives the budget, while the per-op
/// cap keeps the inactivity bound as tight as before.
pub(crate) struct DeadlineStream {
    tcp: TcpStream,
    deadline: std::time::Instant,
    per_op: Duration,
}

impl DeadlineStream {
    pub(crate) fn new(tcp: TcpStream, budget: Duration, per_op: Duration) -> Self {
        Self {
            tcp,
            deadline: std::time::Instant::now() + budget,
            per_op,
        }
    }

    /// Time allowed for the next socket operation: the smaller of the per-op
    /// cap and what is left of the connection budget. Errors once the budget
    /// is exhausted (`set_read_timeout` rejects zero, and a spent budget must
    /// fail rather than grant more time).
    fn op_timeout(&self) -> std::io::Result<Duration> {
        let remaining = self
            .deadline
            .saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "connection wall-clock budget exhausted",
            ));
        }
        Ok(remaining.min(self.per_op))
    }
}

impl Read for DeadlineStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let timeout = self.op_timeout()?;
        self.tcp.set_read_timeout(Some(timeout))?;
        self.tcp.read(buf)
    }
}

impl Write for DeadlineStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let timeout = self.op_timeout()?;
        self.tcp.set_write_timeout(Some(timeout))?;
        self.tcp.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.tcp.flush()
    }
}

/// Converts an accepted connection (already under its deadline) into a served
/// stream: identity for plaintext, a rustls session when `api-tls` is active.
/// The wrap only constructs the session — the TLS handshake itself runs lazily
/// on the first read/write, through the [`DeadlineStream`], so the handshake
/// is charged against the same per-op timeouts and wall-clock budget as the
/// request that follows it.
pub(crate) type StreamWrap =
    Arc<dyn Fn(DeadlineStream) -> std::io::Result<Box<dyn ReadWrite + Send>> + Send + Sync>;

/// Identity wrap: serve the deadline-bounded TCP stream directly (no TLS).
pub(crate) fn plain_wrap() -> StreamWrap {
    Arc::new(|stream| Ok(Box::new(stream) as Box<dyn ReadWrite + Send>))
}

/// In-process TLS for the token-bearing HTTP surfaces (feature `api-tls`).
/// The capability token crosses the network in plaintext otherwise, which is
/// why the exposure gates below only relax for TLS that is actually ACTIVE.
#[cfg(feature = "api-tls")]
pub(crate) mod tls {
    use super::{DeadlineStream, ReadWrite, StreamWrap};
    use anyhow::{anyhow, Context, Result};
    use rustls::ServerConfig;
    use std::sync::Arc;

    /// Build a rustls server config (no client auth) from in-memory PEM
    /// bytes — [`super::ApiTlsConfig`] holds material as bytes, not paths.
    pub(crate) fn server_config_from_pem(
        cert_pem: &[u8],
        key_pem: &[u8],
    ) -> Result<Arc<ServerConfig>> {
        let certs = rustls_pemfile::certs(&mut &cert_pem[..])
            .collect::<std::result::Result<Vec<_>, _>>()
            .context("parsing TLS certificate PEM")?;
        if certs.is_empty() {
            return Err(anyhow!("no certificates found in TLS cert PEM"));
        }
        let key = rustls_pemfile::private_key(&mut &key_pem[..])
            .context("parsing TLS key PEM")?
            .ok_or_else(|| anyhow!("no private key found in TLS key PEM"))?;
        let config = ServerConfig::builder_with_provider(crate::transport::tls_crypto_provider())
            .with_safe_default_protocol_versions()
            .context("selecting TLS protocol versions")?
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .context("building TLS server config")?;
        Ok(Arc::new(config))
    }

    /// A served TLS session that sends `close_notify` on drop, so strict
    /// clients see an orderly TLS closure instead of a bare TCP EOF after the
    /// response (every response carries Content-Length, so this is protocol
    /// hygiene, not data integrity). Best-effort: a failed flush on teardown
    /// is ignored — the response is already written.
    pub(crate) struct TlsStream(rustls::StreamOwned<rustls::ServerConnection, DeadlineStream>);

    impl std::io::Read for TlsStream {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.0.read(buf)
        }
    }

    impl std::io::Write for TlsStream {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.write(buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.0.flush()
        }
    }

    impl Drop for TlsStream {
        fn drop(&mut self) {
            self.0.conn.send_close_notify();
            let _ = self.0.conn.write_tls(&mut self.0.sock);
        }
    }

    /// Wrap every accepted connection in an in-process rustls session. The
    /// session reads and writes through the [`DeadlineStream`], so handshake
    /// bytes are charged against the connection's wall-clock budget.
    pub(crate) fn tls_wrap(config: Arc<ServerConfig>) -> StreamWrap {
        Arc::new(move |stream: DeadlineStream| {
            let conn = rustls::ServerConnection::new(Arc::clone(&config))
                .map_err(std::io::Error::other)?;
            Ok(Box::new(TlsStream(rustls::StreamOwned::new(conn, stream)))
                as Box<dyn ReadWrite + Send>)
        })
    }

    /// Resolve an [`super::ApiTlsConfig`] into a server config, or `None`
    /// when no material is configured. Mismatched halves are an error.
    pub(crate) fn resolve(cfg: &super::ApiTlsConfig) -> Result<Option<Arc<ServerConfig>>> {
        match (&cfg.cert_pem, &cfg.key_pem) {
            (Some(cert), Some(key)) => Ok(Some(server_config_from_pem(cert, key)?)),
            (None, None) => Ok(None),
            _ => Err(anyhow!("TLS cert and key must be configured together")),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ApiConfig {
    pub addr: String,
    pub export_options: ExportOptions,
    pub token_path: Option<PathBuf>,
    /// Allow plaintext HTTP without TLS. Logs a conformance alarm if true.
    pub allow_insecure: bool,
    /// Max requests per client IP per minute on every endpoint except
    /// `/health` (fixed window). Applies before token validation, so a
    /// stolen-or-not client cannot hammer `/events` or `POST /verify`
    /// (which walks the whole sealed log). 0 disables the limit.
    pub rate_limit_per_minute: u32,
    /// In-process TLS material for the event API socket. With the `api-tls`
    /// feature compiled in, a configured cert/key means every accepted
    /// connection is served through an in-process rustls session (and a
    /// non-loopback bind no longer needs the insecure override). Without the
    /// feature, configuring this is a startup error.
    pub tls: ApiTlsConfig,
    /// The fleet peer summary `event_mqtt_bridge --fleet-peers-path` writes
    /// (`crate::fleet_peers`). When set and `fleet_rollcall` is
    /// [`FleetRollcall::Full`], `/api/fleet` lists the Canaries the bridge
    /// has heard beside the kernel's own row; unset (the default), under
    /// the default `self` roll-call, or missing on disk, the document is
    /// the kernel alone. Read per request,
    /// never cached, so a bridge restart or a deleted file takes effect on
    /// the next poll.
    pub fleet_peers_path: Option<PathBuf>,
    /// The viewer credential file ([`ViewerTokenSet`]): long-lived bearer
    /// tokens, each good for exactly one read — `GET /api/sealed-log` — and
    /// nothing else. Minted by `witness_api mint-viewer-token`, stored as
    /// sha256 only, read per request like `fleet_peers_path` so a
    /// revocation takes effect on the next poll. Unset or missing on disk,
    /// the route stays exactly as it was: capability token only.
    pub viewer_token_path: Option<PathBuf>,
    /// The pairing files ([`pairing`]): the pairing-code file
    /// `POST /api/pair` redeems and the paired-bearer set it appends to,
    /// which every token-gated route then accepts beside the capability
    /// token. Unset, `/api/pair` answers its constant refusal and no paired
    /// bearer exists (the add-on, where Home Assistant reads the token file
    /// instead).
    pub pairing: Option<PairingPaths>,
    /// Whether `/api/fleet` lists the Canaries the bridge heard
    /// ([`FleetRollcall::Full`], the Witness Wall's roll-call) or only the
    /// kernel's own row ([`FleetRollcall::SelfOnly`], what a sidecar with a
    /// published port serves unless the owner opts in).
    pub fleet_rollcall: FleetRollcall,
}

/// What the open `/api/fleet` read discloses.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FleetRollcall {
    /// The kernel's row plus every peer the bridge heard — including the
    /// per-room wellbeing words (`presence`, `occupants`, `breathing`) a
    /// peer publishes on its unsigned `state` topic. Opt in for a Witness
    /// Wall on a trusted LAN; the route is unauthenticated.
    Full,
    /// The kernel's row alone (the default): nothing on `/api/fleet` that a
    /// broker client could forge about a room, and nothing about who is
    /// home for a LAN host without a token to read.
    #[default]
    SelfOnly,
}

impl FleetRollcall {
    /// Parse the `WITNESS_API_FLEET_ROLLCALL` / `api.fleet_rollcall` word.
    pub fn parse(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "full" => Ok(Self::Full),
            "self" => Ok(Self::SelfOnly),
            other => Err(anyhow!(
                "fleet rollcall must be `full` or `self`, got {other:?}"
            )),
        }
    }

    /// The word `/api/identity` reports.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::SelfOnly => "self",
        }
    }
}

/// Generous for legitimate clients — the HA coordinator polls every 30 s and
/// the panel is human-driven — while capping what a leaked capability token
/// is worth for resource exhaustion.
pub const DEFAULT_API_RATE_LIMIT_PER_MINUTE: u32 = 120;

impl Default for ApiConfig {
    fn default() -> Self {
        Self {
            addr: "127.0.0.1:8799".to_string(),
            export_options: ExportOptions::default(),
            token_path: None,
            allow_insecure: false,
            rate_limit_per_minute: DEFAULT_API_RATE_LIMIT_PER_MINUTE,
            tls: ApiTlsConfig::default(),
            fleet_peers_path: None,
            viewer_token_path: None,
            pairing: None,
            // `self`, the documented default and the one the binaries'
            // config resolves to: an embedder that sets only
            // `fleet_peers_path` must not start serving every peer's
            // presence words on the unauthenticated `/api/fleet`.
            fleet_rollcall: FleetRollcall::default(),
        }
    }
}

#[derive(Debug)]
pub struct ApiHandle {
    pub addr: SocketAddr,
    pub token: String,
    pub token_path: Option<PathBuf>,
    shutdown: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl ApiHandle {
    pub fn stop(mut self) -> Result<()> {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(join) = self.join.take() {
            join.join()
                .map_err(|_| anyhow!("api server thread panicked"))?;
        }
        Ok(())
    }
}

/// How long after its bucket ends a rotated-out capability token is still
/// accepted. A client that read the token file just before the 10-minute
/// boundary (the HA coordinator, the bridge) used to take one 401 — and one
/// strike toward the lockout — every rotation; 90 s covers a poll interval
/// plus the file re-read, and bounds the old token's whole life at 11.5
/// minutes. A constant, not a knob: anything older still strikes.
pub const CAPABILITY_TOKEN_GRACE_SECS: u64 = 90;

#[derive(Clone, Debug)]
pub struct CapabilityTokenManager {
    current_bucket: Option<TimeBucket>,
    token: [u8; 32],
    /// The token rotated out most recently and the bucket it was current
    /// for, honored until that bucket's end plus the grace. `None` until
    /// the first rotation.
    previous: Option<([u8; 32], TimeBucket)>,
}

impl CapabilityTokenManager {
    pub fn new(bucket: TimeBucket) -> Result<Self> {
        let mut token = [0u8; 32];
        rand::fill(&mut token[..]);
        Ok(Self {
            current_bucket: Some(bucket),
            token,
            previous: None,
        })
    }

    pub fn rotate_if_needed(&mut self, bucket: TimeBucket) -> Result<bool> {
        if self.current_bucket == Some(bucket) {
            return Ok(false);
        }
        let mut token = [0u8; 32];
        rand::fill(&mut token[..]);
        // Only a token that was current for a known bucket earns the grace.
        self.previous = self.current_bucket.map(|was| (self.token, was));
        self.current_bucket = Some(bucket);
        self.token = token;
        Ok(true)
    }

    pub fn token_hex(&self) -> String {
        hex::encode(self.token)
    }

    /// Accept `presented` when it is the token current for `bucket`, or the
    /// token rotated out last while `now_epoch_s` is still inside its
    /// bucket's end plus [`CAPABILITY_TOKEN_GRACE_SECS`]. Both compares run
    /// whenever a candidate exists; neither short-circuits on a byte.
    pub fn validate(&self, presented: &str, bucket: TimeBucket, now_epoch_s: u64) -> Result<()> {
        let presented = parse_hex32(presented)?;
        // SECURITY: Use constant-time comparison to prevent timing side-channel
        // attacks that could leak token bytes. The `!=` operator on byte arrays
        // short-circuits on the first differing byte, enabling byte-by-byte
        // extraction via response-time measurement.
        let current_bucket_ok = self.current_bucket == Some(bucket);
        let current_ok = presented.ct_eq(&self.token).unwrap_u8() == 1;
        let previous_ok = match &self.previous {
            Some((token, was)) => {
                let grace_end = was
                    .start_epoch_s
                    .saturating_add(u64::from(was.size_s))
                    .saturating_add(CAPABILITY_TOKEN_GRACE_SECS);
                presented.ct_eq(token).unwrap_u8() == 1 && now_epoch_s < grace_end
            }
            None => false,
        };
        if (current_bucket_ok && current_ok) || previous_ok {
            return Ok(());
        }
        if !current_bucket_ok {
            return Err(anyhow!("capability token expired"));
        }
        Err(anyhow!("capability token invalid"))
    }
}

// ---------------------------------------------------------------------------
// Viewer credential — a second, narrower credential class.
//
// The capability token above rotates every 10-minute bucket and lives in a
// file the HA integration re-reads; a television cannot read a file, so a
// pasted capability token dies within ten minutes. A viewer token is the
// credential the Witness Wall CAN hold: minted once by the operator, pasted
// into the TV with the kernel's current verifying key (a pairing receipt),
// and honored on exactly one route — `GET /api/sealed-log`, the
// non-queryable, size-capped, signed chain tail (Invariant VII bounds it).
// On any other path or method it is an auth failure like any bad token.
// At rest the kernel keeps only its sha256; the compare is constant-time;
// the file is read per request so `revoke-viewer-token` is immediate.
// ---------------------------------------------------------------------------

/// Schema version of the viewer-token file.
pub const VIEWER_TOKEN_FILE_VERSION: u32 = 1;
/// File name of the viewer credential set when only `token_path` is
/// configured: it sits beside the capability token, in the directory the
/// operator already treats as secret.
pub const VIEWER_TOKEN_FILE_NAME: &str = "viewer_tokens.json";
/// A handful of rows at most; the reader refuses anything larger than this
/// rather than parsing a planted file whole.
pub const VIEWER_TOKEN_MAX_FILE_BYTES: u64 = 64 * 1024;
/// Longest label kept for a viewer token (a room name, not a paragraph).
pub const VIEWER_TOKEN_LABEL_MAX_CHARS: usize = 64;
/// What the kernel calls itself in the fleet roll-call and on a receipt.
pub const KERNEL_NAME: &str = "witness-kernel";

/// One minted viewer credential, as stored: never the token itself.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewerTokenEntry {
    /// Short handle for `revoke-viewer-token`: the first 8 hex characters
    /// of `sha256`.
    pub id: String,
    /// Hex sha256 over the 32 raw token bytes — the only form kept at rest.
    pub sha256: String,
    /// The operator's label ("living room tv"), bounded and control-free.
    pub label: String,
    /// Epoch seconds when it was minted.
    pub minted: u64,
}

/// The viewer credential file (`viewer_tokens.json`, 0600):
/// `{"v":1,"tokens":[{"id","sha256","label","minted"}]}`.
#[derive(Clone, Debug, Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewerTokenSet {
    pub v: u32,
    pub tokens: Vec<ViewerTokenEntry>,
}

impl Default for ViewerTokenSet {
    /// The empty set, at the current schema version — what a missing file
    /// reads as.
    fn default() -> Self {
        Self {
            v: VIEWER_TOKEN_FILE_VERSION,
            tokens: Vec::new(),
        }
    }
}

/// What `mint-viewer-token` prints, once. The token is in it; the file on
/// disk holds only the hash, so this is the only copy that will ever exist.
#[derive(Clone, Debug, Serialize)]
pub struct ViewerReceipt {
    /// [`KERNEL_NAME`] — what the roll-call calls this source.
    pub kernel: &'static str,
    /// Where to reach the API, when the operator told the minter
    /// (`--base-url`); the kernel does not know its own LAN address.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// The bearer for `GET /api/sealed-log`, 64 hex.
    pub sealed_log_token: String,
    /// The CURRENT device verifying key, 64 hex — the same value
    /// `SealedLogDocument::verifying_key` serves, so the Wall pins at
    /// pairing what it will compare every walk against.
    pub verifying_key: String,
    /// The entry's `id`, for `revoke-viewer-token`.
    pub token_id: String,
}

/// One freshly minted bearer: the clear token (the only copy there will
/// ever be) and the entry the file now holds for it.
#[derive(Clone, Debug)]
pub struct MintedBearer {
    /// 64 hex — the bearer itself.
    pub token_hex: String,
    pub entry: ViewerTokenEntry,
}

impl ViewerTokenSet {
    /// Read the set at `path`. A missing file is an empty set (the route
    /// stays capability-only); a file past the size bound, malformed, or
    /// of another schema version is an error the caller decides on.
    pub fn load(path: &Path) -> Result<Self> {
        Self::load_kind(path, "viewer token")
    }

    /// [`Self::load`] naming the credential class in its errors — the
    /// paired-bearer file has the same schema and a different name.
    pub fn load_kind(path: &Path, kind: &str) -> Result<Self> {
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => {
                return Err(anyhow!(
                    "failed to open {kind} file {}: {err}",
                    path.display()
                ))
            }
        };
        let declared = file.metadata()?.len();
        if declared > VIEWER_TOKEN_MAX_FILE_BYTES {
            return Err(anyhow!(
                "{kind} file {} is {declared} bytes, past the {VIEWER_TOKEN_MAX_FILE_BYTES}-byte bound",
                path.display()
            ));
        }
        let mut bytes = Vec::new();
        file.take(VIEWER_TOKEN_MAX_FILE_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > VIEWER_TOKEN_MAX_FILE_BYTES {
            return Err(anyhow!(
                "{kind} file {} grew past the {VIEWER_TOKEN_MAX_FILE_BYTES}-byte bound",
                path.display()
            ));
        }
        let set: Self = serde_json::from_slice(&bytes)
            .map_err(|err| anyhow!("{kind} file {} is malformed: {err}", path.display()))?;
        if set.v != VIEWER_TOKEN_FILE_VERSION {
            return Err(anyhow!(
                "{kind} file {} is schema v{}, this kernel reads v{VIEWER_TOKEN_FILE_VERSION}",
                path.display(),
                set.v
            ));
        }
        Ok(set)
    }

    /// Mint one bearer into the file at `path` and return it in the clear,
    /// once. The shared half of [`Self::mint`] (viewer) and `POST /api/pair`
    /// (paired): 32 random bytes, sha256 at rest, id = the hash's first 8
    /// hex, label cleaned and required.
    pub fn append(path: &Path, label: &str, kind: &str) -> Result<MintedBearer> {
        let label = clean_viewer_label(label);
        if label.is_empty() {
            return Err(anyhow!("a {kind} needs a label"));
        }
        let mut set = Self::load_kind(path, kind)?;
        let mut token = [0u8; 32];
        rand::fill(&mut token[..]);
        let sha256 = hex::encode(viewer_token_digest(&token));
        let id = sha256[..8].to_string();
        let minted = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let entry = ViewerTokenEntry {
            id,
            sha256,
            label,
            minted,
        };
        set.tokens.push(entry.clone());
        set.save(path)?;
        Ok(MintedBearer {
            token_hex: hex::encode(token),
            entry,
        })
    }

    /// Write the set as a fresh 0600 regular file (atomic replace, never
    /// through a symlink — `write_restricted`'s contract).
    pub fn save(&self, path: &Path) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(self)?;
        crate::break_glass::backend::write_restricted(path, &[bytes.as_slice(), b"\n"].concat())
    }

    /// The entry a presented bearer matches, if any. The token's 32 bytes
    /// are hashed and every stored hash is compared in constant time; a
    /// presented value that is not 64 hex cannot be a viewer token and
    /// matches nothing (the caller then falls through to the capability
    /// token, which rejects it in its own constant-time compare).
    pub fn matches(&self, presented: &str) -> Option<&ViewerTokenEntry> {
        let raw = parse_hex32(presented).ok()?;
        let digest = viewer_token_digest(&raw);
        let mut hit: Option<&ViewerTokenEntry> = None;
        for entry in &self.tokens {
            let Ok(stored) = parse_hex32(&entry.sha256) else {
                continue;
            };
            // No early exit on a match: the walk is the same length for a
            // token that matches the first row and one that matches none.
            if digest.ct_eq(&stored).unwrap_u8() == 1 && hit.is_none() {
                hit = Some(entry);
            }
        }
        hit
    }

    /// Mint a new viewer token into the file at `path` and return the
    /// receipt — the ONE time the token exists in the clear. `verifying_key`
    /// is the kernel's current device key (hex), read by the caller from an
    /// opened `Kernel` so a retired seed cannot mint a receipt that pins the
    /// wrong key.
    pub fn mint(
        path: &Path,
        label: &str,
        verifying_key: String,
        base_url: Option<String>,
    ) -> Result<ViewerReceipt> {
        if clean_viewer_label(label).is_empty() {
            return Err(anyhow!(
                "a viewer token needs a label (which screen holds it, e.g. \"living room tv\")"
            ));
        }
        if hex::decode(&verifying_key).map(|k| k.len()) != Ok(32) {
            return Err(anyhow!("verifying_key must be 64 hex characters"));
        }
        let minted = Self::append(path, label, "viewer token")?;
        Ok(ViewerReceipt {
            kernel: KERNEL_NAME,
            base_url,
            sealed_log_token: minted.token_hex,
            verifying_key,
            token_id: minted.entry.id,
        })
    }

    /// Remove the entry with `id` from the file at `path`; the next request
    /// carrying that token is an auth failure. An unknown id is an error so
    /// a typo never reads as "revoked".
    pub fn revoke(path: &Path, id: &str) -> Result<ViewerTokenEntry> {
        Self::revoke_kind(path, id, "viewer token")
    }

    /// [`Self::revoke`] naming the credential class in its errors.
    pub fn revoke_kind(path: &Path, id: &str, kind: &str) -> Result<ViewerTokenEntry> {
        let mut set = Self::load_kind(path, kind)?;
        let index = set
            .tokens
            .iter()
            .position(|entry| entry.id == id)
            .ok_or_else(|| {
                anyhow!(
                    "no {kind} with id {id:?} in {} ({} minted)",
                    path.display(),
                    set.tokens.len()
                )
            })?;
        let removed = set.tokens.remove(index);
        set.save(path)?;
        Ok(removed)
    }
}

/// sha256 over a viewer token's 32 raw bytes — the only form kept at rest.
fn viewer_token_digest(raw: &[u8; 32]) -> [u8; 32] {
    <sha2::Sha256 as sha2::Digest>::digest(raw).into()
}

/// A label is a room name: trimmed, control characters dropped, bounded.
fn clean_viewer_label(label: &str) -> String {
    label
        .chars()
        .filter(|c| !c.is_control())
        .take(VIEWER_TOKEN_LABEL_MAX_CHARS)
        .collect::<String>()
        .trim()
        .to_string()
}

pub struct ApiServer {
    cfg: ApiConfig,
    kernel_cfg: KernelConfig,
    storage_health: Option<SharedStorageHealth>,
    last_verify: Option<VerifyReport>,
}

impl ApiServer {
    pub fn new(cfg: ApiConfig, kernel_cfg: KernelConfig) -> Self {
        Self {
            cfg,
            kernel_cfg,
            storage_health: None,
            last_verify: None,
        }
    }

    /// Seed the server's last verify report — the verdict `/api/identity`
    /// (`last_verify`), `/digest` and the `/api/fleet` self row (`chain`)
    /// report until a `POST /verify` replaces it. witnessd passes the
    /// report of its boot-time chain verification, so a freshly booted hub
    /// reports the verdict it already computed instead of "no verify has
    /// run". `None` (the default) leaves those fields absent until the
    /// first `POST /verify`.
    pub fn with_last_verify(mut self, report: Option<VerifyReport>) -> Self {
        self.last_verify = report;
        self
    }

    /// Attach a storage-health snapshot shared with the witnessd main loop.
    /// When attached, `GET /status` (token-gated) serves the latest report.
    pub fn with_storage_health(mut self, snapshot: SharedStorageHealth) -> Self {
        self.storage_health = Some(snapshot);
        self
    }

    pub fn spawn(self) -> Result<ApiHandle> {
        // Resolve in-process TLS up front so bad material fails startup, not
        // the first connection. `tls_config` is Some only when this BUILD can
        // actually terminate it — the exposure gate below keys off that, never
        // off configuration alone.
        #[cfg(feature = "api-tls")]
        let tls_config = tls::resolve(&self.cfg.tls)?;
        #[cfg(not(feature = "api-tls"))]
        let tls_config: Option<()> = match (&self.cfg.tls.cert_pem, &self.cfg.tls.key_pem) {
            (None, None) => None,
            // Material a build cannot terminate must not look like protection.
            (Some(_), Some(_)) => {
                return Err(anyhow!(
                    "API TLS cert/key configured, but this build has no in-process TLS \
                     (feature `api-tls` is not compiled in). Rebuild with --features api-tls, \
                     or remove the cert/key and keep the loopback bind behind a TLS reverse \
                     proxy or SSH tunnel."
                ))
            }
            // Same message an `api-tls` build gives for a lone half, so fixing
            // the config isn't chasing a different error per build.
            _ => return Err(anyhow!("TLS cert and key must be configured together")),
        };
        let tls_active = tls_config.is_some();

        // The kernel's own policy, not a firmware one: a Canary release image
        // still serves plain HTTP until FEATURE_HTTPS fits its slot, and no
        // firmware macro requires TLS. When in-process TLS is not active, the
        // honest remedies are: keep the default loopback bind and put a TLS
        // reverse proxy or SSH tunnel in front of it, provide cert/key to an
        // `api-tls` build, or accept plaintext exposure explicitly with
        // WITNESS_API_ALLOW_INSECURE=1.
        if !tls_active && !self.cfg.allow_insecure {
            log::warn!(
                "CONFORMANCE: event API serves plaintext HTTP (in-process TLS not \
                 active). Keep the bind \
                 loopback behind a TLS reverse proxy or SSH tunnel, configure \
                 cert/key on an `api-tls` build, or set \
                 WITNESS_API_ALLOW_INSECURE=1 to accept plaintext exposure."
            );
        }
        if tls_active {
            log::info!("event API terminating TLS in-process");
        }

        let configured_addr: SocketAddr = self.cfg.addr.parse()?;
        // Fail closed on off-host exposure: unless in-process TLS actually
        // wraps the accepted sockets, a non-loopback bind puts the bearer
        // capability token on the wire in cleartext, so it needs the explicit
        // operator override. Gated on TLS being ACTIVE (feature compiled in
        // AND material loaded), not on config being present. Mirrors the
        // break-glass server's validate_exposure; the loopback path (behind a
        // TLS reverse proxy or SSH tunnel) is the default.
        if !configured_addr.ip().is_loopback() && !tls_active && !self.cfg.allow_insecure {
            return Err(anyhow!(
                "refusing to bind non-loopback address '{configured_addr}': the event API \
                 capability token would cross the network in cleartext. Terminate TLS \
                 in-process (build with --features api-tls and configure cert/key), bind a \
                 loopback address behind a TLS reverse proxy or SSH tunnel, or set \
                 WITNESS_API_ALLOW_INSECURE=1 to accept plaintext exposure explicitly."
            ));
        }
        let listener = TcpListener::bind(configured_addr)?;
        let addr = listener.local_addr()?;
        if configured_addr.ip().is_loopback() && !addr.ip().is_loopback() {
            return Err(anyhow!(
                "api configured for loopback address '{}', but bound to non-loopback address '{}'",
                configured_addr,
                addr
            ));
        }
        listener.set_nonblocking(true)?;

        let bucket = TimeBucket::now_10min()?;
        let mut token_mgr = CapabilityTokenManager::new(bucket)?;
        let token = token_mgr.token_hex();
        if let Some(path) = &self.cfg.token_path {
            write_token_file(path, &token)?;
        }

        #[cfg(feature = "api-tls")]
        let wrap: StreamWrap = match tls_config {
            Some(config) => tls::tls_wrap(config),
            None => plain_wrap(),
        };
        #[cfg(not(feature = "api-tls"))]
        let wrap: StreamWrap = plain_wrap();

        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_thread = shutdown.clone();
        let token_path = self.cfg.token_path.clone();
        let join = std::thread::spawn(move || {
            if let Err(err) = run_api(listener, self, &mut token_mgr, shutdown_thread, wrap) {
                log::error!("event api stopped: {}", err);
            }
        });

        Ok(ApiHandle {
            addr,
            token,
            token_path,
            shutdown,
            join: Some(join),
        })
    }
}

/// Hard bound on tracked failing IPs — mirrors `RATE_MAX_TRACKED_IPS`.
const AUTH_MAX_TRACKED_IPS: usize = 4096;

/// Per-IP auth failure tracker with exponential backoff.
/// Aligned with firmware's DEFAULT_AUTH_LOCKOUT_BASE_SEC / DEFAULT_AUTH_LOCKOUT_CAP_SEC.
struct AuthFailureTracker {
    entries: HashMap<std::net::IpAddr, AuthFailureEntry>,
    base_lockout_ms: u64,
    cap_lockout_ms: u64,
    max_attempts: u32,
}

struct AuthFailureEntry {
    /// Failures since last lockout (or since start).
    failure_count: u32,
    /// Number of times this IP has been locked out (drives exponential backoff).
    lockout_count: u32,
    /// Epoch ms when lockout expires.
    locked_until_ms: u64,
}

impl AuthFailureTracker {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            base_lockout_ms: 2_000, // firmware: DEFAULT_AUTH_LOCKOUT_BASE_SEC = 2
            cap_lockout_ms: 300_000, // firmware: DEFAULT_AUTH_LOCKOUT_CAP_SEC = 300
            max_attempts: 5,        // firmware: DEFAULT_AUTH_MAX_ATTEMPTS = 5
        }
    }

    fn now_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
    }

    fn is_locked(&self, ip: &std::net::IpAddr) -> Option<u64> {
        if let Some(entry) = self.entries.get(ip) {
            let now = Self::now_ms();
            if entry.locked_until_ms > now {
                return Some((entry.locked_until_ms - now).div_ceil(1000));
            }
        }
        None
    }

    fn record_failure(&mut self, ip: std::net::IpAddr) {
        // Same hard cap the RateLimiter already has (docs/strategy/12, K6):
        // entries are added per distinct failing IP and previously removed
        // only on auth *success*, so a source cycling addresses grew this
        // map without bound. Sweep expired lockouts first; if rotation kept
        // everything live, evict the soonest-expiring entry — that client
        // merely restarts its failure count, which beats unbounded memory.
        if !self.entries.contains_key(&ip) && self.entries.len() >= AUTH_MAX_TRACKED_IPS {
            let now = Self::now_ms();
            self.entries.retain(|_, e| e.locked_until_ms > now);
            while self.entries.len() >= AUTH_MAX_TRACKED_IPS {
                let soonest = self
                    .entries
                    .iter()
                    .min_by_key(|(_, e)| e.locked_until_ms)
                    .map(|(ip, _)| *ip);
                match soonest {
                    Some(ip) => self.entries.remove(&ip),
                    None => break,
                };
            }
        }
        let entry = self.entries.entry(ip).or_insert(AuthFailureEntry {
            failure_count: 0,
            lockout_count: 0,
            locked_until_ms: 0,
        });
        entry.failure_count += 1;
        if entry.failure_count >= self.max_attempts {
            entry.lockout_count += 1;
            let lockout_ms = std::cmp::min(
                self.base_lockout_ms * 2u64.saturating_pow(entry.lockout_count.saturating_sub(1)),
                self.cap_lockout_ms,
            );
            entry.locked_until_ms = Self::now_ms() + lockout_ms;
            // Reset failure count so the next round requires max_attempts again
            entry.failure_count = 0;
        }
    }

    fn clear_on_success(&mut self, ip: &std::net::IpAddr) {
        self.entries.remove(ip);
    }
}

/// Per-IP fixed-window request limiter for everything except `/health`.
///
/// The auth-failure tracker above throttles clients that *fail* auth; this
/// caps how fast a client that *holds* the capability token can drive the
/// single-threaded API (each `/events` re-exports, `POST /verify` walks the
/// whole sealed log). A fixed one-minute window is deliberately simple: the
/// worst-case burst is 2× the configured rate at a window boundary.
struct RateLimiter {
    limit_per_minute: u32,
    windows: HashMap<std::net::IpAddr, RateWindow>,
}

struct RateWindow {
    window_start_ms: u64,
    count: u32,
}

const RATE_WINDOW_MS: u64 = 60_000;
/// Backstop against per-IP state growth from address-rotating clients.
const RATE_MAX_TRACKED_IPS: usize = 4096;

impl RateLimiter {
    fn new(limit_per_minute: u32) -> Self {
        Self {
            limit_per_minute,
            windows: HashMap::new(),
        }
    }

    /// Count one request. Returns `Some(retry_after_s)` when over the limit.
    fn check(&mut self, ip: std::net::IpAddr) -> Option<u64> {
        if self.limit_per_minute == 0 {
            return None;
        }
        let now = AuthFailureTracker::now_ms();
        if self.windows.len() >= RATE_MAX_TRACKED_IPS {
            self.windows
                .retain(|_, w| now.saturating_sub(w.window_start_ms) < RATE_WINDOW_MS);
            // Mass IP rotation can keep every tracked window active, so the
            // stale sweep alone doesn't bound the map. Evict the oldest
            // window to make the cap hard: the evicted client merely starts
            // a fresh count, which beats unbounded memory growth or turning
            // a full map into a lockout for new legitimate clients.
            while self.windows.len() >= RATE_MAX_TRACKED_IPS {
                let oldest = self
                    .windows
                    .iter()
                    .min_by_key(|(_, w)| w.window_start_ms)
                    .map(|(ip, _)| *ip);
                match oldest {
                    Some(ip) => self.windows.remove(&ip),
                    None => break,
                };
            }
        }
        let window = self.windows.entry(ip).or_insert(RateWindow {
            window_start_ms: now,
            count: 0,
        });
        if now.saturating_sub(window.window_start_ms) >= RATE_WINDOW_MS {
            window.window_start_ms = now;
            window.count = 0;
        }
        window.count = window.count.saturating_add(1);
        if window.count > self.limit_per_minute {
            let elapsed = now.saturating_sub(window.window_start_ms);
            Some((RATE_WINDOW_MS - elapsed).div_ceil(1000).max(1))
        } else {
            None
        }
    }
}

/// The server-side state one request handler sees: the open kernel, both
/// configs, the storage snapshot and the cached verify report. Bundled so
/// the auth gate and every route handler share one signature.
struct ServerState<'a> {
    kernel: &'a mut Kernel,
    cfg: &'a ApiConfig,
    kernel_cfg: &'a KernelConfig,
    storage_health: Option<&'a SharedStorageHealth>,
    /// Most recent verify outcome — `POST /verify`, or before the first
    /// one the report the server was seeded with
    /// ([`ApiServer::with_last_verify`], witnessd's boot verification) —
    /// surfaced in /digest, /api/identity and the /api/fleet self row so
    /// consumers get chain status without re-running verification on every
    /// request.
    last_verify: &'a mut Option<VerifyReport>,
}

fn run_api(
    listener: TcpListener,
    server: ApiServer,
    token_mgr: &mut CapabilityTokenManager,
    shutdown: Arc<AtomicBool>,
    wrap: StreamWrap,
) -> Result<()> {
    // `last_verify` starts as whatever the server was seeded with
    // (`ApiServer::with_last_verify`); `POST /verify` replaces it.
    let ApiServer {
        cfg,
        kernel_cfg,
        storage_health,
        mut last_verify,
    } = server;
    let mut kernel = Kernel::open(&kernel_cfg)?;
    let mut auth_tracker = AuthFailureTracker::new();
    let mut rate_limiter = RateLimiter::new(cfg.rate_limit_per_minute);
    loop {
        if shutdown.load(Ordering::SeqCst) {
            break;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                let state = ServerState {
                    kernel: &mut kernel,
                    cfg: &cfg,
                    kernel_cfg: &kernel_cfg,
                    storage_health: storage_health.as_ref(),
                    last_verify: &mut last_verify,
                };
                if let Err(err) = handle_connection(
                    stream,
                    &wrap,
                    state,
                    token_mgr,
                    &mut auth_tracker,
                    &mut rate_limiter,
                ) {
                    log::warn!("event api request rejected: {}", err);
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            Err(err) => match crate::accept_error_disposition(&err) {
                crate::AcceptErrorDisposition::Retry => continue,
                crate::AcceptErrorDisposition::BackOff => {
                    log::warn!("event api accept backing off: {}", err);
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
                crate::AcceptErrorDisposition::Fatal => return Err(err.into()),
            },
        }
    }
    Ok(())
}

fn now_epoch_s() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The 8-hex id a `DELETE /api/pair/<id>` names, when the path has that
/// exact shape (lowercase hex, as `hex::encode` spells every id).
fn pair_revoke_id(path: &str) -> Option<&str> {
    let id = path.strip_prefix("/api/pair/")?;
    let well_formed = id.len() == 8
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    well_formed.then_some(id)
}

/// The first `key=` value in `raw_path`'s query string, undecoded.
fn query_param<'a>(raw_path: &'a str, key: &str) -> Option<&'a str> {
    let query = raw_path.split('?').nth(1)?;
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == key).then_some(v)
    })
}

fn handle_connection(
    stream: TcpStream,
    wrap: &StreamWrap,
    mut state: ServerState<'_>,
    token_mgr: &mut CapabilityTokenManager,
    auth_tracker: &mut AuthFailureTracker,
    rate_limiter: &mut RateLimiter,
) -> Result<()> {
    // Addresses are taken on the TCP stream BEFORE any TLS wrap; every
    // subsequent socket operation (the lazy rustls handshake included) runs
    // through the DeadlineStream, which enforces a 2s per-op inactivity
    // timeout AND an absolute wall-clock budget for the whole connection.
    // The per-op timeout alone is not enough: a peer dripping bytes — or
    // draining a response one byte at a time — resets it forever and wedges
    // this single-threaded accept loop, /health included (docs/strategy/12,
    // K6; slowloris). The budget caps any one peer's hold on the loop.
    let peer = stream.peer_addr()?;
    let local = stream.local_addr()?;
    let stream = DeadlineStream::new(stream, API_CONNECTION_BUDGET, Duration::from_secs(2));
    let mut stream = wrap(stream)?;
    if local.ip().is_loopback() && !peer.ip().is_loopback() {
        write_json_response(&mut stream, 403, r#"{"error":"forbidden"}"#)?;
        return Ok(());
    }

    // Check auth lockout before reading the request: a locked address is
    // answered without the server spending a read on it.
    if let Some(retry_after) = auth_tracker.is_locked(&peer.ip()) {
        let body = format!(r#"{{"error":"auth_locked","retry_after":{}}}"#, retry_after);
        write_json_response(&mut stream, 429, &body)?;
        return Ok(());
    }

    // The request is read in full — headers, and a declared body up to
    // `REQUEST_BODY_DRAIN_MAX` — before any other answer is written: a
    // response written onto a socket that still holds unread request bytes
    // is lost to an RST when the socket closes, and the client sees
    // "connection reset" where it was sent a 400 or a 401. The read is
    // bounded by the same timeouts as everything else.
    let request = read_request(&mut stream)?;
    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/health") => {
            write_json_response(&mut stream, 200, r#"{"status":"ok"}"#)?;
            return Ok(());
        }
        // `/api/fleet` is the coarse, UNAUTHENTICATED fleet-presence contract
        // every networked Canary answers (tvos/discovery/DISCOVERY.md) — the
        // Witness Wall and the Flasher's post-flash discovery read it from a
        // browser on another origin, so it carries CORS and answers the
        // preflight. By default (`self`) it says nothing an observer on the
        // LAN could not already see (the kernel is up; its own chain verdict,
        // if one was computed); no event, zone, or key material — those stay
        // behind the token. `full` adds every peer's row, wellbeing words
        // included, and is the operator's opt-in for a Witness Wall.
        ("OPTIONS", "/api/fleet") => {
            let cors = fleet_cors_headers(request.headers.get("origin").map(String::as_str));
            let cors: Vec<(&str, &str)> = cors.iter().map(|(k, v)| (*k, v.as_str())).collect();
            write_response_with_headers(&mut stream, 204, "application/json", b"", &cors)?;
            return Ok(());
        }
        ("GET", "/api/fleet") => {}
        // `/status` (storage health) is token-gated like `/events`: storage
        // metrics are operational metadata and stay behind the capability
        // token (Invariant III posture — only `/health` liveness is open).
        // `/api/sealed-log` (the checkpoint-anchored chain tail for read-only
        // verifiers) and `/api/identity` (the kernel's id, key and chain
        // head) are token-gated the same way. The sealed log takes ONE
        // query parameter, the incremental cursor `from_seq` (a sequential
        // position, not a selector — Invariant VII stays intact); anything
        // else in a query string is ignored the way `/events` ignores one.
        ("GET", "/events")
        | ("GET", "/events/latest")
        | ("GET", "/digest")
        | ("GET", "/status")
        | ("GET", "/export/bundle")
        | ("GET", "/api/sealed-log")
        | ("GET", "/api/identity") => {}
        // POST /verify carries no body — verification has no parameters and
        // request parsing stays at the 8 KB header-only surface.
        ("POST", "/verify") => {
            if request
                .headers
                .get("content-length")
                .and_then(|v| v.parse::<usize>().ok())
                .is_some_and(|len| len > 0)
            {
                write_json_response(&mut stream, 400, r#"{"error":"body_not_allowed"}"#)?;
                return Ok(());
            }
        }
        // The two routes with a body. Each handler reads it itself, bounded
        // (`PAIR_REQUEST_MAX_BYTES`, `SIGN_ANNOUNCE_MAX_BYTES`), and
        // `/api/sign-announce` only after the token has been checked.
        ("POST", "/api/pair") | ("POST", "/api/sign-announce") => {}
        ("DELETE", path) if pair_revoke_id(path).is_some() => {}
        (_, "/health")
        | (_, "/events")
        | (_, "/events/latest")
        | (_, "/digest")
        | (_, "/verify")
        | (_, "/status")
        | (_, "/export/bundle")
        | (_, "/api/sealed-log")
        | (_, "/api/fleet")
        | (_, "/api/pair")
        | (_, "/api/identity")
        | (_, "/api/sign-announce") => {
            write_json_response(&mut stream, 405, r#"{"error":"method_not_allowed"}"#)?;
            return Ok(());
        }
        // Under `/api/pair/`: a DELETE naming something that is not an id
        // has nothing to revoke (404); any other method there is a 405.
        ("DELETE", path) if path.starts_with("/api/pair/") => {
            write_json_response(&mut stream, 404, r#"{"error":"not_found"}"#)?;
            return Ok(());
        }
        (_, path) if path.starts_with("/api/pair/") => {
            write_json_response(&mut stream, 405, r#"{"error":"method_not_allowed"}"#)?;
            return Ok(());
        }
        _ => {
            write_json_response(&mut stream, 404, r#"{"error":"not_found"}"#)?;
            return Ok(());
        }
    }

    // Rate limit everything past `/health`, before any token work — the
    // constant-time compare and the handlers below are all budgeted.
    if let Some(retry_after) = rate_limiter.check(peer.ip()) {
        let body = format!(
            r#"{{"error":"rate_limited","retry_after":{}}}"#,
            retry_after
        );
        write_json_response(&mut stream, 429, &body)?;
        return Ok(());
    }

    if request.path == "/api/fleet" {
        // The GET is rate-limited like every route past /health (the OPTIONS
        // preflight above is answered before the limiter: no I/O, a 204, and
        // a 429 there would block the GET it precedes), but no token: this
        // is the anyone-who-asks surface, and it is served before the token
        // machinery so an unauthenticated poll never counts as an auth
        // failure against the caller's address. Under `self` roll-call
        // (a sidecar whose port is published for pairing) the peers the
        // bridge heard stay off this open read: who is home is the owner's
        // to opt into, not a side effect of pairing.
        let peers = match (
            state.cfg.fleet_rollcall,
            state.cfg.fleet_peers_path.as_deref(),
        ) {
            (FleetRollcall::Full, Some(path)) => crate::fleet_peers::load_rows(path, now_epoch_s()),
            _ => Vec::new(),
        };
        let body = fleet_document(state.last_verify.as_ref().map(|r| r.chain_valid), &peers);
        let cors = fleet_cors_headers(request.headers.get("origin").map(String::as_str));
        let cors: Vec<(&str, &str)> = cors.iter().map(|(k, v)| (*k, v.as_str())).collect();
        write_response_with_headers(&mut stream, 200, "application/json", body.as_bytes(), &cors)?;
        return Ok(());
    }

    // `POST /api/pair` is the one unauthenticated write: it is what mints a
    // credential for a client that has none. Served after the lockout and
    // the limiter (every refusal below is a strike), before the token
    // machinery (a caller with no token is the expected caller here).
    if request.method == "POST" && request.path == "/api/pair" {
        return handle_pair(&mut stream, &request, &state, auth_tracker, peer.ip());
    }

    if request.has_query_token() {
        write_json_response(
            &mut stream,
            400,
            r#"{"error":"token_query_param_not_allowed"}"#,
        )?;
        return Ok(());
    }

    let token = match request.bearer_token() {
        Some(token) => token,
        None => {
            auth_tracker.record_failure(peer.ip());
            write_json_response(&mut stream, 401, r#"{"error":"missing_token"}"#)?;
            return Ok(());
        }
    };

    // Viewer credential (see `ViewerTokenSet`): checked before the
    // capability token so a viewer read never rotates or touches the
    // capability machinery. It opens exactly one door — GET /api/sealed-log,
    // served by the same writer as the capability path, so the bytes are
    // identical — and presented at any other door it is an auth failure
    // that counts toward the lockout like any bad token. The file is read
    // per request; a malformed one is logged and treated as empty (fail
    // closed: no viewer is admitted through a file the kernel cannot read).
    // A good viewer read does NOT clear the address's failure history: the
    // lockout guards the capability token too, and a holder of the narrower
    // credential must not be able to reset it by slipping a read between
    // every four capability-token guesses. Only a capability success clears.
    if let Some(viewer_path) = &state.cfg.viewer_token_path {
        let viewers = ViewerTokenSet::load(viewer_path).unwrap_or_else(|err| {
            log::warn!("viewer token file ignored: {err:#}");
            ViewerTokenSet::default()
        });
        if let Some(entry) = viewers.matches(&token) {
            if request.method == "GET" && request.path == "/api/sealed-log" {
                return serve_sealed_log(&mut stream, &request, state.kernel);
            }
            auth_tracker.record_failure(peer.ip());
            write_json_response(&mut stream, 401, r#"{"error":"invalid_token"}"#)?;
            return Err(anyhow!(
                "viewer token {} presented outside GET /api/sealed-log ({} {})",
                entry.id,
                request.method,
                request.path
            ));
        }
    }

    // Paired bearer (see `pairing`): the credential `POST /api/pair`
    // minted. Checked before the capability token so it never rotates or
    // touches that machinery, and admitted to every door the capability
    // token opens — the receipts and the revocation rule are what tell
    // the two apart. Read per request (a revocation lands on the next
    // poll); a file the kernel cannot read admits no one. A paired
    // success clears the address's failure history like a capability
    // success: it is a full credential, not the viewer's narrow one.
    if let Some(paths) = &state.cfg.pairing {
        let paired =
            ViewerTokenSet::load_kind(&paths.tokens_path, "paired token").unwrap_or_else(|err| {
                log::warn!("paired token file ignored: {err:#}");
                ViewerTokenSet::default()
            });
        if let Some(entry) = paired.matches(&token) {
            auth_tracker.clear_on_success(&peer.ip());
            let credential = ApiCredential::Paired {
                token_id: entry.id.clone(),
            };
            return serve_authenticated(&mut stream, &request, &mut state, credential);
        }
    }

    let now_bucket = TimeBucket::now_10min()?;
    if token_mgr.rotate_if_needed(now_bucket)? {
        if let Some(path) = &state.cfg.token_path {
            write_token_file(path, &token_mgr.token_hex())?;
        } else {
            // SECURITY: Never log the token value, even to stderr.
            // Token material in logs can be captured by log aggregators,
            // process monitors, or shell history. Require explicit file path.
            log::warn!(
                "event api capability token rotated but WITNESS_API_TOKEN_PATH not set; \
                 new token is NOT accessible — configure the path to persist tokens"
            );
        }
    }

    if let Err(err) = token_mgr.validate(&token, now_bucket, now_epoch_s()) {
        auth_tracker.record_failure(peer.ip());
        write_json_response(&mut stream, 401, r#"{"error":"invalid_token"}"#)?;
        return Err(err);
    }

    // Successful auth — clear any failure history for this IP
    auth_tracker.clear_on_success(&peer.ip());

    serve_authenticated(&mut stream, &request, &mut state, ApiCredential::Capability)
}

/// `POST /api/pair`: redeem a pairing code for a paired bearer.
///
/// Malformed input is a 400 and not a strike; every refusal of a code —
/// wrong, never issued, burned, expired, or pairing not configured at all —
/// is the SAME 401 body and a per-IP strike, so an unauthenticated caller
/// learns nothing about the pairing state from the answer. On success the
/// code file is already gone (consumed inside `redeem`) before the bearer
/// is minted, and the response is the one copy of the bearer. A success
/// does not clear the address's strikes: the credential just minted will,
/// on its first authenticated request.
fn handle_pair<S: Write>(
    stream: &mut S,
    request: &HttpRequest,
    state: &ServerState<'_>,
    auth_tracker: &mut AuthFailureTracker,
    ip: std::net::IpAddr,
) -> Result<()> {
    use pairing::{PairRequest, PairResponse, PairingCodeFile, Redeem};

    let body = match read_body(request, pairing::PAIR_REQUEST_MAX_BYTES) {
        Ok(body) => body,
        Err(refusal) => {
            write_json_response(stream, 400, refusal.error_body())?;
            return Ok(());
        }
    };
    let parsed: PairRequest = match serde_json::from_slice(&body) {
        Ok(parsed) => parsed,
        Err(_) => {
            write_json_response(stream, 400, r#"{"error":"bad_request"}"#)?;
            return Ok(());
        }
    };
    if !pairing::is_well_formed_code(&parsed.code) {
        write_json_response(stream, 400, r#"{"error":"bad_request"}"#)?;
        return Ok(());
    }
    let label = parsed
        .label
        .as_deref()
        .map(clean_viewer_label)
        .filter(|label| !label.is_empty())
        .unwrap_or_else(|| pairing::DEFAULT_PAIRED_LABEL.to_string());

    let refuse = |stream: &mut S, auth_tracker: &mut AuthFailureTracker| -> Result<()> {
        auth_tracker.record_failure(ip);
        write_json_response(stream, 401, r#"{"error":"invalid_pairing_code"}"#)
    };
    let Some(paths) = &state.cfg.pairing else {
        return refuse(stream, auth_tracker);
    };
    // The paired set is bounded (`pairing::PAIRED_TOKEN_LIMIT`): past the
    // file's read bound every paired client would be refused at once. A
    // full set refuses the ceremony BEFORE the code is consumed — and only
    // to a caller holding the right code, so the answer is no oracle — and
    // the log names the remedy. A set the kernel cannot read is left to
    // `append` below, which says why as a 500.
    let has_room = match ViewerTokenSet::load_kind(&paths.tokens_path, "paired token") {
        Ok(set) => set.tokens.len() < pairing::PAIRED_TOKEN_LIMIT,
        Err(_) => true,
    };
    let issued_for =
        match PairingCodeFile::redeem_if(&paths.code_path, &parsed.code, now_epoch_s(), has_room) {
            Ok(Redeem::Accepted { label }) => label,
            Ok(Redeem::Refused) => return refuse(stream, auth_tracker),
            Ok(Redeem::AtCapacity) => {
                log::warn!(
                    "pairing refused: {} paired tokens are already issued (the limit); the code \
                 is still valid — revoke one with `witness_api list-paired-tokens` and \
                 `witness_api revoke-paired-token <id>` (`docker exec securacv unpair <id>`), \
                 then enter the same code again",
                    pairing::PAIRED_TOKEN_LIMIT
                );
                write_json_response(stream, 403, r#"{"error":"paired_token_limit"}"#)?;
                return Ok(());
            }
            Err(err) => {
                // The code's bookkeeping could not be written; refusing without
                // counting the guess would make it free, and minting on top of
                // a file we cannot update would be worse. Say so and stop.
                log::error!("pairing refused: {err:#}");
                write_json_response(stream, 500, r#"{"error":"internal_error"}"#)?;
                return Ok(());
            }
        };
    let minted = match ViewerTokenSet::append(&paths.tokens_path, &label, "paired token") {
        Ok(minted) => minted,
        Err(err) => {
            log::error!(
                "pairing code consumed but no paired token could be written: {err:#}; \
                 issue a new code once {} is writable",
                paths.tokens_path.display()
            );
            write_json_response(stream, 500, r#"{"error":"internal_error"}"#)?;
            return Ok(());
        }
    };
    log::info!(
        "paired token {} issued for {:?} (pairing code issued for {:?})",
        minted.entry.id,
        label,
        issued_for
    );
    let response = PairResponse {
        token: minted.token_hex,
        token_id: minted.entry.id,
        device_id: crate::ha_device_id(&state.kernel_cfg.device_key_seed),
        verifying_key: hex::encode(state.kernel.device_verifying_key().to_bytes()),
        kernel_version: state.kernel_cfg.kernel_version.clone(),
    };
    let payload = serde_json::to_vec(&response)?;
    write_response(stream, 200, "application/json", &payload)
}

/// The sealed-log document, for whichever credential opened the route
/// (viewer, paired or capability): the ONE writer, so every credential
/// serves byte-identical bytes, with the `from_seq` cursor applied when the
/// query names one.
fn serve_sealed_log<S: Write>(
    stream: &mut S,
    request: &HttpRequest,
    kernel: &Kernel,
) -> Result<()> {
    let from_seq = match query_param(&request.raw_path, "from_seq") {
        None => None,
        Some(raw) => match raw.parse::<u64>() {
            Ok(seq) => Some(seq),
            Err(_) => {
                let body = serde_json::json!({
                    "error": "bad_request",
                    "detail": "from_seq must be a non-negative integer",
                });
                write_json_response(stream, 400, &body.to_string())?;
                return Ok(());
            }
        },
    };
    write_sealed_log_document(stream, kernel, from_seq)
}

/// Every route behind a full credential (capability token or paired
/// bearer), with the credential named so a receipt can record it.
fn serve_authenticated<S: Write>(
    stream: &mut S,
    request: &HttpRequest,
    state: &mut ServerState<'_>,
    credential: ApiCredential,
) -> Result<()> {
    let expected_ruleset_hash = state.kernel_cfg.ruleset_hash;

    if request.path == "/status" {
        let report = state
            .storage_health
            .and_then(|shared| shared.read().ok().and_then(|guard| guard.as_ref().cloned()));
        match report {
            Some(report) => {
                #[derive(serde::Serialize)]
                struct StatusResponse<'a> {
                    kernel_version: &'a str,
                    #[serde(flatten)]
                    report: crate::storage_health::StorageHealthReport,
                }
                let payload = serde_json::to_vec(&StatusResponse {
                    kernel_version: &state.kernel_cfg.kernel_version,
                    report,
                })?;
                write_response(stream, 200, "application/json", &payload)?;
            }
            // No snapshot yet (monitoring disabled, or first sample pending):
            // 404 lets clients distinguish "not available" from an error.
            None => write_json_response(stream, 404, r#"{"error":"not_available"}"#)?,
        }
        return Ok(());
    }

    if request.path == "/verify" {
        // Synchronous and read-only against the kernel's open connection.
        // The log holds coarse, deduplicated events, so a full pass is
        // cheap — but it does block this single-threaded API briefly.
        // Route through the kernel so a configured high-water-mark is checked
        // here too (mirrors witnessd's boot verify) — a rolled-back log fails
        // closed rather than reporting valid.
        let report = state.kernel.verify_sealed_log()?;
        *state.last_verify = Some(report.clone());
        let payload = serde_json::to_vec(&report)?;
        write_response(stream, 200, "application/json", &payload)?;
        return Ok(());
    }

    if request.path == "/api/identity" {
        let document = identity_document(state)?;
        let payload = serde_json::to_vec(&document)?;
        write_response(stream, 200, "application/json", &payload)?;
        return Ok(());
    }

    if request.path == "/api/sign-announce" {
        // The bridge's announce, signed by the key the bridge does not
        // hold. Only a body that names THIS kernel is signed, and the bytes
        // signed are the bytes received (see `announce`).
        let body = match read_body(request, announce::SIGN_ANNOUNCE_MAX_BYTES) {
            Ok(body) => body,
            Err(refusal) => {
                write_json_response(stream, 400, refusal.error_body())?;
                return Ok(());
            }
        };
        let own_device_id = crate::ha_device_id(&state.kernel_cfg.device_key_seed);
        let own_key = hex::encode(state.kernel.device_verifying_key().to_bytes());
        if let Err(refusal) = announce::check_announce_body(&body, &own_device_id, &own_key) {
            let body = serde_json::json!({"error": "bad_request", "detail": refusal.detail()});
            write_json_response(stream, 400, &body.to_string())?;
            return Ok(());
        }
        let sig = state.kernel.sign_announce(&body);
        let payload = serde_json::to_vec(&serde_json::json!({ "sig": sig }))?;
        write_response(stream, 200, "application/json", &payload)?;
        return Ok(());
    }

    if let Some(id) = pair_revoke_id(&request.path) {
        // Revocation: the capability token (local, rotating) may revoke any
        // paired bearer; a paired bearer may revoke ONLY itself — that is
        // what lets the integration clean up after its own removal without
        // letting one stolen bearer evict the others.
        let Some(paths) = &state.cfg.pairing else {
            write_json_response(stream, 404, r#"{"error":"not_found"}"#)?;
            return Ok(());
        };
        if let ApiCredential::Paired { token_id } = &credential {
            if token_id != id {
                write_json_response(stream, 403, r#"{"error":"forbidden"}"#)?;
                return Ok(());
            }
        }
        let set = ViewerTokenSet::load_kind(&paths.tokens_path, "paired token")?;
        if !set.tokens.iter().any(|entry| entry.id == id) {
            write_json_response(stream, 404, r#"{"error":"not_found"}"#)?;
            return Ok(());
        }
        let removed = ViewerTokenSet::revoke_kind(&paths.tokens_path, id, "paired token")?;
        log::info!(
            "paired token {} ({:?}) revoked over the API; the next request carrying it is refused",
            removed.id,
            removed.label
        );
        let payload = serde_json::to_vec(&serde_json::json!({ "revoked": id }))?;
        write_response(stream, 200, "application/json", &payload)?;
        return Ok(());
    }

    if request.path == "/export/bundle" {
        // One-click "download my events": the full signed ExportBundle
        // (artifact + chained receipt + verifying keys) so the file is
        // self-verifying offline. Optional window: ?last=24h or
        // ?start=<epoch_s>&end=<epoch_s>, aligned outward to bucket
        // boundaries. A disclosure act: the receipt names the credential
        // (`api` for the capability token, `paired` + `token_id` for a
        // paired bearer) and records the window.
        let window = match parse_window_query(&request.raw_path) {
            Ok(window) => window,
            Err(e) => {
                let body = serde_json::json!({"error": "bad_window", "detail": e.to_string()});
                write_json_response(stream, 400, &body.to_string())?;
                return Ok(());
            }
        };
        let bundle = state.kernel.export_events_bundle_for_api_with(
            expected_ruleset_hash,
            ExportOptions {
                window,
                ..state.cfg.export_options
            },
            credential,
        )?;
        let payload = serde_json::to_vec(&bundle)?;
        let filename = format!(
            "securacv-events-{}.json",
            TimeBucket::now_10min()?.start_epoch_s
        );
        write_download_response(stream, "application/json", &payload, &filename)?;
        return Ok(());
    }

    if request.path == "/api/sealed-log" {
        // The checkpoint-anchored sealed-log tail as a self-contained
        // document (verifying key + entries exactly as stored) for read-only
        // chain verifiers such as the Witness Wall's `tvos/witness-core` and
        // the Home Assistant integration's own walk. A rotation-crossing
        // tail is never served — the walk re-anchors at the newest rotation
        // record so a single-key verifier verifies everything it receives
        // (see Kernel::sealed_log_document).
        //
        // Deliberate, and different from `/export/bundle`: the payloads are
        // the STORED bytes, so nothing can be redacted from them — not even
        // `correlation_token`, which the export path's reshaped rows strip —
        // because any byte removed breaks the entry-hash walk that is this
        // endpoint's entire purpose. The capability token therefore reads
        // the chain as the chain, and redaction remains the export lane's
        // job. Receipt-less: a chain walk is a read, not a disclosure. The
        // one query parameter is the `from_seq` cursor; a viewer token
        // reaches the same writer (and only this writer) above.
        return serve_sealed_log(stream, request, state.kernel);
    }

    // The state reads: a projection of the sealed log that writes nothing
    // (`Kernel::view_events`). `/events` without a cursor is the bulk
    // artifact export, which stays receipted — it is the whole retained log
    // handed over in one piece.
    if request.path == "/events" {
        let since_bucket = match query_param(&request.raw_path, "since_bucket") {
            None => None,
            Some(raw) => match raw.parse::<u64>() {
                Ok(since) => Some(since),
                Err(_) => {
                    let body = serde_json::json!({
                        "error": "bad_request",
                        "detail": "since_bucket must be a non-negative integer (a bucket start)",
                    });
                    write_json_response(stream, 400, &body.to_string())?;
                    return Ok(());
                }
            },
        };
        let artifact = match since_bucket {
            Some(since) => state.kernel.view_events(
                expected_ruleset_hash,
                state.cfg.export_options,
                Some(since),
            )?,
            None => state.kernel.export_events_for_api_with(
                expected_ruleset_hash,
                state.cfg.export_options,
                credential,
            )?,
        };
        let payload = serde_json::to_vec(&artifact)?;
        write_response(stream, 200, "application/json", &payload)?;
        return Ok(());
    }

    let artifact =
        state
            .kernel
            .view_events(expected_ruleset_hash, state.cfg.export_options, None)?;

    if request.path == "/digest" {
        let digest = build_digest(
            &artifact,
            state.kernel_cfg.retention,
            state.last_verify.clone(),
        )?;
        let payload = serde_json::to_vec(&digest)?;
        write_response(stream, 200, "application/json", &payload)?;
        return Ok(());
    }

    if request.path == "/events/latest" {
        if let Some(event) = latest_event(&artifact) {
            let payload = serde_json::to_vec(event)?;
            write_response(stream, 200, "application/json", &payload)?;
        } else {
            write_json_response(stream, 404, r#"{"error":"no_events"}"#)?;
        }
        return Ok(());
    }

    // Every routed path is handled above; the route table admits nothing else.
    write_json_response(stream, 404, r#"{"error":"not_found"}"#)
}

/// `GET /api/identity`: who this kernel is, for a client that needs to pin
/// it (the integration's TOFU pin, the bridge's announce). Field order is
/// the wire order. Never the seed, a token, a token hash, a zone or an
/// event.
#[derive(Clone, Debug, Serialize, serde::Deserialize)]
pub struct IdentityDocument {
    pub v: u32,
    /// `pwk_<8 hex>` — [`crate::ha_device_id`] of the seed.
    pub device_id: String,
    /// The CURRENT device key, 64 hex — the same bytes
    /// `SealedLogDocument::verifying_key` serves.
    pub verifying_key: String,
    pub key_algorithm: String,
    pub kernel_version: String,
    pub ruleset_id: String,
    /// Rows in the sealed log (every record kind).
    pub chain_length: u64,
    /// Hex `entry_hash` of the newest row, or the all-zero genesis anchor.
    pub latest_hash: String,
    /// The kernel's own last `POST /verify` outcome — a self-report, never
    /// a verification a client may call its own. `null` until one has run.
    pub last_verify: Option<LastVerifySummary>,
    /// `full` | `self`: what `/api/fleet` discloses.
    pub fleet_rollcall: String,
    /// How many paired bearers are outstanding (0 when pairing is off).
    pub paired_tokens: u32,
}

/// The coarse summary of a kernel self-verify: `at` is a bucket start.
#[derive(Clone, Debug, Serialize, serde::Deserialize)]
pub struct LastVerifySummary {
    pub at: u64,
    pub bucket_size: u32,
    pub ok: bool,
    pub verdict: String,
    pub identity_verified: bool,
}

fn identity_document(state: &ServerState<'_>) -> Result<IdentityDocument> {
    let (chain_length, latest) = state.kernel.sealed_log_tail()?;
    let paired_tokens = match &state.cfg.pairing {
        Some(paths) => ViewerTokenSet::load_kind(&paths.tokens_path, "paired token")
            .map(|set| u32::try_from(set.tokens.len()).unwrap_or(u32::MAX))
            .unwrap_or_else(|err| {
                log::warn!("paired token file ignored: {err:#}");
                0
            }),
        None => 0,
    };
    Ok(IdentityDocument {
        v: 1,
        device_id: crate::ha_device_id(&state.kernel_cfg.device_key_seed),
        verifying_key: hex::encode(state.kernel.device_verifying_key().to_bytes()),
        key_algorithm: "ed25519".to_string(),
        kernel_version: state.kernel_cfg.kernel_version.clone(),
        ruleset_id: state.kernel_cfg.ruleset_id.clone(),
        chain_length,
        latest_hash: hex::encode(latest.unwrap_or([0u8; 32])),
        last_verify: state.last_verify.as_ref().map(|report| LastVerifySummary {
            at: report.verified_at_bucket_start,
            bucket_size: report.verified_at_bucket_size,
            ok: report.chain_valid,
            verdict: report.verdict.clone(),
            identity_verified: report.identity_verified,
        }),
        fleet_rollcall: state.cfg.fleet_rollcall.as_str().to_string(),
        paired_tokens,
    })
}

/// Rolling 24h digest of the privacy-preserving event log.
///
/// Built exclusively from the already-exported artifact (privacy-filtered,
/// bucket-coarsened by `export_events_for_api`), so it can never carry more
/// than the export path does. Time-of-day breakdown uses four 6-hour UTC
/// periods — strictly coarser than the 10-minute buckets it is derived from
/// (invariants §5 metadata minimization).
#[derive(Debug, Clone, Serialize)]
pub struct DigestPayload {
    pub total_events: u64,
    pub per_zone: BTreeMap<String, u64>,
    pub per_period: BTreeMap<String, u64>,
    pub event_types: BTreeMap<String, u64>,
    pub window_secs: u64,
    pub retention_days: u64,
    pub generated_at_bucket_start: u64,
    pub generated_at_bucket_size: u32,
    /// Most recent POST /verify outcome, if verification has run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_verify: Option<VerifyReport>,
}

const DIGEST_WINDOW_SECS: u64 = 24 * 60 * 60;

fn build_digest(
    artifact: &ExportArtifact,
    retention: Duration,
    last_verify: Option<VerifyReport>,
) -> Result<DigestPayload> {
    let now_bucket = TimeBucket::now_10min()?;
    let cutoff = now_bucket
        .start_epoch_s
        .saturating_sub(DIGEST_WINDOW_SECS.saturating_sub(u64::from(now_bucket.size_s)));

    let mut total_events = 0u64;
    let mut per_zone: BTreeMap<String, u64> = BTreeMap::new();
    let mut per_period: BTreeMap<String, u64> = BTreeMap::new();
    let mut event_types: BTreeMap<String, u64> = BTreeMap::new();

    for batch in &artifact.batches {
        for bucket in &batch.buckets {
            for event in &bucket.events {
                if event.time_bucket.start_epoch_s < cutoff {
                    continue;
                }
                total_events += 1;
                *per_zone.entry(event.zone_id.clone()).or_default() += 1;
                *per_period
                    .entry(period_of_day(event.time_bucket.start_epoch_s).to_string())
                    .or_default() += 1;
                *event_types
                    .entry(format!("{:?}", event.event_type))
                    .or_default() += 1;
            }
        }
    }

    Ok(DigestPayload {
        total_events,
        per_zone,
        per_period,
        event_types,
        window_secs: DIGEST_WINDOW_SECS,
        retention_days: retention.as_secs() / 86_400,
        generated_at_bucket_start: now_bucket.start_epoch_s,
        generated_at_bucket_size: now_bucket.size_s,
        last_verify,
    })
}

fn period_of_day(epoch_s: u64) -> &'static str {
    match (epoch_s % 86_400) / 3_600 {
        0..=5 => "night",
        6..=11 => "morning",
        12..=17 => "afternoon",
        _ => "evening",
    }
}

/// Read and parse one HTTP request (header section only). Generic over the
/// stream so it serves both plaintext and in-process-TLS connections; the
/// socket timeouts bounding this read are set in `handle_connection` before
/// any TLS wrap.
fn read_request<S: Read>(stream: &mut S) -> Result<HttpRequest> {
    let mut buf = [0u8; 1024];
    let mut data = Vec::new();
    let mut header_end: Option<usize> = None;
    loop {
        let n = stream.read(&mut buf)?;
        if n == 0 {
            break;
        }
        data.extend_from_slice(&buf[..n]);
        if data.len() > MAX_REQUEST_BYTES {
            return Err(anyhow!("request too large"));
        }
        if let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = Some(pos + 4);
            break;
        }
    }
    // Whatever arrived after the terminator belongs to the body.
    let (head, body_prefix) = match header_end {
        Some(end) => data.split_at(end),
        None => (data.as_slice(), &[][..]),
    };
    let mut body = body_prefix.to_vec();
    let text = String::from_utf8_lossy(head);
    let mut lines = text.split("\r\n");
    let request_line = lines.next().ok_or_else(|| anyhow!("empty request"))?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().ok_or_else(|| anyhow!("missing method"))?;
    let raw_path = parts.next().ok_or_else(|| anyhow!("missing path"))?;
    let mut headers = HashMap::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_lowercase(), v.trim().to_string());
        }
    }
    let path = raw_path.split('?').next().unwrap_or(raw_path).to_string();

    // Read a declared body up to the drain bound, whatever the route will
    // make of it (see `handle_connection`). A larger declared body is left
    // unread; the route refuses it on the declared length alone. A peer
    // that stops short of its declaration (or stalls into the per-op
    // timeout) leaves a short body, which `read_body` reports as truncated
    // — a 400, not a dropped connection.
    let declared = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    if declared <= REQUEST_BODY_DRAIN_MAX {
        body.truncate(declared);
        while body.len() < declared {
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let take = (declared - body.len()).min(n);
                    body.extend_from_slice(&buf[..take]);
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) =>
                {
                    break
                }
                Err(err) => return Err(err.into()),
            }
        }
    }

    Ok(HttpRequest {
        method: method.to_string(),
        path,
        headers,
        raw_path: raw_path.to_string(),
        body,
    })
}

/// Fuzz entry point (`fuzz/fuzz_targets/api_read_request.rs`): parse `bytes`
/// as one Event API request exactly as a connection's read would, then run
/// what reads the parsed request before any credential is checked — the two
/// token extractors and the body accessor. Asserts the parser's own bounds:
/// it never buffers a body past `REQUEST_BODY_DRAIN_MAX`, and a body a
/// route accepts is exactly its declared length.
///
/// Compiled only under `--cfg fuzzing` (cargo-fuzz sets it, nothing else
/// does — the `vault::format` precedent), so the shipped API surface does
/// not grow by a parser entry point.
#[cfg(fuzzing)]
#[doc(hidden)]
pub fn fuzz_read_request(bytes: &[u8]) {
    let mut stream = std::io::Cursor::new(bytes);
    let Ok(request) = read_request(&mut stream) else {
        return;
    };
    assert!(
        request.body.len() <= REQUEST_BODY_DRAIN_MAX,
        "read_request buffered {} body bytes, past the drain bound",
        request.body.len()
    );
    let _ = request.bearer_token();
    let _ = request.has_query_token();
    if let Ok(body) = read_body(&request, REQUEST_BODY_DRAIN_MAX) {
        let declared = request
            .headers
            .get("content-length")
            .and_then(|v| v.parse::<usize>().ok());
        assert_eq!(
            Some(body.len()),
            declared,
            "an accepted body is exactly its declared length"
        );
    }
}

/// Why a request body was not read: the 400 the route answers with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BodyRefusal {
    /// No usable `Content-Length` (absent, unparsable, or zero).
    Required,
    /// `Content-Length` past the route's bound.
    TooLarge,
    /// The peer closed before sending what it declared.
    Truncated,
}

impl BodyRefusal {
    fn error_body(self) -> &'static str {
        match self {
            Self::Required => r#"{"error":"body_required"}"#,
            Self::TooLarge => r#"{"error":"body_too_large"}"#,
            Self::Truncated => r#"{"error":"bad_request"}"#,
        }
    }
}

/// The request body a route accepts: exactly its declared `Content-Length`
/// bytes, which must be present, at most `max`, and fully received
/// (`read_request` reads a body up to the drain bound; a route's `max` is
/// far below it, so a body past `max` was refused on its declaration and
/// never allocated for).
fn read_body(request: &HttpRequest, max: usize) -> std::result::Result<Vec<u8>, BodyRefusal> {
    let declared = match request
        .headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
    {
        Some(len) if len > 0 => len,
        _ => return Err(BodyRefusal::Required),
    };
    if declared > max {
        return Err(BodyRefusal::TooLarge);
    }
    if request.body.len() < declared {
        return Err(BodyRefusal::Truncated);
    }
    Ok(request.body[..declared].to_vec())
}

/// The one writer for `GET /api/sealed-log`, whichever credential opened
/// it: the capability token, a paired bearer and a viewer token must serve
/// byte-identical documents, so no path may serialize on its own.
fn write_sealed_log_document<S: Write>(
    stream: &mut S,
    kernel: &Kernel,
    from_seq: Option<u64>,
) -> Result<()> {
    let doc = kernel.sealed_log_document_from(from_seq)?;
    let payload = serde_json::to_vec(&doc)?;
    write_response(stream, 200, "application/json", &payload)
}

fn write_json_response<S: Write>(stream: &mut S, status: u16, body: &str) -> Result<()> {
    write_response(stream, status, "application/json", body.as_bytes())
}

/// Parse the optional export window from `/export/bundle` query parameters:
/// `?last=24h` (trailing duration) or `?start=<epoch_s>&end=<epoch_s>`.
/// Bounds are aligned outward to bucket boundaries; the filename-safe
/// duration grammar is the same one `export_events --last` accepts.
fn parse_window_query(raw_path: &str) -> Result<Option<crate::ExportWindow>> {
    let query = match raw_path.split('?').nth(1) {
        Some(query) if !query.is_empty() => query,
        _ => return Ok(None),
    };
    let mut last: Option<&str> = None;
    let mut start: Option<&str> = None;
    let mut end: Option<&str> = None;
    for pair in query.split('&') {
        match pair.split_once('=') {
            Some(("last", value)) => last = Some(value),
            Some(("start", value)) => start = Some(value),
            Some(("end", value)) => end = Some(value),
            _ => return Err(anyhow!("unknown query parameter (expected last|start&end)")),
        }
    }
    match (last, start, end) {
        (Some(last), None, None) => Ok(Some(crate::ExportWindow::last(crate::parse_duration_s(
            last,
        )?)?)),
        (None, Some(start), Some(end)) => {
            let start: u64 = start.parse().map_err(|_| anyhow!("invalid start"))?;
            let end: u64 = end.parse().map_err(|_| anyhow!("invalid end"))?;
            Ok(Some(crate::ExportWindow::aligned(start, end)?))
        }
        (None, None, None) => Ok(None),
        _ => Err(anyhow!("use either ?last=<dur> or ?start=&end=, not both")),
    }
}

/// As [`write_response`] but marked as a browser download. `filename` is
/// produced internally (timestamp pattern) — never derived from request input.
fn write_download_response<S: Write>(
    stream: &mut S,
    content_type: &str,
    body: &[u8],
    filename: &str,
) -> Result<()> {
    let header = format!(
        "HTTP/1.1 200 OK\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {len}\r\n\
         Content-Disposition: attachment; filename=\"{filename}\"\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         X-Frame-Options: DENY\r\n\
         Referrer-Policy: no-referrer\r\n\
         Permissions-Policy: camera=(), microphone=(), geolocation=()\r\n\
         \r\n",
        content_type = content_type,
        len = body.len(),
        filename = filename
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(body)?;
    // Flush matters under TLS: buffered records must reach the socket before
    // the connection is dropped (no-op for a plain TcpStream).
    stream.flush()?;
    Ok(())
}

fn write_response<S: Write>(
    stream: &mut S,
    status: u16,
    content_type: &str,
    body: &[u8],
) -> Result<()> {
    write_response_with_headers(stream, status, content_type, body, &[])
}

/// Browser origins allowed to read `/api/fleet` cross-origin. The contract's
/// "CORS is the whole trick" (`tvos/discovery/DISCOVERY.md`) used to be a
/// wildcard, which let any page a household member happened to open read who
/// is home. The native readers — the Witness Wall on tvOS and the iPhone app,
/// both `URLSession` — send no `Origin` and need no CORS header, so this list
/// is only for the browser pages that genuinely render the fleet:
///
/// * `https://kmay89.github.io` — the in-browser Lab and flasher (the
///   `flasher.url` origin in `firmware/build_matrix.json`), whose post-flash
///   discovery and Witness Wall emulator read a hub;
/// * `https://securacv.com` — the public site's Witness Wall emulator, for a
///   kernel served over TLS with a trusted certificate (a plain-`http` kernel
///   is mixed content for it regardless of CORS);
/// * `http://localhost[:port]`, `http://127.0.0.1[:port]` and
///   `http://[::1][:port]` — a local checkout of either site
///   (`python3 -m http.server`, with or without `--bind ::1`), the "try it
///   in 30 seconds" path in the contract doc. Matched by
///   `fleet_origin_is_local` with an exact host, so `localhost.example` is
///   not local, and a numeric port that parses as one.
///
/// Every other `Origin` gets no `Access-Control-Allow-Origin` at all and the
/// browser refuses the read. No config surface carries origins today, so the
/// list is a constant rather than a new key nobody asked for; the response
/// always carries `Vary: Origin` because it differs by requester.
pub const FLEET_ALLOWED_ORIGINS: &[&str] = &["https://kmay89.github.io", "https://securacv.com"];

/// `http://localhost` / `http://127.0.0.1` / `http://[::1]`, with or without
/// a port. The IPv6 loopback arrives bracketed (`Origin: http://[::1]:8000`),
/// so the host is split off at the closing bracket, not the first colon.
fn fleet_origin_is_local(origin: &str) -> bool {
    let Some(host_port) = origin.strip_prefix("http://") else {
        return false;
    };
    let (host, port) = if let Some(bracketed) = host_port.strip_prefix('[') {
        let Some((host, rest)) = bracketed.split_once(']') else {
            return false;
        };
        match rest.strip_prefix(':') {
            Some(port) => (host, Some(port)),
            None if rest.is_empty() => (host, None),
            None => return false,
        }
    } else {
        match host_port.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (host_port, None),
        }
    };
    let host_ok = host.eq_ignore_ascii_case("localhost")
        || host == "127.0.0.1"
        || host == "::1"
        || host == "0:0:0:0:0:0:0:1";
    // Digits only (u16's parser would take a leading `+`), and a real port.
    let port_ok = port.is_none_or(|p| {
        !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u16>().is_ok()
    });
    host_ok && port_ok
}

/// Whether a request `Origin` may read `/api/fleet` from a browser. Scheme
/// and host are compared case-insensitively (browsers serialize them in
/// lowercase; a hand-written client may not).
pub fn fleet_origin_allowed(origin: &str) -> bool {
    let origin = origin.trim().to_ascii_lowercase();
    FLEET_ALLOWED_ORIGINS.contains(&origin.as_str()) || fleet_origin_is_local(&origin)
}

/// The CORS headers for one `/api/fleet` response (GET or the OPTIONS
/// preflight): `Vary: Origin` always; the allow-list's echo of the origin,
/// plus the methods and headers a preflight asks about, only for an allowed
/// one. No `Origin` (native clients, curl) means no CORS header is needed and
/// none is sent. Every other route stays same-origin-only on purpose: the
/// capability token must never be readable by a cross-origin script, so
/// nothing that requires it may be CORS-open.
fn fleet_cors_headers(origin: Option<&str>) -> Vec<(&'static str, String)> {
    let mut headers = vec![("Vary", "Origin".to_string())];
    if let Some(origin) = origin.filter(|o| fleet_origin_allowed(o)) {
        headers.push(("Access-Control-Allow-Origin", origin.trim().to_string()));
        headers.push(("Access-Control-Allow-Methods", "GET, OPTIONS".to_string()));
        headers.push(("Access-Control-Allow-Headers", "accept".to_string()));
    }
    headers
}

/// The `/api/fleet` body: the kernel reporting itself as one fleet member in
/// the shape `firmware/common/fleet_selfreport/fleet_selfreport.h` writes for
/// a Canary, followed by the peers the MQTT bridge has heard
/// (`crate::fleet_peers::fleet_rows`, already projected to the contract's
/// words). `self_chain_ok` is the kernel's LAST computed verdict (`POST
/// /verify`, or before the first one the boot verification witnessd seeds
/// the server with through [`ApiServer::with_last_verify`]) and the key is
/// omitted when none has run — a silent key is never a claim
/// (DISCOVERY.md). `verified_through` is
/// "now", exactly what firmware sends: it is the device's self-report, and the
/// Wall labels it as reported rather than as something the Wall measured.
fn fleet_document(self_chain_ok: Option<bool>, peers: &[FleetRow]) -> String {
    /// The document, typed so its bytes do not depend on `serde_json`'s map
    /// implementation: with `preserve_order` (which the `c2pa-export` feature
    /// pulls in) a `Map` keeps insertion order, without it keys sort — and
    /// the shared fleet vector pins these bytes exactly. Struct fields
    /// serialize in declaration order under either.
    #[derive(serde::Serialize)]
    struct FleetDocument<'a> {
        kernel: &'static str,
        verified_through: &'static str,
        devices: Vec<&'a FleetRow>,
    }
    let me = FleetRow {
        name: "Witness kernel".to_string(),
        online: true,
        chain: self_chain_ok.map(|ok| if ok { "ok" } else { "degraded" }.to_string()),
        product: Some(KERNEL_NAME.to_string()),
        presence: None,
        occupants: None,
        breathing: None,
    };
    let mut devices = Vec::with_capacity(1 + peers.len());
    devices.push(&me);
    devices.extend(peers.iter());
    let doc = FleetDocument {
        kernel: KERNEL_NAME,
        verified_through: "now",
        devices,
    };
    // Serializing a struct of strings, bools and a Vec cannot fail.
    serde_json::to_string(&doc).unwrap_or_else(|_| String::from("{}"))
}

fn write_response_with_headers<S: Write>(
    stream: &mut S,
    status: u16,
    content_type: &str,
    body: &[u8],
    extra_headers: &[(&str, &str)],
) -> Result<()> {
    let status_line = match status {
        200 => "HTTP/1.1 200 OK",
        204 => "HTTP/1.1 204 No Content",
        400 => "HTTP/1.1 400 Bad Request",
        401 => "HTTP/1.1 401 Unauthorized",
        403 => "HTTP/1.1 403 Forbidden",
        404 => "HTTP/1.1 404 Not Found",
        405 => "HTTP/1.1 405 Method Not Allowed",
        429 => "HTTP/1.1 429 Too Many Requests",
        _ => "HTTP/1.1 500 Internal Server Error",
    };
    // Security headers aligned with canary-vision/device-api/middleware/security-headers.js
    let header = format!(
        "{status_line}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {len}\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         X-Frame-Options: DENY\r\n\
         Referrer-Policy: no-referrer\r\n\
         Permissions-Policy: camera=(), microphone=(), geolocation=()\r\n\
         {extra}\r\n",
        status_line = status_line,
        content_type = content_type,
        len = body.len(),
        extra = extra_headers
            .iter()
            .map(|(name, value)| format!("{name}: {value}\r\n"))
            .collect::<String>()
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(body)?;
    // Flush matters under TLS: buffered records must reach the socket before
    // the connection is dropped (no-op for a plain TcpStream).
    stream.flush()?;
    Ok(())
}

#[derive(Debug)]
struct HttpRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    raw_path: String,
    /// The declared body, read up to `REQUEST_BODY_DRAIN_MAX` (possibly
    /// short of the declaration if the peer stopped early); see `read_body`.
    body: Vec<u8>,
}

impl HttpRequest {
    fn bearer_token(&self) -> Option<String> {
        if let Some(value) = self.headers.get("authorization") {
            let parts: Vec<&str> = value.split_whitespace().collect();
            if parts.len() == 2 && parts[0].eq_ignore_ascii_case("bearer") {
                return Some(parts[1].to_string());
            }
        }
        if let Some(value) = self.headers.get("x-witness-token") {
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
        None
    }

    fn has_query_token(&self) -> bool {
        if let Some(query) = self.raw_path.split('?').nth(1) {
            for pair in query.split('&') {
                if let Some((k, _)) = pair.split_once('=') {
                    if k == "token" {
                        return true;
                    }
                }
            }
        }
        false
    }
}

fn write_token_file(path: &Path, token: &str) -> Result<()> {
    // A fresh 0600 regular file on every rotation: `mode()` only applies when a
    // file is created, so a pre-existing lax-mode file would keep its mode, and
    // a planted symlink at the path must never receive the token.
    crate::break_glass::backend::write_restricted(path, format!("{token}\n").as_bytes())
}

fn parse_hex32(value: &str) -> Result<[u8; 32]> {
    let bytes = hex::decode(value)?;
    if bytes.len() != 32 {
        return Err(anyhow!("token must be 32 bytes"));
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Ok(out)
}

fn latest_event(artifact: &crate::ExportArtifact) -> Option<&crate::ExportEvent> {
    artifact
        .batches
        .iter()
        .flat_map(|batch| &batch.buckets)
        .flat_map(|bucket| &bucket.events)
        .last()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_limiter_map_is_hard_bounded_under_ip_rotation() {
        // Every request from a distinct IP inside one window: the stale sweep
        // frees nothing, so the oldest-entry eviction must hold the line.
        let mut limiter = RateLimiter::new(10);
        for i in 0..(RATE_MAX_TRACKED_IPS as u128 + 500) {
            let ip = std::net::IpAddr::V6(std::net::Ipv6Addr::from(0xfd00_0000_0000_0000_u128 + i));
            let _ = limiter.check(ip);
            assert!(
                limiter.windows.len() <= RATE_MAX_TRACKED_IPS,
                "tracked-IP map exceeded its cap at request {i}"
            );
        }
    }

    #[test]
    fn auth_failure_tracker_is_hard_bounded_under_ip_rotation() {
        // One failed auth from each of many distinct IPs. Entries were
        // previously removed only on auth success, so rotation grew the map
        // without bound; the cap must hold even though nothing ever succeeds.
        let mut tracker = AuthFailureTracker::new();
        for i in 0..(AUTH_MAX_TRACKED_IPS as u128 + 500) {
            let ip = std::net::IpAddr::V6(std::net::Ipv6Addr::from(0xfd00_0000_0000_1000_u128 + i));
            tracker.record_failure(ip);
            assert!(
                tracker.entries.len() <= AUTH_MAX_TRACKED_IPS,
                "auth-failure map exceeded its cap at request {i}"
            );
        }
    }

    // ---------------------------------------------------------------
    // GET /api/sealed-log — the checkpoint-anchored chain tail served
    // to read-only verifiers. The harness mirrors the crate's API
    // integration tests (tests/api_export_bundle.rs): a real Kernel on
    // a temp DB, a spawned ApiServer, raw HTTP over loopback.
    // ---------------------------------------------------------------

    use crate::crypto::signatures::{
        domain_separated_hash, SignatureKeys, DOMAIN_SEALED_LOG_ENTRY,
    };
    use crate::{
        CandidateEvent, EventType, InferenceBackend, Kernel, KernelConfig, ModuleDescriptor,
        SealedLogDocument, TimeBucket, ZonePolicy,
    };
    use anyhow::{anyhow, Result};
    use std::net::TcpStream;

    fn sealed_log_kernel_config(db_path: &std::path::Path) -> KernelConfig {
        KernelConfig {
            db_path: db_path.to_string_lossy().to_string(),
            ruleset_id: "ruleset:test".to_string(),
            ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
            kernel_version: "0.0.0-test".to_string(),
            retention: std::time::Duration::from_secs(60),
            device_key_seed: "devkey:test:a1b2c3d4e5f6a7b8c9d0".to_string(),
            zone_policy: ZonePolicy::default(),
        }
    }

    fn seal_event(kernel: &mut Kernel, cfg: &KernelConfig, zone: &str) -> Result<()> {
        seal_event_aged(kernel, cfg, zone, 0)
    }

    /// Seals an event whose SIGNED time bucket lies `age_s` seconds in the
    /// past: retention ages rows by the signed bucket, so a test that wants
    /// an expired row seals one, never rewrites the `created_at` column.
    fn seal_event_aged(
        kernel: &mut Kernel,
        cfg: &KernelConfig,
        zone: &str,
        age_s: u64,
    ) -> Result<()> {
        let desc = ModuleDescriptor {
            id: "test_module",
            allowed_event_types: &[EventType::BoundaryCrossingObjectLarge],
            requested_capabilities: &[],
            supported_backends: &[InferenceBackend::Stub],
        };
        let now = TimeBucket::now(600)?;
        let time_bucket = TimeBucket {
            start_epoch_s: now.start_epoch_s.saturating_sub(age_s) / 600 * 600,
            size_s: 600,
        };
        kernel.append_event_checked(
            &desc,
            CandidateEvent {
                event_type: EventType::BoundaryCrossingObjectLarge,
                time_bucket,
                zone_id: zone.to_string(),
                confidence: 0.5,
                correlation_token: None,
                attestation: None,
            },
            &cfg.kernel_version,
            &cfg.ruleset_id,
            cfg.ruleset_hash,
        )?;
        Ok(())
    }

    /// Append one correctly chained and signed row whose `payload_json` is
    /// the EXACT given string — spacing, key order, tabs and all — bypassing
    /// serde so the byte-verbatim serving contract is actually exercised.
    fn plant_verbatim_payload(kernel: &Kernel, cfg: &KernelConfig, payload: &str) -> Result<i64> {
        let signing_key = crate::signing_key_from_seed(&cfg.device_key_seed)?;
        let keys = SignatureKeys::new(&signing_key);
        let prev = kernel.last_event_hash_or_checkpoint_head()?;
        let entry_hash = crate::log::hash_entry(&prev, payload.as_bytes());
        let signatures = crate::log::sign_entry(&keys, &entry_hash, DOMAIN_SEALED_LOG_ENTRY)?;
        kernel.conn.execute(
            "INSERT INTO sealed_events(created_at, payload_json, prev_hash, entry_hash, signature) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![
                0i64,
                payload,
                prev.to_vec(),
                entry_hash.to_vec(),
                signatures.ed25519_signature,
            ],
        )?;
        Ok(kernel.conn.last_insert_rowid())
    }

    struct SealedLogTestApi {
        _dir: tempfile::TempDir,
        api_handle: Option<ApiHandle>,
    }

    impl SealedLogTestApi {
        /// Spawn the API server over a kernel DB prepared by `prepare`.
        fn spawn(prepare: impl FnOnce(&mut Kernel, &KernelConfig) -> Result<()>) -> Result<Self> {
            Self::spawn_with(prepare, |_, _| {})
        }

        /// Like [`Self::spawn`], with a hook to adjust the [`ApiConfig`]
        /// (handed the temp dir so a test can point paths inside it).
        fn spawn_with(
            prepare: impl FnOnce(&mut Kernel, &KernelConfig) -> Result<()>,
            configure: impl FnOnce(&mut ApiConfig, &std::path::Path),
        ) -> Result<Self> {
            Self::spawn_seeded(prepare, configure, false)
        }

        /// Like [`Self::spawn`], the way witnessd starts the API: the
        /// prepared log is verified first (`Kernel::verify_sealed_log`, the
        /// boot check) and the server is seeded with that report.
        fn spawn_boot_verified(
            prepare: impl FnOnce(&mut Kernel, &KernelConfig) -> Result<()>,
        ) -> Result<Self> {
            Self::spawn_seeded(prepare, |_, _| {}, true)
        }

        fn spawn_seeded(
            prepare: impl FnOnce(&mut Kernel, &KernelConfig) -> Result<()>,
            configure: impl FnOnce(&mut ApiConfig, &std::path::Path),
            boot_verify: bool,
        ) -> Result<Self> {
            let dir = tempfile::tempdir()?;
            let cfg = sealed_log_kernel_config(&dir.path().join("witness.db"));
            let mut kernel = Kernel::open(&cfg)?;
            prepare(&mut kernel, &cfg)?;
            let boot_report = if boot_verify {
                Some(kernel.verify_sealed_log()?)
            } else {
                None
            };
            drop(kernel);

            let mut api_config = ApiConfig {
                addr: "127.0.0.1:0".to_string(),
                ..ApiConfig::default()
            };
            configure(&mut api_config, dir.path());
            let api_handle = ApiServer::new(api_config, cfg)
                .with_last_verify(boot_report)
                .spawn()?;
            Ok(Self {
                _dir: dir,
                api_handle: Some(api_handle),
            })
        }

        fn handle(&self) -> &ApiHandle {
            self.api_handle
                .as_ref()
                .expect("test API handle should be initialized")
        }

        /// The temp dir the kernel DB (and any file `configure` pointed
        /// inside it) lives in.
        fn dir(&self) -> &std::path::Path {
            self._dir.path()
        }

        fn request(&self, method: &str, path: &str, with_token: bool) -> Result<(String, String)> {
            self.request_with_headers(method, path, with_token, "")
        }

        /// `extra` is raw header lines, each `\r\n`-terminated (e.g. an
        /// `Origin:` a browser would add).
        fn request_with_headers(
            &self,
            method: &str,
            path: &str,
            with_token: bool,
            extra: &str,
        ) -> Result<(String, String)> {
            let mut stream = TcpStream::connect(self.handle().addr)?;
            let token_header = if with_token {
                format!("X-Witness-Token: {}\r\n", self.handle().token)
            } else {
                String::new()
            };
            let request =
                format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\n{token_header}{extra}\r\n");
            stream.write_all(request.as_bytes())?;
            let mut response = String::new();
            stream.read_to_string(&mut response)?;
            let mut parts = response.splitn(2, "\r\n\r\n");
            let headers = parts.next().unwrap_or("").to_string();
            let body = parts.next().unwrap_or("").to_string();
            Ok((headers, body))
        }

        fn get(&self, path: &str, with_token: bool) -> Result<(String, String)> {
            self.request("GET", path, with_token)
        }
    }

    impl Drop for SealedLogTestApi {
        fn drop(&mut self) {
            if let Some(handle) = self.api_handle.take() {
                if let Err(err) = handle.stop() {
                    eprintln!("Failed to stop API server: {err}");
                }
            }
        }
    }

    /// Walk a served document exactly the way a read-only verifier does
    /// (`tvos/witness-core::verify_chain`), but using the KERNEL's own
    /// hashing and domain separation — proving the served fields reproduce
    /// the stored chain. Returns how many entries verified before the walk
    /// stopped.
    fn walk_with_kernel_hashing(doc: &SealedLogDocument) -> Result<u64> {
        use ed25519_dalek::Signature;
        let key_bytes: [u8; 32] = hex::decode(&doc.verifying_key)?
            .try_into()
            .map_err(|_| anyhow!("verifying_key is not 32 bytes"))?;
        let key = crate::crypto::signatures::verifying_key_strict(&key_bytes)?;
        let mut expected_prev: [u8; 32] = match &doc.checkpoint_head {
            Some(head) => hex::decode(head)?
                .try_into()
                .map_err(|_| anyhow!("checkpoint_head is not 32 bytes"))?,
            None => [0u8; 32],
        };
        let mut verified = 0u64;
        for entry in &doc.entries {
            let prev_hash: [u8; 32] = hex::decode(&entry.prev_hash)?
                .try_into()
                .map_err(|_| anyhow!("prev_hash is not 32 bytes"))?;
            if prev_hash != expected_prev {
                break;
            }
            let stored_hash: [u8; 32] = hex::decode(&entry.entry_hash)?
                .try_into()
                .map_err(|_| anyhow!("entry_hash is not 32 bytes"))?;
            if crate::log::hash_entry(&expected_prev, entry.payload.as_bytes()) != stored_hash {
                break;
            }
            let signature: [u8; 64] = hex::decode(&entry.signature)?
                .try_into()
                .map_err(|_| anyhow!("signature is not 64 bytes"))?;
            let signing_hash = domain_separated_hash(DOMAIN_SEALED_LOG_ENTRY, &stored_hash);
            if key
                .verify_strict(&signing_hash, &Signature::from_bytes(&signature))
                .is_err()
            {
                break;
            }
            expected_prev = stored_hash;
            verified += 1;
        }
        Ok(verified)
    }

    #[test]
    fn default_config_serves_the_self_roll_call() -> Result<()> {
        // The library default is the documented one. `Full` here meant an
        // embedder who set only `fleet_peers_path` served every peer's
        // presence words on the unauthenticated `/api/fleet`.
        assert_eq!(ApiConfig::default().fleet_rollcall, FleetRollcall::SelfOnly);
        assert_eq!(FleetRollcall::default(), FleetRollcall::SelfOnly);

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs();
        let api = SealedLogTestApi::spawn_with(
            |kernel, cfg| seal_event(kernel, cfg, "zone:a"),
            |api_config, dir| {
                let path = dir.join("fleet_peers.json");
                planted_peer_summary(now)
                    .write_atomic(&path)
                    .expect("summary written");
                api_config.fleet_peers_path = Some(path);
            },
        )?;
        let (headers, body) = api.get("/api/fleet", false)?;
        assert!(headers.contains("200 OK"), "headers: {headers}");
        let doc: serde_json::Value = serde_json::from_str(&body)?;
        let devices = doc["devices"].as_array().expect("devices array");
        assert_eq!(devices.len(), 1, "body: {body}");
        assert_eq!(devices[0]["product"], "witness-kernel");
        assert!(!body.contains("Bedroom"), "body: {body}");
        Ok(())
    }

    #[test]
    fn boot_verify_report_reaches_identity_and_the_fleet_self_row() -> Result<()> {
        // witnessd verifies the chain before it serves anything. That
        // verdict used to stop at the daemon: `/api/identity` said
        // `last_verify: null` and the `/api/fleet` self row carried no
        // `chain` until some client issued `POST /verify`.
        let api =
            SealedLogTestApi::spawn_boot_verified(|kernel, cfg| seal_event(kernel, cfg, "zone:a"))?;
        let (headers, body) = api.get("/api/identity", true)?;
        assert!(headers.contains("200 OK"), "headers: {headers}");
        let identity: serde_json::Value = serde_json::from_str(&body)?;
        assert_eq!(identity["last_verify"]["ok"], true, "body: {body}");
        assert_eq!(
            identity["last_verify"]["verdict"],
            "self-consistent; identity unverified"
        );
        assert_eq!(
            identity["last_verify"]["at"].as_u64().unwrap_or(1) % 600,
            0,
            "coarse time only: {body}"
        );
        let (_, body) = api.get("/api/fleet", false)?;
        let fleet: serde_json::Value = serde_json::from_str(&body)?;
        assert_eq!(fleet["devices"][0]["chain"], "ok", "body: {body}");
        drop(api);

        // A log that fails the boot check — witnessd's safe mode, where the
        // read and verify API stays up — reports the failure, not silence.
        let api = SealedLogTestApi::spawn_boot_verified(|kernel, cfg| {
            seal_event(kernel, cfg, "zone:a")?;
            seal_event(kernel, cfg, "zone:b")?;
            let rewritten = kernel.conn.execute(
                "UPDATE sealed_events \
                 SET payload_json = replace(payload_json, 'zone:a', 'zone:x') WHERE id = 1",
                [],
            )?;
            assert_eq!(rewritten, 1);
            Ok(())
        })?;
        let (_, body) = api.get("/api/identity", true)?;
        let identity: serde_json::Value = serde_json::from_str(&body)?;
        assert_eq!(identity["last_verify"]["ok"], false, "body: {body}");
        let (_, body) = api.get("/api/fleet", false)?;
        let fleet: serde_json::Value = serde_json::from_str(&body)?;
        assert_eq!(fleet["devices"][0]["chain"], "degraded", "body: {body}");

        // A later POST /verify still replaces the seeded report.
        let (headers, report) = api.request("POST", "/verify", true)?;
        assert!(headers.contains("200 OK"), "headers: {headers}");
        let report: serde_json::Value = serde_json::from_str(&report)?;
        assert_eq!(report["chain_valid"], false, "report: {report}");
        Ok(())
    }

    #[test]
    fn fleet_is_open_and_never_claims_a_chain_it_did_not_verify() -> Result<()> {
        let api = SealedLogTestApi::spawn(|kernel, cfg| seal_event(kernel, cfg, "zone:a"))?;

        // No token: the contract's first rule. No `Origin` (the Wall and the
        // iPhone are native URLSession clients): served as before, and with
        // no CORS header, because none is needed and none was asked for.
        let (headers, body) = api.get("/api/fleet", false)?;
        assert!(headers.contains("200 OK"), "headers: {headers}");
        assert!(
            !headers.contains("Access-Control-Allow-Origin"),
            "headers: {headers}"
        );
        assert!(headers.contains("Vary: Origin"), "headers: {headers}");
        let doc: serde_json::Value = serde_json::from_str(&body)?;
        assert_eq!(doc["kernel"], "witness-kernel");
        let devices = doc["devices"].as_array().expect("devices array");
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0]["name"], "Witness kernel");
        assert_eq!(devices[0]["online"], true);
        assert_eq!(devices[0]["product"], "witness-kernel");
        // No /verify has run on this server: the chain key must be ABSENT,
        // not "ok" — a silent key is never a presence claim.
        assert!(devices[0].get("chain").is_none(), "body: {body}");
        // Nothing token-gated leaks through the open surface.
        for forbidden in ["verifying_key", "entries", "zone", "correlation_token"] {
            assert!(!body.contains(forbidden), "{forbidden} in body: {body}");
        }

        // After a verify pass the verdict rides along.
        let (headers, _) = api.request("POST", "/verify", true)?;
        assert!(headers.contains("200 OK"), "headers: {headers}");
        let (_, body) = api.get("/api/fleet", false)?;
        let doc: serde_json::Value = serde_json::from_str(&body)?;
        assert_eq!(doc["devices"][0]["chain"], "ok", "body: {body}");

        // The method the contract does not allow.
        let (headers, _) = api.request("POST", "/api/fleet", false)?;
        assert!(
            headers.contains("405 Method Not Allowed"),
            "headers: {headers}"
        );

        // Every other route stays same-origin: no CORS header escapes, even
        // when an allowed origin asks.
        let (headers, _) = api.request_with_headers(
            "GET",
            "/api/sealed-log",
            true,
            "Origin: https://securacv.com\r\n",
        )?;
        assert!(
            !headers.contains("Access-Control-Allow-Origin"),
            "headers: {headers}"
        );
        Ok(())
    }

    #[test]
    fn fleet_origin_allow_list_is_exact() {
        for allowed in [
            "https://kmay89.github.io",
            "https://securacv.com",
            "http://localhost",
            "http://localhost:8080",
            "http://127.0.0.1:8080",
            "http://127.0.0.1",
            "HTTP://LOCALHOST:3000",
            "http://[::1]",
            "http://[::1]:8000",
            "http://[0:0:0:0:0:0:0:1]:8000",
        ] {
            assert!(fleet_origin_allowed(allowed), "{allowed} should be allowed");
        }
        for foreign in [
            "https://evil.example",
            "http://kmay89.github.io", // scheme matters
            "https://kmay89.github.io.evil.example",
            "https://securacv.com.evil.example",
            "https://www.securacv.com", // not the site's origin
            "http://localhost.evil.example",
            "http://localhost:80a",
            "http://localhost:99999", // five digits, not a port
            "http://localhost:+80",   // u16 would parse it; a browser never sends it
            "http://localhost:",
            "http://127.0.0.1.evil.example",
            "http://192.168.1.20:8080", // a LAN page is not "local"
            "https://localhost:8080",   // the local Lab is plain http
            "http://[::2]",
            "http://[::1",
            "http://[::1]x",
            "http://[::1]:",
            "http://[fe80::1]:8000",
            "null",
            "",
        ] {
            assert!(
                !fleet_origin_allowed(foreign),
                "{foreign} must not be allowed"
            );
        }
    }

    #[test]
    fn fleet_cors_echoes_only_allowed_origins_for_get_and_preflight() -> Result<()> {
        let api = SealedLogTestApi::spawn(|kernel, cfg| seal_event(kernel, cfg, "zone:a"))?;

        for allowed in ["https://kmay89.github.io", "http://localhost:8080"] {
            let origin = format!("Origin: {allowed}\r\n");
            // GET: echoed exactly, never `*`, with Vary.
            let (headers, body) = api.request_with_headers("GET", "/api/fleet", false, &origin)?;
            assert!(headers.contains("200 OK"), "headers: {headers}");
            assert!(
                headers.contains(&format!("Access-Control-Allow-Origin: {allowed}\r\n")),
                "headers: {headers}"
            );
            assert!(!headers.contains("Access-Control-Allow-Origin: *"));
            assert!(headers.contains("Vary: Origin"), "headers: {headers}");
            assert!(
                body.contains("\"kernel\":\"witness-kernel\""),
                "body: {body}"
            );
            // OPTIONS preflight: the same echo plus the methods.
            let (headers, _) = api.request_with_headers("OPTIONS", "/api/fleet", false, &origin)?;
            assert!(headers.contains("204 No Content"), "headers: {headers}");
            assert!(
                headers.contains(&format!("Access-Control-Allow-Origin: {allowed}\r\n")),
                "headers: {headers}"
            );
            assert!(
                headers.contains("Access-Control-Allow-Methods: GET, OPTIONS"),
                "headers: {headers}"
            );
            assert!(headers.contains("Vary: Origin"), "headers: {headers}");
        }

        // A foreign origin: served (it is the open surface) but with no
        // Access-Control header at all, so the browser refuses the read.
        for foreign in ["https://evil.example", "http://192.168.1.20:8080"] {
            let origin = format!("Origin: {foreign}\r\n");
            let (headers, _) = api.request_with_headers("GET", "/api/fleet", false, &origin)?;
            assert!(headers.contains("200 OK"), "headers: {headers}");
            assert!(!headers.contains("Access-Control-"), "headers: {headers}");
            assert!(headers.contains("Vary: Origin"), "headers: {headers}");
            let (headers, _) = api.request_with_headers("OPTIONS", "/api/fleet", false, &origin)?;
            assert!(headers.contains("204 No Content"), "headers: {headers}");
            assert!(!headers.contains("Access-Control-"), "headers: {headers}");
        }

        // No origin at all: the preflight still answers (harmless), also
        // without CORS headers.
        let (headers, _) = api.request("OPTIONS", "/api/fleet", false)?;
        assert!(headers.contains("204 No Content"), "headers: {headers}");
        assert!(!headers.contains("Access-Control-"), "headers: {headers}");
        Ok(())
    }

    /// A summary the bridge could have written: one peer proven present by a
    /// signed publish 30 s ago with a fresh room reading the device signed
    /// (the verified `state` mark beside it is what lets the words be
    /// served), one heard only over unsigned heartbeats, both carrying the
    /// bridge's private bookkeeping (the pinned key) that must never be
    /// served.
    fn planted_peer_summary(now: u64) -> crate::fleet_peers::PeerSummaryFile {
        let json = serde_json::json!({
            "schema": crate::fleet_peers::FLEET_PEERS_SCHEMA,
            "written_at_epoch_s": now,
            "peers": [
                {
                    "device_id": "canary-sense-01",
                    "name": "Bedroom",
                    "device_type": "canary-sense",
                    "last_seen_epoch_s": now - 10,
                    "last_signed_epoch_s": now - 30,
                    "chain": "ok",
                    "pinned_key_hex": "3b6a27bcceb6a42d62a3a8d02a6f0d73653215771de243a63ac048a18b59da29",
                    "presence": "present",
                    "occupants": "1",
                    "breathing": true,
                    "wellbeing_epoch_s": now - 10,
                    "last_verified_state": {"chain_length": 3, "seq": 1}
                },
                {
                    "device_id": "canary-wap-porch",
                    "device_type": "canary-wap",
                    "last_seen_epoch_s": now - 5,
                    "chain": "unknown"
                }
            ]
        });
        crate::fleet_peers::PeerSummaryFile::from_json(json.to_string().as_bytes())
            .expect("planted summary parses")
    }

    #[test]
    fn fleet_lists_the_peers_the_bridge_heard_from_the_summary_file() -> Result<()> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs();
        let api = SealedLogTestApi::spawn_with(
            |kernel, cfg| seal_event(kernel, cfg, "zone:a"),
            |api_config, dir| {
                let path = dir.join("fleet_peers.json");
                planted_peer_summary(now)
                    .write_atomic(&path)
                    .expect("summary written");
                api_config.fleet_peers_path = Some(path);
                // The owner's opt-in: the default roll-call is `self`.
                api_config.fleet_rollcall = FleetRollcall::Full;
            },
        )?;
        let (headers, body) = api.get("/api/fleet", false)?;
        assert!(headers.contains("200 OK"), "headers: {headers}");
        let doc: serde_json::Value = serde_json::from_str(&body)?;
        let devices = doc["devices"].as_array().expect("devices array");
        assert_eq!(devices.len(), 3, "body: {body}");
        assert_eq!(devices[0]["product"], "witness-kernel");
        assert_eq!(devices[1]["name"], "Bedroom");
        assert_eq!(devices[1]["online"], true);
        assert_eq!(devices[1]["chain"], "ok");
        assert_eq!(devices[1]["product"], "canary-sense");
        assert_eq!(devices[1]["presence"], "present");
        assert_eq!(devices[1]["occupants"], "1");
        assert_eq!(devices[1]["breathing"], true);
        assert_eq!(devices[2]["name"], "canary-wap-porch");
        assert_eq!(
            devices[2]["online"], false,
            "unsigned heartbeats prove nothing"
        );
        assert!(
            devices[2].get("chain").is_none(),
            "unknown is not a claim: {body}"
        );
        assert!(devices[2].get("presence").is_none());
        for forbidden in [
            "pinned_key",
            "public_key",
            "device_id",
            "last_seen",
            "last_signed",
            "wellbeing_epoch",
            "3b6a27bc",
            "\"fp\"",
        ] {
            assert!(!body.contains(forbidden), "{forbidden} in body: {body}");
        }
        Ok(())
    }

    /// The kernel's aggregated document, pinned to the SAME vector file the
    /// Apple TV core replays (`tvos/witness-core/tests/fixtures/
    /// fleet_contract_vectors.json`): the bytes this kernel serves for one
    /// planted peer are that vector's `input`, and the Wall's normalizer must
    /// hand Swift its `normalized`. Neither side can move the contract alone.
    #[test]
    fn fleet_document_matches_the_shared_two_row_vector() -> Result<()> {
        const NAME: &str =
            "the kernel's aggregated document (fleet_document, verbatim): itself plus one Canary the bridge heard";
        const NOW: u64 = 1_700_000_000;
        let mut summary = planted_peer_summary(NOW);
        summary.peers.truncate(1);
        let peers = crate::fleet_peers::fleet_rows(&summary, NOW);
        let served = fleet_document(Some(true), &peers);

        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tvos/witness-core/tests/fixtures/fleet_contract_vectors.json");
        let vectors: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path)?)?;
        let vector = vectors["vectors"]
            .as_array()
            .and_then(|v| v.iter().find(|v| v["name"] == NAME))
            .unwrap_or_else(|| panic!("no vector named {NAME:?} in {}", path.display()));
        assert_eq!(
            vector["input"].as_str().unwrap_or(""),
            served,
            "the kernel's /api/fleet bytes drifted from the shared fleet contract vector; \
             if the contract changed on purpose, update DISCOVERY.md, then the vector's \
             `input` to the served string above and its `normalized` to match, and expect \
             the Apple TV core's fleet_contract test to check the other half"
        );
        Ok(())
    }

    /// The displaced ledger the bridge keeps in the same file
    /// (`fleet_peers::DisplacedPin`: pins and verified lengths of ids it
    /// displaced at the cap) is bookkeeping, never wire: with a ledger in the
    /// summary the served bytes are still exactly the shared vector's.
    #[test]
    fn fleet_document_bytes_are_unchanged_by_a_displaced_ledger() -> Result<()> {
        const NAME: &str =
            "the kernel's aggregated document (fleet_document, verbatim): itself plus one Canary the bridge heard";
        const NOW: u64 = 1_700_000_000;
        let mut summary = planted_peer_summary(NOW);
        summary.peers.truncate(1);
        let without = fleet_document(Some(true), &crate::fleet_peers::fleet_rows(&summary, NOW));
        summary.displaced = vec![crate::fleet_peers::DisplacedPin {
            device_id: "canary-wap-displaced".to_string(),
            pinned_key_hex: Some(
                "3b6a27bcceb6a42d62a3a8d02a6f0d73653215771de243a63ac048a18b59da29".to_string(),
            ),
            last_verified_length: Some(9),
            last_verified_state: Some(crate::fleet_peers::StateMark {
                chain_length: 9,
                seq: 4,
            }),
            pin_conflict: true,
        }];
        let with = fleet_document(Some(true), &crate::fleet_peers::fleet_rows(&summary, NOW));
        assert_eq!(with, without);
        assert!(!with.contains("displaced"), "{with}");
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tvos/witness-core/tests/fixtures/fleet_contract_vectors.json");
        let vectors: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path)?)?;
        let vector = vectors["vectors"]
            .as_array()
            .and_then(|v| v.iter().find(|v| v["name"] == NAME))
            .unwrap_or_else(|| panic!("no vector named {NAME:?} in {}", path.display()));
        assert_eq!(vector["input"].as_str().unwrap_or(""), with);
        Ok(())
    }

    /// The shared anti-drift vector for the WHOLE sealed-log document, not
    /// just the domain-separated hash: three planted entries under the test
    /// seed, serialized exactly as `/api/sealed-log` serves them. The Apple TV
    /// core (`tvos/witness-core/tests/vectors.rs`) verifies the same file with
    /// its own implementation, so the two can no longer disagree on
    /// `hash_entry`, the Ed25519 domain, or the document shape without a test
    /// going red on one side. Regenerate only from THIS kernel:
    /// `UPDATE_SEALED_LOG_VECTOR=1 cargo test --lib sealed_log_document_matches`
    /// — never from the TV crate, which would delete the check.
    #[test]
    fn sealed_log_document_matches_the_shared_vector() -> Result<()> {
        const PAYLOADS: [&str; 3] = [
            r#"{"record_type":"event","event_type":"BoundaryCrossingObjectLarge","zone_id":"zone:a","time_bucket":{"start_epoch_s":1700000400,"size_s":600}}"#,
            r#"{"record_type":"event","event_type":"BoundaryCrossingObjectLarge","zone_id":"zone:b","time_bucket":{"start_epoch_s":1700001000,"size_s":600}}"#,
            r#"{"record_type":"heartbeat","time_bucket":{"start_epoch_s":1700001600,"size_s":600}}"#,
        ];
        let api = SealedLogTestApi::spawn(|kernel, cfg| {
            for payload in PAYLOADS {
                plant_verbatim_payload(kernel, cfg, payload)?;
            }
            Ok(())
        })?;
        let (headers, body) = api.get("/api/sealed-log", true)?;
        assert!(headers.contains("200 OK"), "headers: {headers}");
        let served: serde_json::Value = serde_json::from_str(&body)?;
        assert_eq!(served["entries"].as_array().map(Vec::len), Some(3));

        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/envelope/sealed_log_document_vector.json");
        if std::env::var_os("UPDATE_SEALED_LOG_VECTOR").is_some() {
            std::fs::write(&path, serde_json::to_string_pretty(&served)? + "\n")?;
        }
        let pinned: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path)?)?;
        assert_eq!(
            served, pinned,
            "the served sealed-log document drifted from tests/fixtures/envelope/sealed_log_document_vector.json; \
             if the kernel's chain math changed on purpose, regenerate with UPDATE_SEALED_LOG_VECTOR=1 and \
             expect the Apple TV core's vectors test to tell you what it now disagrees with"
        );
        Ok(())
    }

    #[test]
    fn sealed_log_requires_capability_token() -> Result<()> {
        let api = SealedLogTestApi::spawn(|kernel, cfg| seal_event(kernel, cfg, "zone:a"))?;

        let (headers, body) = api.get("/api/sealed-log", false)?;
        assert!(headers.contains("401 Unauthorized"), "headers: {headers}");
        assert!(body.contains("missing_token"), "body: {body}");

        let (headers, body) = api.get("/api/sealed-log", true)?;
        assert!(headers.contains("200 OK"), "headers: {headers}");
        let doc: SealedLogDocument = serde_json::from_str(&body)?;
        assert_eq!(doc.entries.len(), 1);

        let (headers, _) = api.request("POST", "/api/sealed-log", true)?;
        assert!(
            headers.contains("405 Method Not Allowed"),
            "headers: {headers}"
        );
        Ok(())
    }

    // ---------------------------------------------------------------
    // Viewer tokens — the credential the Witness Wall can hold: minted
    // once, route-scoped to GET /api/sealed-log, sha256 at rest, revoked
    // by id and read per request.
    // ---------------------------------------------------------------

    /// A 64-hex key that is not the kernel's: the receipt's key is the
    /// caller's to supply, and `mint` only checks its shape.
    const SOME_KEY_HEX: &str = "1111111111111111111111111111111111111111111111111111111111111111";

    /// Spawn an API whose viewer file sits in the temp dir, with one sealed
    /// event, and mint one viewer token into it. Returns the API, the file
    /// path, and the token's bearer header line.
    fn viewer_api() -> Result<(SealedLogTestApi, PathBuf, String)> {
        let api = SealedLogTestApi::spawn_with(
            |kernel, cfg| seal_event(kernel, cfg, "zone:a"),
            |api_cfg, dir| api_cfg.viewer_token_path = Some(dir.join(VIEWER_TOKEN_FILE_NAME)),
        )?;
        let path = api.dir().join(VIEWER_TOKEN_FILE_NAME);
        let receipt =
            ViewerTokenSet::mint(&path, "living room tv", SOME_KEY_HEX.to_string(), None)?;
        let bearer = format!("Authorization: Bearer {}\r\n", receipt.sealed_log_token);
        Ok((api, path, bearer))
    }

    #[test]
    fn viewer_token_serves_get_sealed_log_byte_for_byte_and_nothing_else() -> Result<()> {
        let (api, _path, bearer) = viewer_api()?;

        // The one door it opens — and the same bytes the capability token gets.
        let (headers, viewer_body) =
            api.request_with_headers("GET", "/api/sealed-log", false, &bearer)?;
        assert!(headers.contains("200 OK"), "headers: {headers}");
        let (_, capability_body) = api.get("/api/sealed-log", true)?;
        assert_eq!(
            viewer_body, capability_body,
            "a viewer token must serve the identical sealed-log document"
        );
        let doc: SealedLogDocument = serde_json::from_str(&viewer_body)?;
        assert_eq!(doc.entries.len(), 1);

        // Every other token-gated door: the viewer token is a bad token
        // there. The tracker locks an address on its fifth failure, so the
        // six refusals are split by a successful CAPABILITY read — the one
        // success that clears the history (a viewer read does not; see
        // viewer_reads_never_reset_the_lockout_that_guards_the_capability_token).
        let refused = |method: &str, path: &str| -> Result<()> {
            let (headers, body) = api.request_with_headers(method, path, false, &bearer)?;
            assert!(
                headers.contains("401 Unauthorized"),
                "{method} {path}: headers: {headers}"
            );
            assert!(
                body.contains("invalid_token"),
                "{method} {path}: body: {body}"
            );
            Ok(())
        };
        for path in ["/events", "/events/latest", "/digest", "/status"] {
            refused("GET", path)?;
        }
        let (headers, _) = api.get("/api/sealed-log", true)?;
        assert!(headers.contains("200 OK"), "headers: {headers}");
        refused("GET", "/export/bundle")?;
        // POST /verify is the one token-gated write; the viewer never gets it.
        refused("POST", "/verify")?;

        // A method the route does not take is refused before any credential
        // is read (the pre-auth method table), viewer token or not.
        let (headers, _) = api.request_with_headers("POST", "/api/sealed-log", false, &bearer)?;
        assert!(
            headers.contains("405 Method Not Allowed"),
            "headers: {headers}"
        );
        // `?token=` stays rejected for this credential class too.
        let query = format!(
            "/api/sealed-log?token={}",
            bearer.trim().rsplit(' ').next().unwrap_or("")
        );
        let (headers, body) = api.request_with_headers("GET", &query, false, "")?;
        assert!(headers.contains("400 Bad Request"), "headers: {headers}");
        assert!(
            body.contains("token_query_param_not_allowed"),
            "body: {body}"
        );
        Ok(())
    }

    #[test]
    fn viewer_token_serves_the_shared_vector_document() -> Result<()> {
        // The Witness Wall walks exactly these bytes: the document a viewer
        // token opens must be the one the kernel<->core vector pins (read
        // only here — the vector test above is the one that may regenerate
        // it).
        const PAYLOADS: [&str; 3] = [
            r#"{"record_type":"event","event_type":"BoundaryCrossingObjectLarge","zone_id":"zone:a","time_bucket":{"start_epoch_s":1700000400,"size_s":600}}"#,
            r#"{"record_type":"event","event_type":"BoundaryCrossingObjectLarge","zone_id":"zone:b","time_bucket":{"start_epoch_s":1700001000,"size_s":600}}"#,
            r#"{"record_type":"heartbeat","time_bucket":{"start_epoch_s":1700001600,"size_s":600}}"#,
        ];
        let api = SealedLogTestApi::spawn_with(
            |kernel, cfg| {
                for payload in PAYLOADS {
                    plant_verbatim_payload(kernel, cfg, payload)?;
                }
                Ok(())
            },
            |api_cfg, dir| api_cfg.viewer_token_path = Some(dir.join(VIEWER_TOKEN_FILE_NAME)),
        )?;
        let receipt = ViewerTokenSet::mint(
            &api.dir().join(VIEWER_TOKEN_FILE_NAME),
            "tv",
            SOME_KEY_HEX.to_string(),
            None,
        )?;
        let bearer = format!("Authorization: Bearer {}\r\n", receipt.sealed_log_token);
        let (headers, body) = api.request_with_headers("GET", "/api/sealed-log", false, &bearer)?;
        assert!(headers.contains("200 OK"), "headers: {headers}");
        let served: serde_json::Value = serde_json::from_str(&body)?;
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/envelope/sealed_log_document_vector.json");
        let pinned: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path)?)?;
        assert_eq!(
            served, pinned,
            "a viewer token must open the same document the shared vector pins"
        );
        Ok(())
    }

    #[test]
    fn viewer_token_misuse_counts_toward_the_auth_lockout() -> Result<()> {
        let (api, _path, bearer) = viewer_api()?;
        // Five misuses (the tracker's max_attempts) lock the address, and the
        // lock holds even for the door the token DOES open — a bad-token
        // spray with a viewer token costs exactly what one with a capability
        // token costs. (Bearer and route are not even read while locked.)
        for _ in 0..5 {
            let (headers, _) = api.request_with_headers("GET", "/events", false, &bearer)?;
            assert!(headers.contains("401 Unauthorized"), "headers: {headers}");
        }
        // The lock is answered before the request is read, so this probe
        // connects and only listens: a request written into a socket the
        // server closes unread would come back as a reset, not a 429.
        let mut stream = TcpStream::connect(api.handle().addr)?;
        let mut response = String::new();
        stream.read_to_string(&mut response)?;
        assert!(
            response.contains("429 Too Many Requests"),
            "response: {response}"
        );
        assert!(response.contains("auth_locked"), "response: {response}");
        Ok(())
    }

    #[test]
    fn viewer_reads_never_reset_the_lockout_that_guards_the_capability_token() -> Result<()> {
        // The narrower credential must not weaken the lockout on the wider
        // one: four capability-token guesses, a good viewer read, one more
        // guess — and the address is locked, exactly as with no read between.
        let (api, _path, bearer) = viewer_api()?;
        let guess = format!("Authorization: Bearer {}\r\n", "0".repeat(64));
        for _ in 0..4 {
            let (headers, body) = api.request_with_headers("GET", "/events", false, &guess)?;
            assert!(headers.contains("401 Unauthorized"), "headers: {headers}");
            assert!(body.contains("invalid_token"), "body: {body}");
        }
        let (headers, _) = api.request_with_headers("GET", "/api/sealed-log", false, &bearer)?;
        assert!(headers.contains("200 OK"), "headers: {headers}");
        let (headers, _) = api.request_with_headers("GET", "/events", false, &guess)?;
        assert!(headers.contains("401 Unauthorized"), "headers: {headers}");
        // Locked: answered before the request is read (see the misuse test).
        let mut stream = TcpStream::connect(api.handle().addr)?;
        let mut response = String::new();
        stream.read_to_string(&mut response)?;
        assert!(
            response.contains("429 Too Many Requests"),
            "a viewer read between guesses must not reset the count: {response}"
        );
        assert!(response.contains("auth_locked"), "response: {response}");
        Ok(())
    }

    #[test]
    fn viewer_token_revocation_is_immediate_and_a_missing_file_is_capability_only() -> Result<()> {
        let (api, path, bearer) = viewer_api()?;
        let (headers, _) = api.request_with_headers("GET", "/api/sealed-log", false, &bearer)?;
        assert!(headers.contains("200 OK"), "headers: {headers}");

        // Revoke by id — the file is read per request, so no restart.
        let set = ViewerTokenSet::load(&path)?;
        assert_eq!(set.tokens.len(), 1);
        let id = set.tokens[0].id.clone();
        assert!(
            ViewerTokenSet::revoke(&path, "deadbeef").is_err(),
            "an unknown id must be an error, never a silent no-op"
        );
        let removed = ViewerTokenSet::revoke(&path, &id)?;
        assert_eq!(removed.label, "living room tv");
        assert!(ViewerTokenSet::load(&path)?.tokens.is_empty());
        let (headers, body) = api.request_with_headers("GET", "/api/sealed-log", false, &bearer)?;
        assert!(headers.contains("401 Unauthorized"), "headers: {headers}");
        assert!(body.contains("invalid_token"), "body: {body}");

        // No file at all: the route is exactly what it was before viewer
        // tokens existed — capability token or nothing.
        std::fs::remove_file(&path)?;
        let (headers, body) = api.request_with_headers("GET", "/api/sealed-log", false, &bearer)?;
        assert!(headers.contains("401 Unauthorized"), "headers: {headers}");
        assert!(body.contains("invalid_token"), "body: {body}");
        let (headers, body) = api.get("/api/sealed-log", false)?;
        assert!(headers.contains("401 Unauthorized"), "headers: {headers}");
        assert!(body.contains("missing_token"), "body: {body}");
        let (headers, _) = api.get("/api/sealed-log", true)?;
        assert!(headers.contains("200 OK"), "headers: {headers}");
        Ok(())
    }

    #[test]
    fn viewer_token_file_the_kernel_cannot_read_admits_no_one() -> Result<()> {
        let (api, path, bearer) = viewer_api()?;
        for planted in [
            "not json at all",
            r#"{"v":2,"tokens":[]}"#,
            r#"{"v":1,"tokens":[],"extra":1}"#,
        ] {
            std::fs::write(&path, planted)?;
            let (headers, body) =
                api.request_with_headers("GET", "/api/sealed-log", false, &bearer)?;
            assert!(
                headers.contains("401 Unauthorized"),
                "{planted}: headers: {headers}"
            );
            assert!(body.contains("invalid_token"), "{planted}: body: {body}");
            // and the capability path is untouched by the bad file
            let (headers, _) = api.get("/api/sealed-log", true)?;
            assert!(headers.contains("200 OK"), "{planted}: headers: {headers}");
        }
        // Past the size bound: refused unread.
        let big = format!(
            r#"{{"v":1,"tokens":[],"pad":"{}"}}"#,
            "x".repeat(VIEWER_TOKEN_MAX_FILE_BYTES as usize)
        );
        std::fs::write(&path, big)?;
        assert!(ViewerTokenSet::load(&path).is_err());
        Ok(())
    }

    #[test]
    fn viewer_token_file_holds_the_hash_at_0600_and_the_receipt_pins_the_served_key() -> Result<()>
    {
        use sha2::Digest;
        let dir = tempfile::tempdir()?;
        let cfg = sealed_log_kernel_config(&dir.path().join("witness.db"));
        let mut kernel = Kernel::open(&cfg)?;
        seal_event(&mut kernel, &cfg, "zone:a")?;
        // What the CLI does: read the current key off the opened kernel.
        let verifying_key = hex::encode(kernel.device_verifying_key().to_bytes());
        assert_eq!(
            verifying_key,
            kernel.sealed_log_document()?.verifying_key,
            "the receipt's key must be the one /api/sealed-log serves"
        );

        let path = dir.path().join(VIEWER_TOKEN_FILE_NAME);
        let receipt = ViewerTokenSet::mint(
            &path,
            "  living\troom tv  ",
            verifying_key.clone(),
            Some("http://192.168.1.20:8799".to_string()),
        )?;
        assert_eq!(receipt.kernel, KERNEL_NAME);
        assert_eq!(receipt.verifying_key, verifying_key);
        assert_eq!(
            receipt.base_url.as_deref(),
            Some("http://192.168.1.20:8799")
        );
        assert_eq!(receipt.sealed_log_token.len(), 64);
        assert_eq!(receipt.token_id.len(), 8);

        // 0600, and the token itself is nowhere in it: only its sha256.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path)?.permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "viewer token file must be 0600");
        }
        let text = std::fs::read_to_string(&path)?;
        assert!(
            !text.contains(&receipt.sealed_log_token),
            "the token must never be written to disk"
        );
        let raw = hex::decode(&receipt.sealed_log_token)?;
        let expected_sha = hex::encode(sha2::Sha256::digest(&raw));
        assert!(text.contains(&expected_sha), "file: {text}");
        assert_eq!(receipt.token_id, expected_sha[..8]);
        let set = ViewerTokenSet::load(&path)?;
        assert_eq!(set.v, VIEWER_TOKEN_FILE_VERSION);
        assert_eq!(set.tokens.len(), 1);
        assert_eq!(
            set.tokens[0].label, "livingroom tv",
            "label is trimmed and control-free"
        );
        assert!(set.tokens[0].minted > 0);
        assert_eq!(
            set.matches(&receipt.sealed_log_token)
                .map(|e| e.id.as_str()),
            Some(receipt.token_id.as_str())
        );
        assert!(set
            .matches(&receipt.sealed_log_token.to_uppercase())
            .is_some());
        assert!(set.matches("not-hex").is_none());
        assert!(set.matches(SOME_KEY_HEX).is_none());

        // A second mint appends; ids differ; the first still matches.
        let second = ViewerTokenSet::mint(&path, "kitchen", verifying_key.clone(), None)?;
        let set = ViewerTokenSet::load(&path)?;
        assert_eq!(set.tokens.len(), 2);
        assert_ne!(second.token_id, receipt.token_id);
        assert!(set.matches(&receipt.sealed_log_token).is_some());
        assert!(set.matches(&second.sealed_log_token).is_some());

        // What mint refuses: an empty label, a key that is not 32 bytes.
        assert!(ViewerTokenSet::mint(&path, "   ", verifying_key.clone(), None).is_err());
        assert!(ViewerTokenSet::mint(&path, "tv", "abcd".to_string(), None).is_err());
        assert_eq!(ViewerTokenSet::load(&path)?.tokens.len(), 2);
        Ok(())
    }

    #[test]
    fn sealed_log_serves_stored_payload_bytes_verbatim() -> Result<()> {
        // Distinctive spacing, a tab, and non-alphabetical key order: any
        // parse-and-re-serialize (serde_json::Value) would normalize all
        // three and the verifier's entry hash would stop matching.
        const VERBATIM: &str =
            "{\"record_type\": \"event\",   \"zz_last\": 1,\t\"aa_first\": \"kept   verbatim\"}";
        let mut planted_id = 0i64;
        let api = SealedLogTestApi::spawn(|kernel, cfg| {
            seal_event(kernel, cfg, "zone:a")?;
            planted_id = plant_verbatim_payload(kernel, cfg, VERBATIM)?;
            Ok(())
        })?;

        let (headers, body) = api.get("/api/sealed-log", true)?;
        assert!(headers.contains("200 OK"), "headers: {headers}");
        let doc: SealedLogDocument = serde_json::from_str(&body)?;
        let planted = doc
            .entries
            .iter()
            .find(|e| e.id == planted_id)
            .expect("planted row is served");
        assert_eq!(
            planted.payload, VERBATIM,
            "served payload must be byte-identical to storage"
        );
        // And those exact bytes reproduce the stored entry hash.
        let prev: [u8; 32] = hex::decode(&planted.prev_hash)?
            .try_into()
            .map_err(|_| anyhow!("prev_hash is not 32 bytes"))?;
        assert_eq!(
            hex::encode(crate::log::hash_entry(&prev, planted.payload.as_bytes())),
            planted.entry_hash
        );
        Ok(())
    }

    #[test]
    fn sealed_log_tail_is_checkpoint_anchored_and_bounded() -> Result<()> {
        let api = SealedLogTestApi::spawn(|kernel, cfg| {
            // Two rows sealed a day ago (by their signed bucket), then
            // checkpoint-and-prune under a one-hour retention.
            seal_event_aged(kernel, cfg, "zone:a", 86_400)?;
            seal_event_aged(kernel, cfg, "zone:b", 86_400)?;
            kernel.enforce_retention_with_checkpoint(std::time::Duration::from_secs(3600))?;
            seal_event(kernel, cfg, "zone:c")
        })?;

        let (headers, body) = api.get("/api/sealed-log", true)?;
        assert!(headers.contains("200 OK"), "headers: {headers}");
        let doc: SealedLogDocument = serde_json::from_str(&body)?;

        // Bounded: only the post-checkpoint tail, never the whole chain.
        assert_eq!(doc.entries.len(), 1, "entries: {:?}", doc.entries);
        let anchor = doc
            .checkpoint_head
            .as_ref()
            .expect("checkpoint anchor served");
        assert_eq!(&doc.entries[0].prev_hash, anchor);

        // The anchored tail verifies end to end with the kernel's hashing.
        assert_eq!(walk_with_kernel_hashing(&doc)?, 1);
        Ok(())
    }

    #[test]
    fn sealed_log_document_verifies_with_kernel_hashing() -> Result<()> {
        let api = SealedLogTestApi::spawn(|kernel, cfg| {
            seal_event(kernel, cfg, "zone:a")?;
            seal_event(kernel, cfg, "zone:b")?;
            seal_event(kernel, cfg, "zone:c")
        })?;

        let (headers, body) = api.get("/api/sealed-log", true)?;
        assert!(headers.contains("200 OK"), "headers: {headers}");
        let doc: SealedLogDocument = serde_json::from_str(&body)?;
        assert!(doc.checkpoint_head.is_none(), "no checkpoint yet");
        assert_eq!(doc.entries.len(), 3);
        assert_eq!(
            walk_with_kernel_hashing(&doc)?,
            3,
            "a verifier must be able to walk the whole served tail"
        );
        Ok(())
    }

    #[test]
    fn sealed_log_has_no_query_surface() -> Result<()> {
        let api = SealedLogTestApi::spawn(|kernel, cfg| seal_event(kernel, cfg, "zone:a"))?;

        // Non-queryable (Invariant VII): a query string neither filters nor
        // errors — the response is identical to the plain request, exactly
        // as `/events` treats an unexpected query.
        let (_, plain) = api.get("/api/sealed-log", true)?;
        let (headers, queried) = api.get("/api/sealed-log?last=24h&zone=zone:a", true)?;
        assert!(headers.contains("200 OK"), "headers: {headers}");
        assert_eq!(
            plain, queried,
            "a query string must not change the served document"
        );

        // The shared token-in-query guard still applies.
        let (headers, body) = api.get("/api/sealed-log?token=abc", true)?;
        assert!(headers.contains("400 Bad Request"), "headers: {headers}");
        assert!(
            body.contains("token_query_param_not_allowed"),
            "body: {body}"
        );
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn token_file_created_with_restricted_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test-token");
        write_token_file(&path, "secret-token-value").unwrap();

        let metadata = std::fs::metadata(&path).unwrap();
        let mode = metadata.permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "token file should be created with mode 0600");

        let contents = std::fs::read_to_string(&path).unwrap();
        assert_eq!(contents, "secret-token-value\n");
    }

    // ---------------------------------------------------------------
    // Exposure policy + in-process TLS (`api-tls`).
    // ---------------------------------------------------------------

    /// The wall-clock budget is absolute: a peer that keeps individual reads
    /// alive (slowloris) still cannot outlive it — once the budget is spent,
    /// the next socket operation fails instead of granting a fresh timeout.
    #[test]
    fn deadline_stream_budget_is_absolute() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).unwrap();
        let (server_side, _) = listener.accept().unwrap();

        let mut stream = DeadlineStream::new(
            server_side,
            Duration::from_millis(50),
            Duration::from_secs(2),
        );
        std::thread::sleep(Duration::from_millis(80));
        let mut buf = [0u8; 16];
        let err = stream
            .read(&mut buf)
            .expect_err("a spent budget must fail the next operation, not re-arm the timeout");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut, "err: {err}");
        let err = stream
            .write(b"x")
            .expect_err("writes are budgeted like reads");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut, "err: {err}");
        drop(client);
    }

    /// Within the budget, the per-op cap still bounds each operation.
    #[test]
    fn deadline_stream_per_op_timeout_still_applies() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let _client = TcpStream::connect(addr).unwrap();
        let (server_side, _) = listener.accept().unwrap();

        // Budget far from spent; the idle read must still end at the per-op cap.
        let mut stream = DeadlineStream::new(
            server_side,
            Duration::from_secs(30),
            Duration::from_millis(50),
        );
        let started = std::time::Instant::now();
        let mut buf = [0u8; 16];
        let err = stream
            .read(&mut buf)
            .expect_err("an idle peer must hit the per-op timeout");
        assert!(
            matches!(
                err.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ),
            "err: {err}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "read should have timed out at the per-op cap"
        );
    }

    /// The non-loopback fail-closed gate holds whenever in-process TLS is not
    /// ACTIVE — on every build when nothing is configured.
    #[test]
    fn spawn_refuses_non_loopback_plaintext_bind() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = sealed_log_kernel_config(&dir.path().join("witness.db"));
        let api_config = ApiConfig {
            addr: "0.0.0.0:0".to_string(),
            ..ApiConfig::default()
        };
        let err = ApiServer::new(api_config, cfg)
            .spawn()
            .expect_err("plaintext non-loopback bind must be refused");
        assert!(
            err.to_string().contains("refusing to bind non-loopback"),
            "unexpected error: {err}"
        );
    }

    /// A build without `api-tls` must refuse configured material outright:
    /// cert/key that cannot be terminated must not look like protection.
    #[test]
    #[cfg(not(feature = "api-tls"))]
    fn spawn_refuses_tls_material_without_feature() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = sealed_log_kernel_config(&dir.path().join("witness.db"));
        let api_config = ApiConfig {
            addr: "127.0.0.1:0".to_string(),
            tls: ApiTlsConfig {
                cert_pem: Some(b"cert".to_vec()),
                key_pem: Some(b"key".to_vec()),
            },
            ..ApiConfig::default()
        };
        let err = ApiServer::new(api_config, cfg)
            .spawn()
            .expect_err("TLS material on a non-TLS build must be refused");
        assert!(
            err.to_string().contains("api-tls"),
            "unexpected error: {err}"
        );
    }

    #[cfg(feature = "api-tls")]
    mod tls_active {
        use super::*;
        use rustls::pki_types::ServerName;

        /// A fresh self-signed identity for `localhost` (PEM cert + key).
        pub(crate) fn self_signed_identity() -> (Vec<u8>, Vec<u8>) {
            let rcgen::CertifiedKey { cert, signing_key } =
                rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
                    .expect("generate self-signed certificate");
            (
                cert.pem().into_bytes(),
                signing_key.serialize_pem().into_bytes(),
            )
        }

        /// Read until EOF, tolerating the missing-close_notify error a rustls
        /// client reports when the server drops the TCP stream after its
        /// response (this single-connection server does not send close_notify).
        fn read_lenient(stream: &mut impl Read) -> Vec<u8> {
            let mut out = Vec::new();
            let mut buf = [0u8; 2048];
            loop {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => out.extend_from_slice(&buf[..n]),
                }
            }
            out
        }

        fn spawn_tls_api(addr: &str) -> (tempfile::TempDir, ApiHandle) {
            let dir = tempfile::tempdir().unwrap();
            let cfg = sealed_log_kernel_config(&dir.path().join("witness.db"));
            let (cert_pem, key_pem) = self_signed_identity();
            let api_config = ApiConfig {
                addr: addr.to_string(),
                tls: ApiTlsConfig {
                    cert_pem: Some(cert_pem),
                    key_pem: Some(key_pem),
                },
                ..ApiConfig::default()
            };
            let handle = ApiServer::new(api_config, cfg)
                .spawn()
                .expect("TLS API server should spawn");
            (dir, handle)
        }

        #[test]
        fn garbage_pem_is_rejected_at_startup() {
            let err = tls::server_config_from_pem(b"not a cert", b"not a key")
                .expect_err("garbage PEM must not build a server config");
            assert!(
                err.to_string().contains("certificate"),
                "unexpected error: {err}"
            );
        }

        #[test]
        fn mismatched_tls_halves_are_rejected() {
            let dir = tempfile::tempdir().unwrap();
            let cfg = sealed_log_kernel_config(&dir.path().join("witness.db"));
            let api_config = ApiConfig {
                addr: "127.0.0.1:0".to_string(),
                tls: ApiTlsConfig {
                    cert_pem: Some(b"cert only".to_vec()),
                    key_pem: None,
                },
                ..ApiConfig::default()
            };
            let err = ApiServer::new(api_config, cfg)
                .spawn()
                .expect_err("half-configured TLS must be refused");
            assert!(
                err.to_string().contains("together"),
                "unexpected error: {err}"
            );
        }

        /// End to end: the socket actually speaks TLS — a rustls client that
        /// trusts the server certificate completes a handshake and reads
        /// `/health` over the encrypted session. One identity is generated in
        /// the test and shared by both sides: the server terminates with it,
        /// the client pins it as its only trust root.
        #[test]
        fn health_served_over_in_process_tls() {
            let dir = tempfile::tempdir().unwrap();
            let cfg = sealed_log_kernel_config(&dir.path().join("witness.db"));
            let (cert_pem, key_pem) = self_signed_identity();
            let api_config = ApiConfig {
                addr: "127.0.0.1:0".to_string(),
                tls: ApiTlsConfig {
                    cert_pem: Some(cert_pem.clone()),
                    key_pem: Some(key_pem),
                },
                ..ApiConfig::default()
            };
            let handle = ApiServer::new(api_config, cfg)
                .spawn()
                .expect("TLS API server should spawn");

            let mut roots = rustls::RootCertStore::empty();
            for cert in rustls_pemfile::certs(&mut &cert_pem[..]) {
                roots.add(cert.expect("parse test cert")).expect("add root");
            }
            let client_config = rustls::ClientConfig::builder_with_provider(
                crate::transport::tls_crypto_provider(),
            )
            .with_safe_default_protocol_versions()
            .expect("default protocol versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
            let server_name = ServerName::try_from("localhost").expect("server name");
            let conn =
                rustls::ClientConnection::new(std::sync::Arc::new(client_config), server_name)
                    .expect("client connection");
            let tcp = TcpStream::connect(handle.addr).expect("connect");
            let mut tls_stream = rustls::StreamOwned::new(conn, tcp);
            tls_stream
                .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .expect("write request over TLS");
            let response = read_lenient(&mut tls_stream);
            let response = String::from_utf8_lossy(&response);
            assert!(response.contains("200 OK"), "response: {response}");
            assert!(
                response.contains(r#""status":"ok""#),
                "response: {response}"
            );

            handle.stop().expect("stop API server");
        }

        /// A plaintext client against the TLS listener gets no HTTP response —
        /// the capability token surface never falls back to cleartext.
        #[test]
        fn plaintext_client_gets_no_http_from_tls_listener() {
            let (_dir, handle) = spawn_tls_api("127.0.0.1:0");

            let mut stream = TcpStream::connect(handle.addr).expect("connect");
            stream
                .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .expect("write plaintext request");
            let response = read_lenient(&mut stream);
            let response = String::from_utf8_lossy(&response);
            assert!(
                !response.contains("200 OK"),
                "TLS listener must not answer plaintext HTTP: {response}"
            );

            handle.stop().expect("stop API server");
        }

        /// With in-process TLS active, a non-loopback bind is legitimate —
        /// the token never crosses the network in cleartext.
        #[test]
        fn non_loopback_bind_allowed_when_tls_active() {
            let (_dir, handle) = spawn_tls_api("0.0.0.0:0");
            handle.stop().expect("stop API server");
        }
    }
}

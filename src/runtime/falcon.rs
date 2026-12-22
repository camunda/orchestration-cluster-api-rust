//! Falcon Protocol transport (nanobpmn command-stream upgrade).
//!
//! [nanobpmn](https://github.com/jwulf/nano-bpm) is an API/behaviour superset of the
//! Camunda 8 Orchestration Cluster. In addition to the REST API this SDK targets, a
//! nanobpmn gateway exposes a persistent **command-stream** WebSocket that adds
//! graceful, credit-metered flow control the REST path lacks:
//!
//! * process creation is gated on a per-connection **submission-credit** window, so a
//!   flood of creates *queues* on the client instead of being shed with `503`s; and
//! * job delivery is **pushed** to subscribed workers (credit-replenished on
//!   completion) rather than long-polled, removing the thundering-herd cost of many
//!   over-provisioned REST workers.
//!
//! This module is a thin, opt-in upgrade. A gateway is probed **once** per client via
//! `GET /v2/topology`; the response carries a `nano` object only on a nanobpmn gateway
//! ([`detect`]). Against stock Camunda the probe finds no `nano` field and the SDK
//! stays on its byte-identical REST path. The behaviour is gated by
//! `CAMUNDA_FALCON` (default on; set `off`/`false`/`0` to force pure REST) or
//! `CAMUNDA_FORCE_REST=1` (semantic alias for "even if the gateway advertises
//! Falcon, don't use it" — useful when a proxy blocks WebSockets).
//!
//! An `https://` REST address upgrades to `wss://`. The TLS connector is built from the
//! same material as the REST client (`CAMUNDA_MTLS_CA[_PATH]`, `CAMUNDA_MTLS_CERT` /
//! `CAMUNDA_MTLS_KEY`; see `tls::TlsMaterial`), so server-only TLS and mutual TLS work
//! over Falcon exactly as over REST. `wss://` needs the `rustls` feature (the default);
//! a `native-tls`-only build stays on REST against a TLS gateway.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Map, Value};
use tokio::sync::{mpsc, oneshot, Notify};
use tokio_tungstenite::tungstenite::Message;

use camunda_orchestration_api_client::models;

use super::errors::{CamundaError, Result};
use super::random::Random;
use super::retry::Attempt;

/// Default Falcon command-stream path advertised by a nanobpmn gateway.
const DEFAULT_COMMAND_STREAM_PATH: &str = "/falcon";

/// How long to wait for a create `CommandResult` before giving up.
const CREATE_ACK_TIMEOUT: Duration = Duration::from_secs(30);

/// Detected nanobpmn capabilities, derived from `GET /v2/topology`.
#[derive(Debug, Clone)]
pub struct FalconCaps {
    /// Command-stream WebSocket URLs for every node in the cluster (the failover
    /// directory). Single-element for a single-node gateway. The transport picks one at
    /// random on connect and fails over to another on disconnect.
    pub endpoints: Vec<String>,
    /// The TLS connector for `wss://` endpoints (plain for `ws://`).
    pub tls: FalconTls,
}

/// How a command-stream link secures its socket: plain `ws://`, or a rustls `wss://`
/// connector built from the REST client's TLS material (`tls::falcon_rustls_config`).
#[derive(Clone, Default)]
pub struct FalconTls {
    /// The rustls client configuration for `wss://`; `None` for plaintext `ws://`.
    #[cfg(feature = "rustls")]
    config: Option<Arc<rustls::ClientConfig>>,
}

impl FalconTls {
    /// Plaintext `ws://` (no TLS connector).
    pub fn plain() -> Self {
        Self::default()
    }

    /// A `wss://` connector from a rustls client configuration.
    #[cfg(feature = "rustls")]
    pub fn rustls(config: Arc<rustls::ClientConfig>) -> Self {
        Self {
            config: Some(config),
        }
    }

    /// Whether a TLS connector is configured.
    pub fn is_tls(&self) -> bool {
        #[cfg(feature = "rustls")]
        {
            self.config.is_some()
        }
        #[cfg(not(feature = "rustls"))]
        {
            false
        }
    }

    /// Build the `wss://` connector for `rest_address` from `material`, the TLS material
    /// the REST client was built from (resolved once, at client construction, so REST
    /// and Falcon cannot see different file contents). Returns [`FalconTls::plain`] for a non-`https://`
    /// address, and `None` when an `https://` gateway cannot be reached over `wss://`
    /// (no `rustls` backend, or the TLS material does not build); the caller then stays on
    /// REST.
    pub(crate) fn for_address(
        rest_address: &str,
        material: &super::tls::TlsMaterial,
    ) -> Option<Self> {
        if !is_https(rest_address) {
            return Some(Self::plain());
        }
        #[cfg(feature = "rustls")]
        {
            match super::tls::falcon_rustls_config(material) {
                Ok(config) => Some(Self::rustls(config)),
                Err(e) => {
                    tracing::warn!(error = %e, "falcon wss:// TLS setup failed; staying on REST");
                    None
                }
            }
        }
        #[cfg(not(feature = "rustls"))]
        {
            let _ = material;
            tracing::debug!("falcon wss:// needs the `rustls` feature; staying on REST");
            None
        }
    }
}

impl std::fmt::Debug for FalconTls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FalconTls")
            .field("tls", &self.is_tls())
            .finish()
    }
}

/// Whether `address` uses the `https` scheme.
fn is_https(address: &str) -> bool {
    address
        .trim_start()
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
}

/// Returns `false` when the Falcon transport must be off:
///
/// * `CAMUNDA_FORCE_REST` is truthy (any value except `0`/`off`/`false`/`no`), *or*
/// * `CAMUNDA_FALCON` is explicitly falsy (`0`/`off`/`false`/`no`).
///
/// Otherwise returns `true`. `CAMUNDA_FORCE_REST` is a semantic alias for
/// "use plain REST even if the gateway advertises Falcon", intended for
/// environments where WebSockets are blocked (corporate proxies etc.).
pub fn command_stream_enabled() -> bool {
    command_stream_enabled_from(
        std::env::var("CAMUNDA_FALCON").ok().as_deref(),
        std::env::var("CAMUNDA_FORCE_REST").ok().as_deref(),
    )
}

/// Pure decision behind [`command_stream_enabled`], given the values of
/// `CAMUNDA_FALCON` and `CAMUNDA_FORCE_REST` (`None` when unset).
fn command_stream_enabled_from(falcon: Option<&str>, force_rest: Option<&str>) -> bool {
    fn is_truthy(v: &str) -> bool {
        !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "" | "0" | "off" | "false" | "no"
        )
    }
    if force_rest.is_some_and(is_truthy) {
        return false;
    }
    falcon.is_none_or(is_truthy)
}

/// Probe a gateway's `/v2/topology` for the `nano` advertisement.
///
/// Returns `None` for stock Camunda (no `nano` field), when the command stream is
/// disabled by config, when an `https://` gateway has no usable `wss://` connector, or on
/// any error — in every case the caller falls back to REST, so detection never fails a
/// request.
///
/// `bearer` is the static bearer token (the `BEARER` strategy): when set the probe carries
/// `Authorization: Bearer <token>`, which a Nano >= 0.16.0 gateway requires from
/// non-loopback peers.
///
/// `tls` is the connector for the command-stream links, built by the client from the same
/// TLS material as its REST transport; `None` means no Falcon transport can match the REST
/// one (e.g. an `https://` gateway behind a caller-supplied HTTP client whose TLS policy
/// the SDK cannot see), so the client stays on REST.
pub async fn detect(
    rest_address: &str,
    exact: bool,
    http: &reqwest::Client,
    bearer: Option<&str>,
    tls: Option<FalconTls>,
) -> Option<FalconCaps> {
    if !command_stream_enabled() {
        return None;
    }
    let tls = tls?;
    probe_topology(rest_address, exact, http, bearer, tls).await
}

/// Upper bound on reading a non-2xx topology body to reuse its connection.
const ERROR_BODY_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// The environment-independent part of [`detect`]: probe `/topology` regardless of the
/// `CAMUNDA_FALCON` / `CAMUNDA_FORCE_REST` flags.
async fn probe_topology(
    rest_address: &str,
    exact: bool,
    http: &reqwest::Client,
    bearer: Option<&str>,
    tls: FalconTls,
) -> Option<FalconCaps> {
    let url = format!("{}/topology", rest_address.trim_end_matches('/'));
    let mut req = http.get(&url);
    if let Some(token) = bearer {
        req = req.bearer_auth(token);
    }
    let resp = req.send().await.ok()?;
    if !resp.status().is_success() {
        // Read the body so the connection goes back to the pool instead of being closed,
        // but bounded: a gateway that stalls the body must not hold capability detection
        // open. On expiry the connection is dropped (closed) and we fall back to REST.
        let _ = tokio::time::timeout(ERROR_BODY_DRAIN_TIMEOUT, resp.bytes()).await;
        return None;
    }
    let body: Value = resp.json().await.ok()?;
    let nano = body.get("nano")?;
    if nano.is_null() {
        return None;
    }
    let command_stream_path = nano
        .get("falconPath")
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_COMMAND_STREAM_PATH)
        .to_string();
    let endpoints = endpoints_from_topology(rest_address, exact, &command_stream_path, &body);
    Some(FalconCaps { endpoints, tls })
}

/// Build the command-stream failover directory from a `/v2/topology` body.
///
/// Every `brokers[].host:port` becomes a `ws://host:port<path>` endpoint (`wss://` when
/// the gateway was reached over `https://`). A broker may
/// report itself as `0.0.0.0` (the self placeholder); that host is replaced with the host
/// we actually reached the gateway on, so the directory is dialable from the client. The
/// address we connected to is always included as a fallback, and the list is de-duplicated.
/// A single-node gateway yields a one-element directory (today's behaviour).
fn endpoints_from_topology(
    rest_address: &str,
    exact: bool,
    path: &str,
    body: &Value,
) -> Vec<String> {
    let connect_host = host_of(rest_address);
    let scheme = if is_https(rest_address) { "wss" } else { "ws" };
    let mut out: Vec<String> = Vec::new();
    let mut push = |url: String| {
        if !out.contains(&url) {
            out.push(url);
        }
    };

    // The address the client was configured with is always a valid entry.
    push(ws_url(rest_address, exact, path));

    if let Some(brokers) = body.get("brokers").and_then(Value::as_array) {
        for b in brokers {
            let host = b.get("host").and_then(Value::as_str).unwrap_or("");
            let port = b.get("port").and_then(Value::as_i64).unwrap_or(0);
            if port == 0 {
                continue;
            }
            // Replace the self/unspecified placeholder with the reachable host.
            let host = if host.is_empty() || host == "0.0.0.0" || host == "::" || host == "[::]" {
                connect_host.as_deref().unwrap_or("127.0.0.1")
            } else {
                host
            };
            push(format!("{scheme}://{host}:{port}{path}"));
        }
    }

    out
}

/// Extract the bare host of a `scheme://host:port[/...]` address.
fn host_of(address: &str) -> Option<String> {
    let after = address
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(address);
    let authority = after.split(['/', '?']).next().unwrap_or(after);
    // Strip any :port (IPv6 literals are out of scope for the local-cluster demo).
    let host = authority
        .rsplit_once(':')
        .map(|(h, _)| h)
        .unwrap_or(authority);
    if host.is_empty() {
        None
    } else {
        Some(host.to_string())
    }
}

/// Reduce a `scheme://authority[/path][?query]` address to its `scheme://authority`
/// origin. An address without a `://` scheme (or without a path/query after the
/// authority) is returned unchanged.
fn origin_of(address: &str) -> &str {
    match address.split_once("://") {
        Some((scheme, rest)) => {
            let authority = rest.split(['/', '?']).next().unwrap_or(rest);
            if authority.len() == rest.len() {
                // No path/query after the authority: nothing to strip.
                address
            } else {
                &address[..scheme.len() + "://".len() + authority.len()]
            }
        }
        None => address,
    }
}

/// Derive the command-stream WebSocket URL from the REST address.
///
/// `rest_address` is normalised to `<scheme>://host:port/v2` by default; the command
/// stream lives at `ws://host:port<path>` (the `/v2` prefix is stripped and `http`→`ws`).
///
/// When `CAMUNDA_REST_ADDRESS_EXACT` opted out of the `/v2` suffix (`exact` is `true`),
/// `rest_address` may carry an arbitrary gateway base path (e.g. `http://host/custom`,
/// or even one that itself ends in `/v2` like `http://host/custom/v2`). That path is a
/// *REST* prefix owned by the reverse proxy — the command stream is not served under it —
/// so in exact mode the address is reduced to the bare origin regardless of its path:
/// with `http://host/custom` and an advertised `/falcon` path this yields
/// `ws://host/falcon`, not `ws://host/custom/falcon`. The `/v2`-suffix stripping is used
/// only when `exact` is `false`, so an exact path ending in `/v2` is not misclassified.
pub fn ws_url(rest_address: &str, exact: bool, path: &str) -> String {
    let trimmed = rest_address.trim_end_matches('/');
    // Strip the REST base path. In exact mode the entire non-root path is a gateway REST
    // prefix, so reduce to the bare origin; otherwise strip only the well-known `/v2`
    // suffix (keying on the suffix alone would misclassify an exact path ending in `/v2`).
    let origin: &str = if exact {
        origin_of(trimmed)
    } else {
        trimmed.strip_suffix("/v2").unwrap_or(trimmed)
    };
    let origin = origin.trim_start();
    let strip_scheme = |scheme: &str| {
        origin
            .get(..scheme.len())
            .filter(|p| p.eq_ignore_ascii_case(scheme))
            .map(|_| &origin[scheme.len()..])
    };
    let ws_origin = if let Some(rest) = strip_scheme("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = strip_scheme("http://") {
        format!("ws://{rest}")
    } else {
        origin.to_string()
    };
    let path = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };
    format!("{ws_origin}{path}")
}

/// The writer sender and decoded-frame receiver produced by [`dial`].
type DialPair = (
    mpsc::UnboundedSender<Message>,
    mpsc::UnboundedReceiver<Value>,
);

/// Open a command-stream WebSocket and split it into a writer task (fed by the returned
/// sender) and a reader task that decodes server frames into the returned channel.
///
/// Heartbeats and Pings are answered inline by the reader (so the gateway doesn't reap an
/// idle socket). Heartbeats are additionally forwarded as liveness ticks so the
/// [`SupervisedLink`] supervisor's read-idle timer treats a quiet-but-healthy link as
/// alive (it discards them before the client hooks); every other text frame is forwarded
/// as parsed JSON. When the socket closes or errors, the frame channel ends (`recv()`
/// yields `None`), which the supervisor treats as a disconnect.
async fn dial(url: &str, bearer: Option<&str>, tls: &FalconTls) -> Result<DialPair> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut request = url
        .into_client_request()
        .map_err(|e| CamundaError::Config(format!("falcon connect failed: {e}")))?;
    if let Some(token) = bearer {
        let value = format!("Bearer {token}").parse().map_err(|_| {
            CamundaError::Config("falcon connect failed: invalid bearer token header".into())
        })?;
        request.headers_mut().insert("authorization", value);
    }
    #[cfg(feature = "rustls")]
    let connecting = tokio_tungstenite::connect_async_tls_with_config(
        request,
        None,
        false,
        tls.config.clone().map(tokio_tungstenite::Connector::Rustls),
    );
    // Without the `rustls` feature `FalconTls` is always plain (an `https://` gateway
    // stays on REST), so a plain connect is all that is needed.
    #[cfg(not(feature = "rustls"))]
    let connecting = {
        let _ = tls;
        tokio_tungstenite::connect_async(request)
    };
    let (ws, _resp) = connecting
        .await
        .map_err(|e| CamundaError::Config(format!("falcon connect failed: {e}")))?;
    let (mut sink, mut stream) = ws.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
    let (frame_tx, frame_rx) = mpsc::unbounded_channel::<Value>();

    // Writer task: forward queued frames to the socket.
    tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if sink.send(msg).await.is_err() {
                break;
            }
        }
        let _ = sink.close().await;
    });

    // Reader task: decode text frames, auto-answer heartbeats/pings, forward everything.
    let writer = tx.clone();
    tokio::spawn(async move {
        while let Some(Ok(msg)) = stream.next().await {
            match msg {
                Message::Text(text) => {
                    if let Ok(value) = serde_json::from_str::<Value>(&text) {
                        if value.get("type").and_then(Value::as_str) == Some("heartbeat") {
                            // Answer so the gateway's phantom-connection reaper keeps us.
                            let _ = writer.send(Message::Text(r#"{"type":"heartbeat"}"#.into()));
                            // Then fall through and forward the heartbeat too: the
                            // supervisor uses it as a liveness tick to reset its read-idle
                            // timer (a quiet-but-healthy link must not be mistaken for a
                            // dead node) and discards it before the client frame hooks.
                        }
                        if frame_tx.send(value).is_err() {
                            break;
                        }
                    }
                }
                Message::Ping(p) => {
                    let _ = writer.send(Message::Pong(p));
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
        // Dropping frame_tx here ends the supervisor's `recv()` => disconnect.
    });

    Ok((tx, frame_rx))
}

/// Assumed heartbeat cadence (ms) before the gateway's `Welcome` advertises the real
/// one. Mirrors the gateway default; the derived idle timeout is refined the moment the
/// first `Welcome` frame lands.
const DEFAULT_HEARTBEAT_MS: u64 = 15_000;
/// Missed-heartbeat tolerance before a silent link is declared dead. Matches the
/// gateway's own phantom-connection reaper (`LIVENESS_TIMEOUT_MS = 3 × HEARTBEAT_MS`),
/// so client and server agree on when a quiet link is actually gone.
const IDLE_HEARTBEAT_MULT: u64 = 3;

/// Read-idle timeout: with no frame — not even a heartbeat — for this long, the link
/// assumes the node is gone (paused / partitioned) and fails over. Derived from the
/// gateway's advertised heartbeat cadence as `3 × heartbeat_ms`, so a healthy link that
/// is merely quiet (backpressured, or with no jobs to deliver) is never mistaken for a
/// dead node. The earlier flat 4 s default failed over on ordinary backpressure silence
/// (the gateway heartbeats only every 15 s), storming reconnects across the cluster and
/// starving job dispatch. Overridable via `FALCON_LINK_IDLE_MS`.
fn link_idle(heartbeat_ms: u64) -> Duration {
    let override_ms = std::env::var("FALCON_LINK_IDLE_MS")
        .ok()
        .and_then(|v| v.parse().ok());
    link_idle_inner(heartbeat_ms, override_ms)
}

/// Pure core of [`link_idle`] (env override injected) so it is unit-testable without
/// touching process environment.
fn link_idle_inner(heartbeat_ms: u64, override_ms: Option<u64>) -> Duration {
    if let Some(ms) = override_ms {
        return Duration::from_millis(ms);
    }
    let hb = if heartbeat_ms == 0 {
        DEFAULT_HEARTBEAT_MS
    } else {
        heartbeat_ms
    };
    Duration::from_millis(hb.saturating_mul(IDLE_HEARTBEAT_MULT))
}

/// Handle one decoded server frame.
type FrameHook = Box<dyn Fn(&Value) + Send + Sync>;
/// Called right after a (re)connection, with the live writer — used to (re)send the
/// worker subscription so a failed-over worker keeps receiving jobs.
type ConnectHook = Box<dyn Fn(&mpsc::UnboundedSender<Message>) + Send + Sync>;
/// Called on every disconnect — used to fail in-flight waiters promptly.
type DisconnectHook = Box<dyn Fn() + Send + Sync>;

/// Reconnect / failover policy of a Falcon link, fed to the `falconLink` kernel
/// ([`crate::runtime::contract`]'s `FalconLink`). The defaults are the Ada contract's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FalconLinkConfig {
    /// First reconnect backoff (doubles per failure).
    pub reconnect_base_ms: u64,
    /// Reconnect backoff ceiling.
    pub reconnect_cap_ms: u64,
    /// Consecutive failed reconnects before giving up on the link.
    pub max_failures: u32,
    /// After giving up, wait this long and probe again (0: never).
    pub reprobe_ms: u64,
    /// A link up this long counts as stable: the failure streak and backoff reset.
    pub min_up_ms: u64,
}

impl Default for FalconLinkConfig {
    fn default() -> Self {
        FalconLinkConfig {
            reconnect_base_ms: 250,
            reconnect_cap_ms: 30_000,
            max_failures: 6,
            reprobe_ms: 30_000,
            min_up_ms: 5_000,
        }
    }
}

/// Hooks the [`SupervisedLink`] supervisor invokes across the connection lifecycle.
struct LinkHooks {
    on_frame: FrameHook,
    on_connect: ConnectHook,
    on_disconnect: DisconnectHook,
    /// Called when the link gives up reconnecting (REST-only until a re-probe succeeds):
    /// used to wake waiters that would otherwise block on a link that is not coming back.
    on_rest_only: DisconnectHook,
}

/// Shared, swappable state for a reconnecting command-stream link.
struct LinkInner {
    /// Current live writer; `None` while disconnected/reconnecting.
    writer: Mutex<Option<mpsc::UnboundedSender<Message>>>,
    /// The failover directory (≥1 endpoint).
    endpoints: Vec<String>,
    /// Endpoint currently connected (for observability).
    current: Mutex<Option<String>>,
    /// Total successful (re)connections; `connects - 1` = failovers.
    connects: AtomicU64,
    /// Picks the endpoint to dial on each (re)connect.
    random: Arc<dyn Random>,
    /// Static bearer token sent on every WebSocket upgrade (`BEARER` strategy).
    bearer: Option<String>,
    /// TLS connector for `wss://` endpoints.
    tls: FalconTls,
    /// Reconnect / give-up policy.
    policy: FalconLinkConfig,
    /// Whether the link gave up reconnecting: consumers use REST until a re-probe
    /// reconnects (or for good when the policy does not re-probe).
    rest_only: AtomicBool,
}

/// A command-stream link that transparently fails over across a directory of nodes.
///
/// A background supervisor keeps exactly one socket alive: it picks an endpoint at random,
/// runs it until a disconnect or a read-idle timeout, then re-picks (avoiding the node
/// that just failed) and reconnects — re-running `on_connect`. Because any nanobpmn gateway
/// is a full proxy (create-forwarding + cluster-wide job aggregation), reconnecting to any
/// survivor restores whole-cluster access; rebalancing happens server-side.
struct SupervisedLink {
    inner: Arc<LinkInner>,
}

impl SupervisedLink {
    /// Start the supervisor and wait for the first connection before returning, so the
    /// caller can immediately send (e.g. the initial subscribe was already issued by
    /// `on_connect`).
    async fn start(
        endpoints: Vec<String>,
        hooks: LinkHooks,
        random: Arc<dyn Random>,
        bearer: Option<String>,
        tls: FalconTls,
        policy: FalconLinkConfig,
    ) -> Result<SupervisedLink> {
        debug_assert!(!endpoints.is_empty());
        let inner = Arc::new(LinkInner {
            writer: Mutex::new(None),
            endpoints,
            current: Mutex::new(None),
            connects: AtomicU64::new(0),
            random,
            bearer,
            tls,
            policy,
            rest_only: AtomicBool::new(false),
        });
        let (ready_tx, ready_rx) = oneshot::channel::<Result<()>>();
        let sup = inner.clone();
        tokio::spawn(async move {
            supervise(sup, hooks, ready_tx).await;
        });
        // Surface the first connect result (so a bad address still fails fast → REST).
        match ready_rx.await {
            Ok(Ok(())) => Ok(SupervisedLink { inner }),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(CamundaError::Config("falcon link supervisor exited".into())),
        }
    }

    /// Whether the link gave up reconnecting and its consumers should use REST.
    fn is_rest_only(&self) -> bool {
        self.inner.rest_only.load(Ordering::SeqCst)
    }

    /// Send a frame on the current socket. Returns an error while disconnected.
    fn send(&self, msg: Message) -> Result<()> {
        let guard = self.inner.writer.lock().unwrap();
        match guard.as_ref() {
            Some(tx) => tx
                .send(msg)
                .map_err(|_| CamundaError::Config("falcon stream closed".into())),
            None => Err(CamundaError::Config("falcon stream reconnecting".into())),
        }
    }

    /// Run `settle` and then send `msg`, both under the writer lock that a (re)connect
    /// holds while it publishes the writer and runs `on_connect`. While disconnected,
    /// `settle` still runs and nothing is sent: the next connect's snapshot covers it.
    fn send_settled(&self, settle: impl FnOnce(), msg: Message) -> Result<()> {
        let guard = self.inner.writer.lock().unwrap();
        settle();
        match guard.as_ref() {
            Some(tx) => tx
                .send(msg)
                .map_err(|_| CamundaError::Config("falcon stream closed".into())),
            None => Err(CamundaError::Config("falcon stream reconnecting".into())),
        }
    }
}

/// Pick the endpoint the uniform draw `u` in `[0, 1)` selects, avoiding `avoid` (the node
/// that just failed) when the directory has more than one entry.
fn pick_endpoint<'a>(endpoints: &'a [String], avoid: Option<&str>, u: f64) -> &'a str {
    if endpoints.len() == 1 {
        return &endpoints[0];
    }
    let start = (u * endpoints.len() as f64) as usize;
    for i in 0..endpoints.len() {
        let cand = &endpoints[(start + i) % endpoints.len()];
        if Some(cand.as_str()) != avoid {
            return cand;
        }
    }
    &endpoints[start]
}

/// The reconnect loop. Runs until the process ends (the link lives for the client's life).
async fn supervise(inner: Arc<LinkInner>, hooks: LinkHooks, ready_tx: oneshot::Sender<Result<()>>) {
    use crate::runtime::contract::{FalconLink, LinkAction, LinkEvent};
    // Falcon is deliberately still on real time (see the sleep below): the kernel's clock
    // is milliseconds since the supervisor started.
    #[allow(clippy::disallowed_methods)]
    let t0 = std::time::Instant::now();
    let now_ms = move || t0.elapsed().as_millis() as u64;
    let p = inner.policy;
    let mut kernel = FalconLink::new(
        p.reconnect_base_ms,
        p.reconnect_cap_ms,
        p.max_failures,
        p.reprobe_ms,
        p.min_up_ms,
        now_ms(),
    );
    let mut idle = link_idle(DEFAULT_HEARTBEAT_MS);
    let mut last_failed: Option<String> = None;
    let mut ready_tx = Some(ready_tx);

    loop {
        let url = pick_endpoint(
            &inner.endpoints,
            last_failed.as_deref(),
            inner.random.next_f64(),
        )
        .to_string();
        let dialed = dial(&url, inner.bearer.as_deref(), &inner.tls).await;
        let ok = dialed.is_ok();
        // Probing (first dial or a re-probe after giving up) or Reconnecting.
        let probing = kernel.phase == crate::runtime::contract::LinkPhase::Probing;
        let event = match (probing, ok) {
            (true, true) => LinkEvent::ProbeOk,
            (true, false) => LinkEvent::ProbeRejected,
            (false, true) => LinkEvent::ReconnectOk,
            (false, false) => LinkEvent::ReconnectFailed,
        };
        match dialed {
            Ok((tx, mut frames)) => {
                kernel.step(event, now_ms());
                if inner.rest_only.swap(false, Ordering::SeqCst) {
                    tracing::info!(endpoint = %url, "falcon link re-probe succeeded; leaving REST-only mode");
                }
                {
                    // Publish the writer and run `on_connect` under one writer lock, so a
                    // concurrent `send_settled` either lands before the subscribe snapshot
                    // (and is counted in it) or after it (on this connection) -- never both.
                    let mut writer = inner.writer.lock().unwrap();
                    *writer = Some(tx.clone());
                    (hooks.on_connect)(&tx);
                }
                *inner.current.lock().unwrap() = Some(url.clone());
                let n = inner.connects.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1 {
                    if let Some(rt) = ready_tx.take() {
                        let _ = rt.send(Ok(()));
                    }
                } else {
                    tracing::info!(endpoint = %url, failovers = n - 1, "falcon link reconnected");
                }

                // Pump frames; a read-idle timeout means the node went away silently.
                loop {
                    match tokio::time::timeout(idle, frames.recv()).await {
                        Ok(Some(frame)) => {
                            // A link up for `min_up_ms` resets the failure streak.
                            kernel.step(LinkEvent::Tick, now_ms());
                            match frame.get("type").and_then(Value::as_str) {
                                // Liveness only: receiving it already reset the idle
                                // timer above — do not surface it to the client hooks.
                                Some("heartbeat") => continue,
                                // The gateway advertises its real heartbeat cadence in
                                // Welcome; refine the idle timeout to 3× it (matching the
                                // gateway's reaper). Still delivered to the hooks so the
                                // producer seeds its submission-credit window.
                                Some("welcome") => {
                                    if let Some(ms) =
                                        frame.get("heartbeatMs").and_then(Value::as_u64)
                                    {
                                        idle = link_idle(ms);
                                    }
                                }
                                _ => {}
                            }
                            (hooks.on_frame)(&frame);
                        }
                        Ok(None) => break, // socket closed
                        Err(_) => {
                            tracing::warn!(endpoint = %url, "falcon link idle timeout; failing over");
                            break;
                        }
                    }
                }

                *inner.writer.lock().unwrap() = None;
                (hooks.on_disconnect)();
                last_failed = Some(url);
                kernel.step(LinkEvent::Tick, now_ms());
                kernel.step(LinkEvent::LinkLost, now_ms());
            }
            Err(e) => {
                // First-ever connection failed: report so the client falls back to REST.
                if let Some(rt) = ready_tx.take() {
                    let _ = rt.send(Err(e));
                    return;
                }
                last_failed = Some(url);
                let out = kernel.step(event, now_ms());
                if out.log_give_up {
                    tracing::warn!(
                        failures = p.max_failures,
                        reprobe_ms = p.reprobe_ms,
                        "falcon link gave up reconnecting"
                    );
                }
                // `UseRest` (give-up, or a rejected re-probe): consumers switch to REST
                // until a re-probe reconnects.
                if kernel.phase == crate::runtime::contract::LinkPhase::RestOnly
                    && !inner.rest_only.swap(true, Ordering::SeqCst)
                {
                    (hooks.on_rest_only)();
                }
            }
        }

        // Wait out the kernel's backoff (jittered in [wait_min, wait_max]), then tick it
        // until it asks to dial again. Rest-only without a re-probe ends the supervisor.
        loop {
            if kernel.phase == crate::runtime::contract::LinkPhase::RestOnly
                && (!kernel.supported || p.reprobe_ms == 0)
            {
                return;
            }
            let (lo, hi) = (kernel.wait_min_ms, kernel.wait_max_ms);
            let wait = lo + ((hi.saturating_sub(lo)) as f64 * inner.random.next_f64()) as u64;
            let waited = now_ms().saturating_sub(kernel.since_ms);
            // Falcon is deliberately still on real time: this sleep shares `supervise`
            // with five `tokio::time::timeout` I/O bounds, and injecting a clock here
            // means threading one through `LinkInner` and both `start` signatures.
            // Tracked as its own slice rather than half-converting the module.
            #[allow(clippy::disallowed_methods)]
            tokio::time::sleep(Duration::from_millis(wait.saturating_sub(waited).max(1))).await;
            if kernel.step(LinkEvent::Tick, now_ms()).action == LinkAction::Dial {
                break;
            }
        }
    }
}

// ----------------------------------------------------------------------------
// Producer (create-over-stream)
// ----------------------------------------------------------------------------

/// Outcome of a create over the command stream.
pub struct CreateOutcome {
    pub process_instance_key: String,
    pub process_completed: bool,
    /// The BPMN process name from the gateway's ack. Empty when the ack does not carry
    /// it, which reads the same as a process with no name (the REST result's meaning).
    pub process_name: String,
    /// Output variables, populated only for `awaitCompletion` creates.
    pub variables: Option<Value>,
}

impl CreateOutcome {
    /// Reads the fields of a successful create ack (`commandResult` body).
    fn from_ack(body: &Value) -> Self {
        let str_field = |name: &str| {
            body.get(name)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        CreateOutcome {
            process_instance_key: str_field("processInstanceKey"),
            process_completed: body
                .get("processCompleted")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            process_name: str_field("processName"),
            variables: None,
        }
    }
}

struct PendingCreate {
    ack: oneshot::Sender<(u16, Value)>,
}

/// Shared state between [`FalconProducer`]'s public surface and its reader task. Kept in
/// its own `Arc` so the reader closure can capture it directly (no self-reference).
struct ProducerShared {
    credits: AtomicI64,
    credit_ready: Notify,
    pending: Mutex<HashMap<u64, PendingCreate>>,
    await_pending: Mutex<HashMap<u64, oneshot::Sender<(bool, Value)>>>,
}

impl ProducerShared {
    fn on_frame(&self, frame: &Value) {
        match frame.get("type").and_then(Value::as_str) {
            Some("welcome") => {
                if let Some(n) = frame.get("submissionCredits").and_then(Value::as_i64) {
                    self.credits.fetch_add(n, Ordering::SeqCst);
                    self.credit_ready.notify_waiters();
                }
            }
            Some("submissionCredits") => {
                if let Some(n) = frame.get("n").and_then(Value::as_i64) {
                    self.credits.fetch_add(n, Ordering::SeqCst);
                    self.credit_ready.notify_waiters();
                }
            }
            Some("commandResult") => {
                if let Some(corr) = frame.get("corr").and_then(Value::as_u64) {
                    let status = frame.get("status").and_then(Value::as_u64).unwrap_or(500) as u16;
                    let body = frame.get("body").cloned().unwrap_or(Value::Null);
                    if let Some(p) = self.pending.lock().unwrap().remove(&corr) {
                        let _ = p.ack.send((status, body));
                    }
                }
            }
            Some("instanceCompleted") => {
                if let Some(corr) = frame.get("corr").and_then(Value::as_u64) {
                    let completed = frame
                        .get("processCompleted")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let variables = frame.get("variables").cloned().unwrap_or(Value::Null);
                    if let Some(tx) = self.await_pending.lock().unwrap().remove(&corr) {
                        let _ = tx.send((completed, variables));
                    }
                }
            }
            _ => {}
        }
    }

    /// On disconnect: reset the credit window (the next `Welcome` re-grants a fresh one)
    /// and fail every in-flight create promptly, so callers see an error and retry on the
    /// failed-over socket instead of blocking on a `CommandResult` that will never arrive.
    fn on_disconnect(&self) {
        self.credits.store(0, Ordering::SeqCst);
        self.pending.lock().unwrap().clear();
        self.await_pending.lock().unwrap().clear();
    }
}

/// A persistent, credit-metered create producer over a single command-stream socket.
///
/// Cloneable handles share one socket. Creation is gated on the server-granted
/// submission-credit window: when credits are exhausted, [`FalconProducer::create`]
/// *waits* (no `503`, no client-side retry) until the gateway replenishes.
pub struct FalconProducer {
    link: SupervisedLink,
    next_corr: AtomicU64,
    shared: Arc<ProducerShared>,
}

impl FalconProducer {
    /// Connect a new producer over the failover directory `endpoints` (≥1). The supervisor
    /// picks one at random and fails over to a survivor on disconnect.
    pub async fn start(
        endpoints: Vec<String>,
        random: Arc<dyn Random>,
        bearer: Option<String>,
        tls: FalconTls,
        policy: FalconLinkConfig,
    ) -> Result<Arc<FalconProducer>> {
        let shared = Arc::new(ProducerShared {
            credits: AtomicI64::new(0),
            credit_ready: Notify::new(),
            pending: Mutex::new(HashMap::new()),
            await_pending: Mutex::new(HashMap::new()),
        });

        let frame_shared = shared.clone();
        let disc_shared = shared.clone();
        let rest_shared = shared.clone();
        let hooks = LinkHooks {
            on_frame: Box::new(move |frame| frame_shared.on_frame(frame)),
            // The producer needs no re-handshake: each new connection's `Welcome` re-grants
            // a fresh submission-credit window.
            on_connect: Box::new(|_tx| {}),
            on_disconnect: Box::new(move || disc_shared.on_disconnect()),
            // Wake every create parked on the credit window so it falls back to REST.
            on_rest_only: Box::new(move || rest_shared.credit_ready.notify_waiters()),
        };
        let link = SupervisedLink::start(endpoints, hooks, random, bearer, tls, policy).await?;

        Ok(Arc::new(FalconProducer {
            link,
            next_corr: AtomicU64::new(1),
            shared,
        }))
    }

    /// Take one submission credit, waiting for the gateway to replenish when exhausted.
    /// Fails (nothing sent) once the link gives up reconnecting, so the caller uses REST.
    async fn acquire_credit(&self) -> Result<()> {
        let credits = &self.shared.credits;
        let credit_ready = &self.shared.credit_ready;
        loop {
            // Register interest with the Notify BEFORE checking credits. `notify_waiters`
            // (fired when a reconnect's Welcome re-grants the credit window) only wakes
            // waiters that are already registered, so checking first and awaiting second
            // would lose the wakeup and deadlock the producer across a failover.
            let notified = credit_ready.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if self.link.is_rest_only() {
                return Err(CamundaError::Config(
                    "falcon link gave up reconnecting; using REST".into(),
                ));
            }
            let mut cur = credits.load(Ordering::SeqCst);
            while cur > 0 {
                match credits.compare_exchange_weak(
                    cur,
                    cur - 1,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                ) {
                    Ok(_) => return Ok(()),
                    Err(actual) => cur = actual,
                }
            }
            notified.await;
        }
    }

    /// Create a process instance over the command stream.
    ///
    /// A failure after the frame was sent (a lost or timed-out acknowledgement) is a
    /// [`CamundaError::OutcomeUnknown`]: the instance may exist. A failure to send the
    /// frame is any other non-`Api` error.
    pub async fn create(
        &self,
        process_definition_id: Option<&str>,
        process_definition_key: Option<&str>,
        variables: Option<Map<String, Value>>,
        await_completion: bool,
        fetch_variables: Option<Vec<String>>,
        request_timeout: Option<i64>,
    ) -> Result<CreateOutcome> {
        self.acquire_credit().await?;
        let corr = self.next_corr.fetch_add(1, Ordering::SeqCst);

        let (ack_tx, ack_rx) = oneshot::channel();
        self.shared
            .pending
            .lock()
            .unwrap()
            .insert(corr, PendingCreate { ack: ack_tx });

        let await_rx = if await_completion {
            let (tx, rx) = oneshot::channel();
            self.shared.await_pending.lock().unwrap().insert(corr, tx);
            Some(rx)
        } else {
            None
        };

        let mut frame = json!({
            "type": "createInstance",
            "corr": corr,
            "awaitCompletion": await_completion,
        });
        let obj = frame.as_object_mut().unwrap();
        if let Some(id) = process_definition_id {
            obj.insert("processDefinitionId".into(), json!(id));
        }
        if let Some(key) = process_definition_key {
            obj.insert("processDefinitionKey".into(), json!(key));
        }
        if let Some(vars) = variables {
            obj.insert("variables".into(), Value::Object(vars));
        }
        if let Some(fv) = fetch_variables {
            obj.insert("fetchVariables".into(), json!(fv));
        }
        if let Some(rt) = request_timeout {
            obj.insert("requestTimeout".into(), json!(rt));
        }

        self.link
            .send(Message::Text(frame.to_string().into()))
            .inspect_err(|_| {
                // Reconnecting/closed: release the slots we reserved for this corr.
                self.shared.pending.lock().unwrap().remove(&corr);
                self.shared.await_pending.lock().unwrap().remove(&corr);
            })?;

        let (status, body) = tokio::time::timeout(CREATE_ACK_TIMEOUT, ack_rx)
            .await
            .map_err(|_| sent_but_unanswered("falcon create timed out"))?
            .map_err(|_| sent_but_unanswered("falcon stream closed"))?;

        if status != 200 {
            self.shared.await_pending.lock().unwrap().remove(&corr);
            let detail = match &body {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            return Err(CamundaError::Api {
                status,
                body: Some(detail),
            });
        }

        let mut outcome = CreateOutcome::from_ack(&body);

        if let Some(rx) = await_rx {
            // Bound the completion wait. `instanceCompleted` arrives only once a worker
            // finishes the job; if the owning node is paused/partitioned after the create
            // was acked, the frame may never arrive and no disconnect fires on this link.
            // Cap the wait at the caller's request timeout (a sane default otherwise) so a
            // stuck await-create errors and the caller can retry on a survivor instead of
            // blocking forever.
            let await_budget = request_timeout
                .filter(|ms| *ms > 0)
                .map(|ms| Duration::from_millis(ms as u64))
                .unwrap_or(CREATE_ACK_TIMEOUT);
            match tokio::time::timeout(await_budget, rx).await {
                Ok(Ok((completed, vars))) => {
                    outcome.process_completed = completed;
                    outcome.variables = Some(vars);
                }
                // Timed out, or the await channel was dropped on disconnect: surface an
                // error so the caller retries (the instance itself was created — the
                // gateway will still run it; this is an at-least-once create signal).
                _ => {
                    self.shared.await_pending.lock().unwrap().remove(&corr);
                    return Err(sent_but_unanswered(
                        "falcon await-completion timed out (node paused or partitioned)",
                    ));
                }
            }
        }

        Ok(outcome)
    }
}

// ----------------------------------------------------------------------------
// Stream job worker
// ----------------------------------------------------------------------------

/// How long a job command waits for its `commandResult` when the caller gives no bound.
pub(crate) const DEFAULT_JOB_COMMAND_ACK_TIMEOUT: Duration = Duration::from_secs(30);

/// Job commands sent on the worker link and still waiting for their `commandResult`, keyed
/// by `corr`. Shared between the worker's public surface and the link hooks.
#[derive(Default)]
struct WorkerCommands {
    pending: Mutex<HashMap<u64, oneshot::Sender<(u16, Value)>>>,
}

impl WorkerCommands {
    /// Settle the command a `commandResult` frame acknowledges.
    fn on_result(&self, frame: &Value) {
        let Some(corr) = frame.get("corr").and_then(Value::as_u64) else {
            return;
        };
        let status = frame.get("status").and_then(Value::as_u64).unwrap_or(500) as u16;
        let body = frame.get("body").cloned().unwrap_or(Value::Null);
        if let Some(tx) = self.pending.lock().unwrap().remove(&corr) {
            let _ = tx.send((status, body));
        }
    }

    /// The link dropped: every unacknowledged command now has an unknown outcome. Dropping
    /// the senders wakes each waiter with a closed channel.
    fn on_disconnect(&self) {
        self.pending.lock().unwrap().clear();
    }
}

/// A push-based job worker over a single command-stream socket.
///
/// Subscribes to one job type with an initial credit batch; the gateway pushes matching
/// jobs (each consuming a delivery credit). A job command (complete / fail / throwError)
/// carries a unique `corr` and settles only when the gateway acknowledges it with the
/// matching `commandResult`; only then is the job's delivery credit replenished. So jobs in
/// flight plus unacknowledged commands stay bounded by the initial credit window
/// (= `max_jobs_to_activate`).
pub struct FalconStreamWorker {
    link: SupervisedLink,
    jobs: tokio::sync::Mutex<mpsc::UnboundedReceiver<models::ActivatedJobResult>>,
    job_type: String,
    next_corr: AtomicU64,
    commands: Arc<WorkerCommands>,
    credits: Arc<DeliveryCredits>,
}

/// Delivery-credit accounting for one worker: the configured window and the jobs delivered
/// but not yet settled (buffered, running, or awaiting their command's ack).
struct DeliveryCredits {
    window: i64,
    outstanding: std::sync::atomic::AtomicI64,
}

impl DeliveryCredits {
    /// Credits to grant on a (re)subscribe: the window minus every delivery not yet
    /// settled. A reconnect must not re-grant the full window while jobs from the previous
    /// connection are still held, or the local job queue grows without bound; those jobs
    /// return their credit on the new connection once they settle.
    fn subscribe_credits(&self) -> i64 {
        (self.window - self.outstanding.load(Ordering::SeqCst).max(0)).max(0)
    }

    fn delivered(&self) {
        self.outstanding.fetch_add(1, Ordering::SeqCst);
    }

    fn settled(&self, n: i64) {
        let _ = self
            .outstanding
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |v| Some((v - n).max(0)));
    }
}

/// Delivery credits held outside the push path (REST activations during REST-only mode,
/// or buffered pushed jobs run over REST). Dropping it settles the credits and, when the
/// link is connected, grants them back to the gateway (`jobCredits`); while disconnected
/// it only settles, and the next subscribe snapshot covers it.
#[must_use = "the credits are returned as soon as the hold is dropped"]
pub(crate) struct CreditHold {
    credits: Arc<DeliveryCredits>,
    link: Arc<LinkInner>,
    job_type: String,
    count: u32,
}

impl CreditHold {
    /// The number of credits this hold still covers.
    pub(crate) fn count(&self) -> u32 {
        self.count
    }

    /// Split one credit off this hold, for one dispatched job.
    pub(crate) fn split_one(&mut self) -> CreditHold {
        let one = self.count.min(1);
        self.count -= one;
        CreditHold {
            credits: self.credits.clone(),
            link: self.link.clone(),
            job_type: self.job_type.clone(),
            count: one,
        }
    }
}

impl Drop for CreditHold {
    fn drop(&mut self) {
        if self.count == 0 {
            return;
        }
        let n = i64::from(self.count);
        let frame = json!({"type": "jobCredits", "jobType": self.job_type, "n": n});
        let credits = &self.credits;
        let link = SupervisedLink {
            inner: self.link.clone(),
        };
        let _ = link.send_settled(
            || credits.settled(n),
            Message::Text(frame.to_string().into()),
        );
    }
}

/// Removes a job command's correlation entry when its ack wait ends for any reason,
/// including cancellation (an aborted worker task), so `pending` never leaks an entry.
struct PendingGuard<'a> {
    commands: &'a WorkerCommands,
    corr: u64,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut pending) = self.commands.pending.lock() {
            pending.remove(&self.corr);
        }
    }
}

/// How a command-stream link dials: the endpoint picker and the optional static bearer
/// token sent on every WebSocket upgrade.
pub struct LinkSettings {
    /// Picks the endpoint to dial on each (re)connect.
    pub random: Arc<dyn Random>,
    /// Static bearer token (`BEARER` strategy).
    pub bearer: Option<String>,
    /// TLS connector for `wss://` endpoints ([`FalconCaps::tls`]).
    pub tls: FalconTls,
    /// Reconnect / give-up policy.
    pub policy: FalconLinkConfig,
}

impl FalconStreamWorker {
    /// Connect over the failover directory `endpoints` (≥1), subscribe to `job_type`, and
    /// start buffering pushed jobs. On failover the subscription is automatically re-sent to
    /// the survivor, so the worker keeps receiving jobs across a node pause/restart.
    pub async fn subscribe(
        endpoints: Vec<String>,
        job_type: &str,
        job_credits: i64,
        fetch_variable: Option<Vec<String>>,
        timeout_ms: Option<u64>,
        worker: Option<String>,
        link: LinkSettings,
    ) -> Result<FalconStreamWorker> {
        let LinkSettings {
            random,
            bearer,
            tls,
            policy,
        } = link;
        let (jobs_tx, jobs_rx) = mpsc::unbounded_channel::<models::ActivatedJobResult>();
        let commands = Arc::new(WorkerCommands::default());
        let credits = Arc::new(DeliveryCredits {
            window: job_credits,
            outstanding: std::sync::atomic::AtomicI64::new(0),
        });

        let frame_credits = credits.clone();
        let frame_commands = commands.clone();
        let on_frame = move |frame: &Value| match frame.get("type").and_then(Value::as_str) {
            Some("job") => {
                if let Some(job) = frame.get("job").cloned() {
                    if let Ok(activated) = serde_json::from_value::<models::ActivatedJobResult>(job)
                    {
                        frame_credits.delivered();
                        let _ = jobs_tx.send(activated);
                    }
                }
            }
            Some("commandResult") => frame_commands.on_result(frame),
            _ => {}
        };

        // Build the subscribe frame once; (re)send it on every (re)connection with the
        // credits not held by unsettled deliveries.
        let mut sub = json!({
            "type": "subscribe",
            "jobType": job_type,
            "jobCredits": job_credits,
        });
        let obj = sub.as_object_mut().unwrap();
        if let Some(fv) = fetch_variable {
            obj.insert("fetchVariable".into(), json!(fv));
        }
        if let Some(t) = timeout_ms {
            obj.insert("timeout".into(), json!(t));
        }
        if let Some(w) = worker {
            obj.insert("worker".into(), json!(w));
        }
        let connect_credits = credits.clone();
        let on_connect = move |tx: &mpsc::UnboundedSender<Message>| {
            let mut frame = sub.clone();
            frame["jobCredits"] = json!(connect_credits.subscribe_credits());
            let _ = tx.send(Message::Text(frame.to_string().into()));
        };

        let disc_commands = commands.clone();
        let hooks = LinkHooks {
            on_frame: Box::new(on_frame),
            on_connect: Box::new(on_connect),
            on_disconnect: Box::new(move || disc_commands.on_disconnect()),
            // The dispatch loop polls `is_rest_only` and switches to REST polling itself.
            on_rest_only: Box::new(|| {}),
        };
        let link = SupervisedLink::start(endpoints, hooks, random, bearer, tls, policy).await?;

        Ok(FalconStreamWorker {
            link,
            jobs: tokio::sync::Mutex::new(jobs_rx),
            job_type: job_type.to_string(),
            next_corr: AtomicU64::new(1),
            commands,
            credits,
        })
    }

    /// Whether the link gave up reconnecting: jobs must be polled over REST until a
    /// re-probe reconnects (the subscription is then re-sent automatically).
    pub fn is_rest_only(&self) -> bool {
        self.link.is_rest_only()
    }

    /// Await the next pushed job, or `None` if no job arrives within `wait`.
    pub async fn next_job(&self, wait: Duration) -> Option<models::ActivatedJobResult> {
        let mut rx = self.jobs.lock().await;
        tokio::time::timeout(wait, rx.recv())
            .await
            .unwrap_or_default()
    }

    /// Grant the gateway `n` more delivery credits for this worker's job type.
    pub fn replenish(&self, n: i64) {
        let frame = json!({"type": "jobCredits", "jobType": self.job_type, "n": n});
        let credits = &self.credits;
        let _ = self.link.send_settled(
            || credits.settled(n),
            Message::Text(frame.to_string().into()),
        );
    }

    /// Send one job-command frame with a fresh non-zero `corr` and wait for its
    /// `commandResult`. This is one attempt of the job-command retry rule:
    ///
    /// * 2xx ack -> [`Attempt::Sent`];
    /// * non-2xx ack -> `Err(CamundaError::Api { status, body })`;
    /// * link not connected (nothing sent) -> a synthetic `503`, i.e. *not applied*;
    /// * link dropped before the ack, or no ack within `ack_timeout` ->
    ///   [`Attempt::Unknown`]: the command may have been applied, never report success.
    ///
    /// Does not replenish the delivery credit: the caller settles the job.
    pub(crate) async fn send_command(
        &self,
        mut frame: Value,
        ack_timeout: Duration,
    ) -> Result<Attempt> {
        let corr = self.next_corr.fetch_add(1, Ordering::SeqCst);
        frame
            .as_object_mut()
            .expect("job command frames are objects")
            .insert("corr".into(), json!(corr));
        let (tx, rx) = oneshot::channel();
        {
            // Hold the pending-map lock across registration *and* enqueueing, so a
            // disconnect (which clears this map after dropping the writer) cannot clear
            // the waiter between the two and let the frame go out on the replacement
            // connection with no waiter for its ack. Lock order: pending -> writer; the
            // disconnect path releases the writer before taking pending, so no deadlock.
            let mut pending = self.commands.pending.lock().unwrap();
            if let Err(e) = self.link.send(Message::Text(frame.to_string().into())) {
                // Nothing left the client: the command was not applied, so it may be retried.
                return Err(CamundaError::Api {
                    status: 503,
                    body: Some(format!("{e}; job command not sent")),
                });
            }
            pending.insert(corr, tx);
        }
        let _guard = PendingGuard {
            commands: &self.commands,
            corr,
        };
        match tokio::time::timeout(ack_timeout, rx).await {
            Ok(Ok((status, body))) => {
                if (200..300).contains(&status) {
                    Ok(Attempt::Sent)
                } else {
                    let detail = match body {
                        Value::Null => None,
                        Value::String(s) => Some(s),
                        other => Some(other.to_string()),
                    };
                    Err(CamundaError::Api {
                        status,
                        body: detail,
                    })
                }
            }
            Ok(Err(_)) => Ok(Attempt::Unknown(CamundaError::Config(
                "falcon link dropped before the job command was acknowledged; outcome unknown"
                    .into(),
            ))),
            Err(_) => {
                // `_guard` removes the correlation entry, so a late ack finds no waiter.
                Ok(Attempt::Unknown(CamundaError::Config(format!(
                    "no falcon commandResult within {} ms; outcome unknown",
                    ack_timeout.as_millis()
                ))))
            }
        }
    }

    /// Hold `n` delivery credits for jobs activated over REST while the link is in
    /// REST-only mode, so a re-probe that reconnects re-subscribes with only the credits
    /// not held by REST activations or jobs. The window is shared across both transports:
    /// a REST job in flight is never doubled by a pushed one. Taken under the writer lock,
    /// so a concurrent (re)subscribe snapshot either counts it or precedes it.
    ///
    /// The hold covers at most the credits not already outstanding, so it may be smaller
    /// than `n` (even empty); the caller activates no more jobs than it holds.
    ///
    /// Returns `None` (reserving nothing) when a re-probe has already reconnected: the
    /// subscribe snapshot then gave the gateway these credits, so REST must not activate
    /// against them. The caller releases its slots and hands back to push dispatch.
    pub(crate) fn try_hold_credits(&self, n: u32) -> Option<CreditHold> {
        let n = {
            // A reconnect clears `rest_only` before it takes this lock to publish the writer
            // and snapshot the window, so seeing REST-only here means the snapshot follows
            // (and counts) this reservation.
            let _writer = self.link.inner.writer.lock().unwrap();
            if !self.link.is_rest_only() {
                return None;
            }
            // Bounded by the credits still free: a delivery buffered by a brief reconnect
            // holds a credit (but no worker slot), so slots alone would over-reserve.
            let free = u32::try_from(self.credits.subscribe_credits()).unwrap_or(u32::MAX);
            let n = n.min(free);
            self.credits
                .outstanding
                .fetch_add(i64::from(n), Ordering::SeqCst);
            n
        };
        Some(self.adopt_credits(n))
    }

    /// Unconditional hold, for tests that exercise the window accounting directly.
    #[cfg(test)]
    pub(crate) fn hold_credits(&self, n: u32) -> CreditHold {
        {
            let _writer = self.link.inner.writer.lock().unwrap();
            self.credits
                .outstanding
                .fetch_add(i64::from(n), Ordering::SeqCst);
        }
        self.adopt_credits(n)
    }

    /// A [`CreditHold`] over `n` credits already counted as outstanding (delivered jobs).
    fn adopt_credits(&self, n: u32) -> CreditHold {
        CreditHold {
            credits: self.credits.clone(),
            link: self.link.inner.clone(),
            job_type: self.job_type.clone(),
            count: n,
        }
    }

    /// Take every pushed job still buffered (not yet dispatched), each with a hold on its
    /// delivery credit. Used on the handover to REST polling, so buffered deliveries are
    /// run over REST now instead of sitting unread until a later re-probe hands them out
    /// after their activation deadline.
    pub(crate) fn take_buffered(&self) -> Vec<(models::ActivatedJobResult, CreditHold)> {
        let mut out = Vec::new();
        if let Ok(mut rx) = self.jobs.try_lock() {
            while let Ok(job) = rx.try_recv() {
                out.push((job, self.adopt_credits(1)));
            }
        }
        out
    }

    /// Force the link's REST-only flag (tests: simulate a give-up and a re-probe reconnect).
    #[cfg(test)]
    pub(crate) fn set_rest_only_for_test(&self, on: bool) {
        self.link.inner.rest_only.store(on, Ordering::SeqCst);
    }

    /// Number of job commands sent and not yet acknowledged (tests / observability).
    #[cfg(test)]
    pub(crate) fn unacknowledged(&self) -> usize {
        self.commands.pending.lock().unwrap().len()
    }

    /// Credits a (re)subscribe would grant now (tests / observability).
    #[cfg(test)]
    pub(crate) fn subscribe_credits(&self) -> i64 {
        self.credits.subscribe_credits()
    }
}

/// A `completeJob` frame (without `corr`; [`FalconStreamWorker::send_command`] assigns it).
///
/// Field names follow the REST `JobCompletionRequest`.
pub(crate) fn complete_frame(job_key: &str, variables: Option<Map<String, Value>>) -> Value {
    let mut frame = json!({"type": "completeJob", "jobKey": job_key});
    let obj = frame.as_object_mut().unwrap();
    if let Some(vars) = variables {
        obj.insert("variables".into(), Value::Object(vars));
    }
    frame
}

/// A `failJob` frame (without `corr`). Field names follow the REST `JobFailRequest`.
pub(crate) fn fail_frame(
    job_key: &str,
    retries: Option<i32>,
    error_message: Option<String>,
    retry_backoff_ms: Option<i64>,
) -> Value {
    let mut frame = json!({"type": "failJob", "jobKey": job_key});
    let obj = frame.as_object_mut().unwrap();
    if let Some(r) = retries {
        obj.insert("retries".into(), json!(r));
    }
    if let Some(m) = error_message {
        obj.insert("errorMessage".into(), json!(m));
    }
    if let Some(ms) = retry_backoff_ms {
        obj.insert("retryBackOff".into(), json!(ms));
    }
    frame
}

/// A `throwError` frame (without `corr`). Field names follow the REST `JobErrorRequest`.
pub(crate) fn throw_error_frame(
    job_key: &str,
    error_code: &str,
    error_message: Option<String>,
    variables: Option<Map<String, Value>>,
) -> Value {
    let mut frame = json!({
        "type": "throwError",
        "jobKey": job_key,
        "errorCode": error_code,
    });
    let obj = frame.as_object_mut().unwrap();
    if let Some(m) = error_message {
        obj.insert("errorMessage".into(), json!(m));
    }
    if let Some(vars) = variables {
        obj.insert("variables".into(), Value::Object(vars));
    }
    frame
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_ack_carries_the_process_name() {
        let outcome = CreateOutcome::from_ack(&serde_json::json!({
            "processInstanceKey": "2251799813685249",
            "processCompleted": false,
            "processName": "Order fulfilment",
        }));
        assert_eq!(outcome.process_instance_key, "2251799813685249");
        assert!(!outcome.process_completed);
        assert_eq!(outcome.process_name, "Order fulfilment");
        assert!(outcome.variables.is_none());
    }

    #[test]
    fn create_ack_without_a_process_name_reads_as_unnamed() {
        let outcome = CreateOutcome::from_ack(&serde_json::json!({
            "processInstanceKey": "2251799813685249",
            "processCompleted": true,
        }));
        assert!(outcome.process_completed);
        assert_eq!(outcome.process_name, "");
    }

    #[test]
    fn ws_url_strips_v2_and_swaps_scheme() {
        assert_eq!(
            ws_url("http://localhost:8080/v2", false, "/falcon"),
            "ws://localhost:8080/falcon"
        );
        assert_eq!(
            ws_url("http://localhost:8080/v2/", false, "/falcon"),
            "ws://localhost:8080/falcon"
        );
        assert_eq!(
            ws_url("https://gw.example.com/v2", false, "/falcon"),
            "wss://gw.example.com/falcon"
        );
        // Scheme matching mirrors is_https: case-insensitive, leading whitespace ignored.
        assert_eq!(
            ws_url("HTTPS://localhost:8443/v2", false, "/falcon"),
            "wss://localhost:8443/falcon"
        );
        assert_eq!(
            ws_url("  https://gw.example.com", true, "/falcon"),
            "wss://gw.example.com/falcon"
        );
        assert_eq!(ws_url("Http://h:1/v2", false, "/falcon"), "ws://h:1/falcon");
        // Path without leading slash is normalised.
        assert_eq!(ws_url("http://h:1/v2", false, "falcon"), "ws://h:1/falcon");
        // No /v2 suffix: origin used as-is.
        assert_eq!(ws_url("http://h:1", false, "/falcon"), "ws://h:1/falcon");
    }

    #[test]
    fn ws_url_strips_exact_mode_base_path() {
        // With CAMUNDA_REST_ADDRESS_EXACT the REST base path may be an arbitrary
        // gateway prefix; the command stream is not served under it, so the WS URL
        // is built from the bare origin.
        assert_eq!(
            ws_url("http://host/custom", true, "/falcon"),
            "ws://host/falcon"
        );
        assert_eq!(
            ws_url("http://host:8080/api/camunda/", true, "/falcon"),
            "ws://host:8080/falcon"
        );
        assert_eq!(
            ws_url("https://gw.example.com/custom", true, "/falcon"),
            "wss://gw.example.com/falcon"
        );
        // Root path ("/") is trimmed to the bare origin by the caller's trim.
        assert_eq!(ws_url("http://h:1/", true, "/falcon"), "ws://h:1/falcon");
        // An address without scheme is left untouched except for the path join.
        assert_eq!(ws_url("h:1", true, "/falcon"), "h:1/falcon");
    }

    #[test]
    fn ws_url_exact_mode_strips_nested_path_ending_in_v2() {
        // An exact-mode gateway prefix that itself ends in `/v2` must still be reduced
        // to the bare origin — not misclassified as a conventionally normalised address
        // and stripped of only the trailing `/v2` (issue: nested exact `/v2` path).
        assert_eq!(
            ws_url("http://host/custom/v2", true, "/falcon"),
            "ws://host/falcon"
        );
        assert_eq!(
            ws_url("https://gw.example.com/api/v2", true, "/falcon"),
            "wss://gw.example.com/falcon"
        );
        // The same address in default (non-exact) mode strips only the `/v2` suffix.
        assert_eq!(
            ws_url("http://host/custom/v2", false, "/falcon"),
            "ws://host/custom/falcon"
        );
    }

    // These tests exercise the pure decision function so they never touch
    // the process environment (parallel tests mutating env vars race).
    #[test]
    fn command_stream_flag_defaults_on() {
        assert!(command_stream_enabled_from(None, None));
        assert!(!command_stream_enabled_from(Some("off"), None));
        assert!(command_stream_enabled_from(Some("1"), None));
    }

    #[test]
    fn force_rest_env_disables_falcon() {
        for truthy in ["1", "true", "TRUE", "yes", "on"] {
            assert!(
                !command_stream_enabled_from(None, Some(truthy)),
                "CAMUNDA_FORCE_REST={truthy} should disable falcon",
            );
            assert!(!command_stream_enabled_from(Some("1"), Some(truthy)));
        }
        for falsy in ["0", "off", "false", "no", ""] {
            assert!(
                command_stream_enabled_from(None, Some(falsy)),
                "CAMUNDA_FORCE_REST={falsy:?} should not disable falcon",
            );
            assert!(!command_stream_enabled_from(Some("off"), Some(falsy)));
        }
    }

    #[test]
    fn host_of_extracts_bare_host() {
        assert_eq!(
            host_of("http://127.0.0.1:8080/v2").as_deref(),
            Some("127.0.0.1")
        );
        assert_eq!(
            host_of("http://gw.example.com:8080").as_deref(),
            Some("gw.example.com")
        );
        assert_eq!(host_of("https://h").as_deref(), Some("h"));
    }

    #[test]
    fn endpoints_from_topology_builds_directory() {
        // A two-node cluster: node 0 reports itself as the self-placeholder 0.0.0.0,
        // which must be rewritten to the host we actually connected on (127.0.0.1).
        let body = serde_json::json!({
            "nano": { "falconPath": "/falcon" },
            "brokers": [
                { "nodeId": 0, "host": "0.0.0.0", "port": 8080 },
                { "nodeId": 1, "host": "127.0.0.1", "port": 8081 }
            ]
        });
        let eps = endpoints_from_topology("http://127.0.0.1:8080/v2", false, "/falcon", &body);
        assert!(eps.contains(&"ws://127.0.0.1:8080/falcon".to_string()));
        assert!(eps.contains(&"ws://127.0.0.1:8081/falcon".to_string()));
        // De-duplicated: the configured address coincides with node 0.
        assert_eq!(eps.len(), 2);
    }

    #[test]
    fn endpoints_from_topology_single_node_fallback() {
        // No brokers array → just the configured address.
        let body = serde_json::json!({ "nano": { "falconPath": "/falcon" } });
        let eps = endpoints_from_topology("http://localhost:8080/v2", false, "/falcon", &body);
        assert_eq!(eps, vec!["ws://localhost:8080/falcon".to_string()]);
    }

    /// Draws the same value every time.
    #[derive(Debug)]
    struct Fixed(f64);

    impl Random for Fixed {
        fn next_f64(&self) -> f64 {
            self.0
        }
    }

    #[test]
    fn pick_endpoint_maps_the_draw_onto_the_directory() {
        let eps = vec![
            "ws://a/cs".to_string(),
            "ws://b/cs".to_string(),
            "ws://c/cs".to_string(),
        ];
        for (u, avoid, want) in [
            (0.0, None, "ws://a/cs"),
            (0.34, None, "ws://b/cs"),
            (0.999, None, "ws://c/cs"),
            // The drawn node failed last time: take the next one round the ring.
            (0.5, Some("ws://b/cs"), "ws://c/cs"),
            (0.9, Some("ws://c/cs"), "ws://a/cs"),
        ] {
            assert_eq!(
                pick_endpoint(&eps, avoid, u),
                want,
                "u={u}, avoid={avoid:?}"
            );
        }
        // Single-element directory always returns its only entry, even if "avoided".
        let one = vec!["ws://solo/cs".to_string()];
        assert_eq!(
            pick_endpoint(&one, Some("ws://solo/cs"), 0.5),
            "ws://solo/cs"
        );
    }

    /// A settlement racing a reconnect must not grant its credit twice: while the
    /// connect holds the writer lock (publishing the writer and sending the subscribe
    /// snapshot), `send_settled` blocks, so its settle lands after the snapshot and its
    /// credit is sent exactly once, on the new connection.
    #[test]
    fn settlement_is_serialized_with_the_reconnect_snapshot() {
        let link = Arc::new(SupervisedLink {
            inner: Arc::new(LinkInner {
                writer: Mutex::new(None),
                endpoints: vec!["ws://x/cs".into()],
                current: Mutex::new(None),
                connects: AtomicU64::new(0),
                random: Arc::new(Fixed(0.0)),
                bearer: None,
                tls: FalconTls::plain(),
                policy: FalconLinkConfig::default(),
                rest_only: AtomicBool::new(false),
            }),
        });
        let credits = Arc::new(DeliveryCredits {
            window: 2,
            outstanding: std::sync::atomic::AtomicI64::new(2),
        });
        let (tx, mut rx) = mpsc::unbounded_channel::<Message>();

        // Reconnect in progress: writer lock held across publish + snapshot.
        let mut writer = link.inner.writer.lock().unwrap();
        *writer = Some(tx.clone());
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let (l2, c2) = (link.clone(), credits.clone());
        let settler = std::thread::spawn(move || {
            let _ = l2.send_settled(|| c2.settled(1), Message::Text("credit".into()));
            done_tx.send(()).unwrap();
        });
        assert!(
            done_rx.recv_timeout(Duration::from_millis(100)).is_err(),
            "settlement must wait for the reconnect snapshot"
        );
        let snapshot = credits.subscribe_credits();
        drop(writer);
        settler.join().unwrap();

        assert_eq!(snapshot, 0, "both jobs still held at snapshot time");
        let mut sent = 0;
        while rx.try_recv().is_ok() {
            sent += 1;
        }
        assert_eq!(sent, 1, "the settled credit is granted once");
        assert_eq!(credits.subscribe_credits(), 1);
    }

    /// The supervisor dials the endpoint the injected source selects. With one dead and
    /// one live node, the draw alone decides whether the first dial succeeds.
    #[tokio::test]
    async fn the_first_dial_goes_where_the_source_points() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let live = format!("ws://{}/falcon", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    if let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await {
                        while ws.next().await.is_some() {}
                    }
                });
            }
        });
        let eps = vec!["ws://127.0.0.1:1/falcon".to_string(), live];

        assert!(
            FalconProducer::start(
                eps.clone(),
                Arc::new(Fixed(0.9)),
                None,
                FalconTls::plain(),
                FalconLinkConfig::default()
            )
            .await
            .is_ok(),
            "a draw selecting the live node should connect"
        );
        assert!(
            FalconProducer::start(
                eps,
                Arc::new(Fixed(0.1)),
                None,
                FalconTls::plain(),
                FalconLinkConfig::default()
            )
            .await
            .is_err(),
            "a draw selecting the dead node should fail the first dial"
        );
    }

    /// After the link gives up reconnecting (`UseRest`), a create parked on the credit
    /// window wakes and fails as not-sent (so the client falls back to REST), later
    /// creates fail the same way at once, and the link reports REST-only mode.
    #[tokio::test]
    async fn give_up_wakes_parked_creates_and_reports_rest_only() {
        use futures_util::StreamExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/falcon", listener.local_addr().unwrap());
        let (drop_tx, drop_rx) = oneshot::channel::<()>();
        tokio::spawn(async move {
            // Accept exactly one connection (no `welcome`, so no credits), then close it
            // and the listener once told to, so every reconnect is refused.
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            drop(listener);
            let _ = drop_rx.await;
            let _ = ws.close(None).await;
            while ws.next().await.is_some() {}
        });
        let policy = FalconLinkConfig {
            reconnect_base_ms: 1,
            reconnect_cap_ms: 5,
            max_failures: 1,
            reprobe_ms: 0,
            min_up_ms: 60_000,
        };
        let producer = FalconProducer::start(
            vec![url],
            Arc::new(Fixed(0.5)),
            None,
            FalconTls::plain(),
            policy,
        )
        .await
        .unwrap();
        assert!(!producer.link.is_rest_only());

        let parked = {
            let p = producer.clone();
            tokio::spawn(async move { p.create(Some("p"), None, None, false, None, None).await })
        };
        tokio::task::yield_now().await;
        drop_tx.send(()).unwrap();

        let res = tokio::time::timeout(Duration::from_secs(10), parked)
            .await
            .expect("a parked create must wake when the link gives up")
            .unwrap();
        assert!(
            matches!(res, Err(CamundaError::Config(_))),
            "not sent, so the client falls back to REST"
        );
        assert!(producer.link.is_rest_only());
        let again = tokio::time::timeout(
            Duration::from_secs(1),
            producer.create(Some("p"), None, None, false, None, None),
        )
        .await
        .expect("a create in REST-only mode must not block");
        assert!(matches!(again, Err(CamundaError::Config(_))));
    }

    #[test]
    fn link_idle_scales_with_heartbeat_cadence() {
        // Derived as 3 × the gateway's advertised cadence — matching the gateway's own
        // phantom-connection reaper — so a quiet-but-healthy link is never mistaken for
        // a dead node (the old flat 4 s default failed over on 15 s heartbeat gaps).
        assert_eq!(link_idle_inner(15_000, None), Duration::from_millis(45_000));
        // A zero / missing advertised cadence falls back to the assumed default.
        assert_eq!(
            link_idle_inner(0, None),
            Duration::from_millis(DEFAULT_HEARTBEAT_MS * IDLE_HEARTBEAT_MULT)
        );
        // An explicit override wins outright (tuning / tests).
        assert_eq!(
            link_idle_inner(15_000, Some(1_234)),
            Duration::from_millis(1_234)
        );
    }

    /// The topology probe carries the static bearer token when one is configured.
    #[tokio::test]
    async fn detect_sends_the_bearer_token_on_the_probe() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let mut head = Vec::new();
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = sock.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                head.extend_from_slice(&buf[..n]);
            }
            let body = r#"{"brokers":[],"nano":{"falconPath":"/falcon"}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            String::from_utf8_lossy(&head).to_ascii_lowercase()
        });
        // `probe_topology` ignores the env flags, so parallel flag-mutating tests cannot
        // make it skip the connection and leave the server blocked in `accept()`.
        let caps = probe_topology(
            &format!("http://{addr}/v2"),
            false,
            &reqwest::Client::new(),
            Some("probe-token"),
            FalconTls::plain(),
        )
        .await;
        let head = tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("probe server timed out")
            .unwrap();
        assert!(
            head.contains("authorization: bearer probe-token"),
            "probe lacked the bearer header: {head}"
        );
        assert!(caps.is_some());
    }

    /// Serve keep-alive `404` responses with a body; count accepted connections.
    async fn serve_keepalive_404(
        stall_body: bool,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let counter = accepts.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                counter.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let mut head = Vec::new();
                    loop {
                        while let Some(end) = head.windows(4).position(|w| w == b"\r\n\r\n") {
                            head.drain(..end + 4);
                            let body = "not found";
                            let resp = format!(
                                "HTTP/1.1 404 Not Found\r\ncontent-length: {}\r\n\r\n",
                                body.len()
                            );
                            if sock.write_all(resp.as_bytes()).await.is_err() {
                                return;
                            }
                            if stall_body {
                                // Never send the promised body; hold the socket open.
                                std::future::pending::<()>().await;
                            }
                            if sock.write_all(body.as_bytes()).await.is_err() {
                                return;
                            }
                        }
                        match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => head.extend_from_slice(&buf[..n]),
                        }
                    }
                });
            }
        });
        (format!("http://{addr}/v2"), accepts)
    }

    /// A non-2xx topology response is read, so its connection returns to the pool and
    /// the next request reuses it instead of opening another socket.
    #[tokio::test]
    async fn probe_drains_a_non_2xx_body_so_the_connection_is_reused() {
        use std::sync::atomic::Ordering;
        let (address, accepts) = serve_keepalive_404(false).await;
        let http = reqwest::Client::new();
        let caps = probe_topology(&address, false, &http, None, FalconTls::plain()).await;
        assert!(caps.is_none());
        let resp = http
            .get(format!("{address}/topology"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 404);
        resp.bytes().await.unwrap();
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            1,
            "the probe connection was not reused"
        );
    }

    /// A gateway that stalls a non-2xx body does not hold capability detection open.
    #[tokio::test]
    async fn probe_bounds_the_read_of_a_stalled_non_2xx_body() {
        let (address, _accepts) = serve_keepalive_404(true).await;
        let caps = tokio::time::timeout(
            ERROR_BODY_DRAIN_TIMEOUT + Duration::from_secs(5),
            probe_topology(
                &address,
                false,
                &reqwest::Client::new(),
                None,
                FalconTls::plain(),
            ),
        )
        .await
        .expect("the error-body read was not bounded");
        assert!(caps.is_none());
    }

    /// The Falcon WebSocket upgrade request carries the static bearer token.
    // The handshake callback's `Err` type is fixed by tungstenite's `Callback` trait.
    #[allow(clippy::result_large_err)]
    #[tokio::test]
    async fn falcon_upgrade_sends_the_bearer_token() {
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/falcon", listener.local_addr().unwrap());
        let (seen_tx, seen_rx) = oneshot::channel::<Option<String>>();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut seen_tx = Some(seen_tx);
            let cb = |req: &Request, resp: Response| {
                let auth = req
                    .headers()
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                if let Some(tx) = seen_tx.take() {
                    let _ = tx.send(auth);
                }
                Ok(resp)
            };
            if let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(stream, cb).await {
                while ws.next().await.is_some() {}
            }
        });
        let _producer = FalconProducer::start(
            vec![url],
            Arc::new(Fixed(0.5)),
            Some("ws-token".to_string()),
            FalconTls::plain(),
            FalconLinkConfig::default(),
        )
        .await
        .expect("connects");
        assert_eq!(seen_rx.await.unwrap().as_deref(), Some("Bearer ws-token"));
    }
}

/// `wss://` and mutual TLS (issue #275): the Falcon connector is built from the same TLS
/// material as the reqwest client.
#[cfg(all(test, feature = "rustls"))]
mod tls_tests {
    use super::*;
    use crate::runtime::config::TlsConfig;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_rustls::TlsAcceptor;

    struct Pki {
        ca_pem: String,
        server_chain: Vec<rustls::pki_types::CertificateDer<'static>>,
        server_key: rustls::pki_types::PrivateKeyDer<'static>,
        client_cert_pem: String,
        client_key_pem: String,
        ca_der: rustls::pki_types::CertificateDer<'static>,
    }

    fn pki() -> Pki {
        let alg = &rcgen::PKCS_ECDSA_P384_SHA384;
        let ca_key = rcgen::KeyPair::generate_for(alg).unwrap();
        let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![
            rcgen::KeyUsagePurpose::KeyCertSign,
            rcgen::KeyUsagePurpose::CrlSign,
        ];
        ca_params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "falcon wss test CA");
        let ca_cert = ca_params.self_signed(&ca_key).unwrap();
        let issuer = rcgen::Issuer::new(ca_params, &ca_key);

        let server_key = rcgen::KeyPair::generate_for(alg).unwrap();
        let server = rcgen::CertificateParams::new(vec!["localhost".to_string()])
            .unwrap()
            .signed_by(&server_key, &issuer)
            .unwrap();

        let client_key = rcgen::KeyPair::generate_for(alg).unwrap();
        let mut client_params =
            rcgen::CertificateParams::new(vec!["falcon-client".to_string()]).unwrap();
        client_params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ClientAuth];
        let client = client_params.signed_by(&client_key, &issuer).unwrap();

        Pki {
            ca_pem: ca_cert.pem(),
            ca_der: ca_cert.der().clone(),
            server_chain: vec![server.der().clone()],
            server_key: rustls::pki_types::PrivateKeyDer::try_from(server_key.serialize_der())
                .unwrap(),
            client_cert_pem: client.pem(),
            client_key_pem: client_key.serialize_pem(),
        }
    }

    fn acceptor(pki: &Pki, require_client_cert: bool) -> TlsAcceptor {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let builder = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .unwrap();
        let builder = if require_client_cert {
            let mut roots = rustls::RootCertStore::empty();
            roots.add(pki.ca_der.clone()).unwrap();
            let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
                Arc::new(roots),
                provider,
            )
            .build()
            .unwrap();
            builder.with_client_cert_verifier(verifier)
        } else {
            builder.with_no_client_auth()
        };
        let config = builder
            .with_single_cert(pki.server_chain.clone(), pki.server_key.clone_key())
            .unwrap();
        TlsAcceptor::from(Arc::new(config))
    }

    /// A TLS server on `localhost` serving `GET /v2/topology` (a nanobpmn advertisement)
    /// and the Falcon WebSocket upgrade. Returns the port and a receiver of completed
    /// WebSocket handshakes.
    async fn serve(acceptor: TlsAcceptor) -> (u16, mpsc::UnboundedReceiver<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (ws_tx, ws_rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else {
                    return;
                };
                let acceptor = acceptor.clone();
                let ws_tx = ws_tx.clone();
                tokio::spawn(async move {
                    // A rejected handshake (e.g. no client certificate) just drops here.
                    let Ok(mut tls) = acceptor.accept(sock).await else {
                        return;
                    };
                    let mut head = Vec::new();
                    let mut buf = [0u8; 4096];
                    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                        match tls.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => head.extend_from_slice(&buf[..n]),
                        }
                    }
                    let head = String::from_utf8_lossy(&head).to_string();
                    let key = head.lines().find_map(|l| {
                        let (name, value) = l.split_once(':')?;
                        name.eq_ignore_ascii_case("sec-websocket-key")
                            .then(|| value.trim().to_string())
                    });
                    match key {
                        Some(key) => {
                            let accept =
                                tokio_tungstenite::tungstenite::handshake::derive_accept_key(
                                    key.as_bytes(),
                                );
                            let resp = format!(
                                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                            );
                            tls.write_all(resp.as_bytes()).await.unwrap();
                            let _ = ws_tx.send(());
                            let mut ws = tokio_tungstenite::WebSocketStream::from_raw_socket(
                                tls,
                                tokio_tungstenite::tungstenite::protocol::Role::Server,
                                None,
                            )
                            .await;
                            while ws.next().await.is_some() {}
                        }
                        None => {
                            let body = r#"{"brokers":[{"host":"0.0.0.0","port":0}],"nano":{"falconPath":"/falcon"}}"#;
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = tls.write_all(resp.as_bytes()).await;
                            let _ = tls.shutdown().await;
                        }
                    }
                });
            }
        });
        (port, ws_rx)
    }

    fn server_tls_only(pki: &Pki) -> TlsConfig {
        TlsConfig {
            ca: Some(pki.ca_pem.clone()),
            ..TlsConfig::default()
        }
    }

    fn mutual_tls(pki: &Pki) -> TlsConfig {
        TlsConfig {
            ca: Some(pki.ca_pem.clone()),
            cert: Some(pki.client_cert_pem.clone()),
            key: Some(pki.client_key_pem.clone()),
            ..TlsConfig::default()
        }
    }

    async fn dial_with(port: u16, tls: &TlsConfig) -> Result<DialPair> {
        let falcon_tls = FalconTls::for_address(
            &format!("https://localhost:{port}/v2"),
            &crate::runtime::tls::TlsMaterial::resolve(tls).unwrap(),
        )
        .expect("an https address with the rustls feature yields a connector");
        assert!(falcon_tls.is_tls());
        tokio::time::timeout(
            Duration::from_secs(30),
            dial(&format!("wss://localhost:{port}/falcon"), None, &falcon_tls),
        )
        .await
        .expect("dial timed out")
    }

    #[test]
    fn plain_address_needs_no_connector() {
        let tls = FalconTls::for_address("http://localhost:8080/v2", &Default::default());
        assert!(!tls.unwrap().is_tls());
    }

    #[test]
    fn https_topology_directory_uses_wss() {
        let body = serde_json::json!({"brokers":[{"host":"10.0.0.2","port":8443}]});
        let eps = endpoints_from_topology("https://gw:8443/v2", false, "/falcon", &body);
        assert_eq!(
            eps,
            vec![
                "wss://gw:8443/falcon".to_string(),
                "wss://10.0.0.2:8443/falcon".to_string()
            ]
        );
    }

    /// Server-only TLS: `wss://` connects when the custom CA is configured, and is
    /// refused when it is not (the server certificate is then untrusted).
    #[tokio::test]
    async fn wss_connects_to_a_tls_server_trusting_the_configured_ca() {
        let pki = pki();
        let (port, mut handshakes) = serve(acceptor(&pki, false)).await;
        dial_with(port, &server_tls_only(&pki))
            .await
            .expect("wss connects with the configured CA");
        assert!(handshakes.recv().await.is_some());
        assert!(
            dial_with(port, &TlsConfig::default()).await.is_err(),
            "an untrusted server certificate must be rejected"
        );
    }

    /// Mutual TLS: `wss://` connects to a server requiring a client certificate only when
    /// `CAMUNDA_MTLS_CERT` / `CAMUNDA_MTLS_KEY` are configured.
    #[tokio::test]
    async fn wss_connects_to_an_mtls_server_only_with_the_client_certificate() {
        let pki = pki();
        let (port, mut handshakes) = serve(acceptor(&pki, true)).await;
        assert!(
            dial_with(port, &server_tls_only(&pki)).await.is_err(),
            "an mTLS server must refuse a client without a certificate"
        );
        dial_with(port, &mutual_tls(&pki))
            .await
            .expect("wss connects with the client certificate");
        assert!(handshakes.recv().await.is_some());
    }

    /// One `TlsConfig` builds both transports: the reqwest client (REST probe) and the
    /// Falcon connector reach the same mTLS gateway, and the probe of an `https://`
    /// address yields a `wss://` directory the producer then dials.
    #[tokio::test]
    async fn rest_and_falcon_share_the_tls_material() {
        let pki = pki();
        let (port, mut handshakes) = serve(acceptor(&pki, true)).await;
        let tls = mutual_tls(&pki);
        let rest_address = format!("https://localhost:{port}/v2");

        let http = crate::runtime::tls::apply_tls(reqwest::Client::builder(), &tls)
            .unwrap()
            .build()
            .unwrap();
        let falcon_tls = FalconTls::for_address(
            &rest_address,
            &crate::runtime::tls::TlsMaterial::resolve(&tls).unwrap(),
        )
        .unwrap();
        let caps = tokio::time::timeout(
            Duration::from_secs(30),
            probe_topology(&rest_address, false, &http, None, falcon_tls),
        )
        .await
        .unwrap()
        .expect("the REST client reaches the mTLS gateway");
        assert_eq!(
            caps.endpoints,
            vec![format!("wss://localhost:{port}/falcon")]
        );
        assert!(caps.tls.is_tls());

        let _producer = tokio::time::timeout(
            Duration::from_secs(30),
            FalconProducer::start(
                caps.endpoints,
                Arc::new(super::tests_support::Half),
                None,
                caps.tls,
                FalconLinkConfig::default(),
            ),
        )
        .await
        .unwrap()
        .expect("the Falcon connector reaches the same mTLS gateway");
        assert!(handshakes.recv().await.is_some());
    }
}

#[cfg(all(test, feature = "rustls"))]
mod tests_support {
    /// A fixed endpoint draw.
    #[derive(Debug)]
    pub(super) struct Half;
    impl crate::runtime::random::Random for Half {
        fn next_f64(&self) -> f64 {
            0.5
        }
    }
}

/// A failure after a create frame was sent: the instance may exist.
fn sent_but_unanswered(msg: &str) -> CamundaError {
    CamundaError::OutcomeUnknown {
        source: Box::new(CamundaError::Config(msg.into())),
    }
}

//! The HTTP transport pool (decision `transport.pool-overflow`, #401) against a local
//! keep-alive HTTP/1.1 server that counts the connections it accepts and the requests it
//! holds at once.
//!
//! The conformance check `pool:throughput-under-cap` saw 36 TCP connections for a peak of
//! 32 calls in flight: the HTTP library opened speculative connections instead of reusing
//! kept-alive ones. Here the pool must keep accepted connections at or under the peak, and
//! the server must never hold more calls than the configured cap.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use camunda_orchestration_sdk::{CamundaClient, CamundaError, CamundaOptions};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const TOPOLOGY: &str = r#"{"brokers":[],"clusterId":null,"clusterSize":1,"partitionsCount":1,"replicationFactor":1,"gatewayVersion":"8.11.0","lastCompletedChangeId":"0"}"#;

#[derive(Default)]
struct Counts {
    accepted: AtomicUsize,
    in_flight: AtomicUsize,
    peak: AtomicUsize,
}

/// Serve keep-alive responses after `latency`, counting connections and concurrency.
async fn serve(latency: Duration) -> (String, Arc<Counts>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let counts = Arc::new(Counts::default());
    let c = counts.clone();
    tokio::spawn(async move {
        loop {
            let (mut sock, _) = listener.accept().await.unwrap();
            c.accepted.fetch_add(1, Ordering::SeqCst);
            let c = c.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    // GET requests: the headers are the whole request.
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        match sock.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let end = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
                    buf.drain(..end);
                    let now = c.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    c.peak.fetch_max(now, Ordering::SeqCst);
                    // The stub server stands in for the engine's latency; it is not SDK cadence.
                    #[allow(clippy::disallowed_methods)]
                    tokio::time::sleep(latency).await;
                    c.in_flight.fetch_sub(1, Ordering::SeqCst);
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\n\r\n{TOPOLOGY}",
                        TOPOLOGY.len()
                    );
                    if sock.write_all(response.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (format!("http://{addr}"), counts)
}

fn client(base: &str, pairs: &[(&str, &str)]) -> CamundaClient {
    let blanked = std::env::vars()
        .map(|(k, _)| k)
        .filter(|k| k.starts_with("CAMUNDA_") || k.starts_with("ZEEBE_"))
        .fold(CamundaOptions::new(), |o, k| o.with(&k, ""));
    let options = [
        ("CAMUNDA_REST_ADDRESS", base),
        ("CAMUNDA_AUTH_STRATEGY", "NONE"),
        ("CAMUNDA_FALCON", "off"),
        ("CAMUNDA_SDK_HTTP_RETRY_MAX_ATTEMPTS", "1"),
        ("CAMUNDA_SDK_BACKPRESSURE_PROFILE", "LEGACY"),
    ]
    .iter()
    .chain(pairs)
    .fold(blanked, |o, (k, v)| o.with(*k, *v));
    CamundaClient::new(options).expect("valid config")
}

async fn burst(client: &CamundaClient, workers: usize, calls_each: usize) {
    let mut tasks = Vec::new();
    for _ in 0..workers {
        let client = client.clone();
        tasks.push(tokio::spawn(async move {
            for _ in 0..calls_each {
                client.topology().await.expect("topology");
            }
        }));
    }
    for t in tasks {
        bounded("a burst call", t).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_burst_under_the_cap_reuses_its_connections() {
    let (base, counts) = serve(Duration::from_millis(20)).await;
    let client = client(&base, &[("CAMUNDA_SDK_HTTP_MAX_IN_FLIGHT", "32")]);
    burst(&client, 32, 10).await;
    let peak = counts.peak.load(Ordering::SeqCst);
    let accepted = counts.accepted.load(Ordering::SeqCst);
    assert!(peak <= 32, "server held {peak} calls at once");
    assert!(
        accepted <= peak.max(1),
        "{accepted} connections opened for a peak of {peak} calls in flight"
    );
    let stats = client.transport_pool_stats();
    assert_eq!(stats.max_in_flight, 32);
    assert_eq!(stats.max_connections, 32);
    assert_eq!(stats.in_flight, 0);
    assert_eq!(stats.connects_ungranted, 0, "{stats:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_cap_bounds_the_wire_and_the_connections() {
    let (base, counts) = serve(Duration::from_millis(10)).await;
    let client = client(&base, &[("CAMUNDA_SDK_HTTP_MAX_IN_FLIGHT", "4")]);
    burst(&client, 16, 5).await;
    assert!(counts.peak.load(Ordering::SeqCst) <= 4);
    assert!(counts.accepted.load(Ordering::SeqCst) <= 4);
    assert!(client.transport_pool_stats().waited > 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fail_fast_rejects_a_call_over_the_cap() {
    let (base, _counts) = serve(Duration::from_millis(200)).await;
    let client = client(
        &base,
        &[
            ("CAMUNDA_SDK_HTTP_MAX_IN_FLIGHT", "1"),
            ("CAMUNDA_SDK_HTTP_POOL_OVERFLOW", "fail-fast"),
        ],
    );
    let first = {
        let client = client.clone();
        tokio::spawn(async move { client.topology().await })
    };
    // Wait (through the SDK's own view) until the first call is on the wire.
    wait_until("the first call is in flight", &first, || {
        client.transport_pool_stats().in_flight > 0
    })
    .await;
    let err = bounded("the over-cap call", client.topology())
        .await
        .expect_err("over the cap");
    assert!(matches!(err, CamundaError::Backpressure(_)), "{err:?}");
    bounded("the first call", first)
        .await
        .unwrap()
        .expect("the admitted call succeeds");
    assert_eq!(client.transport_pool_stats().rejected, 1);
}

/// Bounds a test await so a regression fails the test instead of hanging CI.
async fn bounded<T>(what: &str, fut: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), fut)
        .await
        .unwrap_or_else(|_| panic!("timed out after 10s: {what}"))
}

/// Waits (bounded) until `cond` holds, failing at once if `task` ends first.
async fn wait_until<T>(what: &str, task: &tokio::task::JoinHandle<T>, cond: impl Fn() -> bool) {
    bounded(what, async {
        while !cond() {
            assert!(!task.is_finished(), "the call finished before: {what}");
            tokio::task::yield_now().await;
        }
    })
    .await
}

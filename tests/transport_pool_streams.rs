//! The transport pool (#401) for calls whose response outlives their scope: streaming
//! downloads keep their admission until the body is done, and probe answers are admitted
//! through their own pool so they progress while pending probe creations fill the main one.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use camunda_orchestration_sdk::apis::{document_api, probe_api};
use camunda_orchestration_sdk::models;
use camunda_orchestration_sdk::{CamundaClient, CamundaOptions};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Notify;

#[derive(Default)]
struct Server {
    /// Connections that carried a request from the SDK. A bare accept is not counted: the
    /// listener sits on an ephemeral loopback port, where other software on the host (e.g.
    /// a port-forwarding daemon probing `GET /`) can connect, so counting every accept made
    /// the connection-reuse assertions flaky.
    accepted: AtomicUsize,
    answered: Notify,
}

/// A keep-alive HTTP/1.1 server. `POST /probes` answers only after a probe answer
/// (`POST /probes/{key}/answer`) arrived; `GET /documents/{id}` streams a chunked body
/// whose last chunk is sent when `release_body` is notified.
async fn serve(release_body: Arc<Notify>) -> (String, Arc<Server>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = Arc::new(Server::default());
    let s = server.clone();
    tokio::spawn(async move {
        loop {
            let (mut sock, _) = listener.accept().await.unwrap();
            let s = s.clone();
            let release_body = release_body.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let mut counted = false;
                loop {
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        match sock.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let end = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
                    let head = String::from_utf8_lossy(&buf[..end]).to_string();
                    if !counted && head.contains("camunda-orchestration-sdk-rust") {
                        counted = true;
                        s.accepted.fetch_add(1, Ordering::SeqCst);
                    }
                    let length = head
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())?
                        })
                        .unwrap_or(0);
                    while buf.len() < end + length {
                        match sock.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    }
                    buf.drain(..end + length);
                    let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
                    let written = if path.ends_with("/probes/activation") {
                        let body = r#"{"probes":[]}"#;
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                             Content-Length: {}\r\n\r\n{body}",
                            body.len()
                        );
                        sock.write_all(response.as_bytes()).await
                    } else if path.ends_with("/answer") || path.ends_with("/completion") {
                        s.answered.notify_one();
                        sock.write_all(b"HTTP/1.1 204 No Content\r\n\r\n").await
                    } else if path.ends_with("/probes") || path.ends_with("/process-instances") {
                        s.answered.notified().await;
                        let body = if path.ends_with("/probes") {
                            r#"{"outcome":"OK","worker":"w","data":{}}"#
                        } else {
                            r#"{"processDefinitionId":"p","processDefinitionVersion":1,"processDefinitionKey":"1","processInstanceKey":"2","tenantId":"<default>","variables":{}}"#
                        };
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                             Content-Length: {}\r\n\r\n{body}",
                            body.len()
                        );
                        sock.write_all(response.as_bytes()).await
                    } else if path.contains("/documents/") {
                        let first = sock
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\n\
                                  Transfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n",
                            )
                            .await;
                        if first.is_err() {
                            return;
                        }
                        release_body.notified().await;
                        sock.write_all(b"6\r\n world\r\n0\r\n\r\n").await
                    } else {
                        sock.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                            .await
                    };
                    if written.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (format!("http://{addr}"), server)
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
        ("CAMUNDA_SDK_HTTP_MAX_IN_FLIGHT", "1"),
    ]
    .iter()
    .chain(pairs)
    .fold(blanked, |o, (k, v)| o.with(*k, *v));
    CamundaClient::new(options).expect("valid config")
}

fn document(id: &str) -> document_api::GetDocumentParams {
    document_api::GetDocumentParams {
        document_id: id.to_string(),
        store_id: None,
        content_hash: None,
    }
}

// Single-threaded on purpose: the first body frees its admission when its last frame is
// read, and the HTTP library puts the connection back in its idle pool from a task of its
// own shortly after. The second call's connect yields `RETURN_TURNS` scheduler turns for
// that return before it treats the kept-alive connection as lost. On a multi-thread
// runtime those turns run on one worker while the returning task may wait on another, so
// whether the connection lands in time depends on thread scheduling. On one thread the
// return runs within those turns.
#[tokio::test(flavor = "current_thread")]
async fn a_streaming_download_holds_its_admission_until_the_body_is_read() {
    let release = Arc::new(Notify::new());
    let (base, server) = serve(release.clone()).await;
    let client = client(&base, &[]);
    let response = bounded("first download", client.get_document(document("d1")))
        .await
        .expect("headers");
    // The response keeps what the caller reads from it.
    assert_eq!(response.status(), 200);
    assert_eq!(response.url().path(), "/v2/documents/d1");
    assert_eq!(response.version(), reqwest::Version::HTTP_11);
    assert_eq!(
        response.headers()["content-type"],
        "application/octet-stream"
    );
    // The body still occupies the connection: the call is still in flight.
    assert_eq!(client.transport_pool_stats().in_flight, 1);
    release.notify_one();
    assert_eq!(
        &bounded("first body", response.bytes()).await.unwrap()[..],
        b"hello world"
    );
    assert_eq!(client.transport_pool_stats().in_flight, 0);
    // The next download reuses the connection the first body freed.
    release.notify_one();
    let second = bounded("second download", client.get_document(document("d2")))
        .await
        .unwrap();
    assert_eq!(
        &bounded("second body", second.bytes()).await.unwrap()[..],
        b"hello world"
    );
    assert_eq!(server.accepted.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_download_releases_its_admission() {
    let release = Arc::new(Notify::new());
    let (base, _server) = serve(release.clone()).await;
    let client = client(&base, &[("CAMUNDA_SDK_HTTP_POOL_OVERFLOW", "fail-fast")]);
    let response = bounded("first download", client.get_document(document("d1")))
        .await
        .unwrap();
    // At cap 1 a second call is rejected while the body is unread.
    assert!(
        bounded("over-cap download", client.get_document(document("d2")))
            .await
            .is_err()
    );
    drop(response);
    assert_eq!(client.transport_pool_stats().in_flight, 0);
}

/// A pending probe creation holds its admission until the probe is answered, which needs
/// the same client to activate and answer it: at cap 1 the create is admitted through the
/// awaiting pool, so activation (main pool) and the answer (answer pool) still progress.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_activate_answer_progresses_at_cap_one() {
    let (base, server) = serve(Arc::new(Notify::new())).await;
    let client = client(&base, &[("CAMUNDA_SDK_HTTP_POOL_OVERFLOW", "fail-fast")]);
    let create = {
        let client = client.clone();
        tokio::spawn(async move {
            client
                .create_probe(probe_api::CreateProbeParams {
                    probe_creation_request: models::ProbeCreationRequest::new(
                        models::ProbeId::assume_exists("p"),
                        "in".to_string(),
                    ),
                })
                .await
        })
    };
    wait_until("the probe reaches the server", &create, || {
        server.accepted.load(Ordering::SeqCst) > 0
    })
    .await;
    // The pending create is in flight outside the main pool.
    assert_eq!(client.transport_pool_stats().in_flight, 0);
    tokio::time::timeout(
        Duration::from_secs(10),
        client.activate_probes(probe_api::ActivateProbesParams {
            probe_activation_request: models::ProbeActivationRequest::new(
                vec![models::ProbeId::assume_exists("p")],
                1,
            ),
        }),
    )
    .await
    .expect("the activation is not queued behind the pending probe")
    .expect("activated");
    tokio::time::timeout(
        Duration::from_secs(10),
        client.answer_probe(probe_api::AnswerProbeParams {
            probe_key: "1".to_string(),
            probe_answer_request: models::ProbeAnswerRequest::default(),
        }),
    )
    .await
    .expect("the answer is not queued behind the pending probe")
    .expect("answered");
    tokio::time::timeout(Duration::from_secs(10), create)
        .await
        .expect("the probe completes once answered")
        .unwrap()
        .expect("probe result");
    // One connection per pool: the create, the activation and the answer.
    assert_eq!(server.accepted.load(Ordering::SeqCst), 3);
}

/// An awaiting create holds its admission until the instance finishes, which needs the
/// same client's worker to complete a job: at cap 1 the worker's call still progresses.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_call_progresses_while_an_awaiting_create_is_pending() {
    use camunda_orchestration_sdk::models::{
        ProcessDefinitionId, ProcessInstanceCreationInstruction as I,
        ProcessInstanceCreationInstructionById,
    };
    let (base, _server) = serve(Arc::new(Notify::new())).await;
    let client = client(&base, &[("CAMUNDA_SDK_HTTP_POOL_OVERFLOW", "fail-fast")]);
    let create = {
        let client = client.clone();
        tokio::spawn(async move {
            client
                .create_process_instance(I::ProcessInstanceCreationInstructionById(Box::new(
                    ProcessInstanceCreationInstructionById {
                        process_definition_id: ProcessDefinitionId::assume_exists("p"),
                        await_completion: Some(true),
                        ..Default::default()
                    },
                )))
                .await
        })
    };
    // Let the create reach the server: it is in flight outside the main pool.
    wait_until("the create reaches the server", &create, || {
        _server.accepted.load(Ordering::SeqCst) > 0
    })
    .await;
    assert_eq!(client.transport_pool_stats().in_flight, 0);
    tokio::time::timeout(Duration::from_secs(10), client.complete_job("1", None))
        .await
        .expect("the completion is not queued behind the awaiting create")
        .expect("completed");
    tokio::time::timeout(Duration::from_secs(10), create)
        .await
        .expect("the create finishes once the job completed")
        .unwrap()
        .expect("create result");
}

/// The pooled client counts connections to one origin: it does not follow a redirect to
/// another one (which would open an uncounted socket), and the call fails instead.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cross_origin_redirect_is_not_followed() {
    let (other, other_server) = serve(Arc::new(Notify::new())).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let other = other.clone();
            tokio::spawn(async move {
                let mut tmp = [0u8; 4096];
                let _ = sock.read(&mut tmp).await;
                let response = format!(
                    "HTTP/1.1 307 Temporary Redirect\r\nLocation: {other}/v2/documents/d1\r\n\
                     Content-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = sock.write_all(response.as_bytes()).await;
            });
        }
    });
    let client = client(&format!("http://{addr}"), &[]);
    let result = tokio::time::timeout(Duration::from_secs(10), client.get_document(document("d1")))
        .await
        .expect("the call ends");
    assert!(result.is_err(), "the cross-origin redirect is refused");
    assert_eq!(other_server.accepted.load(Ordering::SeqCst), 0);
    assert_eq!(client.transport_pool_stats().in_flight, 0);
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

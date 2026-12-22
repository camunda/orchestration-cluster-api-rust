//! Regression test for issue #392 (conformance `pool:throughput-under-cap`, decision
//! `transport.reuse`): `N` callers that each send their next request as soon as the last
//! one returns must share `N` keep-alive connections, not open new ones.
//!
//! hyper hands the response to the caller before the connection that carried it is back
//! in the idle pool. A caller that sends again at once found no idle connection, so the
//! pool grew past the peak in flight. The local server below answers every request on a
//! keep-alive connection after a short delay and counts accepted connections.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use camunda_orchestration_sdk::{models, CamundaClient, CamundaOptions};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const CREATED: &str = r#"{"processDefinitionKey":"2251799813685249","processDefinitionId":"p","processDefinitionVersion":1,"processInstanceKey":"2251799813685250","tenantId":"<default>","variables":{},"tags":[],"businessId":null}"#;

const CONCURRENCY: u64 = 32;
const CALLS_PER_CALLER: u64 = 20;
const LATENCY: Duration = Duration::from_millis(50);

/// Find the end of the request headers and the declared body length.
fn request_len(buf: &[u8]) -> Option<usize> {
    let end = buf.windows(4).position(|w| w == b"\r\n\r\n")? + 4;
    let head = std::str::from_utf8(&buf[..end]).ok()?.to_ascii_lowercase();
    let body = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .map_or(0, |v| v.trim().parse().unwrap_or(0));
    Some(end + body)
}

async fn serve_connection(mut sock: TcpStream) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        while request_len(&buf).is_none_or(|n| buf.len() < n) {
            match sock.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
        let n = request_len(&buf).unwrap();
        buf.drain(..n);
        // The server's latency L, as in the conformance scenario; not SDK cadence.
        #[allow(clippy::disallowed_methods)]
        tokio::time::sleep(LATENCY).await;
        let response = ("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
             Transfer-Encoding: chunked\r\nConnection: keep-alive\r\n\r\n")
            .to_string();
        // Headers, then the body in its own chunked write, as Node's `http` server does.
        let body = format!("{:x}\r\n{CREATED}\r\n0\r\n\r\n", CREATED.len());
        for part in [response, body] {
            if sock.write_all(part.as_bytes()).await.is_err() || sock.flush().await.is_err() {
                return;
            }
        }
    }
}

async fn serve(connects: Arc<AtomicU64>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            connects.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(serve_connection(sock));
        }
    });
    format!("http://{addr}")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn back_to_back_calls_reuse_connections() {
    let connects = Arc::new(AtomicU64::new(0));
    let address = serve(connects.clone()).await;
    let client = CamundaClient::new(
        CamundaOptions::new()
            .with("CAMUNDA_REST_ADDRESS", address)
            .with("CAMUNDA_AUTH_STRATEGY", "NONE"),
    )
    .unwrap();

    let mut callers = Vec::new();
    for _ in 0..CONCURRENCY {
        let client = client.clone();
        callers.push(tokio::spawn(async move {
            for _ in 0..CALLS_PER_CALLER {
                let instruction: models::ProcessInstanceCreationInstruction =
                    serde_json::from_value(
                        serde_json::json!({ "processDefinitionKey": "2251799813685249" }),
                    )
                    .unwrap();
                client.create_process_instance(instruction).await.unwrap();
            }
        }));
    }
    for caller in callers {
        caller.await.unwrap();
    }

    let opened = connects.load(Ordering::SeqCst);
    assert!(
        opened <= CONCURRENCY,
        "{opened} connections for {CONCURRENCY} callers in flight: connections are not reused"
    );
}

//! The server listening on a TCP port and a unix socket at the same
//! time. Requests are written by hand rather than through a client
//! crate: the point is that both sockets answer, not how they parse.

use std::path::Path;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use wayfare::listen::{Listen, serve};
use wayfare::trip::Grouper;
use wayfare::web::AppState;

fn state(root: &Path) -> AppState {
    AppState {
        trips_dir: Some(root.join("trips")),
        reservations_dir: Some(root.join("reservations")),
        tickets_dir: Some(root.join("tickets")),
        grouping: Grouper::default(),
        user: Default::default(),
        base_path: String::new(),
        csrf: Default::default(),
        flight_status: None,
        geocode: Default::default(),
        ticket_image_cache: Default::default(),
    }
}

/// Retry until the socket accepts, or give up loudly.
async fn connect<F, Fut, S>(mut attempt: F, what: &str) -> S
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = std::io::Result<S>>,
{
    let deadline = std::time::Duration::from_secs(10);
    tokio::time::timeout(deadline, async {
        loop {
            match attempt().await {
                Ok(stream) => return stream,
                Err(_) => tokio::task::yield_now().await,
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what} socket never accepted a connection"))
}

/// Send `GET /` and return the status line.
async fn get_status<S>(mut stream: S) -> String
where
    S: AsyncReadExt + AsyncWriteExt + Unpin,
{
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.unwrap();
    let text = String::from_utf8_lossy(&response);
    text.lines().next().unwrap().trim_end().to_string()
}

#[tokio::test]
async fn serves_tcp_and_unix_at_once() {
    let tmp = tempfile::tempdir().unwrap();
    let socket = tmp.path().join("wayfare.sock");

    // Port 0 so the test doesn't collide with anything already bound;
    // the OS-assigned port is read back off the listener.
    let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = probe.local_addr().unwrap();
    drop(probe);

    let listen = vec![Listen::Tcp(addr), Listen::Unix(socket.clone())];
    let server = tokio::spawn({
        let state = state(tmp.path());
        async move { serve(state, &listen, None).await }
    });

    // Wait for both sockets to come up rather than sleeping a fixed
    // amount, which would be flaky on a loaded machine. The timeout
    // turns "this socket never appeared" into a failure rather than a
    // test that hangs until the suite is killed.
    let tcp = connect(|| tokio::net::TcpStream::connect(addr), "tcp").await;
    let unix = connect(|| tokio::net::UnixStream::connect(socket.clone()), "unix").await;

    assert_eq!(get_status(tcp).await, "HTTP/1.1 200 OK");
    assert_eq!(get_status(unix).await, "HTTP/1.1 200 OK");

    server.abort();
}

#[tokio::test]
async fn a_taken_address_fails_before_anything_is_served() {
    let tmp = tempfile::tempdir().unwrap();
    let socket = tmp.path().join("wayfare.sock");

    // Hold the port so the second bind has to fail.
    let held = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = held.local_addr().unwrap();

    let listen = vec![Listen::Unix(socket.clone()), Listen::Tcp(addr)];
    let err = serve(state(tmp.path()), &listen, None)
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(err, format!("binding {addr}"));
}

#[tokio::test]
async fn an_empty_listen_list_is_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let err = serve(state(tmp.path()), &[], None)
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(err, "no listen address given");
}

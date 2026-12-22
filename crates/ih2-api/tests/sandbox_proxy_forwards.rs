//! Does the proxy actually carry a request to the right sandbox?
//!
//! The unit tests next to `sandbox_proxy` check the parsing, which is the part
//! that is easy to check and not the part that would embarrass anyone. This
//! runs the thing: a real HTTP/2 backend on one port, the proxy on another,
//! and a real client asking for a sandbox -- over h2 by hostname, and over
//! HTTP/1.1 by header, which is how E2B's own SDK addresses one.
//!
//! No VM and no gRPC service, deliberately. What is under test is the routing
//! and the forwarding; putting a guest behind it would make the test need
//! `/dev/kvm` and a kernel image to tell us something about `hyper`.

use std::net::SocketAddr;
use std::sync::Arc;

use bytes::Bytes;
use http_body_util::{BodyExt, Empty, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::net::{TcpListener, TcpStream};

use ih2_api::sandbox_proxy::{serve_listener, PortMap};

/// A backend that answers every request by describing what it received, so the
/// test can assert on what actually arrived rather than on a status code.
async fn spawn_backend() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind backend");
    let addr = listener.local_addr().expect("backend addr");

    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let service = service_fn(|req: Request<Incoming>| async move {
                    let authority = req
                        .uri()
                        .authority()
                        .map_or_else(|| "(none)".to_owned(), ToString::to_string);
                    let body = format!(
                        "method={} path={} authority={} grpc={}",
                        req.method(),
                        req.uri().path(),
                        authority,
                        req.headers()
                            .get("x-grpc-like")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("(absent)")
                    );
                    Ok::<_, hyper::Error>(Response::new(Full::new(Bytes::from(body))))
                });
                let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });

    addr
}

/// Send one h2 request to `proxy` asking for `authority`, declaring itself
/// gRPC, and return the status plus the gRPC status header if there is one.
async fn grpc_through_proxy(
    proxy: SocketAddr,
    authority: &str,
) -> (StatusCode, Option<String>, Option<String>, usize) {
    let stream = TcpStream::connect(proxy).await.expect("connect to proxy");
    let (mut sender, connection) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(stream))
            .await
            .expect("h2 handshake with proxy");
    tokio::spawn(async move {
        let _ = connection.await;
    });

    let request = Request::builder()
        .method("POST")
        .uri(format!("http://{authority}/process.Process/Start"))
        .header("content-type", "application/grpc")
        .body(Empty::<Bytes>::new())
        .expect("build request");

    let response = sender.send_request(request).await.expect("send");
    let status = response.status();
    let header = |name: &str| {
        response
            .headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    let grpc_status = header("grpc-status");
    let grpc_message = header("grpc-message");
    // The body length matters: a gRPC client decodes a body as length-prefixed
    // messages, so an error must carry none.
    let body_len = response
        .into_body()
        .collect()
        .await
        .expect("collect")
        .to_bytes()
        .len();
    (status, grpc_status, grpc_message, body_len)
}

/// Send one h2 request to `proxy` asking for `authority`.
async fn through_proxy(proxy: SocketAddr, authority: &str, path: &str) -> (StatusCode, String) {
    let stream = TcpStream::connect(proxy).await.expect("connect to proxy");
    let (mut sender, connection) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(stream))
            .await
            .expect("h2 handshake with proxy");
    tokio::spawn(async move {
        let _ = connection.await;
    });

    let request = Request::builder()
        .method("POST")
        .uri(format!("http://{authority}{path}"))
        .header("x-grpc-like", "carried-through")
        .body(Empty::<Bytes>::new())
        .expect("build request");

    let response = sender
        .send_request(request)
        .await
        .expect("send through proxy");
    let status = response.status();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("collect body")
        .to_bytes();
    (status, String::from_utf8_lossy(&body).into_owned())
}

/// Start the proxy on an ephemeral port; returns where it is listening and the
/// shutdown sender.
///
/// The sender comes back rather than being dropped here because dropping it
/// *is* the shutdown signal -- a oneshot receiver resolves when its sender
/// goes away. The first version of this helper bound it as `_tx` and let it
/// fall out of scope, so every proxy stopped before the test could connect and
/// every test failed with a connection reset.
async fn spawn_proxy(routes: Arc<PortMap>) -> (SocketAddr, tokio::sync::oneshot::Sender<()>) {
    // Bound once and handed to the proxy, so the port is held from the moment
    // it is known. Binding to learn it, dropping and letting the proxy bind it
    // again left a window in which a test running beside this one took the
    // same port: the proxy that lost failed to bind, silently, and the test
    // went on to talk to the other's proxy and its routes.
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");

    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _ = serve_listener(listener, routes, rx).await;
    });

    // Connections queue on the bound listener until the proxy accepts them,
    // so there is nothing to wait for.
    (addr, tx)
}

/// The whole point: a request for `{port}-{sandbox}` reaches that sandbox's
/// listener, with its path and headers intact.
#[tokio::test]
async fn a_request_for_a_sandbox_hostname_reaches_that_sandbox() {
    let backend = spawn_backend().await;

    let routes = Arc::new(PortMap::new());
    routes.insert("sbx_test", 49983, backend);
    let (proxy, _shutdown) = spawn_proxy(Arc::clone(&routes)).await;

    let (status, body) = through_proxy(
        proxy,
        "49983-sbx_test.ironhypervisor.local",
        "/process.Process/Start",
    )
    .await;

    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert!(
        body.contains("path=/process.Process/Start"),
        "the path must survive the hop, or gRPC cannot name a method: {body}"
    );
    assert!(
        body.contains("grpc=carried-through"),
        "headers must survive too, since gRPC metadata rides in them: {body}"
    );
    assert!(
        body.contains(&format!("authority={backend}")),
        "the authority should be rewritten to the backend's own: {body}"
    );
}

/// A name that parses but belongs to no sandbox is refused, rather than being
/// sent to whichever sandbox happens to be first.
#[tokio::test]
async fn an_unknown_sandbox_is_not_routed_anywhere() {
    let routes = Arc::new(PortMap::new());
    let (proxy, _shutdown) = spawn_proxy(Arc::clone(&routes)).await;

    let (status, _) = through_proxy(proxy, "49983-sbx_nothere.local", "/x").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// A bare hostname is a request for the control plane. It must not be guessed
/// into a sandbox.
#[tokio::test]
async fn a_hostname_with_no_sandbox_in_it_is_refused() {
    let routes = Arc::new(PortMap::new());
    let (proxy, _shutdown) = spawn_proxy(Arc::clone(&routes)).await;

    let (status, body) = through_proxy(proxy, "api.ironhypervisor.local", "/sandboxes").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

/// A route whose backend is not listening answers 502 rather than hanging or
/// dying: the sandbox's VM may have gone away between the map and the dial.
#[tokio::test]
async fn a_sandbox_whose_listener_is_gone_answers_bad_gateway() {
    // An address nothing can accept on: a connection to port 0 always fails
    // (refused on Linux, invalid on Windows). Binding a listener and
    // dropping it would leave a real port free for another test, running in
    // parallel, to bind -- and answer 404 where this expects a failed dial.
    let dead_addr: std::net::SocketAddr = "127.0.0.1:0".parse().expect("addr");

    let routes = Arc::new(PortMap::new());
    routes.insert("sbx_dead", 49983, dead_addr);
    let (proxy, _shutdown) = spawn_proxy(Arc::clone(&routes)).await;

    let (status, _) = through_proxy(proxy, "49983-sbx_dead.local", "/x").await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
}

/// A gRPC client cannot read an HTTP status. Refusing one with a bare 404
/// reaches it as `Unimplemented ... malformed header: missing HTTP
/// content-type`, which names neither the problem nor the sandbox -- observed
/// with grpcurl against a sandbox that had just been deleted.
#[tokio::test]
async fn a_grpc_client_is_refused_in_grpc_terms() {
    let routes = Arc::new(PortMap::new());
    let (proxy, _shutdown) = spawn_proxy(Arc::clone(&routes)).await;

    // Unknown sandbox: NOT_FOUND is 5.
    let (status, grpc_status, message, body_len) =
        grpc_through_proxy(proxy, "49983-sbx_gone.local").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "gRPC carries its status in a header"
    );
    assert_eq!(grpc_status.as_deref(), Some("5"));
    assert!(
        message.unwrap_or_default().contains("no sandbox"),
        "and says which problem it was"
    );
    assert_eq!(
        body_len, 0,
        "a gRPC error carries no body: a client decodes one as a length-prefixed message and reports a nonsense length"
    );

    // A name that is not a sandbox at all: INVALID_ARGUMENT is 3.
    let (_, grpc_status, _, _) = grpc_through_proxy(proxy, "api.local").await;
    assert_eq!(grpc_status.as_deref(), Some("3"));
}

/// A sandbox whose listener has gone is UNAVAILABLE rather than NOT_FOUND:
/// the name resolved, so telling a client the sandbox does not exist would
/// send it to create another one.
#[tokio::test]
async fn a_dead_listener_is_unavailable_not_missing() {
    // An address nothing can accept on; see the bad-gateway test above.
    let dead_addr: std::net::SocketAddr = "127.0.0.1:0".parse().expect("addr");

    let routes = Arc::new(PortMap::new());
    routes.insert("sbx_dead", 49983, dead_addr);
    let (proxy, _shutdown) = spawn_proxy(Arc::clone(&routes)).await;

    let (_, grpc_status, _, _) = grpc_through_proxy(proxy, "49983-sbx_dead.local").await;
    assert_eq!(grpc_status.as_deref(), Some("14"));
}

/// A non-gRPC client still gets the HTTP status, since that is what it reads.
#[tokio::test]
async fn a_plain_http_client_still_gets_an_http_status() {
    let routes = Arc::new(PortMap::new());
    let (proxy, _shutdown) = spawn_proxy(Arc::clone(&routes)).await;

    let (status, _) = through_proxy(proxy, "49983-sbx_gone.local", "/x").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// Send an ordinary HTTP/1.1 request, the way E2B's own SDK does.
///
/// Separate from [`through_proxy`] because the version is the whole point: an
/// h2 client cannot show that an h1 one is served.
async fn through_proxy_h1(proxy: SocketAddr, headers: &[(&str, &str)]) -> (StatusCode, String) {
    let stream = TcpStream::connect(proxy).await.expect("connect to proxy");
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .expect("h1 handshake with proxy");
    tokio::spawn(async move {
        let _ = connection.await;
    });

    let mut request = Request::builder()
        .method("POST")
        .uri("/filesystem.Filesystem/ListDir")
        .header(hyper::header::HOST, "localhost:49983");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = sender
        .send_request(request.body(Empty::<Bytes>::new()).expect("build request"))
        .await
        .expect("send through proxy");

    let status = response.status();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("collect body")
        .to_bytes();
    (status, String::from_utf8_lossy(&body).into_owned())
}

/// The bug this guards against: the proxy served HTTP/2 with prior knowledge
/// only, so an HTTP/1.1 client was rejected at the connection preface, before
/// any routing ran. Every test above uses an h2 client and so all of them
/// passed while E2B's own SDK could not make a single request.
#[tokio::test]
async fn an_http1_client_is_served_and_routed() {
    let backend = spawn_backend().await;

    let routes = Arc::new(PortMap::new());
    routes.insert("sbx_test", 49983, backend);
    let (proxy, _shutdown) = spawn_proxy(Arc::clone(&routes)).await;

    let (status, body) = through_proxy_h1(
        proxy,
        &[
            ("e2b-sandbox-id", "sbx_test"),
            ("e2b-sandbox-port", "49983"),
        ],
    )
    .await;

    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert!(
        body.contains("path=/filesystem.Filesystem/ListDir"),
        "the path must survive the hop: {body}"
    );
}

/// The SDK names the sandbox in headers and addresses the proxy as plain
/// `localhost:49983`, so there is no hostname carrying the sandbox at all.
#[tokio::test]
async fn the_sdks_headers_route_when_the_hostname_cannot() {
    let backend = spawn_backend().await;
    let routes = Arc::new(PortMap::new());
    routes.insert("sbx_test", 49983, backend);
    let (proxy, _shutdown) = spawn_proxy(Arc::clone(&routes)).await;

    // Without the header there is nothing to route on: `localhost:49983` is
    // the proxy's own address and names no sandbox.
    let (status, body) = through_proxy_h1(proxy, &[]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");

    // With it, the same request reaches the sandbox.
    let (status, _) = through_proxy_h1(proxy, &[("e2b-sandbox-id", "sbx_test")]).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the port should default to envd's when only the id is given"
    );

    // And a header naming nothing is a 404, not someone else's sandbox.
    let (status, _) = through_proxy_h1(proxy, &[("e2b-sandbox-id", "sbx_other")]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

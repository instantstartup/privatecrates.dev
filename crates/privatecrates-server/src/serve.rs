//! Accepting connections and serving each through hyper, with the limits a connection is held to before its requests
//! reach the router; `request_limits` holds the ones each request passes after that.

use std::{
    convert::Infallible,
    io,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use axum::{
    Router,
    body::{Body, Bytes},
    extract::Request,
};
use hyper::body::{Body as HttpBody, Frame, Incoming, SizeHint};
use hyper_util::{
    rt::{TokioExecutor, TokioIo, TokioTimer},
    server::conn::auto::Builder,
    service::TowerToHyperService,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpListener,
    sync::{OwnedSemaphorePermit, Semaphore, watch},
};
use tower::{ServiceExt, service_fn};

use crate::{log_chain::LogChain, request_limits::MAX_CONCURRENT_REQUESTS};

/// The longest a client may take to send a request's headers, and the longest a connection may stay open with no
/// request in flight; the connection is closed past it. hyper's HTTP/1 header timer already runs from the end of one
/// response to the next request's headers, so one limit covers both.
pub const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// Connections open at once; past this, a new connection is closed as soon as it is accepted, without being read.
pub const MAX_CONNECTIONS: usize = 4096;
// Every request the server lets in at once may come on a connection of its own, with as many again left idle.
const _: () = assert!(MAX_CONNECTIONS >= 2 * MAX_CONCURRENT_REQUESTS);
/// How often an HTTP/2 connection is pinged, and how long its answer may take before the connection is closed.
const HTTP2_KEEP_ALIVE: Duration = Duration::from_secs(20);
/// The wait after accepting fails for a reason that is not the one connection's, such as running out of open files.
const ACCEPT_RETRY: Duration = Duration::from_secs(1);

/// The limits [`serve`] holds every connection to.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub header_read_timeout: Duration,
    pub max_connections: usize,
}

impl Limits {
    pub const DEFAULT: Limits = Limits {
        header_read_timeout: HEADER_READ_TIMEOUT,
        max_connections: MAX_CONNECTIONS,
    };
}

/// Serves `app` on every connection `listener` accepts, for as long as the program runs.
pub async fn serve(listener: TcpListener, app: Router, limits: Limits) -> Infallible {
    let permits = Arc::new(Semaphore::new(limits.max_connections));
    let builder = Arc::new(connection_builder(limits));
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(e) if is_connection_error(&e) => {
                log::debug!(error:% = LogChain(&e); "accepting a connection failed");
                continue;
            }
            Err(e) => {
                log::warn!(error:% = LogChain(&e); "accepting connections failed; trying again in a second");
                tokio::time::sleep(ACCEPT_RETRY).await;
                continue;
            }
        };
        // Dropping the stream closes the connection unread: nothing waits for a permit.
        let Ok(permit) = permits.clone().try_acquire_owned() else {
            log::warn!(max_connections = limits.max_connections; "connection refused: at the connection cap");
            continue;
        };
        if let Err(e) = stream.set_nodelay(true) {
            log::debug!(error:% = LogChain(&e); "setting TCP_NODELAY failed");
        }
        tokio::spawn(serve_connection(
            builder.clone(),
            TokioIo::new(stream),
            app.clone(),
            limits,
            permit,
        ));
    }
}

fn connection_builder(limits: Limits) -> Builder<TokioExecutor> {
    let mut builder = Builder::new(TokioExecutor::new());
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(limits.header_read_timeout);
    builder
        .http2()
        .timer(TokioTimer::new())
        .keep_alive_interval(HTTP2_KEEP_ALIVE)
        .keep_alive_timeout(HTTP2_KEEP_ALIVE);
    builder
}

/// Serves one connection; its permit is released when the connection ends. Once it has had no request in flight for
/// its header-read timeout, which also covers what no hyper timer does (telling HTTP/1 from HTTP/2, and HTTP/2's
/// preface and settings), it is shut down gracefully: hyper sends what it still holds of the last response, and an
/// HTTP/2 client is told with a GOAWAY. A client that doesn't take that within the same timeout again is cut off.
async fn serve_connection<I>(
    builder: Arc<Builder<TokioExecutor>>,
    io: TokioIo<I>,
    app: Router,
    limits: Limits,
    _permit: OwnedSemaphorePermit,
) where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let requests = Arc::new(watch::Sender::new(0));
    let service = service_fn({
        let requests = requests.clone();
        move |request: Request<Incoming>| {
            let in_flight = InFlight::start(&requests);
            let call = app.clone().oneshot(request);
            async move {
                let response = call.await?;
                Ok::<_, Infallible>(response.map(|body| Tracked {
                    body,
                    _in_flight: in_flight,
                }))
            }
        }
    });
    let connection = builder.serve_connection_with_upgrades(io, TowerToHyperService::new(service));
    tokio::pin!(connection);
    let result = tokio::select! {
        biased;
        result = connection.as_mut() => result,
        () = idle(&requests, limits.header_read_timeout) => {
            log::debug!("a connection was idle too long; closing it");
            connection.as_mut().graceful_shutdown();
            match tokio::time::timeout(limits.header_read_timeout, connection).await {
                Ok(result) => result,
                Err(_) => {
                    log::debug!("a closing connection did not finish in time; dropping it");
                    return;
                }
            }
        }
    };
    if let Err(e) = result {
        log::debug!(error:% = LogChain(&*e); "a connection ended with an error");
    }
}

/// Ends once the connection has had no request in flight for `limit`; `in_flight` counts its requests whose call is
/// pending or whose response body is still being sent.
async fn idle(in_flight: &watch::Sender<usize>, limit: Duration) {
    // `serve_connection` holds the sender for as long as this runs, so the receiver's waits can't fail.
    const HELD: &str = "serve_connection holds the sender";
    let mut watching = in_flight.subscribe();
    loop {
        watching.wait_for(|n| *n == 0).await.expect(HELD);
        // With none in flight the next change can only be a request starting, so any change, even one whose
        // request has ended again since, restarts the wait.
        match tokio::time::timeout(limit, watching.changed()).await {
            Ok(changed) => changed.expect(HELD),
            Err(_) => return,
        }
    }
}

/// One request in flight, counted in its connection's count until dropped.
struct InFlight(Arc<watch::Sender<usize>>);

impl InFlight {
    fn start(in_flight: &Arc<watch::Sender<usize>>) -> Self {
        in_flight.send_modify(|n| *n += 1);
        Self(in_flight.clone())
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n -= 1);
    }
}

/// A response body that keeps its request in flight until hyper has sent it whole or dropped it.
struct Tracked {
    body: Body,
    _in_flight: InFlight,
}

impl HttpBody for Tracked {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        Pin::new(&mut self.body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

/// An accept error that is the one connection's, gone before it was accepted, rather than the listener's.
fn is_connection_error(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
    )
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use axum::routing::get;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt, DuplexStream},
        net::TcpStream,
        task::JoinHandle,
    };

    use super::*;

    const HALF_HEADERS: &[u8] = b"GET / HTTP/1.1\r\nHost: x\r\n";
    const REST_OF_HEADERS: &[u8] = b"Connection: close\r\n\r\n";
    const REQUEST: &[u8] = b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";

    const KEEP_ALIVE_REQUEST: &[u8] = b"GET / HTTP/1.1\r\nHost: x\r\n\r\n";
    /// How long `/stream` waits between its two chunks: past the idle limit.
    const STREAM_PAUSE: Duration = Duration::from_secs(120);
    /// The size of `/large`'s body: more than hyper's write buffer and the loopback socket buffers hold, so most of it
    /// is still unsent when hyper has taken the whole body.
    const LARGE: usize = 16 << 20;

    fn limits(max_connections: usize) -> Limits {
        Limits {
            header_read_timeout: Duration::from_secs(10),
            max_connections,
        }
    }

    async fn start(limits: Limits) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(serve(listener, app(), limits));
        addr
    }

    /// One connection, served as `serve` serves each, over an in-memory pipe: its client's end, and the server's
    /// task. A write on the pipe wakes the server at once, where loopback TCP can leave bytes in flight while every
    /// task waits, and the paused clock then moves on to the next timer, such as the idle limit.
    fn serve_in_memory(limits: Limits) -> (DuplexStream, JoinHandle<()>) {
        let (client, server) = tokio::io::duplex(64 << 10);
        let permit = Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap();
        let builder = Arc::new(connection_builder(limits));
        let served = tokio::spawn(serve_connection(
            builder,
            TokioIo::new(server),
            app(),
            limits,
            permit,
        ));
        (client, served)
    }

    fn app() -> Router {
        let stream = || async {
            Body::from_stream(futures_util::stream::unfold(0, |step| async move {
                match step {
                    0 => Some((Ok::<_, Infallible>("first"), 1)),
                    1 => {
                        tokio::time::sleep(STREAM_PAUSE).await;
                        Some((Ok("last"), 2))
                    }
                    _ => None,
                }
            }))
        };
        let mut large = vec![b'x'; LARGE];
        large.extend_from_slice(b"end");
        let large = Bytes::from(large);
        Router::new()
            .route("/", get(|| async { "ok" }))
            .route("/stream", get(stream))
            .route("/large", get(move || async move { large }))
    }

    /// What the server sends until it has sent `end`, without waiting for the connection to close.
    async fn read_until(stream: &mut (impl AsyncRead + Unpin), end: &[u8]) -> Vec<u8> {
        let mut answer = Vec::new();
        while !answer.windows(end.len()).any(|w| w == end) {
            let mut chunk = [0; 1024];
            let read = tokio::time::timeout(Duration::from_secs(1), stream.read(&mut chunk))
                .await
                .expect("the server stopped sending")
                .unwrap();
            assert_ne!(read, 0, "closed after {}", String::from_utf8_lossy(&answer));
            answer.extend_from_slice(&chunk[..read]);
        }
        answer
    }

    /// How long the server has to answer or close once nothing is left to wait for: well short of any header timeout
    /// the tests set.
    const PROMPTLY: Duration = Duration::from_secs(1);

    /// Everything the server sends until it closes the connection, which it must do `within` that much of the paused
    /// clock.
    async fn read_to_close(
        stream: &mut (impl AsyncRead + Unpin),
        within: Duration,
    ) -> io::Result<Vec<u8>> {
        let mut answer = Vec::new();
        tokio::time::timeout(within, stream.read_to_end(&mut answer))
            .await
            .expect("the server neither answered nor closed the connection")?;
        Ok(answer)
    }

    async fn assert_answered_ok(stream: &mut TcpStream) {
        let answer = String::from_utf8(read_to_close(stream, PROMPTLY).await.unwrap()).unwrap();
        assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
        assert!(answer.ends_with("\r\n\r\nok"), "{answer}");
    }

    /// The connection, which `what` names in a failure, is closed with no HTTP response; an HTTP/2 server's own
    /// settings frame may come first.
    async fn assert_closed_unanswered(
        stream: &mut (impl AsyncRead + Unpin),
        within: Duration,
        what: &str,
    ) {
        match read_to_close(stream, within).await {
            Ok(answer) => assert!(
                !answer.starts_with(b"HTTP/"),
                "{what}: {}",
                String::from_utf8_lossy(&answer)
            ),
            Err(e) => assert_eq!(e.kind(), io::ErrorKind::ConnectionReset, "{what}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_connection_that_never_finishes_its_first_request_is_closed() {
        const HTTP2_PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
        // Every way to stop short of a request: each prefix of an HTTP/1 request, the empty one included, and of
        // HTTP/2's preface, the whole preface included.
        let prefixes: Vec<&[u8]> = (0..REQUEST.len())
            .map(|len| &REQUEST[..len])
            .chain((1..=HTTP2_PREFACE.len()).map(|len| &HTTP2_PREFACE[..len]))
            .collect();
        let addr = start(limits(prefixes.len() + 1)).await;
        let mut slow = Vec::new();
        for prefix in &prefixes {
            let mut stream = TcpStream::connect(addr).await.unwrap();
            stream.write_all(prefix).await.unwrap();
            slow.push(stream);
        }
        // Answered after every connection before it was accepted, in the order they came.
        let mut prompt = TcpStream::connect(addr).await.unwrap();
        prompt.write_all(REQUEST).await.unwrap();
        assert_answered_ok(&mut prompt).await;

        tokio::time::advance(Duration::from_secs(11)).await;
        for (prefix, stream) in prefixes.iter().zip(&mut slow) {
            // A connection past HTTP/2's whole preface is told with a GOAWAY, which this client never answers, so
            // it is cut off only a timeout later.
            let what = format!("after {:?}", String::from_utf8_lossy(prefix));
            assert_closed_unanswered(stream, Duration::from_secs(11), &what).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn past_the_cap_a_connection_is_closed_without_being_served() {
        let addr = start(limits(1)).await;
        let mut held = TcpStream::connect(addr).await.unwrap();
        held.write_all(HALF_HEADERS).await.unwrap();
        let mut refused = TcpStream::connect(addr).await.unwrap();
        refused.write_all(REQUEST).await.unwrap();
        assert_closed_unanswered(&mut refused, PROMPTLY, "past the cap").await;

        // The held connection is still served, and once it ends its place is free again.
        held.write_all(REST_OF_HEADERS).await.unwrap();
        assert_answered_ok(&mut held).await;
        let mut next = TcpStream::connect(addr).await.unwrap();
        next.write_all(REQUEST).await.unwrap();
        assert_answered_ok(&mut next).await;
    }

    #[tokio::test(start_paused = true)]
    async fn an_idle_keep_alive_connection_is_closed() {
        let (mut kept, served) = serve_in_memory(limits(1));
        // Each request starts the idle time again: requests just under the limit apart keep the connection open.
        for _ in 0..3 {
            kept.write_all(KEEP_ALIVE_REQUEST).await.unwrap();
            read_until(&mut kept, b"\r\n\r\nok").await;
            tokio::time::advance(Duration::from_secs(9)).await;
        }
        tokio::time::advance(Duration::from_secs(2)).await;
        assert_closed_unanswered(&mut kept, PROMPTLY, "idle").await;
        tokio::time::timeout(PROMPTLY, served)
            .await
            .expect("the server kept serving the connection")
            .unwrap();
    }

    /// HTTP/2 needs this test of its own: hyper has no timer for an HTTP/2 connection with no stream open, so only
    /// the idle limit closes it, where an idle HTTP/1 connection is also closed by hyper's header timer.
    #[tokio::test(start_paused = true)]
    async fn an_idle_http2_connection_is_closed() {
        let (client, served) = serve_in_memory(limits(1));
        let (mut sender, connection) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(client))
                .await
                .unwrap();
        let connection = tokio::spawn(connection);
        // Each request starts the idle time again: requests just under the limit apart keep the connection open.
        for _ in 0..3 {
            sender.ready().await.unwrap();
            let request = Request::get("http://x/").body(Body::empty()).unwrap();
            let response = sender.send_request(request).await.unwrap();
            assert_eq!(response.status(), 200);
            let body = axum::body::to_bytes(Body::new(response.into_body()), usize::MAX);
            assert_eq!(body.await.unwrap(), "ok");
            tokio::time::advance(Duration::from_secs(9)).await;
        }
        tokio::time::advance(Duration::from_secs(2)).await;
        tokio::time::timeout(PROMPTLY, connection)
            .await
            .expect("the server kept the connection open")
            .unwrap()
            .unwrap();
        tokio::time::timeout(PROMPTLY, served)
            .await
            .expect("the server kept serving the connection")
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_response_still_being_sent_is_sent_whole() {
        // Each row: the path, what the client reads before it stops reading, for how long, and how the whole response
        // ends. `/stream`'s body is still being produced past the idle limit; `/large`'s has been taken by hyper whole
        // but is still being written to a client that isn't reading.
        let rows: [(&str, &[u8], Duration, &[u8]); 2] = [
            ("/stream", b"first\r\n", STREAM_PAUSE, b"last\r\n0\r\n\r\n"),
            ("/large", b"\r\n\r\n", Duration::from_secs(11), b"xxend"),
        ];
        for (path, read_first, pause, end) in rows {
            let addr = start(limits(1)).await;
            let mut stream = TcpStream::connect(addr).await.unwrap();
            let request = format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
            stream.write_all(request.as_bytes()).await.unwrap();
            let first = read_until(&mut stream, read_first).await;

            tokio::time::advance(pause).await;
            let rest = read_to_close(&mut stream, PROMPTLY).await.unwrap();
            let sent = first.len() + rest.len();
            assert!(
                rest.ends_with(end),
                "{path}: {sent} bytes, ending {:?}",
                String::from_utf8_lossy(&rest[rest.len().saturating_sub(16)..])
            );
        }
    }
}

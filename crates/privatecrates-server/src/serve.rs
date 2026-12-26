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
    net::{TcpListener, TcpStream},
    sync::{OwnedSemaphorePermit, Semaphore, watch},
};
use tower::{ServiceExt, service_fn};

use crate::{log_chain::LogChain, request_limits::MAX_CONCURRENT_REQUESTS};

/// The longest a client may take to send a request's headers, and a new connection its first request's; the
/// connection is closed past it.
pub const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// The longest a connection may stay open with no request in flight after its first; it is closed past it.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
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
    pub idle_timeout: Duration,
    pub max_connections: usize,
}

impl Limits {
    pub const DEFAULT: Limits = Limits {
        header_read_timeout: HEADER_READ_TIMEOUT,
        idle_timeout: IDLE_TIMEOUT,
        max_connections: MAX_CONNECTIONS,
    };
}

/// Serves `app` on every connection `listener` accepts, for as long as the program runs.
pub async fn serve(listener: TcpListener, app: Router, limits: Limits) -> Infallible {
    let permits = Arc::new(Semaphore::new(limits.max_connections));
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
    let builder = Arc::new(builder);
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
        tokio::spawn(serve_connection(
            builder.clone(),
            stream,
            app.clone(),
            limits,
            permit,
        ));
    }
}

/// Serves one connection; its permit is released when the connection ends. The connection is closed once it has had
/// no request in flight for [`idle`]'s limit, which also covers what no hyper timer does: telling HTTP/1 from HTTP/2,
/// and HTTP/2's preface and settings.
async fn serve_connection(
    builder: Arc<Builder<TokioExecutor>>,
    stream: TcpStream,
    app: Router,
    limits: Limits,
    _permit: OwnedSemaphorePermit,
) {
    if let Err(e) = stream.set_nodelay(true) {
        log::debug!(error:% = LogChain(&e); "setting TCP_NODELAY failed");
    }
    let activity = Arc::new(watch::Sender::new(Activity::default()));
    let service = service_fn({
        let activity = activity.clone();
        move |request: Request<Incoming>| {
            let in_flight = InFlight::start(&activity);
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
    let connection = builder
        .serve_connection_with_upgrades(TokioIo::new(stream), TowerToHyperService::new(service));
    tokio::select! {
        biased;
        result = connection => if let Err(e) = result {
            log::debug!(error:% = LogChain(&*e); "a connection ended with an error");
        },
        () = idle(&activity, limits) => log::debug!("a connection was idle too long; closing it"),
    }
}

/// What [`idle`] watches of a connection's requests.
#[derive(Clone, Copy, Default)]
struct Activity {
    /// Requests whose call is pending or whose response body is still being sent.
    in_flight: usize,
    /// Requests ever started, so that one started and ended between two looks still counts.
    started: u64,
}

/// Ends once the connection has had no request in flight for its limit: `limits.header_read_timeout` before its first
/// request, `limits.idle_timeout` after.
async fn idle(activity: &watch::Sender<Activity>, limits: Limits) {
    // `serve_connection` holds the sender for as long as this runs, so the receiver's waits can't fail.
    const HELD: &str = "serve_connection holds the sender";
    let mut watching = activity.subscribe();
    let mut limit = limits.header_read_timeout;
    loop {
        let started = watching
            .wait_for(|a| a.in_flight == 0)
            .await
            .expect(HELD)
            .started;
        let woken = watching.wait_for(|a| a.in_flight > 0 || a.started != started);
        if tokio::time::timeout(limit, woken).await.is_err() {
            return;
        }
        limit = limits.idle_timeout;
    }
}

/// One request in flight, counted in its connection's [`Activity`] until dropped.
struct InFlight(Arc<watch::Sender<Activity>>);

impl InFlight {
    fn start(activity: &Arc<watch::Sender<Activity>>) -> Self {
        activity.send_modify(|a| {
            a.in_flight += 1;
            a.started += 1;
        });
        Self(activity.clone())
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.send_modify(|a| a.in_flight -= 1);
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
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    const HALF_HEADERS: &[u8] = b"GET / HTTP/1.1\r\nHost: x\r\n";
    const REST_OF_HEADERS: &[u8] = b"Connection: close\r\n\r\n";
    const REQUEST: &[u8] = b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";

    const KEEP_ALIVE_REQUEST: &[u8] = b"GET / HTTP/1.1\r\nHost: x\r\n\r\n";
    /// How long `/stream` waits between its two chunks: past the idle limit.
    const STREAM_PAUSE: Duration = Duration::from_secs(120);

    fn limits(max_connections: usize) -> Limits {
        Limits {
            header_read_timeout: Duration::from_secs(10),
            idle_timeout: Duration::from_secs(60),
            max_connections,
        }
    }

    async fn start(limits: Limits) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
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
        let app = Router::new()
            .route("/", get(|| async { "ok" }))
            .route("/stream", get(stream));
        tokio::spawn(serve(listener, app, limits));
        addr
    }

    /// What the server sends until it ends with `end`, without waiting for the connection to close.
    async fn read_until(stream: &mut TcpStream, end: &[u8]) -> Vec<u8> {
        let mut answer = Vec::new();
        while !answer.ends_with(end) {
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

    /// Everything the server sends until it closes the connection. On the paused clock the wait for that is a
    /// second, well short of any header timeout the tests set.
    async fn read_to_close(stream: &mut TcpStream) -> io::Result<Vec<u8>> {
        let mut answer = Vec::new();
        tokio::time::timeout(Duration::from_secs(1), stream.read_to_end(&mut answer))
            .await
            .expect("the server neither answered nor closed the connection")?;
        Ok(answer)
    }

    async fn assert_answered_ok(stream: &mut TcpStream) {
        let answer = String::from_utf8(read_to_close(stream).await.unwrap()).unwrap();
        assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
        assert!(answer.ends_with("\r\n\r\nok"), "{answer}");
    }

    /// The connection is closed with no HTTP response; an HTTP/2 server's own settings frame may come first.
    async fn assert_closed_unanswered(stream: &mut TcpStream) {
        match read_to_close(stream).await {
            Ok(answer) => assert!(
                !answer.starts_with(b"HTTP/"),
                "{}",
                String::from_utf8_lossy(&answer)
            ),
            Err(e) => assert_eq!(e.kind(), io::ErrorKind::ConnectionReset),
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
            println!("prefix: {:?}", String::from_utf8_lossy(prefix));
            assert_closed_unanswered(stream).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn past_the_cap_a_connection_is_closed_without_being_served() {
        let addr = start(limits(1)).await;
        let mut held = TcpStream::connect(addr).await.unwrap();
        held.write_all(HALF_HEADERS).await.unwrap();
        let mut refused = TcpStream::connect(addr).await.unwrap();
        refused.write_all(REQUEST).await.unwrap();
        assert_closed_unanswered(&mut refused).await;

        // The held connection is still served, and once it ends its place is free again.
        held.write_all(REST_OF_HEADERS).await.unwrap();
        assert_answered_ok(&mut held).await;
        let mut next = TcpStream::connect(addr).await.unwrap();
        next.write_all(REQUEST).await.unwrap();
        assert_answered_ok(&mut next).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_keep_alive_connection_idle_past_its_limit_is_closed_and_frees_its_place() {
        let addr = start(limits(1)).await;
        let mut kept = TcpStream::connect(addr).await.unwrap();
        // Each request starts the idle time again: requests just under the limit apart keep the connection open.
        for _ in 0..3 {
            kept.write_all(KEEP_ALIVE_REQUEST).await.unwrap();
            read_until(&mut kept, b"\r\n\r\nok").await;
            tokio::time::advance(Duration::from_secs(59)).await;
        }
        tokio::time::advance(Duration::from_secs(2)).await;
        assert_closed_unanswered(&mut kept).await;

        let mut next = TcpStream::connect(addr).await.unwrap();
        next.write_all(REQUEST).await.unwrap();
        assert_answered_ok(&mut next).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_response_still_streaming_keeps_its_connection_open() {
        let addr = start(limits(1)).await;
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(b"GET /stream HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        read_until(&mut stream, b"first\r\n").await;

        tokio::time::advance(Duration::from_secs(61)).await;
        tokio::time::advance(STREAM_PAUSE - Duration::from_secs(61)).await;
        let rest = read_to_close(&mut stream).await.unwrap();
        assert!(
            rest.ends_with(b"last\r\n0\r\n\r\n"),
            "{}",
            String::from_utf8_lossy(&rest)
        );
    }
}

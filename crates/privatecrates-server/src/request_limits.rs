//! The limits every request passes, from the outside in: the body's limits, the whole request's deadline, load
//! shedding, and response compression on the way out. Each refusal answers in [`ApiError`]'s shape.

use std::{
    convert::Infallible,
    fmt,
    sync::{Arc, OnceLock},
    time::Duration,
};

use axum::{
    BoxError,
    body::{Body, Bytes},
    error_handling::HandleErrorLayer,
    extract::Request,
    http::{Extensions, HeaderMap, HeaderValue, StatusCode, Uri, Version, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::Route,
};
use futures_util::{Stream, StreamExt};
use tower::{
    Layer, Service, ServiceBuilder, limit::GlobalConcurrencyLimitLayer,
    load_shed::error::Overloaded, timeout::error::Elapsed,
};
use tower_http::compression::{CompressionLayer, Predicate, predicate::DefaultPredicate};

use crate::{
    config::{HostKind, host_kind},
    error::ApiError,
    routes,
};

/// Requests in flight at once; past this, more are answered 503 with `Retry-After` rather than queued.
const MAX_CONCURRENT_REQUESTS: usize = 512;
/// The longest a request may take, a publish's upload to GitHub and the reading of its body included.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
/// The longest wait for the next part of a request body: a client that stops sending is cut off.
const BODY_CHUNK_TIMEOUT: Duration = Duration::from_secs(20);

/// The stack, for [`Router::layer`](axum::Router::layer). `max_body` is the largest body anything accepts; each
/// route may accept less (axum's own limit is 2 MiB unless a route raises it).
pub(crate) fn layer(
    max_body: u64,
) -> impl Layer<
    Route,
    Service: Service<Request, Response = Response, Error = Infallible, Future: Send + 'static>
                 + Clone
                 + Send
                 + Sync
                 + 'static,
> + Clone
+ Send
+ Sync
+ 'static {
    ServiceBuilder::new()
        .layer(middleware::from_fn(move |request: Request, next: Next| {
            limit_body(max_body, request, next)
        }))
        .layer(HandleErrorLayer::new(refused))
        .timeout(REQUEST_TIMEOUT)
        .layer(HandleErrorLayer::new(refused))
        .load_shed()
        // axum applies the layer to each route (and, without state, on each request); the global layer's one
        // semaphore makes the limit the server's, where `concurrency_limit` would make one per application.
        .layer(GlobalConcurrencyLimitLayer::new(MAX_CONCURRENT_REQUESTS))
        .layer(CompressionLayer::new().compress_when(DefaultPredicate::new().and(may_compress)))
}

/// The share of requests in flight a request counts against, inside the server's.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Share {
    /// One organisation's registry, by the slug its host names. A slug with no registry has a share of its own too.
    Registry(String),
    /// GitHub's and Stripe's webhook deliveries.
    Webhooks,
    /// The website, the account API, and every host no registry answers.
    Site,
}

/// The share a request counts against: its host classified as the router classifies it, so a request counts
/// against the registry that serves it.
fn share(headers: &HeaderMap, uri: &Uri, base_domain: &str) -> Share {
    let host = routes::request_host(headers, uri).unwrap_or_default();
    match host_kind(base_domain, &host) {
        HostKind::Tenant(slug) => Share::Registry(slug.to_owned()),
        HostKind::Apex if uri.path().starts_with("/webhooks/") => Share::Webhooks,
        HostKind::Apex | HostKind::Www | HostKind::Unknown => Share::Site,
    }
}

/// The errors of tower's load shedding and deadline, the only ones the stack's services return.
async fn refused(error: BoxError) -> ApiError {
    if error.is::<Overloaded>() {
        ApiError::Overloaded {
            retry_after: HeaderValue::from_static("1"),
        }
    } else if error.is::<Elapsed>() {
        ApiError::RequestTimeout {
            seconds: REQUEST_TIMEOUT.as_secs(),
        }
    } else {
        ApiError::internal("a request layer failed")
    }
}

/// Never a response marked `no-store`: those concern a signed-in person or carry a credential, and a secret in one
/// could leak through its compressed length.
fn may_compress(_: StatusCode, _: Version, headers: &HeaderMap, _: &Extensions) -> bool {
    !headers.get_all(header::CACHE_CONTROL).iter().any(|value| {
        value
            .as_bytes()
            .split(|b| *b == b',')
            .any(|directive| directive.trim_ascii().eq_ignore_ascii_case(b"no-store"))
    })
}

/// Why a request body was cut off.
#[derive(Clone, Copy, Debug)]
enum BodyRefusal {
    TooLarge,
    Stalled,
}

impl BodyRefusal {
    fn error(self, max_body: u64) -> ApiError {
        match self {
            Self::TooLarge => ApiError::BodyTooLarge { limit: max_body },
            Self::Stalled => ApiError::BodyStalled {
                seconds: BODY_CHUNK_TIMEOUT.as_secs(),
            },
        }
    }
}

impl fmt::Display for BodyRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TooLarge => "the request body passed its limit",
            Self::Stalled => "the request body stalled",
        })
    }
}

impl std::error::Error for BodyRefusal {}

/// Refuses a compressed body or a declared length past `max_body` before anything reads it, and cuts off a body
/// that passes `max_body` or stalls as it is read. Whatever the handler made of the cut-off body (axum's own
/// rejection, most often), the client is answered with the refusal.
async fn limit_body(max_body: u64, request: Request, next: Next) -> Response {
    let headers = request.headers();
    let compressed = headers
        .get_all(header::CONTENT_ENCODING)
        .iter()
        .any(|encoding| !encoding.as_bytes().eq_ignore_ascii_case(b"identity"));
    if compressed {
        return ApiError::CompressedBody.into_response();
    }
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|length| length.to_str().ok()?.parse::<u64>().ok());
    if declared.is_some_and(|length| length > max_body) {
        return BodyRefusal::TooLarge.error(max_body).into_response();
    }
    let refusal = Arc::new(OnceLock::new());
    let (parts, body) = request.into_parts();
    let body = Body::from_stream(limited(body, max_body, refusal.clone()));
    let response = next.run(Request::from_parts(parts, body)).await;
    match refusal.get() {
        Some(refusal) => refusal.error(max_body).into_response(),
        None => response,
    }
}

/// `body`'s data, ended by the first refusal, which is also kept in `refusal` for [`limit_body`] to answer.
fn limited(
    body: Body,
    max_body: u64,
    refusal: Arc<OnceLock<BodyRefusal>>,
) -> impl Stream<Item = Result<Bytes, BoxError>> + Send + 'static {
    futures_util::stream::unfold(Some((body.into_data_stream(), 0u64)), move |state| {
        let refusal = refusal.clone();
        async move {
            let (mut data, seen) = state?;
            let cut = match tokio::time::timeout(BODY_CHUNK_TIMEOUT, data.next()).await {
                Err(_) => BodyRefusal::Stalled,
                Ok(None) => return None,
                Ok(Some(Err(error))) => return Some((Err(error.into()), None)),
                Ok(Some(Ok(chunk))) => {
                    let seen = seen.saturating_add(chunk.len() as u64);
                    if seen <= max_body {
                        return Some((Ok(chunk), Some((data, seen))));
                    }
                    BodyRefusal::TooLarge
                }
            };
            refusal.get_or_init(|| cut);
            Some((Err(cut.into()), None))
        }
    })
}

#[cfg(test)]
mod tests {
    use axum::{Router, routing::post};
    use tokio::{
        sync::{Notify, mpsc},
        time::Instant,
    };
    use tower::ServiceExt;

    use super::*;

    const MAX_BODY: u64 = 1024;

    /// A router whose one route reads the whole body, behind the stack.
    fn app() -> Router {
        Router::new()
            .route(
                "/",
                post(|body: Bytes| async move { body.len().to_string() }),
            )
            .layer(layer(MAX_BODY))
    }

    fn post_body(body: Body) -> Request {
        Request::post("/").body(body).unwrap()
    }

    async fn code(response: Response) -> String {
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        body["errors"][0]["code"].as_str().unwrap().to_owned()
    }

    /// A body sent in chunks, with no length.
    fn streamed(chunks: Vec<Bytes>) -> Body {
        Body::from_stream(futures_util::stream::iter(
            chunks.into_iter().map(Ok::<_, Infallible>),
        ))
    }

    #[tokio::test(start_paused = true)]
    async fn the_513th_request_in_flight_is_refused_at_once_with_retry_after() {
        let release = Arc::new(Notify::new());
        let (entered, mut entries) = mpsc::unbounded_channel();
        let hold = post(move || {
            let (release, entered) = (release.clone(), entered.clone());
            async move {
                let released = release.notified();
                entered.send(()).unwrap();
                released.await;
            }
        });
        // Two routes: the limit is the whole server's, not each route's.
        let app = Router::new()
            .route("/", hold.clone())
            .route("/other", hold)
            .layer(layer(MAX_BODY));
        let start = Instant::now();
        let held: Vec<_> = (0..MAX_CONCURRENT_REQUESTS)
            .map(|i| {
                let path = if i % 2 == 0 { "/" } else { "/other" };
                let request = Request::post(path).body(Body::empty()).unwrap();
                tokio::spawn(app.clone().oneshot(request))
            })
            .collect();
        for _ in 0..MAX_CONCURRENT_REQUESTS {
            entries.recv().await.unwrap();
        }

        let response = app.oneshot(post_body(Body::empty())).await.unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()[header::RETRY_AFTER], "1");
        assert_eq!(code(response).await, "request::overloaded");
        assert_eq!(Instant::now(), start);
        drop(held);
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_past_120s_times_out() {
        let app = Router::new()
            .route("/", post(|| tokio::time::sleep(Duration::from_secs(121))))
            .layer(layer(MAX_BODY));
        let start = Instant::now();
        let response = app.oneshot(post_body(Body::empty())).await.unwrap();
        assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(code(response).await, "request::timeout");
        assert_eq!(Instant::now() - start, REQUEST_TIMEOUT);
    }

    #[tokio::test(start_paused = true)]
    async fn a_body_over_the_limit_is_refused() {
        let at_limit = vec![0u8; MAX_BODY as usize];
        let response = app().oneshot(post_body(at_limit.into())).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        // Declared: refused before the body is read.
        let request = Request::post("/")
            .header(header::CONTENT_LENGTH, MAX_BODY + 1)
            .body(Body::from(vec![0u8; MAX_BODY as usize + 1]))
            .unwrap();
        // Streamed with no length: cut off as it passes the limit.
        let chunk = Bytes::from(vec![0u8; MAX_BODY as usize / 2]);
        let stream = streamed(vec![chunk.clone(), chunk.clone(), Bytes::from_static(b"!")]);
        for request in [request, post_body(stream)] {
            let response = app().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
            assert_eq!(code(response).await, "request::body_too_large");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_body_that_stalls_20s_is_cut_off() {
        let (chunks, receiver) = mpsc::channel::<Bytes>(1);
        chunks
            .send(Bytes::from_static(b"a first chunk"))
            .await
            .unwrap();
        let body = Body::from_stream(futures_util::stream::unfold(
            receiver,
            |mut receiver| async move {
                let chunk = receiver.recv().await?;
                Some((Ok::<_, Infallible>(chunk), receiver))
            },
        ));
        let start = Instant::now();
        let request = tokio::spawn(app().oneshot(post_body(body)));

        tokio::time::sleep(BODY_CHUNK_TIMEOUT - Duration::from_secs(1)).await;
        assert!(!request.is_finished());

        let response = request.await.unwrap().unwrap();
        assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
        assert_eq!(code(response).await, "request::body_stalled");
        assert_eq!(Instant::now() - start, BODY_CHUNK_TIMEOUT);
        drop(chunks);
    }

    #[tokio::test(start_paused = true)]
    async fn a_compressed_body_is_refused() {
        let request = |encoding| {
            Request::post("/")
                .header(header::CONTENT_ENCODING, encoding)
                .body(Body::from("body"))
                .unwrap()
        };
        let response = app().oneshot(request("gzip")).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(code(response).await, "request::compressed_body");

        let response = app().oneshot(request("identity")).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[test]
    fn each_request_counts_against_the_share_of_the_host_that_serves_it() {
        let registry = |slug: &str| Share::Registry(slug.to_owned());
        let cases = [
            // (base domain, Host, path, share)
            (
                "privatecrates.dev",
                "acme.privatecrates.dev",
                "/index/config.json",
                registry("acme"),
            ),
            (
                "privatecrates.dev",
                "ACME.PrivateCrates.dev",
                "/index/config.json",
                registry("acme"),
            ),
            // A slug with no registry is answered behind its own share.
            (
                "privatecrates.dev",
                "nosuchorg.privatecrates.dev",
                "/",
                registry("nosuchorg"),
            ),
            (
                "privatecrates.dev",
                "acme.privatecrates.dev",
                "/webhooks/github",
                registry("acme"),
            ),
            (
                "localhost:8080",
                "acme.localhost:8080",
                "/index/config.json",
                registry("acme"),
            ),
            // A port the base domain lacks names no registry: the router answers it 404.
            (
                "privatecrates.dev",
                "acme.privatecrates.dev:8443",
                "/",
                Share::Site,
            ),
            (
                "privatecrates.dev",
                "privatecrates.dev",
                "/webhooks/github",
                Share::Webhooks,
            ),
            (
                "privatecrates.dev",
                "PrivateCrates.dev",
                "/webhooks/stripe",
                Share::Webhooks,
            ),
            (
                "privatecrates.dev",
                "privatecrates.dev",
                "/api/session",
                Share::Site,
            ),
            ("privatecrates.dev", "privatecrates.dev", "/", Share::Site),
            (
                "privatecrates.dev",
                "www.privatecrates.dev",
                "/webhooks/github",
                Share::Site,
            ),
            (
                "privatecrates.dev",
                "a.b.privatecrates.dev",
                "/",
                Share::Site,
            ),
            ("privatecrates.dev", "example.com", "/", Share::Site),
        ];
        for (base_domain, host, path, expected) in cases {
            let headers = HeaderMap::from_iter([(header::HOST, HeaderValue::from_static(host))]);
            let uri = Uri::from_static(path);
            assert_eq!(share(&headers, &uri, base_domain), expected, "{host}{path}");
        }
        // No Host header: an HTTP/2 request's authority names the host.
        let uri = Uri::from_static("https://acme.privatecrates.dev/index/config.json");
        assert_eq!(
            share(&HeaderMap::new(), &uri, "privatecrates.dev"),
            registry("acme")
        );
        let uri = Uri::from_static("/");
        assert_eq!(
            share(&HeaderMap::new(), &uri, "privatecrates.dev"),
            Share::Site
        );
    }

    #[test]
    fn no_store_responses_are_never_compressed() {
        let headers = |cache_control: &'static str| {
            HeaderMap::from_iter([(
                header::CACHE_CONTROL,
                HeaderValue::from_static(cache_control),
            )])
        };
        let compress = |headers: &HeaderMap| {
            may_compress(
                StatusCode::OK,
                Version::HTTP_11,
                headers,
                &Extensions::new(),
            )
        };
        assert!(compress(&HeaderMap::new()));
        assert!(compress(&headers("public, max-age=60")));
        assert!(!compress(&headers("no-store")));
        assert!(!compress(&headers("private, No-Store")));
    }
}

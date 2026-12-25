//! Each organisation's registry, and the webhooks, have their own share of the requests in flight, inside the
//! server's limit: one registry's traffic leaves the rest of the server to the others.

use std::{
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use axum::{
    BoxError,
    extract::Request,
    http::{HeaderMap, Uri},
};
use futures_util::future::{self, BoxFuture};
use moka::sync::Cache;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tower::{Layer, Service, load_shed::error::Overloaded};

use crate::{
    config::{HostKind, host_kind},
    routes,
};

/// Requests in flight at once on one organisation's registry: a quarter of the server's. It must stay above the 200
/// CI jobs at once on one organisation that `ci_burst_large` measures (docs/scaling.md).
pub(crate) const MAX_PER_REGISTRY: usize = 256;
/// Webhook deliveries in flight at once. GitHub and Stripe retry a refused delivery, and none has a long body.
pub(crate) const MAX_WEBHOOKS: usize = 32;
/// Shares remembered at once, each a registry's slug (named or not) or the webhooks'. Past it, a share may go
/// unenforced (see [`Shares::semaphores`]); the server's limit still holds.
const MAX_SHARES: u64 = 10_000;
/// How long a share no request has touched is remembered.
pub(crate) const SHARE_IDLE: Duration = Duration::from_secs(600);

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

/// Each share's requests in flight, a layer in front of the server's limit: a request its share has no room for is
/// refused with tower's [`Overloaded`], as one the server has no room for is. One cache, shared by every clone, so
/// each share is the server's whatever route answers it.
#[derive(Clone)]
pub(crate) struct Shares {
    base_domain: Arc<str>,
    /// A request's permit owns an `Arc` of its semaphore, so evicting a share leaks nothing: its permits return to
    /// the evicted semaphore as they end. A share is held only while its entry is: after eviction, the next request
    /// starts a fresh semaphore beside the old one, and a key the full cache refuses to admit gets a semaphore per
    /// request. Either loosens that one share, never the server's limit, which bounds every request whatever its
    /// share. A share in use is touched by each of its requests, so idle expiry never takes it; only a full cache
    /// can.
    semaphores: Cache<Share, Arc<Semaphore>>,
}

impl Shares {
    pub(crate) fn new(base_domain: &str) -> Self {
        Self {
            base_domain: base_domain.into(),
            semaphores: Cache::builder()
                .max_capacity(MAX_SHARES)
                .time_to_idle(SHARE_IDLE)
                .build(),
        }
    }

    /// A permit for one request in flight, held until its response; none for the site, which has no share of its
    /// own: the server's limit alone bounds it.
    fn permit(&self, share: Share) -> Result<Option<OwnedSemaphorePermit>, Overloaded> {
        let limit = match share {
            Share::Registry(_) => MAX_PER_REGISTRY,
            Share::Webhooks => MAX_WEBHOOKS,
            Share::Site => return Ok(None),
        };
        let semaphore = self
            .semaphores
            .get_with(share, || Arc::new(Semaphore::new(limit)));
        match semaphore.try_acquire_owned() {
            Ok(permit) => Ok(Some(permit)),
            Err(_) => Err(Overloaded::new()),
        }
    }
}

impl<S> Layer<S> for Shares {
    type Service = ShareLimit<S>;

    fn layer(&self, inner: S) -> Self::Service {
        ShareLimit {
            inner,
            shares: self.clone(),
        }
    }
}

/// The service [`Shares`] wraps around the server's limit.
#[derive(Clone)]
pub(crate) struct ShareLimit<S> {
    inner: S,
    shares: Shares,
}

impl<S> Service<Request> for ShareLimit<S>
where
    S: Service<Request>,
    S::Response: Send + 'static,
    S::Error: Into<BoxError>,
    S::Future: Send + 'static,
{
    type Response = S::Response;
    type Error = BoxError;
    type Future = BoxFuture<'static, Result<S::Response, BoxError>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        self.inner.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, request: Request) -> Self::Future {
        let share = share(request.headers(), request.uri(), &self.shares.base_domain);
        let permit = match self.shares.permit(share) {
            Ok(permit) => permit,
            Err(overloaded) => return Box::pin(future::ready(Err(overloaded.into()))),
        };
        let response = self.inner.call(request);
        Box::pin(async move {
            let response = response.await.map_err(Into::into);
            drop(permit);
            response
        })
    }
}

#[cfg(test)]
mod tests {
    use axum::{
        Router,
        body::Body,
        error_handling::HandleErrorLayer,
        http::{HeaderValue, StatusCode, header},
        routing::get,
    };
    use tower::{ServiceBuilder, ServiceExt};

    use super::*;

    const BASE: &str = "privatecrates.dev";

    #[test]
    fn each_request_counts_against_the_share_of_the_host_that_serves_it() {
        let registry = |slug: &str| Share::Registry(slug.to_owned());
        let cases = [
            // (base domain, Host, path, share)
            (
                BASE,
                "acme.privatecrates.dev",
                "/index/config.json",
                registry("acme"),
            ),
            (
                BASE,
                "ACME.PrivateCrates.dev",
                "/index/config.json",
                registry("acme"),
            ),
            // A slug with no registry is answered behind its own share.
            (
                BASE,
                "nosuchorg.privatecrates.dev",
                "/",
                registry("nosuchorg"),
            ),
            (
                BASE,
                "acme.privatecrates.dev",
                "/webhooks/github",
                registry("acme"),
            ),
            (
                "localhost:8080",
                "acme.localhost:8080",
                "/",
                registry("acme"),
            ),
            // A port the base domain lacks names no registry: the router answers it 404.
            (BASE, "acme.privatecrates.dev:8443", "/", Share::Site),
            (
                BASE,
                "privatecrates.dev",
                "/webhooks/github",
                Share::Webhooks,
            ),
            (
                BASE,
                "PrivateCrates.dev",
                "/webhooks/stripe",
                Share::Webhooks,
            ),
            (BASE, "privatecrates.dev", "/api/session", Share::Site),
            (BASE, "privatecrates.dev", "/", Share::Site),
            (
                BASE,
                "www.privatecrates.dev",
                "/webhooks/github",
                Share::Site,
            ),
            (BASE, "a.b.privatecrates.dev", "/", Share::Site),
            (BASE, "example.com", "/", Share::Site),
        ];
        for (base_domain, host, path, expected) in cases {
            let headers = HeaderMap::from_iter([(header::HOST, HeaderValue::from_static(host))]);
            let uri = Uri::from_static(path);
            assert_eq!(share(&headers, &uri, base_domain), expected, "{host}{path}");
        }
        // No Host header: an HTTP/2 request's authority names the host.
        let uri = Uri::from_static("https://acme.privatecrates.dev/index/config.json");
        assert_eq!(share(&HeaderMap::new(), &uri, BASE), registry("acme"));
        assert_eq!(
            share(&HeaderMap::new(), &Uri::from_static("/"), BASE),
            Share::Site
        );
    }

    #[tokio::test]
    async fn one_registry_s_requests_keep_one_share() {
        let shares = Shares::new(BASE);
        let app = Router::new()
            .route("/index/config.json", get(|| async { "{}" }))
            .layer(
                ServiceBuilder::new()
                    .layer(HandleErrorLayer::new(|_: BoxError| async {
                        StatusCode::SERVICE_UNAVAILABLE
                    }))
                    .layer(shares.clone()),
            );
        let config = async |host: &str| {
            let request = Request::get("/index/config.json")
                .header(header::HOST, host)
                .body(Body::empty())
                .unwrap();
            app.clone().oneshot(request).await.unwrap().status()
        };
        for _ in 0..100 {
            assert_eq!(config("acme.privatecrates.dev").await, StatusCode::OK);
        }
        // The site keeps no share of its own.
        assert_eq!(config(BASE).await, StatusCode::OK);
        shares.semaphores.run_pending_tasks();
        assert_eq!(shares.semaphores.entry_count(), 1);

        assert_eq!(config("other.privatecrates.dev").await, StatusCode::OK);
        shares.semaphores.run_pending_tasks();
        assert_eq!(shares.semaphores.entry_count(), 2);
    }
}

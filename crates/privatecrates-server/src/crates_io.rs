//! The two crates.io lookups we need: does a name exist there (SPEC §9.3), and search (SPEC §9.2).

use std::{sync::Arc, time::Duration};

use apollo_errors::Error;
use miette::Diagnostic;
use serde::Deserialize;
use url::Url;

use crate::{error::CONTACT_EMAIL, http_error::HttpError};
pub use privatecrates_rate::pacer::Priority;
use privatecrates_rate::pacer::{Busy, Pacer};

#[derive(Debug, Error, Diagnostic)]
pub enum CratesIoError {
    /// Too many requests of this priority already wait for a turn: answer as when crates.io is slow.
    #[error("too many crates.io requests are waiting; try again later")]
    #[diagnostic(code(crates_io::busy))]
    Busy,
    #[error("request to crates.io failed")]
    #[diagnostic(code(crates_io::http))]
    Http {
        #[source]
        source: HttpError,
    },
}

impl From<reqwest::Error> for CratesIoError {
    fn from(source: reqwest::Error) -> Self {
        Self::Http {
            source: source.into(),
        }
    }
}

impl From<Busy> for CratesIoError {
    fn from(_: Busy) -> Self {
        Self::Busy
    }
}

pub struct CratesIo {
    http: reqwest::Client,
    api: Url,
    exists: moka::future::Cache<String, bool>,
    /// (query, per page) → results.
    searches: moka::future::Cache<(String, usize), Arc<SearchPage>>,
    pacer: Pacer,
}

/// One page of crates.io search results: only the fields Cargo shows.
#[derive(Debug, Deserialize)]
pub struct SearchPage {
    pub crates: Vec<SearchResult>,
    pub meta: SearchMeta,
}

#[derive(Debug, Deserialize)]
pub struct SearchResult {
    pub name: String,
    pub max_version: String,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct SearchMeta {
    pub total: usize,
}

impl CratesIo {
    pub fn new(api: Url) -> Self {
        Self {
            // crates.io's crawler policy asks for an identifying User-Agent.
            http: reqwest::Client::builder()
                .user_agent(format!(
                    "privatecrates (https://privatecrates.dev; {CONTACT_EMAIL})"
                ))
                .timeout(Duration::from_secs(10))
                .build()
                .expect("a basic HTTP client builds"),
            api,
            exists: moka::future::Cache::builder()
                .max_capacity(100_000)
                .time_to_live(Duration::from_secs(60 * 60))
                .build(),
            searches: moka::future::Cache::builder()
                .max_capacity(10_000)
                .time_to_live(Duration::from_secs(10 * 60))
                .build(),
            pacer: Pacer::new(),
        }
    }

    /// Whether a crate with this name exists on crates.io. A cached answer takes no turn of the pace.
    pub async fn exists(&self, name: &str, priority: Priority) -> Result<bool, CratesIoError> {
        let name = name.to_ascii_lowercase();
        if let Some(found) = self.exists.get(&name).await {
            return Ok(found);
        }
        let url = self
            .api
            .join(&format!("api/v1/crates/{name}"))
            .expect("crate names are valid URL segments");
        self.pacer.turn(priority).await?;
        let response = self.http.get(url).send().await?;
        let found = match response.status() {
            reqwest::StatusCode::NOT_FOUND => false,
            _ => {
                response.error_for_status()?;
                true
            }
        };
        self.exists.insert(name, found).await;
        Ok(found)
    }

    /// Searches crates.io, as `cargo search` would.
    pub async fn search(
        &self,
        query: &str,
        per_page: usize,
    ) -> Result<Arc<SearchPage>, CratesIoError> {
        let key = (query.to_owned(), per_page);
        if let Some(page) = self.searches.get(&key).await {
            return Ok(page);
        }
        let url = self.api.join("api/v1/crates").expect("a valid URL path");
        self.pacer.turn(Priority::Other).await?;
        let page: Arc<SearchPage> = Arc::new(
            self.http
                .get(url)
                .query(&[("q", query), ("per_page", &per_page.to_string())])
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?,
        );
        self.searches.insert(key, page.clone()).await;
        Ok(page)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_failed_lookup_names_no_crate() {
        let crates_io = CratesIo::new("http://127.0.0.1:1/".parse().unwrap());
        let e = crates_io
            .exists("sentinel-crate", Priority::Publish)
            .await
            .unwrap_err();
        assert!(!e.to_string().contains("sentinel"), "{e}");
        assert!(!format!("{e:?}").contains("sentinel"), "{e:?}");
    }
}

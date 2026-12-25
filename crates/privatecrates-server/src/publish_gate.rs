//! What a publish passes before its body is read.

use std::{
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

use axum::http::{HeaderMap, header};
use sha2::{Digest, Sha256};

/// A fixed-window limit on publishes per token (SPEC §10.2).
pub struct PublishLimiter {
    per_minute: u32,
    counts: moka::future::Cache<[u8; 32], Arc<AtomicU32>>,
}

impl PublishLimiter {
    pub(crate) fn new(per_minute: u32) -> Self {
        Self {
            per_minute,
            counts: moka::future::Cache::builder()
                .max_capacity(100_000)
                .time_to_live(Duration::from_secs(60))
                .build(),
        }
    }

    pub async fn allow(&self, headers: &HeaderMap) -> bool {
        let key: [u8; 32] = Sha256::digest(
            headers
                .get(header::AUTHORIZATION)
                .map(|v| v.as_bytes())
                .unwrap_or_default(),
        )
        .into();
        let count = self
            .counts
            .get_with(key, async { Arc::new(AtomicU32::new(0)) })
            .await;
        count.fetch_add(1, Ordering::Relaxed) < self.per_minute
    }
}

//! How often things may go, on tokio's clock a test can pause: a token bucket, the admission of new tokens it
//! guards, and the crates.io pacer.

pub mod new_tokens;
pub mod pacer;
pub mod token_bucket;

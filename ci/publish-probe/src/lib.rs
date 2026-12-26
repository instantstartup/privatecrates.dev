//! Published by CI to the dev registry, and read back, to show that publishing works end to end.

/// The version this release was published as.
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

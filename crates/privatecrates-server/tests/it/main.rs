//! The server's one integration-test binary. Every test module is a module of it, so the suite links the server and
//! its dependency graph once, not once per file, and `common` is built once and checked for dead code as a whole.

mod account;
mod billing;
mod cache_fill;
mod cargo;
mod cli_flow;
mod cli_setup;
mod common;
mod compliance;
mod concurrency;
mod credential_e2e;
mod index_trust;
mod kms;
mod limits;
mod load;
mod log_fields;
mod personal;
mod publish_gate;
mod publishers;
mod records;
mod registry;
mod search;
mod start;
mod startup;
mod status;
mod stripe_version;
mod webhooks;
mod website;

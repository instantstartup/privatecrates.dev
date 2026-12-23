//! Load: how start-up, memory and GitHub calls grow with the organisations served, whether the server answers while it
//! discovers them, and SPEC §8's latency targets with no other load (`growth`). Every size asserts it served what it
//! was asked; the small sizes run with the suite and pin GitHub calls, never a time; the larger sizes are ignored, run
//! on demand, and each prints its row of one markdown table. docs/load-test.md says how to run them and what each
//! column measures.

#[path = "../common/mod.rs"]
mod common;
mod growth;
mod world;

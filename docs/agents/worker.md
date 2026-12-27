Private Crates is a registry other companies' builds trust. `SPEC.md` is its design and `docs/deploy.md` how it runs: read the parts your change touches, and update them in the same change.

- **This repository is public.** Nothing private goes in code, comments, commits or pull requests: no customer's name, no secret, no unfixed security hole.
- **Security comes before uptime.** A permission check that can't be made refuses. Never log a token, a crate's name or
  an organisation's name. Errors are logged as `error:% = LogChain(&e)`, each cause's Display once; an error type's
  Display leaves its source out and holds no URL, response body or file text.
- **Three separate builds.** The client tools and shared crates are the root workspace, on Rust 1.91 at least.
  `crates/privatecrates-server` is its own workspace with its own `Cargo.lock`, depending by path on root crates
  (`privatecrates-common`, `-verify`, `-testkit`, `-next-steps`, `-crate-file`, `-keyed-lock`, `-rate`,
  `-capped-download`), so pure logic the server needs goes in a root crate; `scripts/check-server-modules.sh` refuses a
  new server module that uses nothing of the server. `website/` and `status/` are pnpm packages.
- **Tests** use the in-process fake GitHub in `privatecrates-testkit`, never GitHub itself, Stripe or a deployed server.
- **Errors** are typed, and say what happened and what to do. No `unsafe`.
- **Dependencies** come from crates.io and pass `deny.toml`. Nothing the server's build needs may come from Private Crates itself.
- **Looking up crates or updating a pnpm lock**: your shell can't, but a temporary check step can. See
  `docs/agents/dependencies.md`.
- **The website's words** follow what is already there: plain, exact, with no claim the code doesn't keep.

# privatecrates-verify

Checks everything [PrivateCrates](https://privatecrates.dev) wrote to your storage repository, so you need not
trust the service: "don't trust us, verify us". It reports:

- any index change other than appends by the storage App and `yanked` flips;
- any change by the storage App to an existing `owners/` file or to `privatecrates.toml`;
- any version whose release is missing or mutable, or whose `.crate` digest differs from the index checksum;
- any version whose provenance is missing, not signed by GitHub, bound to other bytes, or from a repository,
  workflow, environment or ref the owners file did not allow;
- any version whose provenance or `.crate` release asset is larger than the verifier reads (that version is left
  unchecked; the others are checked);
- crate names that clash with crates.io;
- a `privatecrates.toml` the registry can't be served from, checked with the service's own parser.
  `--settings-only` checks just that file in the checkout, with no history, state or network, for a pull request.

Run it in the storage repository itself, on every push and daily, and on pull requests that change
`privatecrates.toml` (`--settings-only`). The simplest way to add the workflow is from the PrivateCrates account
page, or with `cargo privatecrates add-verifier <org>`: an admin commits it with their own GitHub account, so the
service never writes what checks it. The workflow is at <https://privatecrates.dev/docs/verify>. Its install step
downloads this release's binary for the runner and checks it against the release's `SHA256SUMS` and GitHub's build
attestation before it runs. Anywhere else:

```sh
cargo binstall privatecrates-verify   # or: cargo install privatecrates-verify --locked
privatecrates-verify --registry https://acme.privatecrates.dev   # in a clone of the storage repository
```

`privatecrates-verify --help` lists every option. Release binaries carry GitHub build provenance. Check one with the
command below, which accepts only an attestation made by the release workflow at that version's tag:

```sh
gh attestation verify <file> --repo instantstartup/privatecrates.dev \
  --signer-workflow instantstartup/privatecrates.dev/.github/workflows/release.yml --source-ref refs/tags/v<version>
```

## Licence

MIT OR Apache-2.0, at your option.

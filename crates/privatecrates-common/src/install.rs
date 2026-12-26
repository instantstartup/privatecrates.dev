//! Installing our client tools in GitHub Actions: the prebuilt binary from the pinned release, checked against
//! the release's checksums and GitHub's build attestation before it runs, in seconds rather than the minutes
//! `cargo install` takes to compile. Workflows install with our composite action pinned by commit
//! ([`ci_action_step`]), which runs the same check as [`ci_step`]; `ci_step` is that check as plain shell, for
//! organisations that allow no third-party actions.

/// The repository whose releases carry the binaries, and whose release workflow attests them.
pub const RELEASE_REPO: &str = "instantstartup/privatecrates.dev";

/// Our composite action that installs a client tool (`actions/install/action.yml` in [`RELEASE_REPO`]).
pub const INSTALL_ACTION: &str = "instantstartup/privatecrates.dev/actions/install";

/// The commit of [`RELEASE_REPO`] that workflows pin [`INSTALL_ACTION`] to: a full sha, never a tag, so the script
/// that runs is the one readable at that commit. website/src/lib/snippets.ts mirrors it.
pub const INSTALL_ACTION_SHA: &str = "cb8da98f2535ef715b2d714981020741d498484c";

/// The checkout action that the workflows we hand out pin, as a step's whole `uses:` value: a full sha, never a tag,
/// so the code that runs beside a job's OIDC token is the one readable at that commit. website/src/lib/snippets.ts
/// mirrors it.
pub const CHECKOUT_ACTION: &str =
    "actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1";

/// The cache action that the verifier workflow pins, as a step's whole `uses:` value: a full sha, never a tag.
/// website/src/lib/snippets.ts mirrors it.
pub const CACHE_ACTION: &str = "actions/cache@55cc8345863c7cc4c66a329aec7e433d2d1c52a9 # v6.1.0";

/// The release of the client tools that generated workflows install. It is never ahead of what is published: it
/// moves only after that release's binaries and crates exist, so it may lag these crates' own version.
/// website/src/lib/snippets.ts mirrors it.
pub const RELEASE_VERSION: &str = "0.4.0";

/// A workflow step, indented for a job's `steps:`, that installs `binary` at [`RELEASE_VERSION`] into `~/.cargo/bin`
/// on a Linux runner with [`INSTALL_ACTION`] pinned to [`INSTALL_ACTION_SHA`].
pub fn ci_action_step(binary: &str) -> String {
    let version = RELEASE_VERSION;
    format!(
        r#"      - name: Install {binary} {version} (checksummed and attested)
        uses: {INSTALL_ACTION}@{INSTALL_ACTION_SHA} # actions/install, 2026-12-23
        with: {{ tool: {binary}, version: "{version}" }}
"#
    )
}

/// A workflow step, indented for a job's `steps:`, that installs `binary` at [`RELEASE_VERSION`] into `~/.cargo/bin`
/// on a Linux runner (x86_64 or aarch64), as plain shell.
pub fn ci_step(binary: &str) -> String {
    let version = RELEASE_VERSION;
    format!(
        r#"      - name: Install {binary} {version} (checksummed and attested)
        env: {{ GH_TOKEN: "${{{{ github.token }}}}", VERSION: "{version}" }}
        run: |
          cd "$(mktemp -d)"
          name={binary}-$(uname -m)-unknown-linux-gnu
          base=https://github.com/{RELEASE_REPO}/releases/download/v$VERSION
          curl -fsSL --remote-name-all "$base/$name.tgz" "$base/SHA256SUMS"
          sha256sum --check --ignore-missing SHA256SUMS
          gh attestation verify "$name.tgz" --repo {RELEASE_REPO} \
            --signer-workflow {RELEASE_REPO}/.github/workflows/release.yml --source-ref refs/tags/v$VERSION
          tar -xzf "$name.tgz"
          install -D "$name/{binary}" ~/.cargo/bin/{binary}
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_action_step_pins_the_action_by_full_sha_and_the_pinned_release() {
        assert_eq!(INSTALL_ACTION_SHA.len(), 40);
        assert!(
            INSTALL_ACTION_SHA
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
        let step = ci_action_step("cargo-credential-privatecrates");
        assert!(step.contains(&format!(
            "uses: instantstartup/privatecrates.dev/actions/install@{INSTALL_ACTION_SHA}"
        )));
        assert!(step.contains("tool: cargo-credential-privatecrates"));
        assert!(step.contains(&format!("version: \"{RELEASE_VERSION}\"")));
        assert!(!step.contains("@v"), "{step}");
    }

    #[test]
    fn the_step_pins_the_pinned_release_and_checks_the_download() {
        let step = ci_step("cargo-credential-privatecrates");
        assert!(step.contains(&format!("VERSION: \"{RELEASE_VERSION}\"")));
        assert!(step.contains("GH_TOKEN: \"${{ github.token }}\""));
        assert!(
            step.contains("name=cargo-credential-privatecrates-$(uname -m)-unknown-linux-gnu\n")
        );
        assert!(step.contains("sha256sum --check --ignore-missing SHA256SUMS\n"));
        // Built by our release workflow, from this version's tag: not by any other workflow of the repository.
        // One backslash: the shell joins the two lines into one command.
        assert!(step.contains(
            "gh attestation verify \"$name.tgz\" --repo instantstartup/privatecrates.dev \\\n            --signer-workflow"
        ));
        assert!(step.contains(
            "--signer-workflow instantstartup/privatecrates.dev/.github/workflows/release.yml --source-ref \
             refs/tags/v$VERSION\n"
        ));
        assert!(step.ends_with("~/.cargo/bin/cargo-credential-privatecrates\n"));
    }

    #[test]
    fn handed_out_actions_are_pinned_by_full_sha() {
        for action in [CHECKOUT_ACTION, CACHE_ACTION] {
            let (_, rest) = action.split_once('@').unwrap();
            let sha = rest.split(' ').next().unwrap();
            assert_eq!(sha.len(), 40, "{action}");
            assert!(
                sha.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                "{action}"
            );
        }
    }

    /// A release is tagged from these crates' version, so a pin past it names a release that cannot exist yet.
    #[test]
    fn the_pinned_release_is_never_ahead_of_these_crates() {
        let parse = |version: &str| -> [u64; 3] {
            let parts: Vec<u64> = version
                .split('.')
                .map(|part| part.parse().unwrap_or_else(|e| panic!("{version}: {e}")))
                .collect();
            parts
                .try_into()
                .unwrap_or_else(|_| panic!("{version} is not X.Y.Z"))
        };
        let pin = parse(RELEASE_VERSION);
        let crates = parse(env!("CARGO_PKG_VERSION"));
        assert!(
            pin <= crates,
            "RELEASE_VERSION {RELEASE_VERSION} is ahead of these crates' {}",
            env!("CARGO_PKG_VERSION")
        );
    }
}

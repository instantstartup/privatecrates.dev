//! The workflow that runs `privatecrates-verify` in a storage repository (SPEC §10.3). An admin adds it with their
//! own GitHub account, never our Apps: it checks us, so we do not write or maintain it.

/// Where the workflow is added, in the storage repository.
pub const WORKFLOW_PATH: &str = ".github/workflows/privatecrates-verify.yml";

/// What identifies a workflow that runs the verifier.
pub const VERIFIER: &str = "privatecrates-verify";

/// The verifier's state file, in the runner's temporary directory (`$RUNNER_TEMP`), outside the checkout it
/// verifies; the workflow caches it there.
pub const STATE_FILE: &str = "privatecrates-verify.json";

/// The workflow for a registry (`https://acme.privatecrates.dev`). It runs on every push (each publish, yank and
/// settings change is one) and daily (release changes are not pushes), with the verifier pinned to this version and
/// installed from its release, checked: well under a minute a run. On a pull request that changes
/// `privatecrates.toml` it checks only that file (`--settings-only`), so a broken one is caught before it is merged;
/// its concurrency group is per ref, so such a run never cancels a push's.
pub fn workflow(registry_url: &str) -> String {
    let install = crate::install::ci_step(VERIFIER);
    format!(
        r#"# Checks this PrivateCrates registry independently of PrivateCrates: every crate file is an immutable release
# that matches the index, and every version's provenance is signed by GitHub. Findings fail the run.
name: verify registry
on:
  push:
  pull_request: {{ paths: [privatecrates.toml] }}   # checks only the settings file
  schedule: [{{ cron: "17 4 * * *" }}]   # daily, for changes to releases
  workflow_dispatch:
permissions:
  contents: read
concurrency: {{ group: "verify-${{{{ github.ref }}}}", cancel-in-progress: true }}
jobs:
  verify:
    if: github.event_name != 'pull_request'
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/checkout@v5
        with: {{ fetch-depth: 0 }}
      - uses: actions/cache@v4
        with: {{ path: "${{{{ runner.temp }}}}/{STATE_FILE}", key: "verify-${{{{ github.run_id }}}}", restore-keys: verify- }}
{install}      - run: privatecrates-verify --registry {registry_url}
        env: {{ GITHUB_TOKEN: "${{{{ github.token }}}}" }}
  settings:
    if: github.event_name == 'pull_request'
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/checkout@v5
{install}      - run: privatecrates-verify --settings-only
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_workflow_pins_this_version() {
        let workflow = workflow("https://acme.privatecrates.dev");
        assert!(workflow.contains(&crate::install::ci_step(VERIFIER)));
        assert!(workflow.contains(
            "      - run: privatecrates-verify --registry https://acme.privatecrates.dev\n"
        ));
        assert!(workflow.contains(VERIFIER));
    }

    #[test]
    fn a_pull_request_checks_only_the_settings() {
        let workflow = workflow("https://acme.privatecrates.dev");
        assert!(workflow.contains("  pull_request: { paths: [privatecrates.toml] }"));
        assert!(workflow.contains(
            "concurrency: { group: \"verify-${{ github.ref }}\", cancel-in-progress: true }\n"
        ));
        let settings = workflow.split_once("\n  settings:\n").unwrap().1;
        assert!(settings.contains("    if: github.event_name == 'pull_request'\n"));
        assert!(settings.ends_with("      - run: privatecrates-verify --settings-only\n"));
        assert!(!settings.contains("GITHUB_TOKEN"));
        assert_eq!(workflow.matches("actions/cache").count(), 1);
        assert!(!settings.contains("actions/cache"));
    }

    #[test]
    fn the_workflow_caches_state_outside_the_checkout() {
        let workflow = workflow("https://acme.privatecrates.dev");
        assert!(workflow.contains(
            "        with: { path: \"${{ runner.temp }}/privatecrates-verify.json\", key:"
        ));
        assert!(!workflow.contains("--state"));
    }
}

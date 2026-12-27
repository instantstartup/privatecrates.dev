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
/// its concurrency group is per ref, so such a run never cancels a push's. A failed check opens an issue in the
/// storage repository, or comments on the one still open, so everyone watching the repository is told.
pub fn workflow(registry_url: &str) -> String {
    use crate::install::{CACHE_ACTION, CHECKOUT_ACTION};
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
      - uses: {CHECKOUT_ACTION}
        with: {{ fetch-depth: 0 }}
      - uses: {CACHE_ACTION}
        with: {{ path: "${{{{ runner.temp }}}}/{STATE_FILE}", key: "verify-${{{{ github.run_id }}}}", restore-keys: verify- }}
{install}      - run: privatecrates-verify --registry {registry_url}
        env: {{ GITHUB_TOKEN: "${{{{ github.token }}}}" }}
  report:   # a failed check reaches the people watching this repository, not only the run's actor
    needs: verify
    if: failure()
    runs-on: ubuntu-24.04
    permissions: {{ issues: write }}
    steps:
      - env: {{ GH_TOKEN: "${{{{ github.token }}}}", GH_REPO: "${{{{ github.repository }}}}", RUN: "${{{{ github.server_url }}}}/${{{{ github.repository }}}}/actions/runs/${{{{ github.run_id }}}}" }}
        run: |
          title="privatecrates-verify found problems"
          open=$(gh issue list --author app/github-actions --search "in:title \"$title\"" --json number --jq '.[0].number // empty')
          if [ -n "$open" ]; then gh issue comment "$open" --body "Failed again: $RUN"
          else gh issue create --title "$title" --body "The registry check failed: $RUN. Close this issue once the findings are dealt with."; fi
  settings:
    if: github.event_name == 'pull_request'
    runs-on: ubuntu-24.04
    steps:
      - uses: {CHECKOUT_ACTION}
{install}      - run: privatecrates-verify --settings-only
"#
    )
}

/// Whether a workflow installs the verifier the way [`workflow`] does today: with its install step, or our composite
/// action, at [`RELEASE_VERSION`](crate::install::RELEASE_VERSION). An older workflow may install from an address that
/// no longer serves the verifier, or check less, so once the pinned release moves every older one is out of date.
pub fn installs_current_verifier(workflow: &str) -> bool {
    workflow.contains(&crate::install::ci_step(VERIFIER))
        || workflow.contains(&crate::install::ci_action_step(VERIFIER))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_workflow_is_current_only_with_today_s_install_step() {
        use crate::install::{RELEASE_VERSION, ci_action_step};
        for url in ["https://acme.privatecrates.dev", "https://globex.example"] {
            assert!(installs_current_verifier(&workflow(url)), "{url}");
        }
        let current = workflow("https://acme.privatecrates.dev");
        let older = current.replace(RELEASE_VERSION, "0.3.0");
        assert!(!installs_current_verifier(&older));
        let unpinned = "jobs:\n  verify:\n    steps:\n      - run: cargo install privatecrates-verify\n      - run: privatecrates-verify\n";
        assert!(!installs_current_verifier(unpinned));
        let action = format!(
            "jobs:\n  verify:\n    steps:\n{}      - run: privatecrates-verify\n",
            ci_action_step(VERIFIER)
        );
        assert!(installs_current_verifier(&action));
    }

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
    fn the_workflow_pins_its_actions_by_commit() {
        use crate::install::{CACHE_ACTION, CHECKOUT_ACTION};
        let workflow = workflow("https://acme.privatecrates.dev");
        assert_eq!(
            workflow
                .matches(&format!("uses: {CHECKOUT_ACTION}\n"))
                .count(),
            2
        );
        assert!(workflow.contains(&format!("uses: {CACHE_ACTION}\n")));
        assert!(!workflow.contains("@v"), "{workflow}");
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
    fn a_failed_check_opens_an_issue() {
        let workflow = workflow("https://acme.privatecrates.dev");
        let report = workflow.split_once("\n  report:").unwrap().1;
        let report = report.split_once("\n  settings:\n").unwrap().0;
        for needed in [
            "    needs: verify\n",
            "    if: failure()\n",
            "    permissions: { issues: write }\n",
            "gh issue create",
            "gh issue comment",
        ] {
            assert!(report.contains(needed), "{needed}");
        }
        assert!(!report.contains("uses:"));
        assert!(!report.contains("checkout"));
    }

    #[test]
    fn only_the_report_can_write() {
        let workflow = workflow("https://acme.privatecrates.dev");
        let (before, report) = workflow.split_once("\n  report:").unwrap();
        let settings = report.split_once("\n  settings:\n").unwrap().1;
        assert!(before.contains("\npermissions:\n  contents: read\n"));
        assert!(!before.contains("write"));
        assert!(!settings.contains("write"));
        assert_eq!(workflow.matches("write").count(), 1);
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

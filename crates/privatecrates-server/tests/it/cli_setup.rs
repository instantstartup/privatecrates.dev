//! `cargo privatecrates login` and `setup` against a real server and a fake GitHub.

use std::{path::Path, process::Output};

use crate::common::{Harness, Options};
use privatecrates_common::TERMS_VERSION;
use privatecrates_testkit::{Org, READER_APP_ID, STORAGE_APP_ID};
use serde_json::{Value, json};

static CLI: std::sync::LazyLock<std::path::PathBuf> =
    std::sync::LazyLock::new(|| crate::common::client_binary("cargo-privatecrates"));

/// A stand-in for `gh`, the admin's own login, whose GitHub is files beside it: the storage repository exists once
/// `gh-repo` does, and `gh-immutable` says whether its immutable releases are on. Each call that changes something is
/// recorded in `gh-calls`, every argument in brackets, and fails with the text of `gh-fail-{its first argument}` when
/// that file exists; asking whether the repository exists fails with a 401 and the text of `gh-fail-include`.
const GH: &str = r#"#!/bin/sh
dir=$(dirname "$0")
case "$1 $2" in
  "api --include")
    if [ -e "$dir/gh-fail-include" ]; then
      echo 'HTTP/2.0 401 Unauthorized'; cat "$dir/gh-fail-include" >&2; exit 1
    fi
    if [ -e "$dir/gh-repo" ]; then echo 'HTTP/2.0 200 OK'; exit 0; fi
    echo 'HTTP/2.0 404 Not Found'; exit 1 ;;
  "api repos/"*) cat "$dir/gh-immutable" 2>/dev/null || echo false; exit 0 ;;
esac
for a in "$@"; do printf '[%s]' "$a" >> "$dir/gh-calls"; done; echo >> "$dir/gh-calls"
if [ -e "$dir/gh-fail-$1" ]; then cat "$dir/gh-fail-$1" >&2; exit 1; fi
case "$1" in
  repo) touch "$dir/gh-repo" ;;
  api) echo true > "$dir/gh-immutable" ;;
esac
"#;

/// Sets what the admin's `gh` sees: whether the storage repository exists, and whether its immutable releases are on.
fn gh_sees(config: &Path, repo: bool, immutable: bool) {
    let marker = config.join("gh-repo");
    if repo {
        std::fs::write(&marker, "").unwrap();
    } else if marker.exists() {
        std::fs::remove_file(&marker).unwrap();
    }
    std::fs::write(config.join("gh-immutable"), immutable.to_string()).unwrap();
}

/// Runs `cargo privatecrates …` with its tokens in `config`, and [`GH`] for `gh`.
async fn cli(config: &Path, args: &[&str]) -> Output {
    let gh = config.join("gh");
    std::fs::write(&gh, GH).unwrap();
    std::fs::set_permissions(&gh, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    tokio::process::Command::new(&*CLI)
        .arg("privatecrates")
        .args(args)
        .env("PRIVATECRATES_CREDENTIAL_STORE", "file")
        .env("PRIVATECRATES_CONFIG_DIR", config)
        .env("PRIVATECRATES_TRUST_REGISTRY_GITHUB_URL", "1")
        .env("PRIVATECRATES_GH", &gh)
        .output()
        .await
        .unwrap()
}

/// A step of the checklist, by its id.
fn step<'a>(setup: &'a Value, id: &str) -> &'a Value {
    setup["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == id)
        .unwrap_or_else(|| panic!("no step {id} in {setup}"))
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!(
            "{e}: {}\n{}",
            stdout(output),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn statuses(setup: &Value) -> Vec<(String, String)> {
    setup["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["id"].as_str().unwrap().to_owned(),
                s["status"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

#[tokio::test]
async fn an_admin_sets_up_a_registry() {
    let h = Harness::start().await;
    let globex = h.fake.add_org_without_apps("globex");
    let token = h.fake.add_user("alice", "ghu_", &[]);
    h.fake.add_member(&token, &globex, "admin");
    h.fake.set_device_flow_user(&token);
    let config = tempfile::tempdir().unwrap();
    let domain = h.apex("");
    let with_domain = |args: &[&'static str]| {
        let mut all: Vec<&str> = args.to_vec();
        all.extend(["--domain", domain.as_str()]);
        all
    };

    // Not signed in yet: setup says how to sign in, and starts nothing interactive.
    let output = cli(config.path(), &with_domain(&["setup", "globex"])).await;
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&format!(
            "run `cargo privatecrates login --domain {domain}`"
        )),
        "{stderr}"
    );

    let output = cli(config.path(), &with_domain(&["login", "--json"])).await;
    assert!(output.status.success(), "{:?}", output);
    assert_eq!(json(&output)["user"], "alice");
    assert!(String::from_utf8_lossy(&output.stderr).contains("enter the code WDJB-MJHT"));
    // Shared with the credential provider: its store, keyed by the apex.
    let stored = std::fs::read_to_string(config.path().join("credentials.json")).unwrap();
    assert!(stored.contains(&format!("\"{domain}\"")), "{stored}");

    // Nothing installed: the Apps need a person; the storage repository is the admin's own gh commands.
    let output = cli(config.path(), &with_domain(&["setup", "globex"])).await;
    assert!(output.status.success(), "{:?}", output);
    let text = stdout(&output);
    for expected in [
        "[to do] Install the reader App",
        "A person must do this on GitHub",
        &format!("{}/apps/privatecrates-reader/installations/new", h.fake.url),
        "gh repo create globex/crates-store --private",
        "gh api -X PUT repos/globex/crates-store/immutable-releases",
        "[blocked] Choose the registry name",
    ] {
        assert!(text.contains(expected), "{expected} in:\n{text}");
    }

    // Bearer requests need no CSRF headers, and the JSON has the onboarding document's shape.
    h.fake.install_app(&globex, READER_APP_ID);
    h.fake.install_app(&globex, STORAGE_APP_ID);
    h.account_webhook(&globex, "installation", "d-1").await;
    gh_sees(config.path(), true, true);
    let output = cli(config.path(), &with_domain(&["setup", "globex", "--json"])).await;
    let setup = json(&output);
    assert_eq!(setup["org"]["login"], "globex");
    assert_eq!(setup["suggested_slug"], "globex");
    assert_eq!(setup["registry_url"], Value::Null);
    let settings = &step(&setup, "settings");
    assert_eq!(settings["id"], "settings");
    assert_eq!(settings["status"], "todo");
    assert_eq!(settings["detail"], "Choose your registry name.");
    // The version comes from the server; the person passes it, having read the terms.
    assert_eq!(
        settings["commands"][0],
        format!(
            "cargo privatecrates setup globex --slug globex --accept-terms {TERMS_VERSION} --domain {domain}"
        )
    );
    let terms_url = h.apex("/legal/terms");
    assert_eq!(
        setup["terms"],
        json!({ "version": TERMS_VERSION, "url": terms_url, "accepted": false })
    );
    assert!(step(&setup, "reader_app")["action_url"].as_str().is_some());
    let output = cli(config.path(), &with_domain(&["setup", "globex"])).await;
    let text = stdout(&output);
    assert!(
        text.contains(&format!("Terms ({TERMS_VERSION}): {terms_url}")),
        "{text}"
    );

    // Without accepting the terms, nothing is created: the command says where to read them and what to add.
    let output = cli(
        config.path(),
        &with_domain(&["setup", "globex", "--slug", "globex-crates"]),
    )
    .await;
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(&terms_url), "{stderr}");
    assert!(
        stderr.contains(&format!("--accept-terms {TERMS_VERSION}")),
        "{stderr}"
    );
    let output = cli(
        config.path(),
        &with_domain(&["setup", "globex", "--slug", "globex-crates", "--json"]),
    )
    .await;
    assert_eq!(output.status.code(), Some(1));
    let error = json(&output)["error"].clone();
    assert_eq!(error["code"], "account::terms_not_accepted");
    assert_eq!(
        error["terms"],
        json!({ "version": TERMS_VERSION, "url": terms_url, "accepted": false })
    );
    // Another version: the server refuses it.
    let output = cli(
        config.path(),
        &with_domain(&[
            "setup",
            "globex",
            "--slug",
            "globex-crates",
            "--accept-terms",
            "2026-01-01",
            "--json",
        ]),
    )
    .await;
    assert!(!output.status.success());
    assert_eq!(
        json(&output)["error"]["code"],
        "account::terms_not_accepted"
    );
    assert!(
        h.fake
            .file(globex.storage_repo, "privatecrates.toml")
            .is_none()
    );

    let output = cli(
        config.path(),
        &with_domain(&[
            "setup",
            "globex",
            "--slug",
            "globex-crates",
            "--accept-terms",
            TERMS_VERSION,
            "--json",
        ]),
    )
    .await;
    assert!(output.status.success(), "{:?}", output);
    let setup = json(&output);
    assert_eq!(setup["performed"], serde_json::json!(["settings"]));
    assert_eq!(setup["terms"]["accepted"], true);
    let accepted = h
        .state
        .terms
        .records()
        .acceptance(globex.id, TERMS_VERSION)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (accepted.user_login.as_str(), accepted.via.as_str()),
        ("alice", "cli")
    );
    assert!(
        statuses(&setup).iter().all(|(_, s)| s == "done"),
        "{setup:#}"
    );
    assert_eq!(
        setup["registry_url"],
        format!("http://globex-crates.localhost:{}", h.port)
    );
    assert!(
        h.fake
            .file(globex.storage_repo, "privatecrates.toml")
            .unwrap()
            .contains("slug = \"globex-crates\"")
    );

    // Again: nothing to do. Another name: refused, since only a pull request renames a registry.
    let output = cli(
        config.path(),
        &with_domain(&["setup", "globex", "--slug", "globex-crates", "--json"]),
    )
    .await;
    assert!(output.status.success());
    assert_eq!(json(&output)["performed"], serde_json::json!([]));
    let output = cli(
        config.path(),
        &with_domain(&["setup", "globex", "--slug", "globex2", "--json"]),
    )
    .await;
    assert!(!output.status.success());
    let error = json(&output);
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("already named globex-crates"),
        "{error}"
    );
    let output = cli(config.path(), &with_domain(&["setup", "globex"])).await;
    assert!(
        stdout(&output).contains(&format!(
            "The registry is live: http://globex-crates.localhost:{}",
            h.port
        )),
        "{}",
        stdout(&output)
    );

    // The verifier: without a terminal or --yes, the plan and nothing committed.
    let output = cli(config.path(), &with_domain(&["add-verifier", "globex"])).await;
    assert!(!output.status.success());
    let text = stdout(&output);
    assert!(
        text.contains(".github/workflows/privatecrates-verify.yml"),
        "{text}"
    );
    assert!(text.contains("Nothing was committed"), "{text}");
    assert!(
        text.contains("--registry http://globex-crates.localhost:"),
        "{text}"
    );
    assert!(
        h.fake
            .file(
                globex.storage_repo,
                ".github/workflows/privatecrates-verify.yml"
            )
            .is_none()
    );

    // Immutable releases, checked with the admin's gh login: off is a step to do, with the command.
    gh_sees(config.path(), true, false);
    let output = cli(config.path(), &with_domain(&["setup", "globex", "--json"])).await;
    let setup = json(&output);
    let immutable = step(&setup, "immutable_releases");
    assert_eq!(immutable["status"], "todo");
    assert_eq!(
        immutable["commands"][0],
        "gh api -X PUT repos/globex/crates-store/immutable-releases"
    );
    gh_sees(config.path(), true, true);
    let output = cli(config.path(), &with_domain(&["setup", "globex", "--json"])).await;
    assert_eq!(step(&json(&output), "immutable_releases")["status"], "done");

    // --url names a registry of the same deployment.
    let url = h.base();
    let output = cli(config.path(), &["setup", "acme", "--url", &url, "--json"]).await;
    assert!(!output.status.success());
    assert_eq!(json(&output)["error"]["code"], "account::org_not_found");

    let output = cli(config.path(), &with_domain(&["logout"])).await;
    assert!(output.status.success());
    let output = cli(config.path(), &with_domain(&["setup", "globex"])).await;
    assert!(!output.status.success());
}

/// An admin of `globex` signed in, with neither App installed and, as their own `gh` sees it, no storage repository.
async fn admin_without_storage() -> (Harness, Org, tempfile::TempDir, String) {
    let h = Harness::start().await;
    let globex = h.fake.add_org_without_apps("globex");
    let token = h.fake.add_user("alice", "ghu_", &[]);
    h.fake.add_member(&token, &globex, "admin");
    h.fake.set_device_flow_user(&token);
    let config = tempfile::tempdir().unwrap();
    let domain = h.apex("");
    let output = cli(config.path(), &["login", "--domain", &domain]).await;
    assert!(output.status.success(), "{output:?}");
    (h, globex, config, domain)
}

#[tokio::test]
async fn setup_create_storage_runs_the_needed_gh_commands() {
    let (_h, _, config, domain) = admin_without_storage().await;
    let output = cli(
        config.path(),
        &["setup", "globex", "--domain", &domain, "--json"],
    )
    .await;
    let install = step(&json(&output), "storage_app")["action_url"]
        .as_str()
        .unwrap()
        .to_owned();
    let calls = config.path().join("gh-calls");
    let protected = "[done] Turn on immutable releases in the storage repository";

    // Without a terminal or --yes: the commands, and nothing run.
    let args = ["setup", "globex", "--create-storage", "--domain", &domain];
    let output = cli(config.path(), &args).await;
    assert!(!output.status.success());
    let text = stdout(&output);
    assert!(
        text.contains("With your own gh login, this runs:"),
        "{text}"
    );
    assert!(text.contains("Nothing was run"), "{text}");
    assert!(!text.contains(protected), "{text}");
    assert!(!calls.exists());

    let args = [
        "setup",
        "globex",
        "--create-storage",
        "--yes",
        "--domain",
        &domain,
    ];
    let output = cli(config.path(), &args).await;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        std::fs::read_to_string(&calls).unwrap(),
        "[repo][create][globex/crates-store][--private][--description]\
         [PrivateCrates registry storage: the index and crate releases]\n\
         [api][-X][PUT][repos/globex/crates-store/immutable-releases]\n"
    );
    // The checklist is read again after the run: immutable releases are on now. Next, the person installs the
    // storage App.
    let text = stdout(&output);
    assert!(text.contains(protected), "{text}");
    assert!(text.contains(&install), "{install} in:\n{text}");
}

#[tokio::test]
async fn setup_create_storage_reports_a_failed_gh_call() {
    let (_h, _, config, domain) = admin_without_storage().await;
    let args = [
        "setup",
        "globex",
        "--create-storage",
        "--yes",
        "--domain",
        &domain,
    ];
    let denied = "HTTP 403: Must have admin rights to Repository.";
    let fail = config.path().join("gh-fail-repo");
    std::fs::write(&fail, denied).unwrap();
    let output = cli(config.path(), &args).await;
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("`gh repo create globex/crates-store --private"),
        "{stderr}"
    );
    assert!(stderr.contains(denied), "{stderr}");
    std::fs::remove_file(&fail).unwrap();
}

#[tokio::test]
async fn setup_create_storage_runs_nothing_when_gh_cannot_say_whether_the_repository_exists() {
    let (_h, _, config, domain) = admin_without_storage().await;
    let args = [
        "setup",
        "globex",
        "--create-storage",
        "--yes",
        "--domain",
        &domain,
    ];
    let denied = "HTTP 401: Bad credentials";
    std::fs::write(config.path().join("gh-fail-include"), denied).unwrap();
    let output = cli(config.path(), &args).await;
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("gh could not tell whether globex/crates-store exists, so nothing was run"),
        "{stderr}"
    );
    assert!(stderr.contains(denied), "{stderr}");
    assert!(!config.path().join("gh-calls").exists());
}

#[tokio::test]
async fn setup_create_storage_runs_nothing_when_gh_cannot_see_a_repository_our_apps_see() {
    // Our Apps see the storage repository; the admin's gh login gets a 404 for it, as GitHub answers an account that
    // cannot read a private repository.
    let (h, globex, config, domain) = admin_without_storage().await;
    h.fake.install_app(&globex, READER_APP_ID);
    h.fake.install_app(&globex, STORAGE_APP_ID);
    gh_sees(config.path(), false, false);
    let output = cli(
        config.path(),
        &["setup", "globex", "--domain", &domain, "--json"],
    )
    .await;
    let setup = json(&output);
    assert_eq!(step(&setup, "storage_repo")["status"], "done", "{setup}");
    // gh cannot say, and neither can our Apps: the server's step, with the commands to check and turn it on.
    let immutable = step(&setup, "immutable_releases");
    assert_eq!(immutable["status"], "unchecked");
    assert!(
        immutable["detail"]
            .as_str()
            .unwrap()
            .starts_with(
                "Before your first publish, turn on immutable releases in globex/crates-store's Settings"
            ),
        "{immutable}"
    );
    assert_eq!(
        immutable["commands"],
        serde_json::json!([
            "gh api repos/globex/crates-store/immutable-releases",
            "gh api -X PUT repos/globex/crates-store/immutable-releases",
        ])
    );

    let args = [
        "setup",
        "globex",
        "--create-storage",
        "--yes",
        "--domain",
        &domain,
    ];
    let output = cli(config.path(), &args).await;
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("so nothing was run"), "{stderr}");
    assert!(
        stderr.contains("answered 404 Not Found to your gh login"),
        "{stderr}"
    );
    assert!(!config.path().join("gh-calls").exists());
}

#[tokio::test]
async fn setup_create_storage_runs_only_what_a_failed_run_left() {
    // The repository is created, then turning on immutable releases fails. Our Apps are not installed, so they cannot
    // see the repository: the admin's own gh says it exists.
    let (_h, _, config, domain) = admin_without_storage().await;
    let args = [
        "setup",
        "globex",
        "--create-storage",
        "--yes",
        "--domain",
        &domain,
    ];
    let fail = config.path().join("gh-fail-api");
    std::fs::write(&fail, "HTTP 502: Bad Gateway").unwrap();
    let output = cli(config.path(), &args).await;
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("HTTP 502: Bad Gateway"), "{stderr}");
    assert!(
        stderr.contains("run the same command again, and it runs only what is left"),
        "{stderr}"
    );

    std::fs::remove_file(&fail).unwrap();
    let calls = config.path().join("gh-calls");
    std::fs::remove_file(&calls).unwrap();
    let output = cli(config.path(), &args).await;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        std::fs::read_to_string(&calls).unwrap(),
        "[api][-X][PUT][repos/globex/crates-store/immutable-releases]\n"
    );
}

#[tokio::test]
async fn members_see_the_checklist_but_cannot_act() {
    // Billing on, so that starting the trial is something to refuse.
    let h = Harness::start_with(Options {
        preview: false,
        ..Options::default()
    })
    .await;
    let globex = h.fake.add_org_without_apps("globex");
    h.fake.install_app(&globex, READER_APP_ID);
    h.fake.install_app(&globex, STORAGE_APP_ID);
    h.fake.add_org_members(&globex, 10);
    let token = h.fake.add_user("bob", "ghu_", &[]);
    h.fake.add_member(&token, &globex, "member");
    h.fake.set_device_flow_user(&token);
    let config = tempfile::tempdir().unwrap();
    let domain = h.apex("");
    let output = cli(config.path(), &["login", "--domain", &domain]).await;
    assert!(output.status.success(), "{:?}", output);
    assert!(
        stdout(&output).contains("Signed in to"),
        "{}",
        stdout(&output)
    );

    let output = cli(
        config.path(),
        &["setup", "globex", "--domain", &domain, "--json"],
    )
    .await;
    let setup = json(&output);
    assert_eq!(step(&setup, "settings")["status"], "blocked");
    assert!(
        step(&setup, "settings")["detail"]
            .as_str()
            .unwrap()
            .contains("ask one of them")
    );

    for args in [
        &[
            "setup",
            "globex",
            "--slug",
            "globex",
            "--accept-terms",
            TERMS_VERSION,
            "--json",
        ][..],
        &[
            "setup",
            "globex",
            "--start-trial",
            "--billing-email",
            "billing@globex.example",
            "--json",
        ][..],
    ] {
        let mut args = args.to_vec();
        args.extend(["--domain", domain.as_str()]);
        let output = cli(config.path(), &args).await;
        assert!(!output.status.success(), "{args:?}");
        assert_eq!(
            json(&output)["error"]["code"],
            "account::admin_required",
            "{args:?}"
        );
    }
}

#[tokio::test]
async fn an_admin_starts_the_trial_with_a_billing_email() {
    let h = Harness::start_with(Options {
        preview: false,
        stripe: true,
        ..Options::default()
    })
    .await;
    let stripe = h.stripe.clone().unwrap();
    h.fake.add_org_members(&h.org, 11);
    h.accept_terms().await;
    let token = h.fake.add_user("alice", "ghu_", &[]);
    h.fake.add_member(&token, &h.org, "admin");
    h.fake.set_device_flow_user(&token);
    let config = tempfile::tempdir().unwrap();
    let domain = h.apex("");
    let with_domain = |args: &[&'static str]| {
        let mut all: Vec<&str> = args.to_vec();
        all.extend(["--domain", domain.as_str(), "--json"]);
        all
    };
    let output = cli(config.path(), &with_domain(&["login"])).await;
    assert!(output.status.success(), "{:?}", output);

    // The checklist says how, email included.
    let setup = json(&cli(config.path(), &with_domain(&["setup", "acme"])).await);
    let plan = &step(&setup, "plan");
    assert_eq!(plan["status"], "todo");
    assert_eq!(
        plan["commands"][0],
        format!(
            "cargo privatecrates setup acme --start-trial --billing-email <EMAIL> --domain {domain}"
        )
    );

    // Without the email, nothing is sent.
    let output = cli(
        config.path(),
        &with_domain(&["setup", "acme", "--start-trial"]),
    )
    .await;
    assert!(!output.status.success());
    let error = json(&output);
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("--billing-email"),
        "{error}"
    );
    assert!(stripe.customers().is_empty());

    // The server checks the address.
    let output = cli(
        config.path(),
        &with_domain(&[
            "setup",
            "acme",
            "--start-trial",
            "--billing-email",
            "billing",
        ]),
    )
    .await;
    assert!(!output.status.success());
    assert_eq!(json(&output)["error"]["code"], "billing::email_invalid");

    let output = cli(
        config.path(),
        &with_domain(&[
            "setup",
            "acme",
            "--start-trial",
            "--billing-email",
            "billing@acme.example",
        ]),
    )
    .await;
    assert!(output.status.success(), "{:?}", output);
    let setup = json(&output);
    assert_eq!(setup["performed"], serde_json::json!(["trial"]));
    assert_eq!(step(&setup, "plan")["status"], "done");
    let [customer]: [Value; 1] = stripe.customers().try_into().unwrap();
    assert_eq!(customer["email"], "billing@acme.example");

    // An email without the trial is a mistake in the command.
    let output = cli(
        config.path(),
        &with_domain(&["setup", "acme", "--billing-email", "billing@acme.example"]),
    )
    .await;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--start-trial"));
}

#[tokio::test]
async fn one_command_accepts_the_terms_and_starts_the_trial_with_its_email() {
    let h = Harness::start_with(Options {
        preview: false,
        stripe: true,
        ..Options::default()
    })
    .await;
    let stripe = h.stripe.clone().unwrap();
    h.fake.add_org_members(&h.org, 11);
    let token = h.fake.add_user("alice", "ghu_", &[]);
    h.fake.add_member(&token, &h.org, "admin");
    h.fake.set_device_flow_user(&token);
    let config = tempfile::tempdir().unwrap();
    let domain = h.apex("");
    let with_domain = |args: &[&'static str]| {
        let mut all: Vec<&str> = args.to_vec();
        all.extend(["--domain", domain.as_str(), "--json"]);
        all
    };
    let output = cli(config.path(), &with_domain(&["login"])).await;
    assert!(output.status.success(), "{:?}", output);

    // Billing needs the terms, so the checklist's command accepts them too.
    let setup = json(&cli(config.path(), &with_domain(&["setup", "acme"])).await);
    assert_eq!(
        step(&setup, "plan")["commands"][0],
        format!(
            "cargo privatecrates setup acme --accept-terms {TERMS_VERSION} --start-trial --billing-email <EMAIL> \
             --domain {domain}"
        )
    );

    // Without them the trial is refused, and nothing reaches Stripe.
    let output = cli(
        config.path(),
        &with_domain(&[
            "setup",
            "acme",
            "--start-trial",
            "--billing-email",
            "billing@acme.example",
        ]),
    )
    .await;
    assert!(!output.status.success());
    assert_eq!(json(&output)["error"]["code"], "billing::terms_required");
    assert!(stripe.customers().is_empty());

    // An address the server refuses leaves the terms unaccepted.
    let output = cli(
        config.path(),
        &with_domain(&[
            "setup",
            "acme",
            "--accept-terms",
            TERMS_VERSION,
            "--start-trial",
            "--billing-email",
            "billing",
        ]),
    )
    .await;
    assert!(!output.status.success());
    assert_eq!(json(&output)["error"]["code"], "billing::email_invalid");
    assert!(!h.state.terms.accepted(h.org.id).await);
    assert!(stripe.customers().is_empty());

    // Accepting them starts the trial, with the email given.
    let output = cli(
        config.path(),
        &with_domain(&[
            "setup",
            "acme",
            "--accept-terms",
            TERMS_VERSION,
            "--start-trial",
            "--billing-email",
            "billing@acme.example",
        ]),
    )
    .await;
    assert!(output.status.success(), "{:?}", output);
    let setup = json(&output);
    assert_eq!(setup["performed"], serde_json::json!(["terms", "trial"]));
    assert_eq!(step(&setup, "plan")["status"], "done");
    let [customer]: [Value; 1] = stripe.customers().try_into().unwrap();
    assert_eq!(customer["email"], "billing@acme.example");
}

#[tokio::test]
async fn an_admin_accepts_the_terms_for_an_existing_registry() {
    let h = Harness::start().await;
    let token = h.fake.add_user("alice", "ghu_", &[]);
    h.fake.add_member(&token, &h.org, "admin");
    h.fake.set_device_flow_user(&token);
    let config = tempfile::tempdir().unwrap();
    let domain = h.apex("");
    let with_domain = |args: &[&'static str]| {
        let mut all: Vec<&str> = args.to_vec();
        all.extend(["--domain", domain.as_str()]);
        all
    };
    let output = cli(config.path(), &with_domain(&["login"])).await;
    assert!(output.status.success(), "{:?}", output);
    let terms_url = h.apex("/legal/terms");

    // Set up before the terms: the registry works, and the command says how to accept them.
    let output = cli(config.path(), &with_domain(&["setup", "acme"])).await;
    assert!(output.status.success(), "{:?}", output);
    let text = stdout(&output);
    let accept =
        format!("cargo privatecrates terms acme --accept {TERMS_VERSION} --domain {domain}");
    assert!(text.contains(&accept), "{text}");
    let output = cli(config.path(), &with_domain(&["terms", "acme"])).await;
    assert_eq!(output.status.code(), Some(1));
    let text = stdout(&output);
    assert!(text.contains(&terms_url), "{text}");
    assert!(text.contains(&accept), "{text}");
    let output = cli(config.path(), &with_domain(&["terms", "acme", "--json"])).await;
    let report = json(&output);
    assert_eq!(
        report["terms"],
        json!({ "version": TERMS_VERSION, "url": terms_url, "accepted": false })
    );
    assert_eq!(report["performed"], false);

    let output = cli(
        config.path(),
        &with_domain(&["terms", "acme", "--accept", "2026-01-01", "--json"]),
    )
    .await;
    assert!(!output.status.success());
    assert_eq!(
        json(&output)["error"]["code"],
        "account::terms_not_accepted"
    );

    let output = cli(
        config.path(),
        &with_domain(&["terms", "acme", "--accept", TERMS_VERSION, "--json"]),
    )
    .await;
    assert!(output.status.success(), "{:?}", output);
    let report = json(&output);
    assert_eq!(report["terms"]["accepted"], true);
    assert_eq!(report["performed"], true);
    let output = cli(config.path(), &with_domain(&["terms", "acme"])).await;
    assert!(output.status.success());
    assert!(
        stdout(&output).contains(&format!(
            "acme has accepted the PrivateCrates terms ({TERMS_VERSION})"
        )),
        "{}",
        stdout(&output)
    );

    // `setup --accept-terms` accepts them too, once; here there is nothing left to do.
    let output = cli(
        config.path(),
        &with_domain(&["setup", "acme", "--accept-terms", TERMS_VERSION, "--json"]),
    )
    .await;
    assert!(output.status.success(), "{:?}", output);
    assert_eq!(json(&output)["performed"], json!([]));
}

/// For coding agents, whose shells show output only when a command ends: the code comes back at once, and
/// `--finish` waits for the approval.
#[tokio::test]
async fn login_can_return_before_the_person_approves() {
    let h = Harness::start().await;
    let token = h.fake.add_user("alice", "ghu_", &[]);
    h.fake.set_device_flow_user(&token);
    let config = tempfile::tempdir().unwrap();
    let domain = h.apex("");

    let output = cli(
        config.path(),
        &["login", "--no-wait", "--json", "--domain", &domain],
    )
    .await;
    assert!(output.status.success(), "{output:?}");
    let started = json(&output);
    assert_eq!(started["user_code"], "WDJB-MJHT");
    assert!(
        started["verification_uri"]
            .as_str()
            .unwrap()
            .contains("/login/device")
    );
    assert!(started["expires_in_seconds"].as_i64().unwrap() > 0);
    assert_eq!(
        started["next"],
        format!("cargo privatecrates login --finish --domain {domain}")
    );
    // The device code stays in the pending file, readable only by its owner.
    assert!(started.get("device_code").is_none());
    let pending = config.path().join("pending-login.json");
    let mode = std::os::unix::fs::PermissionsExt::mode(
        &std::fs::metadata(&pending).unwrap().permissions(),
    );
    assert_eq!(mode & 0o777, 0o600);

    let output = cli(
        config.path(),
        &["login", "--finish", "--json", "--domain", &domain],
    )
    .await;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(json(&output)["user"], "alice");

    // Nothing is waiting any more.
    let output = cli(config.path(), &["login", "--finish", "--domain", &domain]).await;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("login --no-wait"));
}

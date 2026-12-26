//! The real `cargo` binary against the server: consuming, manual publishing and yanking.

use std::path::Path;

use crate::common::{Crate, Harness};

struct Cargo<'a> {
    h: &'a Harness,
    home: tempfile::TempDir,
}

impl<'a> Cargo<'a> {
    fn new(h: &'a Harness) -> Self {
        Self {
            h,
            home: tempfile::tempdir().unwrap(),
        }
    }

    /// Runs cargo in `dir` with `token` as the registry token. Returns (success, stderr).
    async fn run(&self, dir: &Path, token: &str, args: &[&str]) -> (bool, String) {
        let output = self.output(dir, token, args).await;
        (
            output.status.success(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }

    async fn output(&self, dir: &Path, token: &str, args: &[&str]) -> std::process::Output {
        tokio::process::Command::new(env!("CARGO"))
            .args(args)
            .current_dir(dir)
            .env("CARGO_HOME", self.home.path())
            .env("CARGO_REGISTRIES_ACME_TOKEN", token)
            .env("CARGO_TERM_COLOR", "never")
            .env_remove("RUSTC_WRAPPER")
            .output()
            .await
            .unwrap()
    }

    /// A project directory whose `.cargo/config.toml` points at the registry.
    fn project(&self, name: &str, manifest: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".cargo")).unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join(".cargo/config.toml"),
            format!(
                "[registries.acme]\nindex = \"{}\"\ncredential-provider = \"cargo:token\"\n",
                self.h.index()
            ),
        )
        .unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), manifest).unwrap();
        std::fs::write(dir.path().join("src/lib.rs"), format!("//! {name}\n")).unwrap();
        dir
    }
}

/// Commits everything in `dir` to a new git repository, as a crate's checkout.
fn commit_all(dir: &Path, message: &str) {
    let git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .current_dir(dir)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    };
    std::fs::write(dir.join(".gitignore"), "/target\n").unwrap();
    git(&["init", "-q"]);
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", message]);
}

/// Lets `alice`, who can push to the crate's repository, publish `story_engine` with `cargo publish`.
fn allow_manual_publish(h: &Harness, repo: u64) {
    h.fake.write_file(
        h.org.storage_repo,
        "owners/story_engine.toml",
        &format!(
            "repository_id = {repo}\nrepository = \"acme/story-engine\"\npublish_workflows = [\"release.yml\"]\nallow_manual_publish = true\n"
        ),
    );
}

#[tokio::test]
async fn cargo_consumes_publishes_and_yanks() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    h.publish_from_ci(
        "acme/story-engine",
        repo,
        &Crate::new("story_engine", "0.1.0", "acme/story-engine"),
    )
    .await;
    let pusher = h.fake.add_user("alice", "ghu_", &[(repo, true)]);
    let outsider = h
        .fake
        .add_user("mallory", "ghu_", &[(h.repo("other"), true)]);
    let cargo = Cargo::new(&h);

    // A consumer resolves and downloads the crate.
    let consumer = cargo.project(
        "site",
        "[package]\nname = \"site\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nstory_engine = { version = \"0.1\", registry = \"acme\" }\n",
    );
    let (ok, stderr) = cargo
        .run(consumer.path(), &pusher, &["generate-lockfile"])
        .await;
    assert!(ok, "generate-lockfile failed:\n{stderr}");
    let (ok, stderr) = cargo.run(consumer.path(), &pusher, &["fetch"]).await;
    assert!(ok, "fetch failed:\n{stderr}");
    let lock = std::fs::read_to_string(consumer.path().join("Cargo.lock")).unwrap();
    assert!(
        lock.contains("name = \"story_engine\"\nversion = \"0.1.0\""),
        "{lock}"
    );

    // Someone without access cannot resolve it.
    let other_home = Cargo::new(&h);
    let (ok, stderr) = other_home
        .run(consumer.path(), &outsider, &["generate-lockfile"])
        .await;
    assert!(!ok);
    assert!(stderr.contains("story_engine"), "{stderr}");

    // With manual publishing allowed, `cargo publish` from a machine works.
    allow_manual_publish(&h, repo);
    h.refresh().await;
    let krate = cargo.project(
        "story_engine",
        "[package]\nname = \"story_engine\"\nversion = \"0.2.0\"\nedition = \"2024\"\nlicense = \"MIT\"\ndescription = \"Stories\"\nrepository = \"https://github.com/acme/story-engine\"\n",
    );
    // Not from a git checkout: the version could not be traced to a commit, so it is refused.
    let (ok, stderr) = cargo
        .run(
            krate.path(),
            &pusher,
            &[
                "publish",
                "--registry",
                "acme",
                "--allow-dirty",
                "--no-verify",
            ],
        )
        .await;
    assert!(!ok);
    assert!(stderr.contains("clean git checkout"), "{stderr}");
    // From a committed checkout, it is published, recording the commit.
    commit_all(krate.path(), "story_engine 0.2.0");
    let (ok, stderr) = cargo
        .run(
            krate.path(),
            &pusher,
            &["publish", "--registry", "acme", "--no-verify"],
        )
        .await;
    assert!(ok, "publish failed:\n{stderr}");
    let commit = h.fake.commits(h.org.storage_repo).pop().unwrap();
    assert!(
        commit
            .message
            .contains("alice (manual publish from commit "),
        "{}",
        commit.message
    );
    let index = h
        .fake
        .file(h.org.storage_repo, "index/st/or/story_engine")
        .unwrap();
    assert!(index.contains("\"vers\":\"0.2.0\""), "{index}");

    // The consumer picks up the new version.
    std::fs::write(
        consumer.path().join("Cargo.toml"),
        "[package]\nname = \"site\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nstory_engine = { version = \"0.2\", registry = \"acme\" }\n",
    )
    .unwrap();
    let (ok, stderr) = cargo.run(consumer.path(), &pusher, &["fetch"]).await;
    assert!(ok, "fetch of 0.2.0 failed:\n{stderr}");

    // `cargo yank` works with push access.
    let (ok, stderr) = cargo
        .run(
            krate.path(),
            &pusher,
            &["yank", "--registry", "acme", "story_engine@0.1.0"],
        )
        .await;
    assert!(ok, "yank failed:\n{stderr}");
    let index = h
        .fake
        .file(h.org.storage_repo, "index/st/or/story_engine")
        .unwrap();
    assert!(index.lines().next().unwrap().contains("\"yanked\":true"));
}

/// What `cargo publish` sends as metadata agrees with the manifest it packages, for every shape of dependency.
#[tokio::test]
async fn cargo_publishes_every_dependency_shape() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    for name in [
        "story_engine",
        "plot",
        "scene",
        "cast",
        "props",
        "lore",
        "chapter",
    ] {
        h.publish_from_ci(
            "acme/story-engine",
            repo,
            &Crate::new(name, "0.1.0", "acme/story-engine"),
        )
        .await;
    }
    let pusher = h.fake.add_user("alice", "ghu_", &[(repo, true)]);
    allow_manual_publish(&h, repo);
    h.refresh().await;
    let cargo = Cargo::new(&h);
    let krate = cargo.project(
        "story_engine",
        "[package]\nname = \"story_engine\"\nversion = \"0.2.0\"\nedition = \"2024\"\nlicense = \"MIT\"\n\
         description = \"Stories\"\nrepository = \"https://github.com/acme/story-engine\"\n\
         rust-version = \"1.85\"\nlinks = \"story\"\n\n\
         [dependencies]\n\
         chapter = \"0.1\"\n\
         tale = { package = \"plot\", version = \"0.1\", registry = \"acme\" }\n\
         scene = { version = \"0.1\", registry = \"acme\", optional = true, default-features = false }\n\n\
         [features]\nstaging = [\"dep:scene\"]\n\n\
         [target.'cfg(unix)'.dependencies]\ncast = { version = \"0.1\", registry = \"acme\" }\n\n\
         [build-dependencies]\nprops = { version = \"0.1\", registry = \"acme\" }\n\n\
         [dev-dependencies]\nlore = { version = \"0.1\", registry = \"acme\" }\nhelper = { path = \"helper\" }\n",
    );
    // `chapter` is a crates.io dependency to Cargo, which resolves it from this registry with no network.
    let config = krate.path().join(".cargo/config.toml");
    let mut text = std::fs::read_to_string(&config).unwrap();
    text.push_str("[source.crates-io]\nreplace-with = \"acme\"\n");
    std::fs::write(&config, text).unwrap();
    std::fs::write(krate.path().join("build.rs"), "fn main() {}\n").unwrap();
    std::fs::create_dir_all(krate.path().join("helper/src")).unwrap();
    std::fs::write(
        krate.path().join("helper/Cargo.toml"),
        "[package]\nname = \"helper\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    std::fs::write(krate.path().join("helper/src/lib.rs"), "").unwrap();
    commit_all(krate.path(), "story_engine 0.2.0");

    let (ok, stderr) = cargo
        .run(
            krate.path(),
            &pusher,
            &["publish", "--registry", "acme", "--no-verify"],
        )
        .await;
    assert!(ok, "publish failed:\n{stderr}");
    let index = h
        .fake
        .file(h.org.storage_repo, "index/st/or/story_engine")
        .unwrap();
    let line: serde_json::Value = serde_json::from_str(index.lines().last().unwrap()).unwrap();
    let mut deps: Vec<(&str, &str)> = line["deps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|dep| (dep["kind"].as_str().unwrap(), dep["name"].as_str().unwrap()))
        .collect();
    deps.sort();
    // The dev-dependency without a version is left out on both sides.
    assert_eq!(
        deps,
        [
            ("build", "props"),
            ("dev", "lore"),
            ("normal", "cast"),
            ("normal", "chapter"),
            ("normal", "scene"),
            ("normal", "tale"),
        ]
    );
    // Cargo sends crates.io by its git index URL, whatever replaces it.
    let chapter = line["deps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|dep| dep["name"] == "chapter")
        .unwrap();
    assert_eq!(
        chapter["registry"],
        "https://github.com/rust-lang/crates.io-index"
    );
}

#[tokio::test]
async fn cargo_publish_of_a_ci_only_crate_explains_what_to_do() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    let pusher = h.fake.add_user("alice", "ghu_", &[(repo, true)]);
    let cargo = Cargo::new(&h);
    let krate = cargo.project(
        "story_engine",
        "[package]\nname = \"story_engine\"\nversion = \"0.1.0\"\nedition = \"2024\"\nlicense = \"MIT\"\ndescription = \"Stories\"\nrepository = \"https://github.com/acme/story-engine\"\n",
    );
    let (ok, stderr) = cargo
        .run(
            krate.path(),
            &pusher,
            &[
                "publish",
                "--registry",
                "acme",
                "--allow-dirty",
                "--no-verify",
            ],
        )
        .await;
    assert!(!ok);
    assert!(
        stderr.contains("published from GitHub Actions only"),
        "{stderr}"
    );
    assert!(stderr.contains("/login#publish"), "{stderr}");
}

#[tokio::test]
async fn cargo_search_shows_private_crates_first() {
    let h = Harness::start().await;
    let repo = h.repo("story-engine");
    h.publish_from_ci(
        "acme/story-engine",
        repo,
        &Crate::new("story_engine", "0.1.0", "acme/story-engine").described("Tell tales", &[]),
    )
    .await;
    h.fake.add_crates_io_crate("storybook");
    let reader = h.fake.add_user("alice", "ghu_", &[(repo, false)]);
    let cargo = Cargo::new(&h);
    let dir = cargo.project(
        "site",
        "[package]\nname = \"site\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    let output = cargo
        .output(
            dir.path(),
            &reader,
            &["search", "--registry", "acme", "story"],
        )
        .await;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "search failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let lines: Vec<&str> = stdout.lines().collect();
    assert!(
        lines[0].starts_with("story_engine = \"0.1.0\"")
            && lines[0].ends_with("# [acme] Tell tales"),
        "{stdout}"
    );
    assert!(lines[1].starts_with("storybook = \"1.0.0\""), "{stdout}");
}

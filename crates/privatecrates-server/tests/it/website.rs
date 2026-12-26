//! Routing by host, and the static website on the apex host.

use std::fs;

use crate::common::{Harness, Options};
use base64::Engine;
use sha2::{Digest, Sha256};

const BOOT: &str = "\n  __sveltekit_boot.start();\n";

fn website() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let write = |path: &str, content: &str| {
        let path = dir.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    };
    write(
        "index.html",
        &format!(
            "<!doctype html><title>Home</title><script type=\"module\" src=\"/_app/immutable/start.js\"></script><script>{BOOT}</script>"
        ),
    );
    write("docs.html", "<!doctype html><title>Docs</title>");
    write("docs/setup.html", "<!doctype html><title>Setup</title>");
    write(
        "pricing/index.html",
        "<!doctype html><title>Pricing</title>",
    );
    write("404.html", "<!doctype html><title>Not found</title>");
    write("_app/immutable/start.js", "export {}");
    write("robots.txt", "User-agent: *");
    write(
        ".well-known/security.txt",
        "Contact: mailto:security@privatecrates.dev\n",
    );
    dir
}

async fn start() -> (Harness, tempfile::TempDir) {
    let dir = website();
    let h = Harness::start_with(Options {
        website_dir: Some(dir.path().to_owned()),
        ..Options::default()
    })
    .await;
    (h, dir)
}

async fn page(
    h: &Harness,
    path: &str,
) -> (reqwest::StatusCode, reqwest::header::HeaderMap, String) {
    let response = h.client.get(h.apex(path)).send().await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    (status, headers, response.text().await.unwrap())
}

#[tokio::test]
async fn serves_the_prerendered_pages() {
    let (h, _dir) = start().await;
    let (status, headers, body) = page(&h, "/").await;
    assert_eq!(status, 200);
    assert!(body.contains("<title>Home</title>"));
    assert_eq!(headers["cache-control"], "no-cache");
    assert!(
        headers["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/html")
    );

    for (path, title) in [
        ("/docs", "Docs"),
        ("/docs/setup", "Setup"),
        ("/pricing/", "Pricing"),
        ("/docs?section=ci", "Docs"),
    ] {
        let (status, _, body) = page(&h, path).await;
        assert_eq!(status, 200, "{path}");
        assert!(
            body.contains(&format!("<title>{title}</title>")),
            "{path}: {body}"
        );
    }

    let (status, headers, _) = page(&h, "/_app/immutable/start.js").await;
    assert_eq!(status, 200);
    assert_eq!(
        headers["cache-control"],
        "public, max-age=31536000, immutable"
    );
    // Not production: the website's own robots.txt is replaced, and nothing may be indexed.
    let (status, headers, body) = page(&h, "/robots.txt").await;
    assert_eq!(status, 200);
    assert_eq!(body, "User-agent: *\nDisallow: /\n");
    assert_eq!(headers["cache-control"], "public, max-age=3600");
    assert!(
        headers["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/plain")
    );

    for path in [
        "/missing",
        "/docs/missing",
        "/../Cargo.toml",
        "/%2e%2e/Cargo.toml",
    ] {
        let (status, headers, body) = page(&h, path).await;
        assert_eq!(status, 404, "{path}");
        assert!(body.contains("<title>Not found</title>"), "{path}: {body}");
        assert_eq!(headers["cache-control"], "no-cache");
    }
}

#[tokio::test]
async fn serves_security_txt_from_the_build() {
    let (h, _dir) = start().await;
    let (status, headers, body) = page(&h, "/.well-known/security.txt").await;
    assert_eq!(status, 200);
    assert_eq!(body, "Contact: mailto:security@privatecrates.dev\n");
    assert_eq!(headers["content-type"], "text/plain; charset=utf-8");
    assert_eq!(headers["cache-control"], "public, max-age=3600");
}

#[tokio::test]
async fn apex_responses_carry_security_headers() {
    let (h, _dir) = start().await;
    for path in ["/", "/missing", "/api/session"] {
        let (_, headers, _) = page(&h, path).await;
        let csp = headers["content-security-policy"].to_str().unwrap();
        let boot = base64::engine::general_purpose::STANDARD.encode(Sha256::digest(BOOT));
        assert!(
            csp.contains(&format!("script-src 'self' 'sha256-{boot}';")),
            "{csp}"
        );
        assert!(csp.contains("default-src 'self'"));
        assert!(csp.contains("img-src 'self' data: https://avatars.githubusercontent.com"));
        assert!(csp.contains("frame-ancestors 'none'"));
        assert_eq!(headers["x-content-type-options"], "nosniff");
        assert_eq!(
            headers["referrer-policy"],
            "strict-origin-when-cross-origin"
        );
        assert_eq!(headers["x-frame-options"], "DENY");
        assert_eq!(headers["cross-origin-opener-policy"], "same-origin");
        assert!(
            headers["permissions-policy"]
                .to_str()
                .unwrap()
                .contains("camera=()")
        );
        // The harness serves plain http, so no HSTS.
        assert!(headers.get("strict-transport-security").is_none());
        // Only production may be indexed.
        assert_eq!(headers["x-robots-tag"], "noindex");
    }
}

#[tokio::test]
async fn routes_by_host() {
    let (h, _dir) = start().await;
    let get = |url: String| h.client.get(url).send();

    // The registry is on the tenant host only.
    assert_eq!(
        get(h.url("/index/config.json")).await.unwrap().status(),
        401
    );
    let (status, _, body) = page(&h, "/index/config.json").await;
    assert_eq!(status, 404);
    assert!(body.contains("Not found"));
    // The account API is on the apex only.
    assert_eq!(get(h.url("/api/session")).await.unwrap().status(), 404);
    assert_eq!(get(h.apex("/api/session")).await.unwrap().status(), 200);

    let www = get(format!("http://www.localhost:{}/docs?x=1", h.port))
        .await
        .unwrap();
    assert_eq!(www.status(), 301);
    assert_eq!(www.headers()["location"], h.apex("/docs?x=1"));

    // Reserved names are never tenants and other hosts get nothing; a name with no registry answers like one
    // (SPEC §6.7).
    for url in [
        format!("http://api.localhost:{}/index/config.json", h.port),
        format!("http://api.localhost:{}/", h.port),
    ] {
        assert_eq!(get(url.clone()).await.unwrap().status(), 404, "{url}");
    }
    let unknown = format!("http://other.localhost:{}/index/config.json", h.port);
    assert_eq!(get(unknown).await.unwrap().status(), 401);
    let foreign = h
        .client
        .get(h.apex("/"))
        .header("Host", "evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(foreign.status(), 404);

    for url in [
        h.apex("/healthz"),
        h.url("/healthz"),
        format!("http://other.localhost:{}/healthz", h.port),
    ] {
        let response = get(url.clone()).await.unwrap();
        assert_eq!(response.status(), 200, "{url}");
        assert_eq!(response.text().await.unwrap(), "ok");
    }

    // Every host's responses carry the transport headers, not just the website's.
    for url in [
        h.url("/index/config.json"),
        h.url("/healthz"),
        format!("http://www.localhost:{}/", h.port),
        format!("http://other.localhost:{}/", h.port),
    ] {
        let response = get(url.clone()).await.unwrap();
        assert_eq!(
            response.headers()["x-content-type-options"],
            "nosniff",
            "{url}"
        );
    }
}

#[tokio::test]
async fn without_a_website_the_apex_serves_only_the_api() {
    let h = Harness::start().await;
    let response = h.client.get(h.apex("/")).send().await.unwrap();
    assert_eq!(response.status(), 404);
    let response = h.client.get(h.apex("/api/session")).send().await.unwrap();
    assert_eq!(response.status(), 200);
}

/// The website's workflows pin the same release and install action as the server's (privatecrates_common::install).
#[test]
fn the_website_pins_this_release() {
    let snippets = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../website/src/lib/snippets.ts"),
    )
    .unwrap();
    let version = privatecrates_common::install::RELEASE_VERSION;
    assert!(
        snippets.contains(&format!("export const RELEASE_VERSION = '{version}';")),
        "website/src/lib/snippets.ts must pin RELEASE_VERSION = '{version}'"
    );
    let sha = privatecrates_common::install::INSTALL_ACTION_SHA;
    assert!(
        snippets.contains(&format!("export const INSTALL_ACTION_SHA = '{sha}';")),
        "website/src/lib/snippets.ts must pin INSTALL_ACTION_SHA = '{sha}'"
    );
    use privatecrates_common::install::{CACHE_ACTION, CHECKOUT_ACTION};
    for (name, action) in [
        ("CHECKOUT_ACTION", CHECKOUT_ACTION),
        ("CACHE_ACTION", CACHE_ACTION),
    ] {
        assert!(
            snippets.contains(&format!("export const {name} = '{action}';")),
            "website/src/lib/snippets.ts must pin {name} = '{action}'"
        );
    }
}

/// The workflows we hand out and document name actions by commit, and run the checkout our own CI runs.
#[test]
fn handed_out_workflows_pin_actions_by_commit() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let read = |path: &str| std::fs::read_to_string(root.join(path)).unwrap();
    let checkout = privatecrates_common::install::CHECKOUT_ACTION;
    assert!(
        read(".github/workflows/ci.yml").contains(&format!("uses: {checkout}\n")),
        "CHECKOUT_ACTION is not the checkout .github/workflows/ci.yml runs"
    );
    for path in [
        "website/src/lib/snippets.ts",
        "website/src/routes/docs/ci/+page.svelte",
        "SPEC.md",
    ] {
        let text = read(path);
        for tag in ["actions/checkout@v", "actions/cache@v"] {
            assert!(!text.contains(tag), "{path} names {tag}…: pin it by commit");
        }
    }
}

/// The website states the server's prices (privatecrates_server::pricing): its own copy of the rule is tested at the
/// same edges (website/scripts/price-steps.test.js).
#[test]
fn the_website_states_the_server_prices() {
    use privatecrates_server::pricing::{MEMBER_PRICE_USD, PRICE_CAP_USD, PRICE_STEPS};
    let site = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../website/src/lib/site.ts"),
    )
    .unwrap();
    // As prettier lays the array out: one step a line.
    let steps = PRICE_STEPS
        .map(|(up_to, usd)| format!("\t{{ upTo: {up_to}, usd: {usd} }}"))
        .join(",\n");
    for lines in [
        format!("\nexport const MEMBER_PRICE_USD = {MEMBER_PRICE_USD};\n"),
        format!("\nexport const PRICE_STEPS = [\n{steps}\n] as const;\n"),
        format!("\nexport const PRICE_CAP_USD = {PRICE_CAP_USD};\n"),
    ] {
        assert!(
            site.contains(&lines),
            "website/src/lib/site.ts must hold the lines `{}`",
            lines.trim()
        );
    }
}

/// actions/install runs the plain-shell step's check (privatecrates_common::install::ci_step) line for line, is a
/// composite action using no other action, and takes its inputs only through `env:`.
#[test]
fn the_install_action_runs_the_same_check_as_the_shell_step() {
    let action = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../actions/install/action.yml"),
    )
    .unwrap();
    assert!(
        action
            .lines()
            .map(str::trim)
            .any(|line| line == "using: composite"),
        "actions/install/action.yml must be a composite action"
    );
    for line in action.lines().map(str::trim) {
        assert!(
            !line.starts_with("uses:") && !line.starts_with("- uses:"),
            "the action must use no other action: {line}"
        );
    }

    let (_, script) = action
        .split_once("run: |\n")
        .expect("the action has a run: block");
    assert!(
        !script.contains("${{"),
        "inputs must reach the script only through env:"
    );
    let script: Vec<&str> = script.lines().map(str::trim).collect();

    let step = privatecrates_common::install::ci_step("$TOOL");
    let check: Vec<&str> = step
        .lines()
        .map(str::trim)
        .skip_while(|line| *line != "cd \"$(mktemp -d)\"")
        .collect();
    assert!(check.last().unwrap().starts_with("install -D "));
    assert!(check.len() >= 9, "{check:?}");
    // One contiguous run, in order: installing before the checks, or splitting the attestation command from its
    // continuation line, would install an unchecked binary.
    assert!(
        script
            .windows(check.len())
            .any(|run| run == check.as_slice()),
        "actions/install/action.yml must run the shell step's check, in order and uninterrupted:\n{}",
        check.join("\n")
    );
}

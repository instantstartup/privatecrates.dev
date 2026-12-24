//! The Stripe API version is pinned in four places that must agree: a webhook endpoint sends payloads in the
//! version the setup script created it with, and the fake refuses requests in any other version.

use std::{fs, path::Path};

fn repository_file(path: &str) -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    fs::read_to_string(root.join(path)).unwrap_or_else(|e| panic!("reading {path}: {e}"))
}

/// The default in `STRIPE_API_VERSION="${STRIPE_API_VERSION:-…}"`.
fn script_default(script: &str) -> Option<String> {
    let line = script
        .lines()
        .find(|line| line.starts_with("STRIPE_API_VERSION="))?;
    let rest = line.split_once(":-")?.1;
    Some(rest.split_once('}')?.0.to_owned())
}

/// The version named as `Stripe API version `…`` in deploy.md's section 5.
fn deploy_doc_version(doc: &str) -> Option<String> {
    let section = doc.split_once("\n## 5. Stripe\n")?.1;
    let section = section.split_once("\n## 6.").map_or(section, |(s, _)| s);
    // The phrase may wrap across lines.
    let flat = section.split_whitespace().collect::<Vec<_>>().join(" ");
    let rest = flat.split_once("Stripe API version `")?.1;
    Some(rest.split_once('`')?.0.to_owned())
}

#[test]
fn stripe_api_version_is_pinned_once() {
    let script = repository_file("scripts/stripe-setup.sh");
    let doc = repository_file("docs/deploy.md");
    let pins = [
        (
            "crates/privatecrates-server/src/billing.rs API_VERSION",
            Some(privatecrates_server::billing::API_VERSION.to_owned()),
        ),
        (
            "crates/privatecrates-testkit/src/stripe.rs API_VERSION",
            Some(privatecrates_testkit::stripe::API_VERSION.to_owned()),
        ),
        (
            "scripts/stripe-setup.sh STRIPE_API_VERSION default",
            script_default(&script),
        ),
        (
            "docs/deploy.md section 5 \"Stripe API version\"",
            deploy_doc_version(&doc),
        ),
    ];
    let listed = pins
        .iter()
        .map(|(place, version)| format!("  {place}: {version:?}"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        pins.iter()
            .all(|(_, version)| version.is_some() && *version == pins[0].1),
        "the Stripe API version pins differ; set them all to one version:\n{listed}"
    );
}

//! `privatecrates-verify`: check a PrivateCrates storage repository for anything the service should not have done.
//!
//! Run it in the storage repository itself, on every push and daily: `cargo privatecrates add-verifier <org>` commits
//! the workflow, which is at <https://privatecrates.dev/docs/verify>.

use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
    process::ExitCode,
};

use clap::Parser;
use privatecrates_common::storage::SETTINGS_PATH;
use privatecrates_verify::{
    Finding, Options, Severity, State, VerifyError, git::Git, remote::GitHub,
    settings::check_settings, verify,
};

#[derive(Parser)]
#[command(version, about)]
struct Args {
    /// The registry's base URL, e.g. https://acme.privatecrates.dev
    #[arg(long)]
    registry: String,
    /// The storage repository, `owner/name`. Defaults to the repository the workflow runs in.
    #[arg(
        long,
        env = "GITHUB_REPOSITORY",
        required_unless_present = "settings_only"
    )]
    repo: Option<String>,
    /// A token that can read the storage repository.
    #[arg(
        long,
        env = "GITHUB_TOKEN",
        hide_env_values = true,
        required_unless_present = "settings_only"
    )]
    token: Option<String>,
    /// The local clone, with full history.
    #[arg(long, default_value = ".")]
    clone: PathBuf,
    /// Where to keep what has been verified, so later runs check only what is new.
    #[arg(long, default_value = ".privatecrates-verify.json")]
    state: PathBuf,
    /// The login of the registry's storage App bot.
    #[arg(long, default_value = "privatecrates-storage[bot]")]
    storage_app: String,
    #[arg(long, env = "GITHUB_API_URL", default_value = "https://api.github.com")]
    github_api: String,
    #[arg(long, default_value = "https://token.actions.githubusercontent.com")]
    oidc_issuer: String,
    #[arg(
        long,
        default_value = "https://token.actions.githubusercontent.com/.well-known/jwks"
    )]
    oidc_jwks: String,
    #[arg(long, default_value = "https://crates.io")]
    crates_io: String,
    /// Check only privatecrates.toml in the checkout, for a pull request: no history, no state, no network.
    #[arg(long)]
    settings_only: bool,
    /// Print the findings as JSON.
    #[arg(long)]
    json: bool,
}

fn main() -> ExitCode {
    let args = Args::parse();
    let json = args.json;
    let findings = if args.settings_only {
        match read_settings(&args.clone.join(SETTINGS_PATH)) {
            Ok(content) => check_settings(content.as_deref()).into_iter().collect(),
            Err(e) => {
                eprintln!("error: could not read {SETTINGS_PATH}: {e}");
                return ExitCode::from(2);
            }
        }
    } else {
        match verify_history(args) {
            Ok(findings) => findings,
            Err(e) => {
                eprintln!("error: {e}");
                return ExitCode::from(2);
            }
        }
    };
    print(&findings, json);
    if findings.iter().any(|f| f.severity == Severity::Error) {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// The file's content, `None` when it doesn't exist.
fn read_settings(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(content) => Ok(Some(content)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Verifies the whole history, from the state file's last commit on, and saves the new state.
fn verify_history(args: Args) -> Result<Vec<Finding>, VerifyError> {
    let state: State = std::fs::read_to_string(&args.state)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    let (Some(repo), Some(token)) = (args.repo, args.token) else {
        unreachable!("clap requires --repo and --token without --settings-only");
    };
    let remote = GitHub {
        http: GitHub::client(),
        api: args.github_api.trim_end_matches('/').to_owned(),
        repo,
        token,
        jwks_url: args.oidc_jwks,
        crates_io: args.crates_io.trim_end_matches('/').to_owned(),
    };
    let options = Options {
        base_url: args.registry.trim_end_matches('/').to_owned(),
        storage_app_login: args.storage_app,
        oidc_issuer: args.oidc_issuer,
    };
    let report = verify(&Git::new(&args.clone), &remote, &options, &state)?;
    if let Err(e) = std::fs::write(
        &args.state,
        serde_json::to_string_pretty(&report.state).expect("state serialises"),
    ) {
        eprintln!("warning: could not save {}: {e}", args.state.display());
    }
    Ok(report.findings)
}

fn print(findings: &[Finding], json: bool) {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(findings).expect("findings serialise")
        );
    } else if findings.is_empty() {
        println!("Verified: nothing to report.");
    } else {
        for f in findings {
            let label = match f.severity {
                Severity::Error => "ERROR",
                Severity::Warning => "warning",
                Severity::Info => "info",
            };
            println!("{label}: {}: {}", f.subject, f.message);
        }
    }
}

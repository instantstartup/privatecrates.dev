//! `privatecrates-verify`: check a PrivateCrates storage repository for anything the service should not have done.
//!
//! Run it in the storage repository itself, on every push and daily: `cargo privatecrates add-verifier <org>` commits
//! the workflow, which is at <https://privatecrates.dev/docs/verify>.

use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
    process::ExitCode,
};

use clap::{CommandFactory, Parser, error::ErrorKind as UsageError};
use privatecrates_common::storage::SETTINGS_PATH;
use privatecrates_verify::{
    Finding, Options, Severity, State, VerifyError, git::Git, has_errors,
    lockfile::verify_lockfiles, remote::GitHub, settings::check_settings, verify,
};

#[derive(Parser)]
#[command(version, about)]
struct Args {
    /// The registry's base URL, e.g. https://acme.privatecrates.dev. Needed unless `--settings-only` is given.
    #[arg(long)]
    registry: Option<String>,
    /// The storage repository, `owner/name`. Defaults to the repository the workflow runs in. Needed unless
    /// `--settings-only` is given.
    #[arg(long, env = "GITHUB_REPOSITORY")]
    repo: Option<String>,
    /// A token that can read the storage repository. Needed unless `--settings-only` is given.
    #[arg(long, env = "GITHUB_TOKEN", hide_env_values = true)]
    token: Option<String>,
    /// The local clone of the storage repository: with full history to verify it, its working tree alone with
    /// `--lockfile` or `--settings-only`.
    #[arg(long, default_value = ".")]
    clone: PathBuf,
    /// A Cargo.lock a build used: every package it has from `--registry` must be in the storage repository's index
    /// in `--clone`, with the same checksum. Give it once per Cargo.lock. Needs `--registry`, but no `--repo`,
    /// `--token` or network.
    #[arg(long, value_name = "PATH", conflicts_with = "settings_only")]
    lockfile: Vec<PathBuf>,
    /// Where to keep what has been verified, so later runs check only what is new.
    #[arg(
        long,
        default_value = ".privatecrates-verify.json",
        conflicts_with = "settings_only"
    )]
    state: PathBuf,
    /// The login of the registry's storage App bot.
    #[arg(
        long,
        default_value = "privatecrates-storage[bot]",
        conflicts_with = "settings_only"
    )]
    storage_app: String,
    #[arg(long, env = "GITHUB_API_URL", default_value = "https://api.github.com")]
    github_api: String,
    #[arg(
        long,
        default_value = "https://token.actions.githubusercontent.com",
        conflicts_with = "settings_only"
    )]
    oidc_issuer: String,
    #[arg(
        long,
        default_value = "https://token.actions.githubusercontent.com/.well-known/jwks",
        conflicts_with = "settings_only"
    )]
    oidc_jwks: String,
    #[arg(
        long,
        default_value = "https://crates.io",
        conflicts_with = "settings_only"
    )]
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
    } else if !args.lockfile.is_empty() {
        let Some(registry) = &args.registry else {
            Args::command()
                .error(
                    UsageError::MissingRequiredArgument,
                    "--registry is needed with --lockfile, e.g. --registry https://acme.privatecrates.dev",
                )
                .exit();
        };
        match verify_lockfiles(&args.clone, &args.lockfile, registry) {
            Ok(findings) => findings,
            Err(e) => {
                eprintln!("error: {}", chain(&e));
                return ExitCode::from(2);
            }
        }
    } else {
        let (Some(registry), Some(repo), Some(token)) =
            (args.registry.clone(), args.repo.clone(), args.token.clone())
        else {
            Args::command()
                .error(
                    UsageError::MissingRequiredArgument,
                    "--registry, --repo and --token (or GITHUB_REPOSITORY and GITHUB_TOKEN) are needed to verify the history; \
                     give --settings-only to check just privatecrates.toml",
                )
                .exit();
        };
        match verify_history(args, registry, repo, token) {
            Ok(findings) => findings,
            Err(e) => {
                eprintln!("error: {e}");
                return ExitCode::from(2);
            }
        }
    };
    print(&findings, json);
    if has_errors(&findings) {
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
fn verify_history(
    args: Args,
    registry: String,
    repo: String,
    token: String,
) -> Result<Vec<Finding>, VerifyError> {
    let state: State = std::fs::read_to_string(&args.state)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    let remote = GitHub {
        http: GitHub::client(),
        api: args.github_api.trim_end_matches('/').to_owned(),
        repo,
        token,
        jwks_url: args.oidc_jwks,
        crates_io: args.crates_io.trim_end_matches('/').to_owned(),
    };
    let options = Options {
        base_url: registry.trim_end_matches('/').to_owned(),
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

/// An error and each of its causes, each once.
fn chain(e: &dyn std::error::Error) -> String {
    let mut text = e.to_string();
    let mut source = e.source();
    while let Some(cause) = source {
        text += &format!(": {cause}");
        source = cause.source();
    }
    text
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

use std::path::PathBuf;

/// Why a command failed. Each message says what to do next, and holds its cause's text: so no variant has a
/// `source()`, and a reader walking the chain shows each cause once.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Auth(#[from] privatecrates_auth::Error),

    #[error("{0}")]
    Invalid(String),

    #[error(
        "setting up {org}'s registry needs an admin of {org} to accept the PrivateCrates terms ({version}). Read \
         them at {url}; to accept them on behalf of {org}, run the command again with `--accept-terms {version}`"
    )]
    TermsRequired {
        org: String,
        version: String,
        url: String,
    },

    #[error("not signed in to {apex}; run `cargo privatecrates login{domain_flag}` first")]
    NotSignedIn { apex: String, domain_flag: String },

    #[error(
        "could not reach {url}: {error}; check your connection and the URL, then try again (see \
         https://status.privatecrates.dev)"
    )]
    Unreachable { url: String, error: reqwest::Error },

    #[error("{url} answered {status}: {detail}")]
    Api {
        url: String,
        status: u16,
        code: Option<String>,
        detail: String,
    },

    #[error(
        "cannot {action} {}: {error}; check the path and its permissions, then run the command again",
        path.display()
    )]
    Io {
        action: &'static str,
        path: PathBuf,
        error: std::io::Error,
    },

    #[error("{} is not valid TOML: {error}; fix it and run the command again", path.display())]
    Toml {
        path: PathBuf,
        error: toml_edit::TomlError,
    },

    #[error("`cargo metadata` failed: {detail}; fix what it reports, then run the command again")]
    CargoMetadata { detail: String },

    /// `cargo metadata` succeeded, but its output is not the JSON this CLI reads.
    #[error(
        "cannot read the output of `cargo metadata`: {error}; this is a PrivateCrates bug: please report it to \
         contact@privatecrates.dev with the command you ran and the output of `cargo --version`"
    )]
    CargoMetadataOutput { error: serde_json::Error },

    /// A `gh` call that could not run, or failed without an exit status of its own to report.
    #[error(
        "`{command}` failed: {detail}; fix that and run the command again{}",
        on_github.as_ref().map(|url| format!(", or do it on GitHub: {url}")).unwrap_or_default()
    )]
    Gh {
        command: String,
        detail: String,
        on_github: Option<String>,
    },

    #[error(
        "gh was not found. Install GitHub's CLI (https://cli.github.com) and run `gh auth login`{}",
        on_github.as_ref().map(|url| format!(", or do it on GitHub: {url}")).unwrap_or_default()
    )]
    GhMissing { on_github: Option<String> },

    #[error(
        "gh could not tell whether {repository} exists, so nothing was run: {stderr}. Check that `gh auth status` shows \
         you signed in{}",
        on_github.as_ref().map(|url| format!(", or do it on GitHub: {url}")).unwrap_or_default()
    )]
    GhUnchecked {
        repository: String,
        stderr: String,
        on_github: Option<String>,
    },

    /// A `gh` call run with the person's own login failed; `done` are those before it, which stay done.
    #[error(
        "`{command}` failed ({status}): {stderr}; fix that{}",
        already_done(done)
    )]
    GhFailed {
        command: String,
        status: std::process::ExitStatus,
        stderr: String,
        done: Vec<String>,
    },

    #[error("{} exists and differs; {detail}. Run again with --force to replace it", path.display())]
    Conflict { path: PathBuf, detail: String },

    /// The server answered with something this CLI refuses to act on.
    #[error(
        "{detail}; this is a PrivateCrates bug: please report it to contact@privatecrates.dev with the command you \
         ran"
    )]
    ServerAnswer { detail: String },
}

/// What a failed run of `gh` calls had already done, and that running it again does only the rest.
fn already_done(done: &[String]) -> String {
    if done.is_empty() {
        return ", then run the same command again".to_owned();
    }
    format!(
        ". `{}` succeeded and stays done (a created repository exists now): run the same command again, and it runs \
         only what is left",
        done.join("`, `")
    )
}

impl Error {
    /// The account API's error code, such as `account::admin_required`, for `--json` output.
    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Api { code, .. } => code.as_deref(),
            Self::TermsRequired { .. } => Some("account::terms_not_accepted"),
            _ => None,
        }
    }

    /// The terms to accept, for `--json` output, when that is what stopped the command.
    pub fn terms(&self) -> Option<serde_json::Value> {
        match self {
            Self::TermsRequired { version, url, .. } => Some(serde_json::json!({
                "version": version, "url": url, "accepted": false,
            })),
            _ => None,
        }
    }

    pub fn io(
        action: &'static str,
        path: impl Into<PathBuf>,
    ) -> impl FnOnce(std::io::Error) -> Self {
        let path = path.into();
        move |error| Self::Io {
            action,
            path,
            error,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::Error;

    privatecrates_next_steps::error_variants!(
        Error;
        Auth,
        Invalid,
        TermsRequired,
        NotSignedIn,
        Unreachable,
        Api,
        Io,
        Toml,
        CargoMetadata,
        CargoMetadataOutput,
        Gh,
        GhMissing,
        GhUnchecked,
        GhFailed,
        Conflict,
        ServerAnswer,
    );

    const EXEMPT: &[(&str, &str)] = &[
        (
            "Auth",
            "privatecrates-auth's messages, which its own test checks",
        ),
        (
            "Api",
            "the server's message, which the server's error-catalog test checks",
        ),
        (
            "Invalid",
            "written at each call site, each of which says what to do",
        ),
    ];

    #[cfg(unix)]
    fn exit_status() -> std::process::ExitStatus {
        std::os::unix::process::ExitStatusExt::from_raw(256)
    }

    #[cfg(windows)]
    fn exit_status() -> std::process::ExitStatus {
        std::os::windows::process::ExitStatusExt::from_raw(1)
    }

    fn examples() -> Vec<Error> {
        let path = || PathBuf::from(".github/workflows/publish.yml");
        let on_github = || Some("https://github.com/acme/crates-store/new/main".to_owned());
        vec![
            Error::Auth(privatecrates_auth::Error::Declined),
            Error::Invalid("`x` is not a registry URL".into()),
            Error::TermsRequired {
                org: "acme".into(),
                version: "2026-11-01".into(),
                url: "https://privatecrates.dev/terms".into(),
            },
            Error::NotSignedIn {
                apex: "https://privatecrates.dev".into(),
                domain_flag: String::new(),
            },
            Error::Unreachable {
                url: "https://privatecrates.dev/api/me".into(),
                error: reqwest::blocking::Client::new()
                    .get("not a url")
                    .build()
                    .unwrap_err(),
            },
            Error::Api {
                url: "https://privatecrates.dev/api/me".into(),
                status: 403,
                code: None,
                detail: "forbidden".into(),
            },
            Error::Io {
                action: "write",
                path: path(),
                error: std::io::Error::from(std::io::ErrorKind::PermissionDenied),
            },
            Error::Toml {
                path: PathBuf::from("Cargo.toml"),
                error: "x = ".parse::<toml_edit::DocumentMut>().unwrap_err(),
            },
            Error::CargoMetadata {
                detail: "error: failed to parse manifest".into(),
            },
            Error::CargoMetadataOutput {
                error: serde_json::from_str::<u8>("{").unwrap_err(),
            },
            Error::Gh {
                command: "gh api -X PUT repos/acme/crates-store/contents/x".into(),
                detail: "Broken pipe".into(),
                on_github: None,
            },
            Error::GhMissing {
                on_github: on_github(),
            },
            Error::GhUnchecked {
                repository: "acme/crates-store".into(),
                stderr: "HTTP 401".into(),
                on_github: None,
            },
            Error::GhFailed {
                command: "gh repo create acme/crates-store --private".into(),
                status: exit_status(),
                stderr: "HTTP 403".into(),
                done: Vec::new(),
            },
            Error::Conflict {
                path: path(),
                detail: "it publishes with a token".into(),
            },
            Error::ServerAnswer {
                detail: "the registry name `-` from the server is not valid".into(),
            },
        ]
    }

    #[test]
    fn every_cli_error_names_a_next_step() {
        privatecrates_next_steps::assert_next_steps(VARIANTS, variant, &examples(), EXEMPT);
    }

    #[test]
    fn a_failed_gh_run_says_what_stays_done() {
        let error = Error::GhFailed {
            command: "gh api -X PATCH repos/acme/crates-store".into(),
            status: exit_status(),
            stderr: "HTTP 403".into(),
            done: vec!["gh repo create acme/crates-store --private".into()],
        };
        assert!(
            error.to_string().ends_with(
                "HTTP 403; fix that. `gh repo create acme/crates-store --private` succeeded and stays done (a \
                 created repository exists now): run the same command again, and it runs only what is left"
            ),
            "{error}"
        );
    }
}

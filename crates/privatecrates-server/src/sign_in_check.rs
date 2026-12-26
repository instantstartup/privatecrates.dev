//! Whether GitHub accepts the Reader App's client secret, the one credential only the website's sign-in uses. A wrong
//! one breaks nothing else, so nothing else would show it: the server asks GitHub at start-up and every [`EVERY`], and
//! each sign-in's own code exchange answers the same question. `GET /api/status` reports the answer.

use std::{future::Future, sync::Mutex, time::Duration};

use crate::{
    AppState,
    github::{GitHubError, now_secs},
    session,
};

pub const EVERY: Duration = Duration::from_secs(15 * 60);

/// A code GitHub never issued. Exchanging it answers `bad_verification_code` when the secret is accepted and
/// `incorrect_client_credentials` when it is not, and signs nobody in.
const MADE_UP_CODE: &str = "privatecrates-client-secret-check";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretState {
    /// No exchange has had a decisive answer yet.
    Unknown,
    Accepted,
    Refused,
}

impl SecretState {
    /// As `GET /api/status` names it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Accepted => "ok",
            Self::Refused => "refused",
        }
    }
}

/// The last decisive answer, and when it came, in Unix seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Checked {
    pub state: SecretState,
    pub at: Option<u64>,
}

pub struct SignInCheck(Mutex<Checked>);

impl Default for SignInCheck {
    fn default() -> Self {
        Self(Mutex::new(Checked {
            state: SecretState::Unknown,
            at: None,
        }))
    }
}

impl SignInCheck {
    pub fn current(&self) -> Checked {
        *self.0.lock().expect("no panic while held")
    }

    /// Records what a code exchange at `now` says of the secret, and answers it. A refusal is logged here; an answer
    /// that says nothing of the secret (`None`: GitHub unreachable, rate limited, any other error) keeps the last one,
    /// and the caller logs it.
    pub fn record<T>(&self, result: &Result<T, GitHubError>, now: u64) -> Option<SecretState> {
        let state = outcome(result)?;
        let before = std::mem::replace(
            &mut *self.0.lock().expect("no panic while held"),
            Checked {
                state,
                at: Some(now),
            },
        );
        match (before.state, state) {
            (_, SecretState::Refused) => log::error!(
                check:% = "READER_APP_CLIENT_SECRET";
                "GitHub refused the Reader App's client secret: sign-in fails until a valid one is set in this environment"
            ),
            (SecretState::Refused, SecretState::Accepted) => {
                log::info!("GitHub accepts the Reader App's client secret again")
            }
            _ => {}
        }
        Some(state)
    }
}

/// What a code exchange's result says of the client secret, if anything.
fn outcome<T>(result: &Result<T, GitHubError>) -> Option<SecretState> {
    match result {
        Ok(_) | Err(GitHubError::CodeRejected) => Some(SecretState::Accepted),
        Err(GitHubError::ClientSecretRefused) => Some(SecretState::Refused),
        Err(
            GitHubError::Sso { .. }
            | GitHubError::Unauthorized
            | GitHubError::AppRefused { .. }
            | GitHubError::NotFound
            | GitHubError::Conflict
            | GitHubError::RateLimited { .. }
            | GitHubError::Status { .. }
            | GitHubError::Http { .. }
            | GitHubError::Unexpected { .. }
            | GitHubError::PermissionsMissing
            | GitHubError::TooLarge { .. }
            | GitHubError::Jwt { .. }
            | GitHubError::Kms { .. },
        ) => None,
    }
}

/// Exchanges [`MADE_UP_CODE`] with this environment's client id and secret and records the answer.
pub async fn check_once(state: &AppState) {
    let config = &state.config;
    let result = state
        .gh
        .exchange_code(
            &config.reader_client_id,
            &config.reader_client_secret,
            MADE_UP_CODE,
            &session::callback_url(config),
        )
        .await;
    if state.sign_in.record(&result, now_secs()).is_none()
        && let Err(e) = &result
    {
        log::warn!(error:% = crate::log_chain::LogChain(e); "checking the Reader App's client secret failed");
    }
}

/// Runs `check` forever: at once, then every [`EVERY`].
pub async fn keep_checking<F, Fut>(mut check: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = ()>,
{
    let mut tick = tokio::time::interval(EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        check().await;
    }
}

#[cfg(test)]
mod tests {
    use reqwest::StatusCode;
    use tokio::time::Instant;

    use super::*;
    use crate::github::{AppKind, RequestId};

    #[test]
    fn only_the_two_decisive_answers_say_anything_of_the_secret() {
        let accepted = Some(SecretState::Accepted);
        assert_eq!(outcome(&Ok::<(), GitHubError>(())), accepted);
        for (error, state) in [
            (GitHubError::CodeRejected, accepted),
            (GitHubError::ClientSecretRefused, Some(SecretState::Refused)),
            (
                GitHubError::Unexpected {
                    reason: "unverified_user_email".into(),
                },
                None,
            ),
            (GitHubError::RateLimited { retry_after: 60 }, None),
            (
                GitHubError::Status {
                    status: StatusCode::BAD_GATEWAY,
                    request_id: RequestId::from_header(&Default::default(), "x-github-request-id"),
                },
                None,
            ),
            (GitHubError::Unauthorized, None),
            (GitHubError::NotFound, None),
            (GitHubError::Conflict, None),
            (GitHubError::TooLarge { max_bytes: 1 }, None),
            (GitHubError::Sso { url: String::new() }, None),
            (
                GitHubError::AppRefused {
                    app: AppKind::Reader,
                },
                None,
            ),
        ] {
            assert_eq!(outcome(&Err::<(), _>(error.clone())), state, "{error}");
        }
    }

    #[test]
    fn the_last_decisive_answer_is_kept_with_its_time() {
        let check = SignInCheck::default();
        let checked = |state, at| Checked {
            state,
            at: Some(at),
        };
        assert_eq!(
            check.current(),
            Checked {
                state: SecretState::Unknown,
                at: None
            }
        );
        for (result, now, after) in [
            (
                Err(GitHubError::ClientSecretRefused),
                10,
                checked(SecretState::Refused, 10),
            ),
            (
                Err(GitHubError::RateLimited { retry_after: 60 }),
                20,
                checked(SecretState::Refused, 10),
            ),
            (Ok(()), 30, checked(SecretState::Accepted, 30)),
            (
                Err(GitHubError::NotFound),
                40,
                checked(SecretState::Accepted, 30),
            ),
            (
                Err(GitHubError::CodeRejected),
                50,
                checked(SecretState::Accepted, 50),
            ),
        ] {
            let answered = check.record(&result, now);
            assert_eq!(check.current(), after, "{result:?} at {now}");
            assert_eq!(answered, outcome(&result), "{result:?} at {now}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn checks_at_once_then_every_fifteen_minutes() {
        let start = Instant::now();
        let (seen, mut checks) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(keep_checking(move || {
            seen.send((Instant::now() - start).as_secs()).unwrap();
            async {}
        }));
        let mut at = Vec::new();
        for _ in 0..3 {
            at.push(checks.recv().await.unwrap());
        }
        task.abort();
        assert_eq!(at, [0, 900, 1800]);
    }
}

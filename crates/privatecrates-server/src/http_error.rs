//! A failed HTTP call to GitHub, Stripe or crates.io, kept so that nothing the call was about reaches its text.

/// A failed HTTP call. It holds neither the request's URL, which names an organisation, a repository or a crate, nor
/// anything of the response's body: serde's message quotes the value it could not read, so an answer of the wrong
/// shape keeps none of it. Built only from a `reqwest::Error`, so `?` converts one.
#[derive(Debug)]
pub enum HttpError {
    /// The answer arrived but did not deserialise.
    Shape,
    /// Sending the request or reading its answer failed, or the answer's status was an error.
    Request(reqwest::Error),
}

impl From<reqwest::Error> for HttpError {
    fn from(e: reqwest::Error) -> Self {
        if e.is_decode() {
            Self::Shape
        } else {
            Self::Request(e.without_url())
        }
    }
}

impl HttpError {
    /// The host could not be reached, or did not answer in time: the call never got an answer to read.
    pub fn is_unreachable(&self) -> bool {
        match self {
            Self::Shape => false,
            Self::Request(e) => e.is_connect() || e.is_timeout(),
        }
    }
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Shape => f.write_str("the answer did not have the expected shape"),
            // reqwest's own text, which leaves its cause to `source`.
            Self::Request(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for HttpError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Shape => None,
            Self::Request(e) => e.source(),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A request to a URL naming an organisation and a repository, refused at once: nothing listens on port 1.
    pub(crate) async fn refused_request() -> reqwest::Error {
        reqwest::Client::new()
            .get("http://127.0.0.1:1/repos/sentinel-org/sentinel-repo")
            .send()
            .await
            .expect_err("nothing listens on port 1")
    }

    /// An answer whose body names an organisation where a number belongs: serde's message quotes it.
    pub(crate) async fn undecodable_answer() -> reqwest::Error {
        reqwest::Response::from(axum::http::Response::new(r#""sentinel-org""#))
            .json::<u64>()
            .await
            .expect_err("a string is not a number")
    }

    #[tokio::test]
    async fn no_error_keeps_the_url_or_the_body() {
        for (e, shown) in [
            (
                HttpError::from(refused_request().await),
                "error sending request",
            ),
            (
                HttpError::from(undecodable_answer().await),
                "the answer did not have the expected shape",
            ),
        ] {
            assert_eq!(e.to_string(), shown);
            let chain = format!("{e:?} {}", crate::log_chain::LogChain(&e));
            assert!(!chain.contains("sentinel"), "{chain}");
        }
    }

    #[tokio::test]
    async fn a_refused_connection_is_unreachable_and_a_bad_answer_is_not() {
        assert!(HttpError::from(refused_request().await).is_unreachable());
        assert!(!HttpError::from(undecodable_answer().await).is_unreachable());
    }
}

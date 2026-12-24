//! The server's open-files limit, raised at start-up.
//!
//! Every connection, request to GitHub and file served holds a descriptor, and a process starts with whatever soft
//! limit its platform hands it, which can sit far below the hard limit the platform allows. Raising the soft limit to
//! the hard one makes that default stop mattering; reporting both lets the deployed values be read from the start-up
//! log.

use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

/// The open-files limit before and after [`raise`]. `None` is unlimited.
#[derive(Debug)]
pub struct FileLimit {
    pub soft_before: Option<u64>,
    pub soft_after: Option<u64>,
    pub hard: Option<u64>,
    /// Why the soft limit could not be raised; start-up goes on at `soft_after`.
    pub error: Option<std::io::Error>,
}

impl FileLimit {
    /// Writes the `open files limit` line: at info, or at warn with the error when the soft limit could not be raised.
    pub fn log(&self) {
        let FileLimit {
            soft_before,
            soft_after,
            hard,
            error,
        } = self;
        match error {
            None => log::info!(soft_before:?, soft_after:?, hard:?; "open files limit"),
            Some(e) => log::warn!(
                soft_before:?, soft_after:?, hard:?, error:% = crate::log_chain::LogChain(e);
                "open files limit"
            ),
        }
    }
}

/// Raises this process's open-files soft limit as far as [`raised_soft`] allows, and reports the limit as it now
/// stands. A refusal is returned in [`FileLimit::error`], not as a failure, so the server still starts.
pub fn raise() -> FileLimit {
    let before = getrlimit(Resource::Nofile);
    let error = raised_soft(before.current, before.maximum).and_then(|soft| {
        let raised = Rlimit {
            current: Some(soft),
            maximum: before.maximum,
        };
        setrlimit(Resource::Nofile, raised)
            .err()
            .map(std::io::Error::from)
    });
    let after = getrlimit(Resource::Nofile);
    FileLimit {
        soft_before: before.current,
        soft_after: after.current,
        hard: after.maximum,
        error,
    }
}

/// The soft limit to set given the current soft and hard limits (`None` is unlimited), or `None` to leave it as it is.
///
/// A finite soft limit under an unlimited hard one is left alone: Linux refuses an unlimited open-files limit above
/// `fs.nr_open`, so raising it would mean choosing a number, which is the platform's to set.
fn raised_soft(soft: Option<u64>, hard: Option<u64>) -> Option<u64> {
    match (soft, hard) {
        (Some(soft), Some(hard)) if soft < hard => Some(hard),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raised_soft_rule() {
        let cases = [
            ("soft under hard", Some(1_024), Some(4_096), Some(4_096)),
            ("soft at hard", Some(4_096), Some(4_096), None),
            ("soft over hard", Some(8_192), Some(4_096), None),
            ("soft unlimited", None, Some(4_096), None),
            ("both unlimited", None, None, None),
            ("hard unlimited, soft finite", Some(1_024), None, None),
        ];
        for (case, soft, hard, want) in cases {
            assert_eq!(raised_soft(soft, hard), want, "{case}");
        }
    }

    #[test]
    fn raise_reaches_the_hard_limit() {
        let limit = raise();
        assert!(limit.error.is_none(), "{:?}", limit.error);
        assert_eq!(
            limit.soft_after,
            raised_soft(limit.soft_before, limit.hard).or(limit.soft_before)
        );
        assert_eq!(getrlimit(Resource::Nofile).current, limit.soft_after);
    }
}

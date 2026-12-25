//! Whether the registry can be served from `privatecrates.toml`, judged by the service's own parser.

use privatecrates_common::{settings::parse_settings, storage::SETTINGS_PATH};

use crate::{Finding, Severity};

/// An error finding when the service would not serve the registry from `content`, the file as it stands (`None`
/// when it is missing). The message names the file's line, never its text.
pub fn check_settings(content: Option<&[u8]>) -> Option<Finding> {
    let message = match content.map(parse_settings) {
        Some(Ok(_)) => return None,
        None => "privatecrates.toml is missing: the registry is not served until it is restored"
            .to_owned(),
        Some(Err(e)) => format!(
            "{e}. The registry is not served while this file is on the default branch: fix it there, or before merging a pull request that changes it."
        ),
    };
    Some(Finding {
        severity: Severity::Error,
        subject: SETTINGS_PATH.to_owned(),
        message,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error(content: Option<&[u8]>) -> String {
        let finding = check_settings(content).expect("a finding");
        assert_eq!(finding.severity, Severity::Error);
        assert_eq!(finding.subject, "privatecrates.toml");
        finding.message
    }

    #[test]
    fn a_valid_file_reports_nothing() {
        assert!(check_settings(Some(b"slug = \"acme\"\n")).is_none());
    }

    #[test]
    fn an_invalid_file_names_its_line_and_says_to_fix_it_before_merging() {
        let message = error(Some(b"slug = \"sentinel\"\nunknown = \"sentinel\"\n"));
        assert!(message.contains("at line 2"), "{message}");
        assert!(message.contains("before merging"), "{message}");
        assert!(!message.contains("sentinel"), "{message}");
    }

    #[test]
    fn a_reserved_slug_is_an_error() {
        let message = error(Some(b"slug = \"www\"\n"));
        assert!(message.contains("the slug is reserved"), "{message}");
    }

    #[test]
    fn a_missing_file_is_an_error() {
        assert_eq!(
            error(None),
            "privatecrates.toml is missing: the registry is not served until it is restored"
        );
    }
}

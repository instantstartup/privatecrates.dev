//! Reading the TOML files of a storage repository, with errors that name a file by its kind and line alone.

use crate::storage::{Owner, SETTINGS_PATH};

/// A file in the storage repository, as errors name it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageFile {
    Settings,
    Owners,
}

impl std::fmt::Display for StorageFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Settings => SETTINGS_PATH,
            Self::Owners => "an owners file",
        })
    }
}

/// The 1-based line a parser's error points at, when it points at one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Line(Option<usize>);

impl std::fmt::Display for Line {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(line) => write!(f, "at line {line}"),
            None => f.write_str("at an unknown line"),
        }
    }
}

/// Why a storage file could not be read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StorageFileError {
    /// Names the file by its kind and the line, never its path or text: an owners file's path names its crate, and
    /// a parser's message quotes the file.
    #[error("{file} is invalid {line}")]
    Invalid { file: StorageFile, line: Line },
    #[error("{file} is not UTF-8 at line {line}")]
    NotUtf8 { file: StorageFile, line: usize },
    #[error("privatecrates.toml is invalid: {reason}")]
    InvalidSettings { reason: &'static str },
    /// Leaves the login out, as `Invalid` leaves out the file's text.
    #[error(
        "an owners file lists a bot in publish_bots by its login alone {line}; write it as {{ login = \"<login>\", \
         id = <id> }}, and run `gh api users/<login> --jq .id` for the id"
    )]
    BotWithoutId { line: Line },
}

fn line_at(bytes: &[u8]) -> usize {
    bytes.iter().filter(|b| **b == b'\n').count() + 1
}

/// Reads an owners file. A `publish_bots` entry given as a login alone gets an error of its own, which says how to
/// find the bot's id.
pub fn parse_owners_file(content: &[u8]) -> Result<Owner, StorageFileError> {
    /// `publish_bots` alone, read leniently, to find an entry written as a string.
    #[derive(serde::Deserialize)]
    struct BotsOnly {
        #[serde(default)]
        publish_bots: Vec<toml::Spanned<toml::Value>>,
    }
    let error = match parse_storage_toml::<Owner>(StorageFile::Owners, content) {
        Err(error @ StorageFileError::Invalid { .. }) => error,
        parsed => return parsed,
    };
    let Ok(bots) = parse_storage_toml::<BotsOnly>(StorageFile::Owners, content) else {
        return Err(error);
    };
    match bots
        .publish_bots
        .iter()
        .find(|bot| matches!(bot.get_ref(), toml::Value::String(_)))
    {
        Some(bot) => Err(StorageFileError::BotWithoutId {
            line: Line(Some(line_at(&content[..bot.span().start]))),
        }),
        None => Err(error),
    }
}

/// Reads a storage file as TOML, its errors naming only `file` and a line.
pub fn parse_storage_toml<T: serde::de::DeserializeOwned>(
    file: StorageFile,
    content: &[u8],
) -> Result<T, StorageFileError> {
    let text = std::str::from_utf8(content).map_err(|e| StorageFileError::NotUtf8 {
        file,
        line: line_at(&content[..e.valid_up_to()]),
    })?;
    toml::from_str(text).map_err(|e: toml::de::Error| StorageFileError::Invalid {
        file,
        line: Line(e.span().map(|span| line_at(&content[..span.start]))),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_owner(content: &[u8]) -> Result<Owner, StorageFileError> {
        parse_owners_file(content)
    }

    #[test]
    fn a_bot_listed_by_login_alone_is_refused_with_the_command() {
        let head = "repository_id = 5\nrepository = \"acme/a\"\n";
        let error =
            parse_owner(format!("{head}publish_bots = [\"release-please[bot]\"]\n").as_bytes())
                .unwrap_err();
        assert_eq!(
            error,
            StorageFileError::BotWithoutId {
                line: Line(Some(3))
            }
        );
        let shown = error.to_string();
        assert!(shown.contains("gh api users/<login> --jq .id"), "{shown}");
        assert!(!shown.contains("release-please"), "{shown}");
        for entry in [
            "{ login = \"release-please[bot]\" }",
            "{ login = \"release-please[bot]\", id = 7, name = \"x\" }",
        ] {
            let error =
                parse_owner(format!("{head}publish_bots = [{entry}]\n").as_bytes()).unwrap_err();
            assert!(
                matches!(error, StorageFileError::Invalid { .. }),
                "{entry}: {error:?}"
            );
        }
    }

    #[test]
    fn an_invalid_owners_file_is_named_by_its_kind_and_line() {
        for (error, shown) in [
            (
                parse_owner(b"repository = \"sentinel-org/x\"\nbad =").unwrap_err(),
                "an owners file is invalid at line 2",
            ),
            (
                parse_owner(b"repository = \"sentinel-org/x\"\nrepository_id = \"sentinel\"\n")
                    .unwrap_err(),
                "an owners file is invalid at line 2",
            ),
            (
                parse_owner(b"repository = \"sentinel-org/x\"\n\n\xff").unwrap_err(),
                "an owners file is not UTF-8 at line 3",
            ),
        ] {
            assert_eq!(error.to_string(), shown);
            assert!(!format!("{error:?}").contains("sentinel"), "{error:?}");
        }
    }
}

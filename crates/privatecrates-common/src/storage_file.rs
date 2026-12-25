//! Reading the TOML files of a storage repository, with errors that name a file by its kind and line alone.

use crate::storage::SETTINGS_PATH;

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
}

/// Reads a storage file as TOML, its errors naming only `file` and a line.
pub fn parse_storage_toml<T: serde::de::DeserializeOwned>(
    file: StorageFile,
    content: &[u8],
) -> Result<T, StorageFileError> {
    let line_at = |bytes: &[u8]| bytes.iter().filter(|b| **b == b'\n').count() + 1;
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
    use crate::storage::Owner;

    fn parse_owner(content: &[u8]) -> Result<Owner, StorageFileError> {
        parse_storage_toml(StorageFile::Owners, content)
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

//! Git's names for file contents, computed here rather than asked of GitHub.

use sha1::{Digest, Sha1};

/// Git's name for a blob: the SHA-1 of `blob {length}\0` and the content, in hex.
pub(crate) fn git_blob_sha(content: &[u8]) -> String {
    let mut hasher = Sha1::new();
    hasher.update(format!("blob {}\0", content.len()));
    hasher.update(content);
    hex::encode(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_blob_shas_are_gits() {
        assert_eq!(
            git_blob_sha(b"hello\n"),
            "ce013625030ba8dba906f756967f9e9ca394464a"
        );
    }
}

//! A storage repository's owners and settings files read from one archive of it (SPEC §8): a cold load then costs
//! the same few GitHub calls whatever the number of crates.
//!
//! GitHub archives a branch by name, so the archive may hold a newer commit than the tree read before it, and
//! `.gitattributes` can change what an archive holds. A file is taken only when its git blob sha is the one the tree
//! names for its path, so it is exactly the blob a per-blob read would give.

use std::{collections::HashMap, io::Read};

use bytes::Bytes;
use sha1::{Digest, Sha1};

use crate::tenant::{SETTINGS_PATH, owner_name};

/// The largest file kept. Owners and settings files are a few hundred bytes; a larger one is left to a per-blob read,
/// so what an archive leaves in memory is bounded by the number of files wanted.
const MAX_KEPT_FILE_BYTES: u64 = 1024 * 1024;

/// The owners and settings files of `archive`, a GitHub tar.gz read as it comes, whose content is the blob `files`
/// (the tree: path → blob sha) names for their path, by blob sha. Every other file is left out, so only the kept files
/// stay in memory. Fails on an archive that is not a tar.gz, or whose reading failed; its error may name a path in it.
pub(crate) fn verified_files(
    archive: impl Read,
    files: &HashMap<String, String>,
) -> std::io::Result<HashMap<String, Bytes>> {
    let mut found = HashMap::new();
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(archive));
    for entry in archive.entries()? {
        let mut entry = entry?;
        if !entry.header().entry_type().is_file() || entry.size() > MAX_KEPT_FILE_BYTES {
            continue;
        }
        let path = entry.path()?;
        // Every path is under one top directory, `{owner}-{repo}-{short commit sha}/`.
        let Some(sha) = path
            .to_str()
            .and_then(|p| p.split_once('/'))
            .map(|(_, p)| p)
            .filter(|p| owner_name(p).is_some() || *p == SETTINGS_PATH)
            .and_then(|p| files.get(p))
            .cloned()
        else {
            continue;
        };
        let mut content = Vec::new();
        entry.read_to_end(&mut content)?;
        if git_blob_sha(&content) == sha {
            found.insert(sha, Bytes::from(content));
        }
    }
    Ok(found)
}

/// Git's name for a blob: the SHA-1 of `blob {length}\0` and the content, in hex.
fn git_blob_sha(content: &[u8]) -> String {
    let mut hasher = Sha1::new();
    hasher.update(format!("blob {}\0", content.len()));
    hasher.update(content);
    hex::encode(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tar.gz of `entries`, each a path and its content, or a directory when it has none.
    fn tar_gz(entries: &[(&str, Option<&str>)]) -> Vec<u8> {
        let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::default(),
        ));
        for (path, content) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_mode(0o644);
            match content {
                Some(content) => {
                    header.set_entry_type(tar::EntryType::Regular);
                    header.set_size(content.len() as u64);
                    tar.append_data(&mut header, path, content.as_bytes())
                }
                None => {
                    header.set_entry_type(tar::EntryType::Directory);
                    header.set_size(0);
                    tar.append_data(&mut header, path, std::io::empty())
                }
            }
            .unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn git_blob_shas_are_gits() {
        assert_eq!(
            git_blob_sha(b"hello\n"),
            "ce013625030ba8dba906f756967f9e9ca394464a"
        );
    }

    #[test]
    fn archive_files_are_accepted_only_by_their_git_sha() {
        let (owner, settings, index) = ("repository_id = 1\n", "slug = \"acme\"\n", "{}\n");
        let files: HashMap<String, String> = [
            ("owners/a.toml", owner),
            ("owners/changed.toml", "repository_id = 2\n"),
            ("owners/missing.toml", "repository_id = 3\n"),
            ("owners/b.toml", "repository_id = 4\n"),
            (SETTINGS_PATH, settings),
            ("index/a", index),
        ]
        .into_iter()
        .map(|(path, content)| (path.to_owned(), git_blob_sha(content.as_bytes())))
        .collect();
        let archive = tar_gz(&[
            ("acme-store-0123456/", None),
            ("acme-store-0123456/owners/a.toml", Some(owner)),
            // Another commit's content: left to a per-blob read.
            (
                "acme-store-0123456/owners/changed.toml",
                Some("repository_id = 9\n"),
            ),
            ("acme-store-0123456/privatecrates.toml", Some(settings)),
            // Neither owners nor settings, though the tree names it.
            ("acme-store-0123456/index/a", Some(index)),
            // Not under the top directory: it is `b.toml` there.
            ("owners/b.toml", Some("repository_id = 4\n")),
        ]);
        let found = verified_files(archive.as_slice(), &files).unwrap();
        let expected = HashMap::from([
            (git_blob_sha(owner.as_bytes()), Bytes::from(owner)),
            (git_blob_sha(settings.as_bytes()), Bytes::from(settings)),
        ]);
        assert_eq!(found, expected);
    }

    #[test]
    fn an_archive_that_is_not_a_tar_gz_is_an_error() {
        assert!(verified_files(&b"not an archive"[..], &HashMap::new()).is_err());
    }
}

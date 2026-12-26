//! Checks that a `.crate` is what its publish metadata says it is (SPEC §4.4, validation 5).

use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    io::Read,
};

use apollo_errors::Error;
use flate2::read::GzDecoder;
use miette::Diagnostic;
use privatecrates_common::{
    index::{PublishDep, PublishMetadata},
    is_crates_io,
};
use semver::VersionReq;

/// The most any `.crate` may unpack to, however large its upload.
const MAX_UNPACKED: u64 = 512 * 1024 * 1024;
/// The most a small `.crate` may unpack to: reading this much takes milliseconds.
const MIN_UNPACKED: u64 = 16 * 1024 * 1024;
/// How many times its upload a `.crate` may unpack to, between the two limits above.
const UNPACK_FACTOR: u64 = 100;
/// What the decompressor reads past the bound: the zero block that ends the archive, which the running total does not
/// count. Every other block is counted before it is read, so an archive that reaches the cut is refused.
const END_ROOM: u64 = 1024;
/// The longest path a GNU long-name entry may give, as Linux's `PATH_MAX`.
const MAX_LONG_NAME: u64 = 4096;
const MAX_MANIFEST: u64 = 1024 * 1024;

#[derive(Debug, PartialEq, Eq, Error, Diagnostic)]
pub enum CrateFileError {
    #[error("the .crate file is not a valid gzip tar archive: {reason}")]
    #[diagnostic(code(crate_file::archive))]
    Archive { reason: String },
    #[error("the .crate file contains `{path}`, outside the `{prefix}` directory")]
    #[diagnostic(code(crate_file::outside_prefix))]
    OutsidePrefix { path: String, prefix: String },
    #[error("the .crate file holds `{path}`, a {kind}; a .crate holds only files and directories")]
    #[diagnostic(code(crate_file::entry_kind))]
    EntryKind { path: String, kind: String },
    #[error(
        "the .crate file unpacks to more than {bound} bytes, the most this registry reads for a .crate of its size; a .crate this compressible is refused"
    )]
    #[diagnostic(code(crate_file::too_large))]
    TooLarge { bound: u64 },
    #[error("the .crate file has no {path}")]
    #[diagnostic(code(crate_file::no_manifest))]
    NoManifest { path: String },
    #[error("the .crate file's Cargo.toml is invalid: {reason}")]
    #[diagnostic(code(crate_file::manifest))]
    Manifest { reason: String },
    #[error("the .crate file's Cargo.toml says {found}, but the upload is for {expected}")]
    #[diagnostic(code(crate_file::mismatch))]
    Mismatch { found: String, expected: String },
    #[error(
        "the .crate file's Cargo.toml and the publish metadata differ on {field}; publish with `cargo publish`, which sends both from the same manifest"
    )]
    #[diagnostic(code(crate_file::index_mismatch))]
    IndexMismatch { field: String },
}

/// What a `.crate`'s `Cargo.toml` says about it, for search (SPEC §9.1).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Metadata {
    pub description: Option<String>,
    pub keywords: Vec<String>,
}

/// Checks that a `.crate` is the one `meta` describes: its `Cargo.toml` agrees with the metadata on everything the
/// index line carries. `own_index` is this registry's index URL, as its clients configure it.
pub fn check(bytes: &[u8], meta: &PublishMetadata, own_index: &str) -> Result<(), CrateFileError> {
    let (manifest, _) = read(bytes, &meta.name, &meta.vers, unpacked_bound(bytes.len()))?;
    match index_mismatch(&manifest, meta, own_index) {
        Some(field) => Err(CrateFileError::IndexMismatch { field }),
        None => Ok(()),
    }
}

/// Where Cargo says a `.crate` was packaged from: `.cargo_vcs_info.json`, which `cargo package` writes when the crate
/// is in a git checkout. It is the packager's claim, not proof; for a manual publish it is what we can record.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Vcs {
    /// The commit checked out, when Cargo recorded one.
    pub commit: Option<String>,
    /// Whether the checkout had uncommitted changes (`cargo publish --allow-dirty`).
    pub dirty: bool,
}

pub fn vcs(bytes: &[u8], name: &str, version: &str) -> Result<Vcs, CrateFileError> {
    #[derive(serde::Deserialize)]
    struct Info {
        git: Option<Git>,
    }
    #[derive(serde::Deserialize)]
    struct Git {
        sha1: String,
        #[serde(default)]
        dirty: bool,
    }
    let (_, info) = read(bytes, name, version, unpacked_bound(bytes.len()))?;
    let git = info
        .and_then(|text| serde_json::from_str::<Info>(&text).ok())
        .and_then(|info| info.git)
        .filter(|git| git.sha1.len() == 40 && git.sha1.bytes().all(|b| b.is_ascii_hexdigit()));
    Ok(match git {
        Some(git) => Vcs {
            commit: Some(git.sha1.to_ascii_lowercase()),
            dirty: git.dirty,
        },
        None => Vcs::default(),
    })
}

/// Reads the description and keywords of a `.crate`, checking it as [`check`] does.
pub fn metadata(bytes: &[u8], name: &str, version: &str) -> Result<Metadata, CrateFileError> {
    let (manifest, _) = read(bytes, name, version, unpacked_bound(bytes.len()))?;
    let package = &manifest.package;
    Ok(Metadata {
        description: package
            .get("description")
            .and_then(|v| v.as_str())
            .map(str::to_owned),
        keywords: package
            .get("keywords")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter_map(|k| k.as_str().map(str::to_owned))
            .collect(),
    })
}

/// A `.crate`'s `Cargo.toml`: its `[package]` table, and the rest of it.
struct Manifest {
    package: toml::Table,
    rest: toml::Table,
}

impl Manifest {
    fn parse(text: &str) -> Result<Self, CrateFileError> {
        let mut rest: toml::Table = toml::from_str(text).map_err(|e| CrateFileError::Manifest {
            reason: e.to_string(),
        })?;
        let Some(toml::Value::Table(package)) = rest.remove("package") else {
            return Err(CrateFileError::Manifest {
                reason: "no [package] table".into(),
            });
        };
        Ok(Self { package, rest })
    }
}

/// The most a `.crate` of `upload_len` bytes may unpack to. Source code rarely compresses more than 20:1, so 100
/// times leaves a wide margin, and decompression per publish stays in proportion to what was uploaded.
fn unpacked_bound(upload_len: usize) -> u64 {
    (upload_len as u64)
        .saturating_mul(UNPACK_FACTOR)
        .clamp(MIN_UNPACKED, MAX_UNPACKED)
}

/// How a `.crate` names an entry it may not hold.
fn kind_name(kind: tar::EntryType) -> &'static str {
    match kind {
        tar::EntryType::Symlink => "symlink",
        tar::EntryType::Link => "hard link",
        tar::EntryType::Char => "character device",
        tar::EntryType::Block => "block device",
        tar::EntryType::Fifo => "fifo",
        _ => "other",
    }
}

fn archive_error(e: std::io::Error) -> CrateFileError {
    CrateFileError::Archive {
        reason: e.to_string(),
    }
}

/// A `.crate`'s `Cargo.toml`, once the archive's layout and the name and version check, and its
/// `.cargo_vcs_info.json`, if it has one. The archive unpacks to at most `bound` bytes.
fn read(
    bytes: &[u8],
    name: &str,
    version: &str,
    bound: u64,
) -> Result<(Manifest, Option<String>), CrateFileError> {
    let prefix = format!("{name}-{version}/");
    let manifest_path = format!("{prefix}Cargo.toml");
    let vcs_path = format!("{prefix}.cargo_vcs_info.json");
    let mut vcs = None;
    let mut unpacked: u64 = 0;
    let decoder = GzDecoder::new(bytes).take(bound + END_ROOM);
    let mut archive = tar::Archive::new(decoder);
    let mut manifest = None;
    let mut long_name: Option<Vec<u8>> = None;
    // Raw, so that long-name and pax entries come through this loop, counted and checked, rather than being read
    // whole by the tar reader.
    let entries = archive.entries().map_err(archive_error)?.raw(true);
    for entry in entries {
        let mut entry = entry.map_err(archive_error)?;
        // Counted from the header, before any of the entry's data is read. The 1024 covers the header block and the
        // data's padding, so that many small files count for the tar they take.
        unpacked = unpacked.saturating_add(entry.size()).saturating_add(1024);
        if unpacked > bound {
            return Err(CrateFileError::TooLarge { bound });
        }
        let kind = entry.header().entry_type();
        if kind.is_gnu_longname() {
            if entry.size() > MAX_LONG_NAME {
                return Err(CrateFileError::Archive {
                    reason: format!(
                        "a long name of {} bytes, past the {MAX_LONG_NAME} a path may take",
                        entry.size()
                    ),
                });
            }
            let mut name = Vec::new();
            entry.read_to_end(&mut name).map_err(archive_error)?;
            while name.last() == Some(&0) {
                name.pop();
            }
            long_name = Some(name);
            continue;
        }
        let path = match long_name.take() {
            Some(name) => String::from_utf8_lossy(&name).into_owned(),
            None => entry
                .path()
                .map_err(archive_error)?
                .to_string_lossy()
                .into_owned(),
        };
        if !matches!(kind, tar::EntryType::Regular | tar::EntryType::Directory) {
            return Err(CrateFileError::EntryKind {
                path,
                kind: kind_name(kind).into(),
            });
        }
        let safe =
            path.starts_with(&prefix) && !path.split('/').any(|part| part == ".." || part == ".");
        if !safe {
            return Err(CrateFileError::OutsidePrefix { path, prefix });
        }
        if path == manifest_path {
            let mut text = String::new();
            entry
                .by_ref()
                .take(MAX_MANIFEST)
                .read_to_string(&mut text)
                .map_err(|e| CrateFileError::Manifest {
                    reason: e.to_string(),
                })?;
            manifest = Some(text);
        } else if path == vcs_path {
            let mut text = String::new();
            // Unreadable is the same as absent: the caller decides what that means.
            if entry
                .by_ref()
                .take(MAX_MANIFEST)
                .read_to_string(&mut text)
                .is_ok()
            {
                vcs = Some(text);
            }
        }
    }
    // A decompressor that ran dry looks to the tar reader like the archive's end, so any entries after the cut were
    // never checked.
    if archive.into_inner().limit() == 0 {
        return Err(CrateFileError::TooLarge { bound });
    }
    let manifest = manifest.ok_or(CrateFileError::NoManifest {
        path: manifest_path,
    })?;
    let manifest = Manifest::parse(&manifest)?;
    let package = &manifest.package;
    let found_name = package.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let found_version = package
        .get("version")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if found_name != name || found_version != version {
        return Err(CrateFileError::Mismatch {
            found: format!("{found_name} {found_version}"),
            expected: format!("{name} {version}"),
        });
    }
    Ok((manifest, vcs))
}

/// The index line is built from the metadata, so it describes the crate only when the metadata says what the
/// packaged manifest says. Returns the first field on which they differ in meaning (not in spelling), or `None`.
///
/// Cargo writes both sides from one manifest. The packaged `Cargo.toml` names a dependency's registry by
/// `registry-index`, and names none for crates.io; the metadata leaves it out for the registry published to and
/// gives the index URL otherwise. Both leave out dev-dependencies without a version.
fn index_mismatch(manifest: &Manifest, meta: &PublishMetadata, own_index: &str) -> Option<String> {
    let package = &manifest.package;
    // Absent is `None`, a value that is not a string `Some(None)`, which equals nothing sent.
    let text = |key: &str| package.get(key).map(toml::Value::as_str);
    if text("rust-version") != meta.rust_version.as_deref().map(Some) {
        return Some("rust-version".into());
    }
    if text("links") != meta.links.as_deref().map(Some) {
        return Some("links".into());
    }
    let features = match manifest.rest.get("features") {
        None => Some(BTreeMap::new()),
        Some(features) => features.as_table().and_then(|features| {
            features
                .iter()
                .map(|(name, values)| Some((name.as_str(), string_set(values)?)))
                .collect()
        }),
    };
    let sent_features = meta
        .features
        .iter()
        .map(|(name, values)| (name.as_str(), values.iter().map(String::as_str).collect()))
        .collect();
    if features != Some(sent_features) {
        return Some("features".into());
    }
    let Some(packaged) = packaged_deps(&manifest.rest, own_index) else {
        return Some("dependencies".into());
    };
    let mut sent = Deps::new();
    for dep in &meta.deps {
        let name = dep.explicit_name_in_toml.as_deref().unwrap_or(&dep.name);
        let target = dep.target.as_deref().map(target_key);
        insert(
            &mut sent,
            (dep.kind.as_str(), target, name),
            sent_dep(dep, own_index),
        );
    }
    packaged
        .keys()
        .chain(sent.keys())
        .find(|key| match (packaged.get(*key), sent.get(*key)) {
            (Some(Some(packaged)), Some(Some(sent))) => packaged != sent,
            _ => true,
        })
        .map(|(_, _, name)| format!("dependency `{name}`"))
}

/// The metadata's dependency kinds, each with the manifest tables that hold it.
const KINDS: [(&str, &[&str]); 3] = [
    ("normal", &["dependencies"]),
    ("build", &["build-dependencies", "build_dependencies"]),
    ("dev", &["dev-dependencies", "dev_dependencies"]),
];

#[derive(Debug, PartialEq, Eq)]
enum Registry<'a> {
    This,
    CratesIo,
    Other(&'a str),
}

/// What the index line says of a dependency.
#[derive(Debug, PartialEq, Eq)]
struct Dep<'a> {
    package: &'a str,
    req: VersionReq,
    features: BTreeSet<&'a str>,
    optional: bool,
    default_features: bool,
    registry: Registry<'a>,
}

/// Dependencies by kind, target and name as written in the manifest. `None` is one that cannot match: unreadable,
/// or given twice.
type Deps<'a> = BTreeMap<(&'a str, Option<String>, &'a str), Option<Dep<'a>>>;

fn insert<'a>(deps: &mut Deps<'a>, key: (&'a str, Option<String>, &'a str), dep: Option<Dep<'a>>) {
    match deps.entry(key) {
        Entry::Vacant(entry) => {
            entry.insert(dep);
        }
        Entry::Occupied(mut entry) => {
            entry.insert(None);
        }
    }
}

/// The manifest's dependencies, `manifest` without its `[package]`, or `None` when a dependency table is not a table.
fn packaged_deps<'a>(manifest: &'a toml::Table, own_index: &str) -> Option<Deps<'a>> {
    let mut tables = vec![(None, manifest)];
    if let Some(targets) = manifest.get("target") {
        for (target, table) in targets.as_table()? {
            tables.push((Some(target_key(target)), table.as_table()?));
        }
    }
    let mut deps = Deps::new();
    for (target, table) in tables {
        for (kind, sections) in KINDS {
            for section in sections.iter().filter_map(|section| table.get(*section)) {
                for (name, value) in section.as_table()? {
                    let dep = packaged_dep(name, value, own_index);
                    insert(&mut deps, (kind, target.clone(), name.as_str()), dep);
                }
            }
        }
    }
    Some(deps)
}

fn packaged_dep<'a>(name: &'a str, value: &'a toml::Value, own_index: &str) -> Option<Dep<'a>> {
    let table = match value {
        toml::Value::String(req) => {
            return Some(Dep {
                package: name,
                req: VersionReq::parse(req).ok()?,
                features: BTreeSet::new(),
                optional: false,
                default_features: true,
                registry: Registry::CratesIo,
            });
        }
        toml::Value::Table(table) => table,
        _ => return None,
    };
    let flag = |keys: &[&str], default: bool| match keys.iter().find_map(|key| table.get(*key)) {
        None => Some(default),
        Some(value) => value.as_bool(),
    };
    // Cargo packages a registry named in `registry` as its `registry-index`; a name left is one nothing resolves.
    if table.contains_key("registry") {
        return None;
    }
    Some(Dep {
        package: match table.get("package") {
            None => name,
            Some(package) => package.as_str()?,
        },
        req: match table.get("version") {
            None => VersionReq::STAR,
            Some(req) => VersionReq::parse(req.as_str()?).ok()?,
        },
        features: match table.get("features") {
            None => BTreeSet::new(),
            Some(features) => string_set(features)?,
        },
        optional: flag(&["optional"], false)?,
        default_features: flag(&["default-features", "default_features"], true)?,
        registry: match table.get("registry-index") {
            None => Registry::CratesIo,
            Some(index) => registry(index.as_str()?, own_index),
        },
    })
}

fn sent_dep<'a>(dep: &'a PublishDep, own_index: &str) -> Option<Dep<'a>> {
    Some(Dep {
        package: &dep.name,
        req: VersionReq::parse(&dep.version_req).ok()?,
        features: dep.features.iter().map(String::as_str).collect(),
        optional: dep.optional,
        default_features: dep.default_features,
        registry: match &dep.registry {
            None => Registry::This,
            Some(index) => registry(index, own_index),
        },
    })
}

fn registry<'a>(index: &'a str, own_index: &str) -> Registry<'a> {
    if index == own_index {
        Registry::This
    } else if is_crates_io(index) {
        Registry::CratesIo
    } else {
        Registry::Other(index)
    }
}

/// A target as Cargo writes it in the metadata, which respaces a `cfg(…)`: whitespace beside `(`, `)`, `,` or `=`
/// outside quotes means nothing, and is dropped; any other is part of a name, and kept.
fn target_key(target: &str) -> String {
    const SEPARATORS: [char; 4] = ['(', ')', ',', '='];
    let mut key = String::with_capacity(target.len());
    // The whitespace run outside quotes since the last character kept, decided on at the next one: one pass, as a
    // target is outside input of up to the manifest's or the request's size.
    let mut run = String::new();
    let mut quoted = false;
    for c in target.chars() {
        if !quoted && c.is_whitespace() {
            run.push(c);
            continue;
        }
        if !key.ends_with(SEPARATORS) && !SEPARATORS.contains(&c) {
            key.push_str(&run);
        }
        run.clear();
        if c == '"' {
            quoted = !quoted;
        }
        key.push(c);
    }
    if !key.ends_with(SEPARATORS) {
        key.push_str(&run);
    }
    key
}

fn string_set(value: &toml::Value) -> Option<BTreeSet<&str>> {
    value.as_array()?.iter().map(toml::Value::as_str).collect()
}

/// Builds a `.crate` of regular files for tests.
#[cfg(test)]
pub(crate) fn build(entries: &[(&str, &str)]) -> Vec<u8> {
    let entries: Vec<_> = entries
        .iter()
        .map(|&(path, content)| (path, tar::EntryType::Regular, content))
        .collect();
    build_with(&entries)
}

/// Builds a `.crate` for tests, as `cargo package` writes one (GNU headers, a long-name entry for a path past 100
/// bytes): each entry a path, its kind and its content, or for a link its target.
#[cfg(test)]
fn build_with(entries: &[(&str, tar::EntryType, &str)]) -> Vec<u8> {
    let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::default(),
    ));
    for &(path, kind, content) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(kind);
        header.set_mode(0o644);
        if kind.is_symlink() || kind.is_hard_link() {
            header.set_size(0);
            builder.append_link(&mut header, path, content).unwrap();
        } else {
            header.set_size(content.len() as u64);
            builder
                .append_data(&mut header, path, content.as_bytes())
                .unwrap();
        }
    }
    builder.into_inner().unwrap().finish().unwrap()
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    const MANIFEST: &str = "[package]\nname = \"story_engine\"\nversion = \"0.2.0\"\n";
    const OWN: &str = "sparse+https://acme.privatecrates.dev/index/";

    /// Publish metadata for `a 1.0.0` with no dependencies or features, `fields` replacing what they name.
    fn sent(fields: Value) -> PublishMetadata {
        let mut meta = json!({"name": "a", "vers": "1.0.0", "deps": [], "features": {}});
        meta.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        serde_json::from_value(meta).unwrap()
    }

    fn named(name: &str, version: &str) -> PublishMetadata {
        sent(json!({"name": name, "vers": version}))
    }

    /// A dependency on crates.io's `name ^1.0` as Cargo sends it, `fields` replacing what they name.
    fn dep(name: &str, fields: Value) -> Value {
        let mut dep = json!({
            "name": name, "version_req": "^1.0", "features": [], "optional": false, "default_features": true,
            "target": null, "kind": "normal", "registry": "https://github.com/rust-lang/crates.io-index",
        });
        dep.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        dep
    }

    #[test]
    fn accepts_a_matching_crate() {
        let bytes = build(&[
            ("story_engine-0.2.0/Cargo.toml", MANIFEST),
            ("story_engine-0.2.0/src/lib.rs", ""),
        ]);
        assert_eq!(check(&bytes, &named("story_engine", "0.2.0"), OWN), Ok(()));
        let mut more = named("story_engine", "0.2.0");
        more.deps = sent(json!({"deps": [dep("story", json!({}))]})).deps;
        assert_eq!(
            check(&bytes, &more, OWN),
            Err(CrateFileError::IndexMismatch {
                field: "dependency `story`".into()
            })
        );
    }

    #[test]
    fn index_mismatch_compares_meanings() {
        let story = || dep("story", json!({}));
        let differs = Some("dependency `story`");
        let rows = [
            (
                "identical",
                "rust-version = \"1.70\"\nlinks = \"z\"\n[dependencies]\nstory = \"^1.0\"\n[features]\ndefault = [\"fast\"]\nfast = []\n",
                sent(json!({
                    "deps": [story()], "features": {"default": ["fast"], "fast": []}, "links": "z", "rust_version": "1.70",
                })),
                None,
            ),
            (
                "a bare requirement is a caret one",
                "[dependencies]\nstory = \"1.0\"\n",
                sent(json!({"deps": [story()]})),
                None,
            ),
            (
                "features in another order",
                "[features]\nall = [\"b\", \"a\"]\na = []\nb = []\n",
                sent(json!({"features": {"a": [], "all": ["a", "b"], "b": []}})),
                None,
            ),
            (
                "renamed",
                "[dependencies]\nfoo = { package = \"bar\", version = \"1.0\" }\n",
                sent(json!({"deps": [dep("bar", json!({"explicit_name_in_toml": "foo"}))]})),
                None,
            ),
            (
                "a target, spaced otherwise",
                "[target.'cfg(target_os=\"linux\")'.build-dependencies]\nstory = \"1.0\"\n",
                sent(
                    json!({"deps": [dep("story", json!({"target": "cfg(target_os = \"linux\")", "kind": "build"}))]}),
                ),
                None,
            ),
            (
                "this registry",
                "[dependencies]\nstory = { version = \"1.0\", registry-index = \"sparse+https://acme.privatecrates.dev/index/\" }\n",
                sent(json!({"deps": [dep("story", json!({"registry": null}))]})),
                None,
            ),
            (
                "another registry",
                "[dependencies]\nstory = { version = \"1.0\", registry-index = \"sparse+https://other.example/index/\" }\n",
                sent(
                    json!({"deps": [dep("story", json!({"registry": "sparse+https://other.example/index/"}))]}),
                ),
                None,
            ),
            (
                "a dev-dependency's features and default features",
                "[dev-dependencies]\nstory = { version = \"1.0\", features = [\"b\", \"a\"], default_features = false }\n",
                sent(
                    json!({"deps": [dep("story", json!({"kind": "dev", "features": ["a", "b"], "default_features": false}))]}),
                ),
                None,
            ),
            (
                "the underscore spellings",
                "[dev_dependencies]\nstory = \"1.0\"\n[build_dependencies]\nplot = \"1.0\"\n",
                sent(
                    json!({"deps": [dep("story", json!({"kind": "dev"})), dep("plot", json!({"kind": "build"}))]}),
                ),
                None,
            ),
            (
                "given under both spellings",
                "[dev-dependencies]\nstory = \"1.0\"\n[dev_dependencies]\nstory = \"1.0\"\n",
                sent(json!({"deps": [dep("story", json!({"kind": "dev"}))]})),
                differs,
            ),
            (
                "a packaged dependency still naming its registry",
                "[dependencies]\nstory = { version = \"1.0\", registry = \"acme\" }\n",
                sent(json!({"deps": [story()]})),
                differs,
            ),
            (
                "a target with a space inside a name",
                "[target.'cfg(unix)'.dependencies]\nstory = \"1.0\"\n",
                sent(json!({"deps": [dep("story", json!({"target": "cfg(un ix)"}))]})),
                differs,
            ),
            (
                "a target with a long run of spaces, read in one pass",
                "[target.'cfg(unix)'.dependencies]\nstory = \"1.0\"\n",
                sent(
                    json!({"deps": [dep("story", json!({"target": format!("cfg({}unix)", " ".repeat(1 << 20))}))]}),
                ),
                None,
            ),
            (
                "crates.io by an index URL Cargo does not send",
                "[dependencies]\nstory = \"1.0\"\n",
                sent(
                    json!({"deps": [dep("story", json!({"registry": "sparse+https://index.crates.io"}))]}),
                ),
                differs,
            ),
            (
                "only in the metadata",
                "",
                sent(json!({"deps": [story()]})),
                differs,
            ),
            (
                "only in the manifest",
                "[dependencies]\nstory = \"1.0\"\n",
                sent(json!({})),
                differs,
            ),
            (
                "sent twice",
                "[dependencies]\nstory = \"1.0\"\n",
                sent(json!({"deps": [story(), story()]})),
                differs,
            ),
            (
                "another requirement",
                "[dependencies]\nstory = \"2.0\"\n",
                sent(json!({"deps": [story()]})),
                differs,
            ),
            (
                "another kind",
                "[build-dependencies]\nstory = \"1.0\"\n",
                sent(json!({"deps": [story()]})),
                differs,
            ),
            (
                "optional",
                "[dependencies]\nstory = { version = \"1.0\", optional = true }\n",
                sent(json!({"deps": [story()]})),
                differs,
            ),
            (
                "default features",
                "[dependencies]\nstory = { version = \"1.0\", default-features = false }\n",
                sent(json!({"deps": [story()]})),
                differs,
            ),
            (
                "a dependency's features",
                "[dependencies]\nstory = { version = \"1.0\", features = [\"fast\"] }\n",
                sent(json!({"deps": [story()]})),
                differs,
            ),
            (
                "another crate under the name",
                "[dependencies]\nstory = { package = \"tale\", version = \"1.0\" }\n",
                sent(json!({"deps": [story()]})),
                differs,
            ),
            (
                "crates.io sent as this registry",
                "[dependencies]\nstory = \"1.0\"\n",
                sent(json!({"deps": [dep("story", json!({"registry": null}))]})),
                differs,
            ),
            (
                "an extra feature",
                "[features]\nfast = []\n",
                sent(json!({"features": {"fast": [], "slow": []}})),
                Some("features"),
            ),
            (
                "a feature's values",
                "[features]\nfast = [\"story\"]\n",
                sent(json!({"features": {"fast": ["story/fast"]}})),
                Some("features"),
            ),
            (
                "links",
                "links = \"z\"\n",
                sent(json!({"links": "y"})),
                Some("links"),
            ),
            (
                "rust-version",
                "rust-version = \"1.70\"\n",
                sent(json!({})),
                Some("rust-version"),
            ),
        ];
        for (case, snippet, meta, expected) in rows {
            let manifest = Manifest::parse(&format!(
                "[package]\nname = \"a\"\nversion = \"1.0.0\"\n{snippet}"
            ))
            .unwrap();
            assert_eq!(
                index_mismatch(&manifest, &meta, OWN).as_deref(),
                expected,
                "{case}"
            );
        }
    }

    #[test]
    fn reads_description_and_keywords() {
        let bytes = build(&[(
            "story_engine-0.2.0/Cargo.toml",
            "[package]\nname = \"story_engine\"\nversion = \"0.2.0\"\ndescription = \"Stories\"\nkeywords = [\"narrative\", \"games\"]\n",
        )]);
        assert_eq!(
            metadata(&bytes, "story_engine", "0.2.0"),
            Ok(Metadata {
                description: Some("Stories".into()),
                keywords: vec!["narrative".into(), "games".into()],
            })
        );
        let bytes = build(&[("story_engine-0.2.0/Cargo.toml", MANIFEST)]);
        assert_eq!(
            metadata(&bytes, "story_engine", "0.2.0"),
            Ok(Metadata::default())
        );
    }

    #[test]
    fn rejects_a_mismatch() {
        let bytes = build(&[("story_engine-0.2.0/Cargo.toml", MANIFEST)]);
        assert!(matches!(
            check(&bytes, &named("story_engine", "0.3.0"), OWN),
            Err(CrateFileError::OutsidePrefix { .. })
        ));
        let bytes = build(&[(
            "story_engine-0.3.0/Cargo.toml",
            "[package]\nname = \"story_engine\"\nversion = \"0.2.0\"\n",
        )]);
        assert!(matches!(
            check(&bytes, &named("story_engine", "0.3.0"), OWN),
            Err(CrateFileError::Mismatch { .. })
        ));
    }

    #[test]
    fn rejects_paths_outside_the_crate_directory() {
        let bytes = build(&[
            ("story_engine-0.2.0/Cargo.toml", MANIFEST),
            ("other/evil.rs", ""),
        ]);
        assert!(matches!(
            check(&bytes, &named("story_engine", "0.2.0"), OWN),
            Err(CrateFileError::OutsidePrefix { .. })
        ));
        // A long name is the path checked, not the header's cut-off one.
        let long = format!("other/{}.rs", "a".repeat(150));
        let bytes = build(&[("story_engine-0.2.0/Cargo.toml", MANIFEST), (&long, "")]);
        assert_eq!(
            check(&bytes, &named("story_engine", "0.2.0"), OWN),
            Err(CrateFileError::OutsidePrefix {
                path: long,
                prefix: "story_engine-0.2.0/".into()
            })
        );
    }

    #[test]
    fn refuses_links_and_special_entries() {
        for (kind, name) in [
            (tar::EntryType::Symlink, "symlink"),
            (tar::EntryType::Link, "hard link"),
            (tar::EntryType::Fifo, "fifo"),
            (tar::EntryType::XHeader, "other"),
        ] {
            let bytes = build_with(&[
                (
                    "story_engine-0.2.0/Cargo.toml",
                    tar::EntryType::Regular,
                    MANIFEST,
                ),
                (
                    "story_engine-0.2.0/src/lib.rs",
                    kind,
                    "story_engine-0.2.0/Cargo.toml",
                ),
            ]);
            assert_eq!(
                check(&bytes, &named("story_engine", "0.2.0"), OWN),
                Err(CrateFileError::EntryKind {
                    path: "story_engine-0.2.0/src/lib.rs".into(),
                    kind: name.into(),
                }),
                "{name}"
            );
        }
    }

    #[test]
    fn accepts_directories_and_long_paths() {
        let long = format!("story_engine-0.2.0/src/{}.rs", "a".repeat(124));
        assert_eq!(long.len(), 150);
        let bytes = build_with(&[
            ("story_engine-0.2.0/src/", tar::EntryType::Directory, ""),
            (
                "story_engine-0.2.0/Cargo.toml",
                tar::EntryType::Regular,
                MANIFEST,
            ),
            (&long, tar::EntryType::Regular, ""),
        ]);
        assert_eq!(check(&bytes, &named("story_engine", "0.2.0"), OWN), Ok(()));
    }

    #[test]
    fn unpacked_bound_scales_with_the_upload() {
        const MIB: u64 = 1024 * 1024;
        for (upload, bound) in [
            (0, 16 * MIB),
            (100 * 1024, 16 * MIB),
            (1 << 20, 100 * MIB),
            (20 << 20, 512 * MIB),
        ] {
            assert_eq!(unpacked_bound(upload), bound, "{upload}");
        }
    }

    #[test]
    fn unpacks_to_at_most_its_bound() {
        // Each entry counts its size and 1024 bytes for its header and padding. The second file's path is past 100
        // bytes, so it comes after a long-name entry of the path and a NUL, which counts the same way.
        let long = format!("story_engine-0.2.0/src/{}.rs", "a".repeat(124));
        let bound = 64 * 1024;
        let fits = bound as usize - 3 * 1024 - MANIFEST.len() - (long.len() + 1);
        for (len, fits) in [(fits, true), (fits + 1, false)] {
            let bytes = build(&[
                ("story_engine-0.2.0/Cargo.toml", MANIFEST),
                (&long, &"\0".repeat(len)),
            ]);
            let result = read(&bytes, "story_engine", "0.2.0", bound).map(|_| ());
            match fits {
                true => assert_eq!(result, Ok(()), "{len}"),
                false => assert_eq!(result, Err(CrateFileError::TooLarge { bound }), "{len}"),
            }
        }
    }

    #[test]
    fn takes_a_long_name_up_to_its_cap() {
        let prefix = "story_engine-0.2.0/";
        for (len, fits) in [(MAX_LONG_NAME, true), (MAX_LONG_NAME + 1, false)] {
            let name = format!("{prefix}{}", "a".repeat(len as usize - prefix.len()));
            let bytes = build_with(&[
                (
                    "story_engine-0.2.0/Cargo.toml",
                    tar::EntryType::Regular,
                    MANIFEST,
                ),
                ("././@LongLink", tar::EntryType::GNULongName, &name),
                ("story_engine-0.2.0/x", tar::EntryType::Regular, ""),
            ]);
            let result = check(&bytes, &named("story_engine", "0.2.0"), OWN);
            match fits {
                true => assert_eq!(result, Ok(()), "{len}"),
                false => assert!(
                    matches!(result, Err(CrateFileError::Archive { .. })),
                    "{len}"
                ),
            }
        }
    }

    #[test]
    fn rejects_garbage_and_missing_manifests() {
        assert!(matches!(
            check(b"not gzip", &sent(json!({})), OWN),
            Err(CrateFileError::Archive { .. })
        ));
        let bytes = build(&[("a-1.0.0/src/lib.rs", "")]);
        assert!(matches!(
            check(&bytes, &sent(json!({})), OWN),
            Err(CrateFileError::NoManifest { .. })
        ));
    }
}

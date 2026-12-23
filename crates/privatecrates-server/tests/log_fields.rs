//! The server's log names organisations, users, repositories and crates only by their numeric GitHub ids, never by a
//! login, slug, crate name or `owner/repo` (docs/agents/worker.md). This reads the server's source and refuses a
//! `log::` call with a key-value field that carries such a name.

use std::path::{Path, PathBuf};

/// Keys that carry a name rather than an id.
const BANNED: &[&str] = &[
    "org",
    "slug",
    "tenant",
    "krate",
    "login",
    "by",
    "user",
    "actor",
    "repository",
    "publisher",
    "url",
];

#[test]
fn no_log_call_names_an_account_repository_or_crate() {
    let src = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/src"));
    let mut files = Vec::new();
    rust_files(src, &mut files);
    files.sort();
    assert!(!files.is_empty(), "no source files under {}", src.display());
    let mut found = Vec::new();
    for file in &files {
        let source = std::fs::read_to_string(file).expect("a readable source file");
        for (line, key) in banned_fields(&source) {
            found.push(format!("{}:{line}: `{key}`", file.display()));
        }
    }
    assert!(
        found.is_empty(),
        "these log fields name an organisation, user, repository or crate; log the numeric id instead \
         (`org_id`, `user_id`, `repository_id`, `actor_id`), or no field:\n{}",
        found.join("\n")
    );
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("a readable source directory") {
        let path = entry.expect("a directory entry").path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// The banned keys in `source`'s `log::<level>!(` calls, each with its 1-based line. A call's key-value fields are
/// the comma-separated parts before the `;` that ends them, or before the call's closing `)`.
fn banned_fields(source: &str) -> Vec<(usize, &str)> {
    let mut found = Vec::new();
    let mut rest = 0;
    while let Some(at) = source[rest..].find("log::") {
        let start = rest + at + "log::".len();
        rest = start;
        let level_len = source[start..]
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(source.len() - start);
        if level_len == 0 || !source[start + level_len..].starts_with("!(") {
            continue;
        }
        let args = start + level_len + 2;
        for (offset, part) in fields(&source[args..]) {
            let key = part.trim_start();
            let key_len = key
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(key.len());
            let (name, after) = key.split_at(key_len);
            let after = after.trim_start();
            let is_field = after.starts_with(":%")
                || after.starts_with(":?")
                || (after.starts_with('=') && !after.starts_with("=="));
            if is_field && BANNED.contains(&name) {
                let at = args + offset + (part.len() - key.len());
                found.push((source[..at].matches('\n').count() + 1, name));
            }
        }
    }
    found
}

/// The top-level comma-separated parts of a macro call's arguments, from just after its `(`, up to the first
/// top-level `;` or the closing `)`; each with its offset. String literals are skipped whole, so a message's text is
/// never read as a field.
fn fields(args: &str) -> Vec<(usize, &str)> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut part_start = 0;
    let mut chars = args.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '"' => {
                while let Some((_, s)) = chars.next() {
                    match s {
                        '\\' => {
                            chars.next();
                        }
                        '"' => break,
                        _ => {}
                    }
                }
            }
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' if depth > 0 => depth -= 1,
            ')' | ';' if depth == 0 => {
                parts.push((part_start, &args[part_start..i]));
                return parts;
            }
            ',' if depth == 0 => {
                parts.push((part_start, &args[part_start..i]));
                part_start = i + 1;
            }
            _ => {}
        }
    }
    parts.push((part_start, &args[part_start..]));
    parts
}

#[test]
fn banned_fields_flags_names_and_passes_ids() {
    let cases: &[(&str, &[(usize, &str)])] = &[
        (r#"log::warn!(org:% = x; "m");"#, &[(1, "org")]),
        (
            r#"log::warn!(tenant:% = t.slug, error:% = e; "m");"#,
            &[(1, "tenant")],
        ),
        (
            r#"log::info!(by:? = u, slug = s; "m");"#,
            &[(1, "by"), (1, "slug")],
        ),
        (r#"log::info!(org_id = x; "m");"#, &[]),
        (r#"log::warn!(user_id:? = y, actor_id = a; "m");"#, &[]),
        (r#"log::info!("a message naming org:% = x");"#, &[]),
        (
            r#"log::info!(via = f(a, b), url:% = u; "m");"#,
            &[(1, "url")],
        ),
        (r#"log::info!(n = 1; "m"); let org = 2;"#, &[]),
        (r#"if a == b { log::info!("m") }"#, &[]),
        (
            "let x = 1;\nlog::error!(\n    wait = w,\n    krate:% = name;\n    \"m\"\n);",
            &[(4, "krate")],
        ),
        (
            "log::info!(\"one\");\nlog::warn!(login:% = l; \"two\");",
            &[(2, "login")],
        ),
    ];
    for (source, expected) in cases {
        assert_eq!(banned_fields(source), *expected, "for {source:?}");
    }
}

//! The server's log names organisations, users, repositories and crates only by their numeric GitHub ids, never by a
//! login, slug, crate name or `owner/repo` (docs/agents/worker.md). This reads the server's source and refuses a
//! `log::` call that carries such a name: in a key-value field, a message's `{capture}` or a positional argument.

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

/// Keys that hold an error, which a log call writes as `error:% = LogChain(&e)`: each cause's Display once. An
/// error's Debug prints every field, a URL or a response body among them, where its Display is written to name
/// nothing; a bare `:% = e` drops the causes.
const ERROR_KEYS: &[&str] = &["error", "e"];

/// Variables that hold a name, refused as a message capture or positional argument beside [`BANNED`].
const NAME_VARIABLES: &[&str] = &["name", "full_name"];

fn holds_a_name(ident: &str) -> bool {
    BANNED.contains(&ident) || NAME_VARIABLES.contains(&ident)
}

#[test]
fn no_log_call_names_an_account_repository_or_crate() {
    let mut found = Vec::new();
    for (file, source) in &sources() {
        for (line, key) in banned_fields(source) {
            found.push(format!("{}:{line}: `{key}`", file.display()));
        }
    }
    assert!(
        found.is_empty(),
        "these log calls name an organisation, user, repository or crate in a field, a message capture or an \
         argument; log the numeric id instead (`org_id`, `user_id`, `repository_id`, `actor_id`), or nothing:\n{}",
        found.join("\n")
    );
}

#[test]
fn every_logged_error_goes_through_log_chain() {
    let found: Vec<String> = sources()
        .iter()
        .flat_map(|(file, source)| {
            unchained_errors(source)
                .into_iter()
                .map(move |(line, key)| format!("{}:{line}: `{key}`", file.display()))
        })
        .collect();
    assert!(
        found.is_empty(),
        "log errors with :% (Display), never :? (Debug), as `error:% = crate::log_chain::LogChain(&e)`, which \
         writes each cause:\n{}",
        found.join("\n")
    );
}

#[test]
fn no_error_repeats_its_source_in_its_display() {
    let found: Vec<String> = sources()
        .iter()
        .flat_map(|(file, source)| {
            displays_with_source(source)
                .into_iter()
                .map(move |line| format!("{}:{line}", file.display()))
        })
        .collect();
    assert!(
        found.is_empty(),
        "an `#[error(...)]` names `{{source}}`, which the log already writes after it through `LogChain`; leave \
         it out:\n{}",
        found.join("\n")
    );
}

/// Every source file of the server, sorted, with its text.
fn sources() -> Vec<(PathBuf, String)> {
    let src = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/src"));
    let mut files = Vec::new();
    rust_files(src, &mut files);
    files.sort();
    assert!(!files.is_empty(), "no source files under {}", src.display());
    files
        .into_iter()
        .map(|file| {
            let source = std::fs::read_to_string(&file).expect("a readable source file");
            (file, source)
        })
        .collect()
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

/// The names in `source`'s `log::<level>!(` calls, each with its 1-based line: a key-value field's key in
/// [`BANNED`], and a field's value, a message's `{capture}` or a positional argument (its last field, as `slug` in
/// `tenant.slug`) that [`holds_a_name`].
fn banned_fields(source: &str) -> Vec<(usize, &str)> {
    let line = |at: usize| line_of(source, at);
    let mut found = Vec::new();
    for (at, text) in log_arguments(source) {
        if text.starts_with('"') {
            for (capture, ident) in captures(text) {
                if holds_a_name(ident) {
                    found.push((line(at + capture), ident));
                }
            }
        } else if let Some((key, after)) = field(text) {
            if BANNED.contains(&key) {
                found.push((line(at), key));
            }
            let value = after.split_once('=').map_or("", |(_, value)| value.trim());
            if let Some(last) = positional(value)
                && holds_a_name(last)
            {
                found.push((line(at), last));
            }
        } else if let Some(last) = positional(text)
            && holds_a_name(last)
        {
            found.push((line(at), last));
        }
    }
    found
}

/// The key-value fields in `source`'s `log::<level>!(` calls whose key is in [`ERROR_KEYS`] and whose value is not
/// `:% = LogChain(..)` (by any path), each with its 1-based line.
fn unchained_errors(source: &str) -> Vec<(usize, &str)> {
    log_arguments(source)
        .into_iter()
        .filter_map(|(at, text)| {
            let (key, after) = field(text)?;
            let value = after.split_once('=').map_or("", |(_, value)| value.trim());
            let chained = after.starts_with(":%")
                && value
                    .split_once('(')
                    .is_some_and(|(path, _)| path == "LogChain" || path.ends_with("::LogChain"));
            (ERROR_KEYS.contains(&key) && !chained).then(|| (line_of(source, at), key))
        })
        .collect()
}

/// The 1-based lines of the `#[error(...)]` attributes in `source` that name `{source}`.
fn displays_with_source(source: &str) -> Vec<usize> {
    source
        .match_indices("#[error(")
        .filter(|&(at, _)| {
            let attribute = &source[at..];
            let end = attribute.find(")]").unwrap_or(attribute.len());
            attribute[..end].contains("{source")
        })
        .map(|(at, _)| line_of(source, at))
        .collect()
}

fn line_of(source: &str, at: usize) -> usize {
    source[..at].matches('\n').count() + 1
}

/// Each argument of each `log::<level>!(` call in `source`, trimmed, with its offset in `source`.
fn log_arguments(source: &str) -> Vec<(usize, &str)> {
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
        for (offset, part) in arguments(&source[args..]) {
            let at = args + offset + (part.len() - part.trim_start().len());
            found.push((at, part.trim()));
        }
    }
    found
}

/// A key-value field's key and what follows it (`:% = e`, `= e`), when `text` is one.
fn field(text: &str) -> Option<(&str, &str)> {
    if text.starts_with('"') {
        return None;
    }
    let key_len = text.find(|c: char| !is_ident(c)).unwrap_or(text.len());
    let (key, after) = text.split_at(key_len);
    let after = after.trim_start();
    let is_field = after.starts_with(":%")
        || after.starts_with(":?")
        || (after.starts_with('=') && !after.starts_with("=="));
    is_field.then_some((key, after))
}

fn is_ident(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// A positional argument's last field, when it is a plain path such as `krate`, `&name` or `tenant.slug`.
fn positional(text: &str) -> Option<&str> {
    let path = text.trim_start_matches('&').trim_start();
    let plain = !path.is_empty() && path.chars().all(|c| is_ident(c) || c == '.');
    plain.then(|| path.rsplit('.').next().unwrap_or(path))
}

/// The named captures in a string literal (`{name}`, `{name:?}`), each with its offset; `{{` and `{}` are not.
fn captures(literal: &str) -> Vec<(usize, &str)> {
    let mut found = Vec::new();
    let bytes = literal.as_bytes();
    let mut i = 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 1,
            b'"' => break,
            b'{' if bytes.get(i + 1) == Some(&b'{') => i += 1,
            b'{' => {
                let inner = &literal[i + 1..];
                let len = inner.find(|c: char| !is_ident(c)).unwrap_or(inner.len());
                let ident = &inner[..len];
                if ident.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
                    found.push((i + 1, ident));
                }
            }
            _ => {}
        }
        i += 1;
    }
    found
}

/// The top-level parts of a macro call's arguments, from just after its `(` to its closing `)`, split at `,` and at
/// the `;` that ends the key-value fields; each with its offset. String literals are kept whole.
fn arguments(args: &str) -> Vec<(usize, &str)> {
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
            ')' if depth == 0 => {
                parts.push((part_start, &args[part_start..i]));
                return parts;
            }
            ',' | ';' if depth == 0 => {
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
            &[(1, "tenant"), (1, "slug")],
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
        (r#"log::warn!("could not index {name}");"#, &[(1, "name")]),
        (
            r#"log::warn!(error:% = e; "failed for {login:?}");"#,
            &[(1, "login")],
        ),
        (r#"log::info!("published {}", krate);"#, &[(1, "krate")]),
        (r#"log::info!("set up {}", &tenant.slug);"#, &[(1, "slug")]),
        (r#"log::info!("{{name}} {} {0}", count);"#, &[]),
        (r#"log::warn!("{app} refused: {}", e.kind());"#, &[]),
        (r#"log::info!(target: "x", "m {}", n);"#, &[]),
        (r#"log::info!(what:% = krate; "m");"#, &[(1, "krate")]),
        (
            r#"log::warn!(owner:% = repo.owner.login; "m");"#,
            &[(1, "login")],
        ),
        (r#"log::info!(org_id = tenant.org_id; "m");"#, &[]),
        (
            "let x = 1;\nlog::error!(\n    wait = w,\n    krate:% = name;\n    \"m\"\n);",
            &[(4, "krate"), (4, "name")],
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

#[test]
fn unchained_errors_flags_debug_and_bare_display() {
    let cases: &[(&str, &[(usize, &str)])] = &[
        (r#"log::error!(error:? = self; "m");"#, &[(1, "error")]),
        (r#"log::warn!(n = 1, e:? = e; "m");"#, &[(1, "e")]),
        (r#"log::error!(error:% = e; "m");"#, &[(1, "error")]),
        (
            r#"log::error!(error:? = LogChain(&e); "m");"#,
            &[(1, "error")],
        ),
        (
            r#"log::error!(error:% = NotLogChain(&e); "m");"#,
            &[(1, "error")],
        ),
        (r#"log::error!(error:% = LogChain(&e); "m");"#, &[]),
        (
            r#"log::error!(code:? = code, error:% = crate::log_chain::LogChain(&self); "m");"#,
            &[],
        ),
        (r#"log::warn!("error:? = e");"#, &[]),
        (
            "log::info!(\"one\");\nlog::error!(\n    error:? = e;\n    \"m\"\n);",
            &[(3, "error")],
        ),
    ];
    for (source, expected) in cases {
        assert_eq!(unchained_errors(source), *expected, "for {source:?}");
    }
}

#[test]
fn displays_with_source_flags_a_repeated_source() {
    let cases: &[(&str, &[usize])] = &[
        (r#"#[error("request failed: {source}")]"#, &[1]),
        (r#"#[error("{source}")]"#, &[1]),
        ("#[derive(Debug)]\n#[error(\n    \"a {source:?}\"\n)]", &[2]),
        (
            r#"#[error("request failed")] Http { #[source] source: E }"#,
            &[],
        ),
        (r#"#[error("{reason}")]"#, &[]),
    ];
    for (source, expected) in cases {
        assert_eq!(displays_with_source(source), *expected, "for {source:?}");
    }
}

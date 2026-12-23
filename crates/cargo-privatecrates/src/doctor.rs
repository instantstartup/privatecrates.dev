//! `cargo privatecrates doctor`: checks that a crate repository can use and publish to its registries, and says
//! how to fix what is missing.

use std::{
    ffi::OsString,
    fmt,
    path::{Path, PathBuf},
};

use privatecrates_auth::{device, store::Store};
use privatecrates_common::{index, name::CrateName};
use reqwest::{StatusCode, blocking::Client};
use serde::Serialize;
use serde_json::Value;
use toml_edit::DocumentMut;

use crate::{
    cargo_config::{Registry, config_files, read_configs},
    init::{PROVIDER, publishes_to},
    project::{self, Package, Project},
    target::{self, Domain},
};

#[derive(Serialize)]
pub struct Report {
    pub checks: Vec<Check>,
    /// No check failed (warnings allowed).
    pub ok: bool,
}

#[derive(Serialize)]
pub struct Check {
    pub check: &'static str,
    /// The registry, package or file checked, where there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    pub status: Status,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

#[derive(Serialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Pass,
    Warn,
    Fail,
}

impl Check {
    fn new(check: &'static str, subject: Option<&str>, status: Status, detail: String) -> Self {
        Self {
            check,
            subject: subject.map(str::to_owned),
            status,
            detail,
            fix: None,
        }
    }

    fn fix(self, fix: impl Into<String>) -> Self {
        Self {
            fix: Some(fix.into()),
            ..self
        }
    }
}

pub struct Options<'a> {
    /// The registries to check; all those using the credential provider when empty.
    pub registries: &'a [String],
    /// Crates to look up, as a developer depending on them; the publishing checks are skipped when there are any.
    pub crates: &'a [String],
    /// For suggested commands.
    pub domain: &'a Domain,
    /// `PATH`, where the provider is looked for.
    pub path: Option<OsString>,
    /// Cargo's home directory, whose `config.toml` Cargo reads after the project's.
    pub cargo_home: Option<PathBuf>,
}

pub fn run(dir: &Path, options: &Options<'_>) -> Report {
    let mut checks = Vec::new();
    let project = match Project::load(dir, None) {
        Ok(project) => Some(project),
        Err(e) => {
            checks.push(
                Check::new("project", None, Status::Fail, e.to_string())
                    .fix("run this in a crate repository or workspace"),
            );
            None
        }
    };
    let root = project.as_ref().map_or(dir, |p| p.root.as_path());
    let init = |name: &str| {
        format!(
            "cargo privatecrates init --registry {name}{}",
            options.domain.flag()
        )
    };

    // Read where Cargo runs, so a configuration in a member's directory counts as it does for Cargo there.
    let (config, configured) = configuration(
        &config_files(dir, options.cargo_home.as_deref()),
        options.registries,
        &init,
    );
    checks.extend(config);
    let registries: Vec<&Registry> = configured.iter().collect();

    checks.push(provider(options.path.as_deref(), &registries));

    let remote = project::github_remote(root);
    let git_root = project::git_root(root).unwrap_or_else(|| root.to_owned());
    let packages: Vec<&Package> = publishable(project.as_ref()).collect();
    let mut published_to: Vec<&str> = Vec::new();
    for registry in &registries {
        let name = registry.name.as_str();
        // Its configuration's failure is reported already.
        let Some(base) = &registry.base else {
            continue;
        };
        let http = match target::http(base) {
            Ok(http) => http,
            Err(e) => {
                checks.push(Check::new(
                    "registry",
                    Some(name),
                    Status::Fail,
                    e.to_string(),
                ));
                continue;
            }
        };
        let answers = answers(&http, base, name);
        let reachable = answers.status == Status::Pass;
        checks.push(answers);
        let token = token(&http, base);
        if reachable {
            checks.push(access(&http, base, name, token.as_deref()));
        }
        if !options.crates.is_empty() {
            if reachable {
                for krate in options.crates {
                    checks.push(dependency(&http, base, name, token.as_deref(), krate));
                }
            }
            continue;
        }
        let Some(found) = publishing_checks(&git_root, &packages, name, &init(name)) else {
            checks.push(not_published_here(name, &init(name)));
            continue;
        };
        published_to.push(name);
        checks.extend(found);
        if let (true, Some(token)) = (reachable, &token) {
            for package in &packages {
                checks.push(published(&http, base, token, package, project.as_ref()));
            }
        }
    }
    checks.extend(project_checks(
        project.as_ref(),
        &packages,
        remote.as_deref(),
        &published_to,
        &init,
        &packaging,
    ));
    let ok = checks.iter().all(|c| c.status != Status::Fail);
    Report { checks, ok }
}

/// The checks of the project's own packages (`package.repository`, the lockfile, packaging). They apply only when
/// the project publishes somewhere: `published_to` lists the registries it publishes to, and the first names the
/// `init` a fix suggests. `packaging` checks that a package packages; it runs Cargo, so a test passes a stub.
fn project_checks(
    project: Option<&Project>,
    packages: &[&Package],
    remote: Option<&str>,
    published_to: &[&str],
    init: &dyn Fn(&str) -> String,
    packaging: &dyn Fn(&Path, &Package) -> Check,
) -> Vec<Check> {
    let (Some(registry), Some(project)) = (published_to.first(), project) else {
        return Vec::new();
    };
    let mut checks: Vec<Check> = packages
        .iter()
        .map(|p| repository(p, remote, &init(registry)))
        .collect();
    checks.extend(lockfile(&project.root, &project.packages));
    checks.extend(packages.iter().map(|p| packaging(&project.root, p)));
    checks
}

/// The registries to check (those named in `names`, or every one using the credential provider when none is), from
/// Cargo's configuration `files` in precedence order (as `config_files` lists them), and the checks of that
/// configuration.
fn configuration(
    files: &[PathBuf],
    names: &[String],
    init: &dyn Fn(&str) -> String,
) -> (Vec<Check>, Vec<Registry>) {
    let mut checks = Vec::new();
    let configured = match read_configs(files) {
        Ok(registries) => registries,
        Err(detail) => {
            checks.push(Check::new("config", None, Status::Fail, detail));
            Vec::new()
        }
    };
    let read = if files.is_empty() {
        "no Cargo config file found".to_owned()
    } else {
        let files: Vec<String> = files.iter().map(|f| f.display().to_string()).collect();
        format!("read: {}", files.join(", "))
    };
    for name in names {
        if !configured.iter().any(|r| &r.name == name) {
            checks.push(
                Check::new(
                    "config",
                    Some(name),
                    Status::Fail,
                    format!("no Cargo config file configures the registry {name} with {PROVIDER} ({read})"),
                )
                .fix(init(name)),
            );
        }
    }
    let registries: Vec<Registry> = configured
        .into_iter()
        .filter(|r| names.is_empty() || names.contains(&r.name))
        .collect();
    if registries.is_empty() && names.is_empty() {
        checks.push(
            Check::new(
                "config",
                None,
                Status::Fail,
                format!("no Cargo config file configures a registry with {PROVIDER} ({read})"),
            )
            .fix(init("<name>")),
        );
    }
    for registry in &registries {
        let name = registry.name.as_str();
        checks.push(match &registry.base {
            Some(base) => Check::new(
                "config",
                Some(name),
                Status::Pass,
                format!("{} uses {base}", registry.source.display()),
            ),
            None => Check::new(
                "config",
                Some(name),
                Status::Fail,
                "its index is not a sparse registry URL ending in /index/".into(),
            )
            .fix(format!("{} --force", init(name))),
        });
    }
    (checks, registries)
}

/// Whether Cargo can package the crate: a manifest mistake such as a `license-file` that does not exist otherwise
/// shows only when the publish runs. `--list --offline` collects the files without resolving dependencies, so it
/// needs no network and no sign-in.
fn packaging(root: &Path, package: &Package) -> Check {
    let name = Some(package.name.as_str());
    let output =
        std::process::Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
            .args([
                "package",
                "--list",
                "--allow-dirty",
                "--offline",
                "--quiet",
                "-p",
                &package.name,
            ])
            .current_dir(root)
            .output();
    match output {
        Ok(o) if o.status.success() => Check::new(
            "package",
            name,
            Status::Pass,
            format!("{} packages", package.name),
        ),
        Ok(o) => {
            let stderr = String::from_utf8_lossy(&o.stderr);
            let problem = stderr
                .lines()
                .find_map(|l| l.strip_prefix("error: "))
                .unwrap_or("cargo package failed")
                .to_owned();
            Check::new("package", name, Status::Fail, problem).fix(format!(
                "fix the manifest; cargo package --list -p {} shows it",
                package.name
            ))
        }
        Err(e) => Check::new(
            "package",
            name,
            Status::Warn,
            format!("could not run cargo package: {e}"),
        ),
    }
}

/// A committed `Cargo.lock` must list every crate of the workspace at its current version. Otherwise `cargo publish`
/// in CI updates it, finds the checkout dirty and refuses: the usual cause is bumping a version without committing
/// the lockfile. Read from the file, without resolving anything, so it needs no network and no sign-in.
pub fn lockfile(root: &Path, packages: &[Package]) -> Option<Check> {
    let text = std::fs::read_to_string(root.join("Cargo.lock")).ok()?;
    if !project::is_tracked(root, "Cargo.lock") {
        return None;
    }
    let lock: DocumentMut = text.parse().ok()?;
    let locked: Vec<(&str, &str)> = lock
        .get("package")
        .and_then(|p| p.as_array_of_tables())
        .map(|packages| {
            packages
                .iter()
                .filter_map(|p| Some((p.get("name")?.as_str()?, p.get("version")?.as_str()?)))
                .collect()
        })
        .unwrap_or_default();
    let stale: Vec<String> = packages
        .iter()
        .filter(|p| !locked.contains(&(p.name.as_str(), p.version.as_str())))
        .map(|p| format!("{} {}", p.name, p.version))
        .collect();
    Some(if !stale.is_empty() {
        Check::new(
            "lockfile",
            Some("Cargo.lock"),
            Status::Fail,
            format!(
                "Cargo.lock is committed but does not list {}: `cargo publish` in CI would update it and refuse the \
                 changed checkout",
                stale.join(", ")
            ),
        )
        .fix("cargo update --workspace, then commit Cargo.lock before pushing the tag")
    } else if project::is_modified(root, "Cargo.lock") {
        Check::new(
            "lockfile",
            Some("Cargo.lock"),
            Status::Warn,
            "Cargo.lock has changes that are not committed; CI publishes what is committed".into(),
        )
        .fix("commit Cargo.lock before pushing the tag")
    } else {
        Check::new(
            "lockfile",
            Some("Cargo.lock"),
            Status::Pass,
            "Cargo.lock lists every crate at its current version".into(),
        )
    })
}

/// The project's packages, except those with `publish = false`.
fn publishable(project: Option<&Project>) -> impl Iterator<Item = &Package> {
    project
        .into_iter()
        .flat_map(|p| &p.packages)
        .filter(|p| !p.publish.as_ref().is_some_and(Vec::is_empty))
}

/// Whether the project publishes to the registry `name`: a package lists it in `publish`, or a workflow of the
/// repository publishes there.
fn publishes_here(packages: &[&Package], name: &str, workflow_found: bool) -> bool {
    workflow_found
        || packages.iter().any(|p| {
            p.publish
                .as_ref()
                .is_some_and(|list| list.iter().any(|r| r == name))
        })
}

/// The checks of publishing to the registry `name` from the repository at `git_root`: its workflow, and each
/// package's `publish`. `None` when nothing here publishes there, so that none of them applies.
fn publishing_checks(
    git_root: &Path,
    packages: &[&Package],
    name: &str,
    init: &str,
) -> Option<Vec<Check>> {
    let workflow = workflow(git_root, name);
    if !publishes_here(packages, name, workflow.is_some()) {
        return None;
    }
    let workflow = workflow.unwrap_or_else(|| {
        Check::new(
            "workflow",
            Some(name),
            Status::Fail,
            format!(
                "no workflow in {} runs `cargo publish --registry {name}`",
                git_root.join(".github/workflows").display()
            ),
        )
        .fix(init)
    });
    Some(
        std::iter::once(workflow)
            .chain(packages.iter().map(|p| publish_restricted(p, name)))
            .collect(),
    )
}

/// Says why the publishing checks of the registry `name` were skipped, and how to start publishing there.
fn not_published_here(name: &str, init: &str) -> Check {
    Check::new(
        "publishing",
        Some(name),
        Status::Pass,
        format!(
            "nothing here publishes to {name} (no package lists it in `publish`, and no workflow runs `cargo publish \
             --registry {name}`), so the publishing checks are skipped. To publish a crate there, run: {init}"
        ),
    )
}

/// The credential provider is installed: on `PATH`, or where the configuration names it.
pub fn provider(path: Option<&std::ffi::OsStr>, registries: &[&Registry]) -> Check {
    let file = format!("{PROVIDER}{}", std::env::consts::EXE_SUFFIX);
    let found = match registries.iter().find_map(|r| r.provider_path.as_ref()) {
        Some(configured) => configured.is_file().then(|| configured.clone()),
        None => path
            .into_iter()
            .flat_map(std::env::split_paths)
            .map(|dir| dir.join(&file))
            .find(|p| p.is_file()),
    };
    match found {
        Some(at) => Check::new(
            "provider",
            None,
            Status::Pass,
            format!("{PROVIDER} is installed at {}", at.display()),
        ),
        None => Check::new(
            "provider",
            None,
            Status::Fail,
            format!("{PROVIDER} is not installed (not found on PATH)"),
        )
        .fix(format!(
            "cargo binstall {PROVIDER}, or cargo install {PROVIDER} --locked"
        )),
    }
}

/// The registry is there and wants a token.
fn answers(http: &Client, base: &str, name: &str) -> Check {
    let url = format!("{base}/index/config.json");
    match http.get(&url).send() {
        Ok(r) if r.status() == StatusCode::UNAUTHORIZED => Check::new(
            "registry",
            Some(name),
            Status::Pass,
            format!("{base} answers, and requires a token"),
        ),
        Ok(r) => Check::new(
            "registry",
            Some(name),
            Status::Fail,
            format!("{url} answered {} without a token, not 401", r.status()),
        )
        .fix("check the registry name and URL in .cargo/config.toml"),
        Err(e) => Check::new(
            "registry",
            Some(name),
            Status::Fail,
            format!("could not reach {base}: {e}"),
        ),
    }
}

/// The stored token for the registry, or for its deployment (the same reader App signs in to both).
fn token(http: &Client, base: &str) -> Option<String> {
    let store = Store::open().ok()?;
    let apex = Domain::of_registry(base).map(|d| d.apex());
    [Some(base.to_owned()), apex]
        .into_iter()
        .flatten()
        .find_map(|key| device::current(http, &key, &store).ok().flatten())
        .map(|stored| stored.access_token)
}

/// The signed-in user can read the registry.
fn access(http: &Client, base: &str, name: &str, token: Option<&str>) -> Check {
    let Some(token) = token else {
        return Check::new(
            "access",
            Some(name),
            Status::Warn,
            "not signed in, so access was not checked".into(),
        )
        .fix(format!("cargo login --registry {name}"));
    };
    let url = format!("{base}/index/config.json");
    match http.get(&url).header("Authorization", token).send() {
        Ok(r) if r.status().is_success() => Check::new(
            "access",
            Some(name),
            Status::Pass,
            "you can read the registry".into(),
        ),
        Ok(r) => {
            let status = r.status();
            let detail = r
                .json::<Value>()
                .ok()
                .and_then(|v| v["errors"][0]["detail"].as_str().map(str::to_owned))
                .unwrap_or_default();
            Check::new(
                "access",
                Some(name),
                Status::Fail,
                format!("{url} answered {status}: {detail}"),
            )
            .fix(format!(
                "sign in again with cargo login --registry {name}, as a member of the organisation"
            ))
        }
        Err(e) => Check::new(
            "access",
            Some(name),
            Status::Fail,
            format!("could not reach {base}: {e}"),
        ),
    }
}

/// A workflow that publishes to the registry, and whether it may request OIDC tokens. `None` when there is none.
pub fn workflow(git_root: &Path, name: &str) -> Option<Check> {
    let dir = git_root.join(".github/workflows");
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "yml" || e == "yaml"))
        .collect();
    files.sort();
    let (path, text) = files.into_iter().find_map(|path| {
        let text = std::fs::read_to_string(&path).ok()?;
        publishes_to(&text, name).then_some((path, text))
    })?;
    let file = path.file_name().map(|f| f.to_string_lossy().into_owned());
    Some(if has_id_token_write(&text) {
        Check::new(
            "workflow",
            file.as_deref(),
            Status::Pass,
            format!(
                "{} publishes to {name} with `id-token: write`",
                path.display()
            ),
        )
    } else {
        Check::new(
            "workflow",
            file.as_deref(),
            Status::Fail,
            format!(
                "{} publishes to {name} but cannot request an OIDC token",
                path.display()
            ),
        )
        .fix("add `permissions: id-token: write` (and `contents: read`) to the workflow or its publish job")
    })
}

/// Whether a workflow grants `id-token: write`.
pub fn has_id_token_write(workflow: &str) -> bool {
    workflow.lines().any(|line| {
        let line = line.split('#').next().unwrap_or_default();
        let compact: String = line.chars().filter(|c| !c.is_whitespace()).collect();
        compact == "id-token:write"
            || compact.contains("id-token:write,")
            || compact.ends_with("id-token:write}")
    })
}

/// `package.repository` names the repository of the `origin` remote.
fn repository(package: &Package, remote: Option<&str>, init: &str) -> Check {
    let name = Some(package.name.as_str());
    match (&package.repository, remote) {
        (None, _) => Check::new(
            "repository",
            name,
            Status::Fail,
            "package.repository is missing; the registry needs it to know the crate's owning repository".into(),
        )
        .fix(init),
        (Some(repository), None) => Check::new(
            "repository",
            name,
            Status::Warn,
            format!("package.repository is {repository}, but the `origin` remote is not a GitHub repository"),
        ),
        (Some(repository), Some(remote)) if project::repository_matches(repository, remote) => {
            Check::new(
                "repository",
                name,
                Status::Pass,
                format!("package.repository is {repository}"),
            )
        }
        (Some(repository), Some(remote)) => Check::new(
            "repository",
            name,
            Status::Fail,
            format!("package.repository is {repository}, but the `origin` remote is {remote}"),
        )
        .fix(format!("set package.repository to {remote}")),
    }
}

/// The package can only be published to the registry, never to crates.io by accident.
fn publish_restricted(package: &Package, registry: &str) -> Check {
    let name = Some(package.name.as_str());
    match &package.publish {
        Some(list) if list.iter().any(|r| r == registry) => {
            Check::new("publish", name, Status::Pass, format!("publish = {list:?}"))
        }
        _ => Check::new(
            "publish",
            name,
            Status::Warn,
            format!("{} may also be published to crates.io", package.name),
        )
        .fix(format!("add publish = [\"{registry}\"] to its [package]")),
    }
}

/// The package's current version is in the registry's index.
fn published(
    http: &Client,
    base: &str,
    token: &str,
    package: &Package,
    project: Option<&Project>,
) -> Check {
    let name = Some(package.name.as_str());
    let url = format!("{base}/index/{}", index::path(&package.name));
    let found = http
        .get(&url)
        .header("Authorization", token)
        .send()
        .ok()
        .filter(|r| r.status().is_success())
        .and_then(|r| r.text().ok())
        .and_then(|text| index::IndexFile::parse(&text).ok())
        .is_some_and(|file| file.contains_version(&package.version));
    if found {
        Check::new(
            "index",
            name,
            Status::Pass,
            format!("{} {} is published", package.name, package.version),
        )
    } else {
        Check::new(
            "index",
            name,
            Status::Warn,
            format!("{} {} is not published yet", package.name, package.version),
        )
        .fix(match project {
            Some(project) => tag_to_push(project, package, |tag| {
                project::tag_exists(&project.root, tag)
            }),
            None => format!(
                "push a tag: git tag v{0} && git push origin v{0}",
                package.version
            ),
        })
    }
}

/// The tag that publishes a crate, from those not taken yet (SPEC §6.4): `v<version>` publishes a single crate or,
/// in a workspace whose crates share the version, all of them in dependency order; `<crate>-v<version>` publishes one
/// crate of a workspace.
fn tag_to_push(project: &Project, package: &Package, exists: impl Fn(&str) -> bool) -> String {
    let push = |tag: &str| {
        format!("merge the workflow, then push a tag: git tag {tag} && git push origin {tag}")
    };
    let version = &package.version;
    let whole = format!("v{version}");
    let shared = publishable(Some(project)).all(|p| &p.version == version);
    if (!project.workspace || shared) && !exists(&whole) {
        return push(&whole);
    }
    let one = format!("{}-v{version}", package.name);
    if project.workspace && !exists(&one) {
        let order = if publishable(Some(project)).count() > 1 {
            " (publish crates others depend on first, and wait for each run)"
        } else {
            ""
        };
        return format!("{}{order}", push(&one));
    }
    format!(
        "the tag {} already exists, on an earlier commit: bump the version in Cargo.toml (and commit Cargo.lock), \
         then push the tag for the new version",
        if project.workspace { one } else { whole }
    )
}

/// A crate a developer depends on: whether they can see it, and if not, the possible reasons. The registry answers
/// 404 both for a crate that does not exist and for one in a repository the user cannot read, so the report cannot
/// tell them apart either.
fn dependency(
    http: &Client,
    base: &str,
    registry: &str,
    token: Option<&str>,
    krate: &str,
) -> Check {
    let subject = Some(krate);
    if let Err(e) = CrateName::parse(krate) {
        return Check::new("crate", subject, Status::Fail, e.to_string());
    }
    let Some(token) = token else {
        return Check::new(
            "crate",
            subject,
            Status::Warn,
            "not signed in, so the crate was not looked up".into(),
        )
        .fix(format!("cargo login --registry {registry}"));
    };
    // Cargo looks a name up with `-` and `_` swapped too.
    let swapped: String = krate
        .chars()
        .map(|c| match c {
            '-' => '_',
            '_' => '-',
            c => c,
        })
        .collect();
    for name in [krate, swapped.as_str()] {
        let url = format!("{base}/index/{}", index::path(name));
        let response = match http.get(&url).header("Authorization", token).send() {
            Ok(response) => response,
            Err(e) => {
                return Check::new(
                    "crate",
                    subject,
                    Status::Fail,
                    format!("could not reach {base}: {e}"),
                );
            }
        };
        match response.status() {
            StatusCode::NOT_FOUND => continue,
            status if status.is_success() => {
                let versions = response
                    .text()
                    .ok()
                    .and_then(|text| index::IndexFile::parse(&text).ok())
                    .map(|file| file.versions().map(str::to_owned).collect::<Vec<_>>())
                    .unwrap_or_default();
                let latest = versions
                    .last()
                    .map_or(String::new(), |v| format!(", latest {v}"));
                return Check::new(
                    "crate",
                    subject,
                    Status::Pass,
                    format!("you can use {name} ({} versions{latest})", versions.len()),
                );
            }
            status => {
                return Check::new(
                    "crate",
                    subject,
                    Status::Fail,
                    format!("{url} answered {status}"),
                )
                .fix(format!("cargo login --registry {registry}"));
            }
        }
    }
    Check::new(
        "crate",
        subject,
        Status::Fail,
        format!(
            "{krate} was not found in {registry}: either no such crate has been published, or you cannot read the \
             GitHub repository it is published from (the registry does not say which, so private names stay private)"
        ),
    )
    .fix(format!(
        "check the name with whoever publishes it, and ask them for read access to its repository on GitHub; \
         see {base}/login#troubleshooting"
    ))
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for check in &self.checks {
            let status = match check.status {
                Status::Pass => "pass",
                Status::Warn => "warn",
                Status::Fail => "FAIL",
            };
            let subject = check
                .subject
                .as_ref()
                .map(|s| format!(" ({s})"))
                .unwrap_or_default();
            writeln!(f, "[{status}] {}{subject}: {}", check.check, check.detail)?;
            if let Some(fix) = &check.fix {
                writeln!(f, "       fix: {fix}")?;
            }
        }
        let count = |s| self.checks.iter().filter(|c| c.status == s).count();
        write!(
            f,
            "\n{} passed, {} warnings, {} failed",
            count(Status::Pass),
            count(Status::Warn),
            count(Status::Fail)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(name: &str, version: &str) -> Package {
        Package {
            name: name.into(),
            version: version.into(),
            manifest_path: PathBuf::from(format!("{name}/Cargo.toml")),
            repository: None,
            publish: None,
        }
    }

    #[test]
    fn the_suggested_tag_is_one_not_taken() {
        let single = Project {
            root: PathBuf::from("."),
            workspace: false,
            packages: vec![member("engine", "0.3.0")],
        };
        let workspace = Project {
            root: PathBuf::from("."),
            workspace: true,
            packages: vec![member("engine", "0.3.0"), member("pack", "0.3.0")],
        };
        let engine = &workspace.packages[0];
        let none = |_: &str| false;
        assert!(
            tag_to_push(&single, &single.packages[0], none)
                .ends_with("git tag v0.3.0 && git push origin v0.3.0")
        );
        // A workspace sharing one version: one tag publishes every crate.
        assert!(
            tag_to_push(&workspace, engine, none)
                .ends_with("git tag v0.3.0 && git push origin v0.3.0")
        );
        // v0.3.0 is left from git dependencies: the crate's own tag, in dependency order.
        let fix = tag_to_push(&workspace, engine, |t| t == "v0.3.0");
        assert!(
            fix.contains("git tag engine-v0.3.0 && git push origin engine-v0.3.0"),
            "{fix}"
        );
        assert!(
            fix.contains("dependency") || fix.contains("depend on first"),
            "{fix}"
        );
        // Both taken, or a single crate's tag taken: a new version.
        let fix = tag_to_push(&workspace, engine, |_| true);
        assert!(
            fix.starts_with("the tag engine-v0.3.0 already exists"),
            "{fix}"
        );
        let fix = tag_to_push(&single, &single.packages[0], |_| true);
        assert!(fix.starts_with("the tag v0.3.0 already exists"), "{fix}");
        // Versions differ: per-crate tags.
        let mixed = Project {
            packages: vec![member("engine", "0.3.0"), member("pack", "0.4.0")],
            ..workspace
        };
        assert!(tag_to_push(&mixed, &mixed.packages[1], none).contains("git tag pack-v0.4.0"));
    }

    #[test]
    fn a_committed_lockfile_must_list_the_current_versions() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .current_dir(root)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        let lock = |version: &str| {
            std::fs::write(
                root.join("Cargo.lock"),
                format!("version = 4\n\n[[package]]\nname = \"hello\"\nversion = \"{version}\"\n"),
            )
            .unwrap();
        };
        let package = |version: &str| Package {
            name: "hello".into(),
            version: version.into(),
            manifest_path: root.join("Cargo.toml"),
            repository: None,
            publish: None,
        };
        git(&["init", "-q"]);
        lock("0.1.0");
        // Not committed: nothing to say (CI generates its own).
        assert!(lockfile(root, &[package("0.1.0")]).is_none());
        git(&["add", "Cargo.lock"]);
        git(&["commit", "-qm", "lock"]);

        assert_eq!(
            lockfile(root, &[package("0.1.0")]).unwrap().status,
            Status::Pass
        );
        // The version bumped without the lockfile.
        let stale = lockfile(root, &[package("0.1.1")]).unwrap();
        assert_eq!(stale.status, Status::Fail);
        assert!(stale.detail.contains("hello 0.1.1"), "{}", stale.detail);
        // Updated, but not committed.
        lock("0.1.1");
        assert_eq!(
            lockfile(root, &[package("0.1.1")]).unwrap().status,
            Status::Warn
        );
    }

    #[test]
    fn the_users_cargo_config_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join("config.toml"),
            "[registries.acme]\nindex = \"sparse+https://acme.privatecrates.dev/index/\"\n\
             credential-provider = [\"cargo-credential-privatecrates\"]\n",
        )
        .unwrap();
        let init = |name: &str| format!("init {name}");
        // The files config_files lists for the project, without the real directories above the temporary one.
        let files = config_files(&project, Some(&home));
        let files: Vec<PathBuf> = files
            .into_iter()
            .filter(|f| f.starts_with(dir.path()))
            .collect();
        assert_eq!(files, [home.join("config.toml")]);
        let (checks, registries) = configuration(&files, &[], &init);
        assert!(checks.iter().all(|c| c.status != Status::Fail));
        let pass = checks.iter().find(|c| c.check == "config").unwrap();
        assert_eq!(pass.status, Status::Pass);
        let file = home.join("config.toml").display().to_string();
        assert!(pass.detail.starts_with(&file), "{}", pass.detail);
        assert_eq!(registries.len(), 1);

        // Named but configured nowhere: the message lists the files read.
        let (checks, registries) = configuration(&files, &["globex".into()], &init);
        assert!(registries.is_empty());
        let fail = &checks[0];
        assert_eq!(fail.status, Status::Fail);
        assert!(fail.detail.contains(&file), "{}", fail.detail);

        // No file at all.
        let (checks, _) = configuration(&[], &[], &init);
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].status, Status::Fail);
        assert!(
            checks[0].detail.contains("no Cargo config file found"),
            "{}",
            checks[0].detail
        );
    }

    #[test]
    fn looks_for_the_provider_on_path() {
        let bin = tempfile::tempdir().unwrap();
        let empty = tempfile::tempdir().unwrap();
        let path = std::env::join_paths([empty.path(), bin.path()]).unwrap();
        assert_eq!(provider(Some(&path), &[]).status, Status::Fail);
        let exe = bin
            .path()
            .join(format!("{PROVIDER}{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&exe, "").unwrap();
        let check = provider(Some(&path), &[]);
        assert_eq!(check.status, Status::Pass, "{}", check.detail);
        assert_eq!(provider(None, &[]).status, Status::Fail);

        // A provider configured by path is looked for there, not on PATH.
        let configured = Registry {
            name: "acme".into(),
            base: None,
            provider_path: Some(empty.path().join(PROVIDER)),
            source: PathBuf::from(".cargo/config.toml"),
        };
        assert_eq!(provider(Some(&path), &[&configured]).status, Status::Fail);
        let configured = Registry {
            provider_path: Some(exe),
            ..configured
        };
        assert_eq!(provider(None, &[&configured]).status, Status::Pass);
    }

    #[test]
    fn checks_the_publish_workflow() {
        let root = tempfile::tempdir().unwrap();
        assert!(workflow(root.path(), "acme").is_none());
        let dir = root.path().join(".github/workflows");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("ci.yml"),
            "jobs:\n  build:\n    steps:\n      - run: cargo build\n",
        )
        .unwrap();
        assert!(workflow(root.path(), "acme").is_none());

        std::fs::write(
            dir.join("release.yaml"),
            "permissions:\n  contents: read\njobs:\n  p:\n    steps:\n      - run: cargo publish --registry acme\n",
        )
        .unwrap();
        let check = workflow(root.path(), "acme").unwrap();
        assert_eq!(check.status, Status::Fail);
        assert_eq!(check.subject.as_deref(), Some("release.yaml"));
        assert!(check.fix.unwrap().contains("id-token: write"));

        std::fs::write(
            dir.join("release.yaml"),
            crate::init::workflow("acme", false, None),
        )
        .unwrap();
        assert_eq!(workflow(root.path(), "acme").unwrap().status, Status::Pass);
        assert!(workflow(root.path(), "globex").is_none());
    }

    #[test]
    fn recognises_id_token_write() {
        assert!(has_id_token_write(
            "permissions:\n  id-token: write   # OIDC\n"
        ));
        assert!(has_id_token_write(
            "permissions: { id-token: write, contents: read }\n"
        ));
        assert!(has_id_token_write(
            "permissions: {contents: read, id-token: write}\n"
        ));
        assert!(!has_id_token_write("permissions:\n  id-token: read\n"));
        assert!(!has_id_token_write("# id-token: write\npermissions: {}\n"));
    }

    fn package(repository: Option<&str>, publish: Option<&[&str]>) -> Package {
        Package {
            name: "story_engine".into(),
            version: "0.1.0".into(),
            manifest_path: PathBuf::from("Cargo.toml"),
            repository: repository.map(str::to_owned),
            publish: publish.map(|p| p.iter().map(|r| (*r).to_owned()).collect()),
        }
    }

    #[test]
    fn checks_the_repository_against_the_remote() {
        let remote = Some("https://github.com/acme/story-engine");
        let status = |repository, remote| repository_status(package(repository, None), remote);
        assert_eq!(
            status(Some("https://github.com/acme/story-engine"), remote),
            Status::Pass
        );
        assert_eq!(
            status(Some("https://github.com/acme/other"), remote),
            Status::Fail
        );
        assert_eq!(status(None, remote), Status::Fail);
        assert_eq!(
            status(Some("https://github.com/acme/story-engine"), None),
            Status::Warn
        );
    }

    fn repository_status(package: Package, remote: Option<&str>) -> Status {
        repository(&package, remote, "cargo privatecrates init --registry acme").status
    }

    /// A repository with the given workflows, for the publishing checks.
    fn repository_with(workflows: &[(&str, &str)]) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join(".github/workflows");
        std::fs::create_dir_all(&dir).unwrap();
        for (file, text) in workflows {
            std::fs::write(dir.join(file), text).unwrap();
        }
        root
    }

    const INIT: &str = "cargo privatecrates init --registry acme";

    #[test]
    fn a_consumer_project_has_no_publishing_failure() {
        let root = repository_with(&[]);
        let consumer = package(None, None);
        assert!(publishing_checks(root.path(), &[&consumer], "acme", INIT).is_none());
        // Publishing elsewhere is not publishing here.
        let elsewhere = package(None, Some(&["globex"]));
        assert!(publishing_checks(root.path(), &[&elsewhere], "acme", INIT).is_none());
        let skipped = not_published_here("acme", INIT);
        assert_eq!(skipped.check, "publishing");
        assert_eq!(skipped.status, Status::Pass);
        assert!(skipped.detail.ends_with(INIT), "{}", skipped.detail);
    }

    #[test]
    fn the_package_checks_run_only_for_a_project_that_publishes() {
        let root = tempfile::tempdir().unwrap();
        let project = Project {
            root: root.path().to_owned(),
            workspace: false,
            packages: vec![package(None, None)],
        };
        let packages: Vec<&Package> = project.packages.iter().collect();
        let init = |name: &str| format!("init {name}");
        let remote = Some("https://github.com/acme/story-engine");
        let packaging = |_: &Path, p: &Package| {
            Check::new(
                "package",
                Some(p.name.as_str()),
                Status::Pass,
                "stub".into(),
            )
        };
        let checks = |published_to: &[&str]| {
            project_checks(
                Some(&project),
                &packages,
                remote,
                published_to,
                &init,
                &packaging,
            )
        };
        // A consumer: no package's `repository`, lockfile or packaging is checked.
        assert!(checks(&[]).is_empty());
        let checks = checks(&["acme"]);
        let repository = checks.iter().find(|c| c.check == "repository").unwrap();
        assert_eq!(repository.fix.as_deref(), Some("init acme"));
        let package = checks.iter().find(|c| c.check == "package").unwrap();
        assert_eq!(package.detail, "stub");
    }

    #[test]
    fn a_package_listing_the_registry_still_needs_a_workflow() {
        let root = repository_with(&[]);
        let publisher = package(None, Some(&["acme"]));
        let checks = publishing_checks(root.path(), &[&publisher], "acme", INIT).unwrap();
        let workflow = checks.iter().find(|c| c.check == "workflow").unwrap();
        assert_eq!(workflow.status, Status::Fail);
        assert_eq!(workflow.fix.as_deref(), Some(INIT));
        assert!(
            checks
                .iter()
                .any(|c| c.check == "publish" && c.status == Status::Pass)
        );
    }

    #[test]
    fn a_workflow_without_id_token_write_still_fails() {
        let root = repository_with(&[(
            "release.yml",
            "jobs:\n  p:\n    steps:\n      - run: cargo publish --registry acme\n",
        )]);
        // No package lists the registry: the workflow alone makes this a publisher.
        let unrestricted = package(None, None);
        let checks = publishing_checks(root.path(), &[&unrestricted], "acme", INIT).unwrap();
        let status = |check| checks.iter().find(|c| c.check == check).unwrap().status;
        assert_eq!(status("workflow"), Status::Fail);
        assert_eq!(status("publish"), Status::Warn);
    }

    #[test]
    fn checks_publishing_is_restricted() {
        assert_eq!(
            publish_restricted(&package(None, Some(&["acme"])), "acme").status,
            Status::Pass
        );
        assert_eq!(
            publish_restricted(&package(None, None), "acme").status,
            Status::Warn
        );
        assert_eq!(
            publish_restricted(&package(None, Some(&["crates-io"])), "acme").status,
            Status::Warn
        );
    }
}

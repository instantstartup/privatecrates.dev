//! Publishing (SPEC §3.4, §4.4): validation, authorisation, and the write order that keeps the index from ever
//! pointing at a missing or mutable file.

use std::sync::Arc;

use axum::Json;
use bytes::Bytes;
use privatecrates_common::{
    audience,
    index::{IndexFile, IndexLine, PublishMetadata},
    is_crates_io,
    name::CrateName,
    sha256_hex, trigger,
};
use time::OffsetDateTime;

use crate::{
    AppState,
    auth::{Caller, Resolver},
    billing::Standing,
    crates_io::{CratesIoError, Priority},
    error::ApiError,
    github::{AppKind, FileWrite, GitHubError, Release},
    index_trust,
    oidc::{ActionsClaims, OidcError},
    publish_gate::Identified,
    tenant::{Owner, Tenant, fold_crate_name, index_path, owner_path},
};
use privatecrates_common::{
    settings::NameClash,
    storage::{BotStanding, bot_standing, crate_asset_name, provenance_asset_name, release_tag},
};
use privatecrates_crate_file as crate_file;

const INDEX_RETRIES: usize = 5;
/// How long a first publish waits for crates.io to say whether its name is taken there.
const PUBLISH_LOOKUP_WAIT: std::time::Duration = std::time::Duration::from_secs(20);

pub struct Upload {
    pub meta: PublishMetadata,
    pub crate_bytes: Bytes,
}

/// Parses Cargo's publish body: a u32 LE length, the JSON metadata, a u32 LE length, the `.crate` bytes.
pub fn parse_body(body: &Bytes, max_crate_bytes: usize) -> Result<Upload, ApiError> {
    let truncated = || ApiError::BodyTruncated;
    let read_len = |at: usize| -> Result<usize, ApiError> {
        let bytes: [u8; 4] = body
            .get(at..at + 4)
            .ok_or_else(truncated)?
            .try_into()
            .expect("slice of length 4");
        Ok(u32::from_le_bytes(bytes) as usize)
    };
    let json_len = read_len(0)?;
    let json_end = 4usize.checked_add(json_len).ok_or_else(truncated)?;
    let json = body.get(4..json_end).ok_or_else(truncated)?;
    let meta: PublishMetadata =
        serde_json::from_slice(json).map_err(|e| ApiError::MetadataInvalid {
            reason: e.to_string(),
        })?;
    let crate_len = read_len(json_end)?;
    if crate_len > max_crate_bytes {
        return Err(ApiError::CrateTooLarge {
            size: crate_len,
            limit: max_crate_bytes,
        });
    }
    let crate_start = json_end + 4;
    if body.len() != crate_start + crate_len {
        return Err(truncated());
    }
    Ok(Upload {
        meta,
        crate_bytes: body.slice(crate_start..),
    })
}

/// Who is publishing, as recorded in the audit trail.
enum Publisher {
    /// A trusted publish: the OIDC token is the provenance, stored with the release.
    Workflow {
        claims: Box<ActionsClaims>,
        token: String,
    },
    /// A manual publish, allowed only when the organisation or the crate opts in: from a clean git checkout, whose
    /// commit is recorded (the packager's claim, not proof).
    User {
        caller: Caller,
        login: String,
        commit: String,
    },
}

impl Publisher {
    /// How it was published, for the log, which names no account or repository.
    fn via(&self) -> &'static str {
        match self {
            Self::Workflow { .. } => "workflow",
            Self::User { .. } => "manual",
        }
    }

    /// Who published and how, for the commit message and release notes (`Published by …`), from which the
    /// compliance dashboard's audit trail reads it back (see `compliance.rs`).
    fn describe(&self) -> String {
        match self {
            Self::Workflow { claims, .. } => {
                let run_id = claims.run_id.as_deref().unwrap_or("unknown");
                let run = match &claims.run_attempt {
                    Some(attempt) => format!("run {run_id}, attempt {attempt}"),
                    None => format!("run {run_id}"),
                };
                format!(
                    "{} via workflow {} ({run}), triggered by {} on {}",
                    claims.actor, claims.job_workflow_ref, claims.event_name, claims.git_ref
                )
            }
            Self::User { login, commit, .. } => {
                format!("{login} (manual publish from commit {commit}, no provenance)")
            }
        }
    }
}

pub async fn publish(
    state: &Arc<AppState>,
    tenant: &Arc<Tenant>,
    publisher: Identified,
    body: Bytes,
) -> Result<Json<serde_json::Value>, ApiError> {
    let base_url = state.config.tenant_base_url(&tenant.slug);
    let upload = parse_body(&body, state.config.max_crate_bytes)?;
    let meta = &upload.meta;
    let name = CrateName::parse(&meta.name).map_err(|e| ApiError::NameInvalid {
        reason: e.to_string(),
    })?;
    semver::Version::parse(&meta.vers).map_err(|e| ApiError::VersionInvalid {
        version: meta.vers.clone(),
        reason: e.to_string(),
    })?;
    let cksum = sha256_hex(&upload.crate_bytes);

    let resolver = Resolver {
        gh: &state.gh,
        cache: &state.permissions,
        registry_tokens: &state.registry_tokens,
        tenant,
    };
    let existing_owner = tenant.owner(name.as_str());
    let target = Target {
        base_url: &base_url,
        name: &name,
        meta,
        crate_bytes: &upload.crate_bytes,
        cksum: &cksum,
        owner: existing_owner.as_ref(),
    };
    let (publisher, new_owner) = authorize(state, tenant, &resolver, publisher, &target).await?;
    // Checked only once the publisher is known to belong here, so that it says nothing to anyone else.
    match state.standing(tenant).await {
        Standing::Active => {}
        Standing::Grace => return Err(crate::routes::publishing_paused(state, tenant)),
        Standing::Lapsed => return Err(crate::routes::lapsed(state, tenant).await),
    }
    // Unpacked only now, for a caller allowed to publish here (an anonymous upload is never decompressed), and off
    // the async workers, since a large archive takes a while to read.
    let (bytes, sent) = (upload.crate_bytes.clone(), meta.clone());
    let own_index = state.config.tenant_index_url(&tenant.slug);
    tokio::task::spawn_blocking(move || crate_file::check(&bytes, &sent, &own_index))
        .await
        .map_err(|_| ApiError::internal("reading the .crate file failed"))?
        .map_err(|e| ApiError::CrateFileInvalid {
            reason: e.to_string(),
        })?;
    let mut warnings = Vec::new();

    if new_owner.is_some() {
        check_name_clash(state, tenant, &name, &mut warnings).await?;
    }
    check_dependencies(state, tenant, &resolver, &publisher, meta).await?;

    // This crate's versions one at a time; other crates go ahead in parallel. Only the commits below wait for the
    // whole registry: GitHub refuses two at once on the same branch.
    let _crate = state
        .crate_locks
        .lock((tenant.storage_repo_id, fold_crate_name(name.as_str())))
        .await;
    // `authorize` read the owners before this lock: another first publish of a name Cargo takes for this one may have
    // recorded its owner since. A retry is answered by that owner.
    if new_owner.is_some() && tenant.owner_of_same_crate(name.as_str()).is_some() {
        return Err(ApiError::CreatedConcurrently {
            name: name.to_string(),
        });
    }
    let index = index_trust::trusted_index(state, tenant, &name).await?;
    if index
        .as_ref()
        .is_some_and(|(_, file)| file.contains_version(&meta.vers))
    {
        return Err(ApiError::VersionExists {
            name: name.to_string(),
            version: meta.vers.clone(),
        });
    }
    let message = format!(
        "Publish {name} {}\n\nPublished by {}\nChecksum: sha256:{cksum}\n",
        meta.vers,
        publisher.describe()
    );
    // A first publish records its owner before storing anything, so one that loses a race to the name leaves no
    // release behind. A failure or crash after it leaves the name recorded for this repository with no version,
    // which the same repository's retry publishes.
    if let Some(owner) = &new_owner {
        let _write = tenant.write_lock.lock().await;
        create_owner(state, tenant, &name, owner, &message).await?;
    }
    // The slow part, uploading to GitHub, runs outside the registry-wide lock. A crash after it leaves a release
    // that a retry reuses (SPEC §4.4).
    store_release(state, tenant, &name, &upload, &cksum, &publisher, &message).await?;
    let line = IndexLine::from_publish(meta, &cksum);
    {
        let _write = tenant.write_lock.lock().await;
        append_index(state, tenant, &name, &line, &message).await?;
    }
    log::info!(org_id = tenant.org_id, version:% = meta.vers, via = publisher.via(); "published");
    warnings.extend(trial_reminder(state, tenant).await);
    warnings.extend(allowance_warning(state, tenant).await);
    Ok(Json(serde_json::json!({
        "warnings": { "invalid_categories": [], "invalid_badges": [], "other": warnings }
    })))
}

/// When the organisation's GitHub API allowance is running low, a warning for whoever publishes: once it runs out,
/// downloads and publishing pause until GitHub refills it.
async fn allowance_warning(state: &AppState, tenant: &Tenant) -> Option<String> {
    let allowance = state.github_allowance(tenant).await?;
    if !allowance.running_low() {
        return None;
    }
    let resets =
        OffsetDateTime::from_unix_timestamp(i64::try_from(allowance.resets_at).ok()?).ok()?;
    Some(format!(
        "{org} has used {used:.0}% of its hourly GitHub API allowance ({remaining} of {limit} calls left until {hour:02}:{minute:02} \
         UTC). If it runs out, downloads and publishing pause until then. Busy CI is the usual cause: see \
         {apex}/docs/setup#limits",
        org = tenant.org_login,
        used = allowance.used() * 100.0,
        remaining = allowance.remaining,
        limit = allowance.limit,
        hour = resets.hour(),
        minute = resets.minute(),
        apex = state.config.apex_url(),
    ))
}

/// While a trial or grace period has no card, a warning on every publish: developers are the people who notice, and
/// a trial that started by itself has no billing email for Stripe's reminders.
async fn trial_reminder(state: &AppState, tenant: &Tenant) -> Option<String> {
    let plan = state
        .plan(tenant.org_id, &tenant.org_login, tenant.personal)
        .await;
    let subscription = plan.subscription.as_ref()?;
    if plan.plan != crate::billing::Plan::Trial || subscription.has_payment_method() {
        return None;
    }
    let ends = subscription.trial_ends_at()?;
    let date = OffsetDateTime::from_unix_timestamp(i64::try_from(ends).ok()?)
        .ok()?
        .date();
    let what = if subscription.is_grace() {
        "grace period"
    } else {
        "free trial"
    };
    Some(format!(
        "{org} has {members} members, more than the free {limit}, so it is on a PrivateCrates {what} until {date}; \
         after that, ${price} a month. Publishing stops on {date} unless an organisation admin adds a card at {url}",
        org = tenant.org_login,
        members = plan.members.unwrap_or_default(),
        limit = state.billing.free_member_limit(),
        price = state.billing.monthly_price_usd(plan.members),
        url = state.config.account_url(&tenant.org_login),
    ))
}

/// What is being published, and the crate's current owner, if it has one.
struct Target<'a> {
    base_url: &'a str,
    name: &'a CrateName,
    meta: &'a PublishMetadata,
    crate_bytes: &'a [u8],
    cksum: &'a str,
    owner: Option<&'a Owner>,
}

async fn authorize(
    state: &Arc<AppState>,
    tenant: &Tenant,
    resolver: &Resolver<'_>,
    publisher: Identified,
    target: &Target<'_>,
) -> Result<(Publisher, Option<Owner>), ApiError> {
    let Target {
        base_url,
        name,
        meta,
        crate_bytes,
        cksum,
        owner,
    } = *target;
    let ci_only = || ApiError::CiOnly {
        name: name.to_string(),
        version: meta.vers.clone(),
        slug: tenant.slug.clone(),
        base_url: base_url.to_owned(),
    };
    match publisher {
        Identified::Workflow {
            token,
            verified,
            repository_id,
        } => {
            let expected = audience::publish(base_url, name.as_str(), &meta.vers, cksum);
            let claims = match verified.for_audience(&expected) {
                Ok(claims) => claims,
                Err(OidcError::Invalid { reason }) => {
                    return Err(ApiError::PublishTokenNotBound {
                        reason,
                        audience: expected,
                    });
                }
                Err(e) => return Err(e.into()),
            };
            if !trigger::may_publish(&claims.event_name) {
                return Err(ApiError::TriggerNotAllowed {
                    name: name.to_string(),
                    event: claims.event_name.clone(),
                });
            }
            let workflow = claims
                .own_workflow_file()
                .ok_or(ApiError::WorkflowElsewhere)?;
            let new_owner = match owner {
                Some(owner) => {
                    if owner.repository_id != repository_id {
                        if !can_read_crate(resolver, Reader::Actor(&claims), owner).await? {
                            return Err(ApiError::NotFound);
                        }
                        return Err(ApiError::NotOwningRepository {
                            name: name.to_string(),
                            owner: owner.repository.clone(),
                            repository: claims.repository.clone(),
                        });
                    }
                    // An owner created by a manual first publish names no workflow: any workflow in the owning
                    // repository may publish, still subject to the trigger and actor checks.
                    if !owner.allows_workflow(workflow) {
                        return Err(ApiError::WorkflowNotAllowed {
                            workflow: workflow.to_owned(),
                            name: name.to_string(),
                            allowed: owner.publish_workflows.join(", "),
                            owners_file: owner_path(name.as_str()),
                        });
                    }
                    if let Some(env) = &owner.publish_environment
                        && claims.environment.as_ref() != Some(env)
                    {
                        return Err(ApiError::EnvironmentRequired {
                            name: name.to_string(),
                            environment: env.clone(),
                        });
                    }
                    if !owner.allows_ref(&claims.git_ref) {
                        return Err(ApiError::RefNotAllowed {
                            name: name.to_string(),
                            git_ref: claims.git_ref.clone(),
                            allowed: owner.publish_refs.join(", "),
                            owners_file: owner_path(name.as_str()),
                        });
                    }
                    None
                }
                None => {
                    refuse_same_crate(resolver, tenant, Reader::Actor(&claims), name).await?;
                    // First publish (SPEC §6.2): `package.repository` must be the workflow's own repository.
                    let declared = meta.repository.as_deref().and_then(github_repository);
                    if declared.as_deref() != Some(&claims.repository.to_ascii_lowercase()) {
                        return Err(ApiError::FirstPublishRepository {
                            name: name.to_string(),
                            declared: meta.repository.clone().unwrap_or_else(|| "not set".into()),
                            repository: claims.repository.clone(),
                        });
                    }
                    Some(Owner {
                        repository_id,
                        repository: claims.repository.clone(),
                        publish_workflows: vec![workflow.to_owned()],
                        publish_environment: None,
                        publish_refs: Vec::new(),
                        allow_manual_publish: false,
                        publish_bots: Vec::new(),
                    })
                }
            };
            check_actor(resolver, name, owner, &claims, repository_id).await?;
            Ok((
                Publisher::Workflow {
                    claims: Box::new(claims),
                    token,
                },
                new_owner,
            ))
        }
        // `identify` has checked that they may use this registry.
        Identified::User { caller, .. } => {
            let settings = &tenant.settings;
            let (repository_id, repository, new_owner) = match owner {
                Some(owner) => {
                    if !resolver.can_read(&caller, owner.repository_id).await? {
                        return Err(ApiError::NotFound);
                    }
                    let allowed = owner.allow_manual_publish
                        || if settings.repositories.is_empty() {
                            settings.allow_manual_publish
                        } else {
                            // Per-repository settings name the repository as it is called now, which may not be
                            // what it was called at the crate's first publish.
                            let token = state
                                .gh
                                .installation_token(AppKind::Reader, tenant.reader_installation)
                                .await?;
                            let current = state
                                .gh
                                .repository_by_id(&token, owner.repository_id)
                                .await?
                                .map_or_else(|| owner.repository.clone(), |repo| repo.full_name);
                            settings.allows_manual_publish(&[&current, &owner.repository])
                        };
                    if !allowed {
                        return Err(ci_only());
                    }
                    (owner.repository_id, owner.repository.clone(), None)
                }
                // A first publish from a developer's machine (SPEC §6.2): only where the organisation allows it, and
                // the owning repository is the one `package.repository` names, in the organisation.
                None => {
                    refuse_same_crate(resolver, tenant, Reader::Person(&caller), name).await?;
                    if !settings.any_manual_publish() {
                        return Err(ci_only());
                    }
                    let repository_required = || ApiError::ManualPublishRepository {
                        name: name.to_string(),
                        org: tenant.org_login.clone(),
                        declared: meta.repository.clone().unwrap_or_else(|| "not set".into()),
                    };
                    let declared = meta
                        .repository
                        .as_deref()
                        .and_then(github_repository)
                        .filter(|full_name| {
                            full_name
                                .split_once('/')
                                .is_some_and(|(org, _)| org.eq_ignore_ascii_case(&tenant.org_login))
                        })
                        .ok_or_else(repository_required)?;
                    let token = state
                        .gh
                        .installation_token(AppKind::Reader, tenant.reader_installation)
                        .await?;
                    // Unknown to the reader App, or unreadable by the caller: the same answer, so private names stay
                    // private.
                    let repo = state
                        .gh
                        .repository(&token, &declared)
                        .await?
                        .ok_or(ApiError::NotFound)?;
                    if !resolver.can_read(&caller, repo.id).await? {
                        return Err(ApiError::NotFound);
                    }
                    if !settings.allows_manual_publish(&[&repo.full_name]) {
                        return Err(ci_only());
                    }
                    let owner = Owner {
                        repository_id: repo.id,
                        repository: repo.full_name.clone(),
                        publish_workflows: Vec::new(),
                        publish_environment: None,
                        publish_refs: Vec::new(),
                        allow_manual_publish: false,
                        publish_bots: Vec::new(),
                    };
                    (repo.id, repo.full_name, Some(owner))
                }
            };
            if !resolver.can_push(&caller, repository_id).await? {
                return Err(ApiError::PushRequired {
                    action: format!("publishing {name}"),
                    repository,
                });
            }
            let vcs = crate_file::vcs(crate_bytes, name.as_str(), &meta.vers).map_err(|e| {
                ApiError::CrateFileInvalid {
                    reason: e.to_string(),
                }
            })?;
            let commit = match vcs.commit {
                Some(commit) if !vcs.dirty => commit,
                _ => {
                    return Err(ApiError::ManualPublishNotClean {
                        name: name.to_string(),
                        version: meta.vers.clone(),
                    });
                }
            };
            let login = resolver.login(&caller).await?;
            Ok((
                Publisher::User {
                    caller,
                    login,
                    commit,
                },
                new_owner,
            ))
        }
    }
}

/// Only people who can create releases in the owning repository may publish its crates, from CI too (SPEC §6.4):
/// the workflow run's actor must have Write access to it now, unless they are a bot the owners file lists by its
/// account id.
async fn check_actor(
    resolver: &Resolver<'_>,
    name: &CrateName,
    owner: Option<&Owner>,
    claims: &ActionsClaims,
    repository_id: u64,
) -> Result<(), ApiError> {
    let actor = &claims.actor;
    let actor_id = claims
        .actor_id()
        .ok_or_else(|| ApiError::OidcTokenInvalid {
            reason: "the token has no valid actor_id".into(),
        })?;
    let refuse = |advice: String| ApiError::ActorCannotRelease {
        actor: actor.clone(),
        name: name.to_string(),
        repository: claims.repository.clone(),
        advice,
    };
    match bot_standing(owner, actor, actor_id) {
        // A GitHub App's bot cannot be given Write access, so a bot's standing is its listing alone.
        BotStanding::Listed => return Ok(()),
        BotStanding::Shared => {
            return Err(refuse(format!(
                "publish_bots in {} cannot allow {actor}, which acts for every workflow in every repository. \
                 List your own GitHub App's bot there instead",
                owner_path(name.as_str())
            )));
        }
        BotStanding::NotListed => {
            return Err(refuse(format!(
                "Ask an administrator to add {{ login = \"{actor}\", id = {actor_id} }} to publish_bots in {} in \
                 the storage repository (a crate's first version must be published by a person)",
                owner_path(name.as_str())
            )));
        }
        BotStanding::Person => {}
    }
    if resolver
        .actor_can_release(&claims.repository, repository_id, actor, actor_id)
        .await?
    {
        return Ok(());
    }
    Err(refuse(format!(
        "Ask an administrator of {} for Write access",
        claims.repository
    )))
}

/// `owner/repo`, lowercased, from a GitHub repository URL.
/// A crate in a monorepo may link to its directory (`https://github.com/acme/mono/tree/main/crates/foo`); anything
/// after `/tree/` or `/blob/` is ignored.
fn github_repository(url: &str) -> Option<String> {
    let rest = url
        .trim()
        .strip_prefix("https://github.com/")
        .or_else(|| url.trim().strip_prefix("http://github.com/"))?;
    let rest = rest.trim_end_matches('/');
    let mut parts = rest.split('/');
    let (owner, repo) = (parts.next()?, parts.next()?);
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    let tail_ok = match parts.next() {
        None => true,
        Some("tree" | "blob") => parts.next().is_some_and(|git_ref| !git_ref.is_empty()),
        Some(_) => false,
    };
    (tail_ok && !owner.is_empty() && !repo.is_empty())
        .then(|| format!("{owner}/{repo}").to_ascii_lowercase())
}

/// A first publish may not take a name Cargo takes for an existing crate's (SPEC §6.2). Checked only once the
/// publisher is known to belong here; the existing crate is named only to a publisher who can read it, and anyone
/// else is answered as for a crate they cannot read.
async fn refuse_same_crate(
    resolver: &Resolver<'_>,
    tenant: &Tenant,
    reader: Reader<'_>,
    name: &CrateName,
) -> Result<(), ApiError> {
    let Some((existing, owner)) = tenant.owner_of_same_crate(name.as_str()) else {
        return Ok(());
    };
    if !can_read_crate(resolver, reader, &owner).await? {
        return Err(ApiError::NotFound);
    }
    Err(ApiError::NameTaken {
        name: name.to_string(),
        existing,
    })
}

/// Who is publishing, for a refusal that names another crate: it is named only to someone who can read it.
enum Reader<'a> {
    Person(&'a Caller),
    /// A workflow run, by its actor.
    Actor(&'a ActionsClaims),
}

/// Whether `reader` can read the crate `owner` owns: its owning repository. A run whose token has no valid actor ID
/// cannot; `check_actor` refuses it later with its own error.
async fn can_read_crate(
    resolver: &Resolver<'_>,
    reader: Reader<'_>,
    owner: &Owner,
) -> Result<bool, ApiError> {
    match reader {
        Reader::Person(caller) => resolver.can_read(caller, owner.repository_id).await,
        Reader::Actor(claims) => match claims.actor_id() {
            Some(actor_id) => {
                resolver
                    .actor_can_read(owner.repository_id, &claims.actor, actor_id)
                    .await
            }
            None => Ok(false),
        },
    }
}

/// What `lookup` answers within [`PUBLISH_LOOKUP_WAIT`]. When it can't answer, `name_clash` decides: refuse the
/// publish, or warn and go on unchecked (`None`).
async fn exists_on_crates_io(
    name_clash: NameClash,
    lookup: impl Future<Output = Result<bool, CratesIoError>>,
    warnings: &mut Vec<String>,
) -> Result<Option<bool>, ApiError> {
    match tokio::time::timeout(PUBLISH_LOOKUP_WAIT, lookup).await {
        Ok(Ok(found)) => return Ok(Some(found)),
        Ok(Err(e)) => {
            log::warn!(error:% = crate::log_chain::LogChain(&e); "crates.io lookup failed")
        }
        Err(_) => log::warn!("crates.io lookup timed out"),
    }
    match name_clash {
        NameClash::Refuse => Err(ApiError::CratesIoUnavailable),
        NameClash::Warn => {
            warnings.push("could not check whether this name exists on crates.io".into());
            Ok(None)
        }
    }
}

async fn check_name_clash(
    state: &AppState,
    tenant: &Tenant,
    name: &CrateName,
    warnings: &mut Vec<String>,
) -> Result<(), ApiError> {
    let lookup = state.crates_io.exists(name.as_str(), Priority::Publish);
    if exists_on_crates_io(tenant.settings.name_clash, lookup, warnings).await? != Some(true) {
        return Ok(());
    }
    match tenant.settings.name_clash {
        NameClash::Refuse => Err(ApiError::NameOnCratesIo {
            name: name.to_string(),
            slug: tenant.slug.clone(),
        }),
        NameClash::Warn => {
            warnings.push(format!(
                "a crate named {name} exists on crates.io. A dependency that forgets `registry = \"{}\"` would \
                 get that crate instead of yours",
                tenant.slug
            ));
            Ok(())
        }
    }
}

async fn check_dependencies(
    state: &AppState,
    tenant: &Tenant,
    resolver: &Resolver<'_>,
    publisher: &Publisher,
    meta: &PublishMetadata,
) -> Result<(), ApiError> {
    // A workflow reads its dependencies as its registry token would: by the tenant's `ci_read`.
    let workflow;
    let caller = match publisher {
        Publisher::Workflow { claims, .. } => {
            workflow = Caller::Ci {
                repository_id: claims
                    .repository_id()
                    .ok_or(ApiError::OidcRepositoryMissing)?,
                actor: claims.actor_id().map(|id| (claims.actor.clone(), id)),
            };
            &workflow
        }
        Publisher::User { caller, .. } => caller,
    };
    let reads_by_actor = resolver.reads_by_actor(caller);
    for dep in &meta.deps {
        match dep.registry.as_deref() {
            Some(registry) if is_crates_io(registry) => {}
            Some(registry) => {
                return Err(ApiError::DependencyRegistry {
                    name: dep.name.clone(),
                    registry: registry.to_owned(),
                });
            }
            None => {
                // One answer whether the crate is missing or unreadable, so a refusal never tells them apart.
                let missing = || {
                    let name = dep.name.clone();
                    if reads_by_actor {
                        ApiError::WorkflowDependencyNotFound { name }
                    } else {
                        ApiError::DependencyNotFound { name }
                    }
                };
                let owner = tenant.owner(&dep.name).ok_or_else(missing)?;
                let path = index_path(&dep.name);
                if tenant.file_sha(&path).is_none() {
                    return Err(missing());
                }
                if !resolver.can_read(caller, owner.repository_id).await? {
                    return Err(missing());
                }
                // Told only to a caller who can read it, as the index file itself would be.
                if let Some((_, index_trust::Trust::Refused)) =
                    index_trust::current_trust(state, tenant, &path).await?
                {
                    return Err(ApiError::IndexNotTrusted {
                        name: dep.name.clone(),
                    });
                }
            }
        }
    }
    Ok(())
}

async fn create_owner(
    state: &AppState,
    tenant: &Tenant,
    name: &CrateName,
    owner: &Owner,
    message: &str,
) -> Result<(), ApiError> {
    let path = owner_path(name.as_str());
    let content = Bytes::from(
        toml::to_string(owner)
            .map_err(|_| ApiError::internal("serialising an owners file failed"))?,
    );
    let token = tenant.storage_token(&state.gh).await?;
    match state
        .gh
        .put_file(
            &token,
            &tenant.storage_repo,
            Some(&tenant.branch),
            FileWrite {
                path: &path,
                content: &content,
                sha: None,
                message,
            },
        )
        .await
    {
        Ok(sha) => {
            tenant.record_write(&state.blobs, &path, sha, content).await;
            Ok(())
        }
        Err(GitHubError::Conflict) => Err(ApiError::CreatedConcurrently {
            name: name.to_string(),
        }),
        Err(e) => Err(e.into()),
    }
}

/// Creates the immutable release holding the `.crate` and its provenance, or reuses one left by a crash between
/// publishing the release and appending the index when it holds the same `.crate` and, for a workflow publish, its
/// provenance (SPEC §4.4).
async fn store_release(
    state: &AppState,
    tenant: &Tenant,
    name: &CrateName,
    upload: &Upload,
    cksum: &str,
    publisher: &Publisher,
    message: &str,
) -> Result<(), ApiError> {
    let gh = &state.gh;
    let repo = &tenant.storage_repo;
    let token = tenant.storage_token(gh).await?;
    let tag = release_tag(name.as_str(), &upload.meta.vers);
    let asset_name = crate_asset_name(name.as_str(), &upload.meta.vers);
    let provenance_name = provenance_asset_name(name.as_str(), &upload.meta.vers);
    let digest = format!("sha256:{cksum}");

    if let Some(existing) = gh.release_by_tag(&token, repo, &tag).await? {
        let has_crate = existing
            .assets
            .iter()
            .any(|a| a.name == asset_name && a.digest.as_deref() == Some(&digest));
        let lacks_provenance = matches!(publisher, Publisher::Workflow { .. })
            && !existing.assets.iter().any(|a| a.name == provenance_name);
        match (existing.immutable, has_crate, lacks_provenance) {
            (true, true, false) => return Ok(()),
            (true, true, true) => {
                return Err(ApiError::ReleaseWithoutProvenance {
                    name: name.to_string(),
                    version: upload.meta.vers.clone(),
                });
            }
            (true, false, _) => {
                return Err(ApiError::ReleaseConflict {
                    name: name.to_string(),
                    version: upload.meta.vers.clone(),
                });
            }
            // A mutable leftover means immutable releases were off; it is not trusted, so replace it.
            (false, _, _) => gh.delete_release(&token, repo, existing.id).await?,
        }
    }
    for draft in gh.drafts_for_tag(&token, repo, &tag).await? {
        gh.delete_release(&token, repo, draft.id).await?;
    }

    let draft = gh
        .create_draft_release(&token, repo, &tag, &tenant.branch, message)
        .await?;
    let result = async {
        let asset = gh
            .upload_asset(&token, &draft, &asset_name, upload.crate_bytes.clone())
            .await?;
        if asset.digest.as_deref() != Some(&digest) {
            log::error!(expected:% = digest, got:? = asset.digest; "uploaded asset digest mismatch");
            return Err(ApiError::DigestMismatch);
        }
        if let Publisher::Workflow { token: oidc, .. } = publisher {
            gh.upload_asset(
                &token,
                &draft,
                &provenance_name,
                Bytes::from(oidc.clone()),
            )
            .await?;
        }
        let released: Release = gh.publish_release(&token, repo, draft.id).await?;
        if !released.immutable {
            gh.delete_release(&token, repo, released.id).await?;
            return Err(ApiError::ImmutableReleasesDisabled {
                repository: repo.clone(),
            });
        }
        Ok(())
    }
    .await;
    if result.is_err() {
        // Best effort: a draft left behind is deleted by the next attempt while it is among the newest 100
        // releases; an older one stays a harmless untagged draft.
        let _ = gh.delete_release(&token, repo, draft.id).await;
    }
    result
}

async fn append_index(
    state: &AppState,
    tenant: &Tenant,
    name: &CrateName,
    line: &IndexLine,
    message: &str,
) -> Result<(), ApiError> {
    let path = index_path(name.as_str());
    let token = tenant.storage_token(&state.gh).await?;
    for _ in 0..INDEX_RETRIES {
        let current = index_trust::trusted_index(state, tenant, name).await?;
        let (sha, mut file) = match current {
            Some((sha, file)) => (Some(sha), file),
            None => (None, IndexFile::default()),
        };
        if file.contains_version(&line.vers) {
            return Err(ApiError::PublishedConcurrently {
                name: name.to_string(),
                version: line.vers.clone(),
            });
        }
        file.append(line);
        let content = Bytes::from(file.render());
        let write = IndexWrite {
            path: &path,
            base: sha.as_deref(),
            message,
        };
        match commit_index(state, tenant, &token, write, content).await? {
            IndexCommit::Made => return Ok(()),
            IndexCommit::Conflicted => tenant.refresh(&state.gh, &state.blobs).await?,
        }
    }
    Err(ApiError::IndexContention)
}

/// A commit of an index file: its path, the blob it replaces (`None` for a new file) and its message.
struct IndexWrite<'a> {
    path: &'a str,
    base: Option<&'a str>,
    message: &'a str,
}

/// How a commit of an index file ended, when GitHub answered.
enum IndexCommit {
    Made,
    /// The file is no longer the blob it was to replace.
    Conflicted,
}

/// Commits `content` as `write` says, recorded as pending first. When GitHub's answer shows the commit was not made,
/// it is no longer pending, so nothing serves it; when the outcome is unknown, it stays pending, and the next read
/// serves it if it is there. A failure to record the commit once made leaves it pending, which the next read records.
/// The storage repository is recorded as holding the organisation's crates before anything is written to it.
async fn commit_index(
    state: &AppState,
    tenant: &Tenant,
    token: &str,
    write: IndexWrite<'_>,
    content: Bytes,
) -> Result<IndexCommit, ApiError> {
    state
        .terms
        .records()
        .record_storage_repository(tenant.org_id, tenant.storage_repo_id, &tenant.storage_repo)
        .await?;
    let pending = index_trust::record_pending(state, tenant, write.path, &content).await?;
    let made = state
        .gh
        .put_file(
            token,
            &tenant.storage_repo,
            Some(&tenant.branch),
            FileWrite {
                path: write.path,
                content: &content,
                sha: write.base,
                message: write.message,
            },
        )
        .await;
    match made {
        Ok(sha) => {
            tenant
                .record_write(&state.blobs, write.path, sha.clone(), content)
                .await;
            index_trust::record_committed(state, tenant, write.path, &sha).await?;
            Ok(IndexCommit::Made)
        }
        Err(e) if e.write_refused() => {
            index_trust::clear_pending(state, tenant, write.path, &pending).await?;
            match e {
                GitHubError::Conflict => Ok(IndexCommit::Conflicted),
                e => Err(e.into()),
            }
        }
        Err(e) => Err(e.into()),
    }
}

/// Sets or clears `yanked` on a version (SPEC §4.5).
pub async fn set_yanked(
    state: &AppState,
    tenant: &Tenant,
    name: &str,
    version: &str,
    yanked: bool,
    login: &str,
) -> Result<(), ApiError> {
    let name = CrateName::parse(name).map_err(|_| ApiError::NotFound)?;
    let path = index_path(name.as_str());
    let token = tenant.storage_token(&state.gh).await?;
    let verb = if yanked { "Yank" } else { "Unyank" };
    let message = format!("{verb} {name} {version}\n\nBy: {login}\n");
    let _write = tenant.write_lock.lock().await;
    for _ in 0..INDEX_RETRIES {
        let (sha, mut file) = index_trust::trusted_index(state, tenant, &name)
            .await?
            .ok_or(ApiError::NotFound)?;
        let before = file.render();
        if !file.set_yanked(version, yanked) {
            return Err(ApiError::NotFound);
        }
        let content = Bytes::from(file.render());
        if content == before.as_bytes() {
            return Ok(());
        }
        let write = IndexWrite {
            path: &path,
            base: Some(&sha),
            message: &message,
        };
        match commit_index(state, tenant, &token, write, content).await? {
            IndexCommit::Made => return Ok(()),
            IndexCommit::Conflicted => tenant.refresh(&state.gh, &state.blobs).await?,
        }
    }
    Err(ApiError::IndexContention)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(meta: &[u8], krate: &[u8]) -> Bytes {
        let mut out = Vec::new();
        out.extend_from_slice(&(meta.len() as u32).to_le_bytes());
        out.extend_from_slice(meta);
        out.extend_from_slice(&(krate.len() as u32).to_le_bytes());
        out.extend_from_slice(krate);
        Bytes::from(out)
    }

    const META: &[u8] = br#"{"name":"a","vers":"1.0.0","deps":[],"features":{}}"#;

    #[tokio::test(start_paused = true)]
    async fn a_crates_io_lookup_that_never_answers_refuses_the_publish() {
        let mut warnings = Vec::new();
        let answer =
            exists_on_crates_io(NameClash::Refuse, std::future::pending(), &mut warnings).await;
        assert!(
            matches!(answer, Err(ApiError::CratesIoUnavailable)),
            "{answer:?}"
        );
    }

    #[test]
    fn parses_a_publish_body() {
        let upload = parse_body(&body(META, b"crate"), 100).unwrap();
        assert_eq!(upload.meta.name, "a");
        assert_eq!(&upload.crate_bytes[..], b"crate");
    }

    #[test]
    fn rejects_truncated_and_oversized_bodies() {
        let full = body(META, b"crate");
        for len in [0, 3, 10, full.len() - 1] {
            assert!(parse_body(&full.slice(..len), 100).is_err(), "{len}");
        }
        let mut extra = full.to_vec();
        extra.push(0);
        assert!(parse_body(&Bytes::from(extra), 100).is_err());
        let err = parse_body(&body(META, &[0; 101]), 100).err().unwrap();
        assert!(matches!(err, ApiError::CrateTooLarge { .. }));
        let mut huge = vec![0xff, 0xff, 0xff, 0xff];
        huge.extend_from_slice(META);
        assert!(parse_body(&Bytes::from(huge), 100).is_err());
    }

    #[test]
    fn repository_urls() {
        assert_eq!(
            github_repository("https://github.com/Acme/Story-Engine").as_deref(),
            Some("acme/story-engine")
        );
        assert_eq!(
            github_repository("https://github.com/acme/story-engine.git/").as_deref(),
            Some("acme/story-engine")
        );
        assert_eq!(github_repository("https://github.com/acme"), None);
        // Monorepo crates link to their directory.
        assert_eq!(
            github_repository("https://github.com/Acme/Mono/tree/main/crates/foo").as_deref(),
            Some("acme/mono")
        );
        assert_eq!(
            github_repository("https://github.com/acme/mono/blob/main/README.md").as_deref(),
            Some("acme/mono")
        );
        assert_eq!(github_repository("https://github.com/acme/mono/tree"), None);
        assert_eq!(
            github_repository("https://github.com/acme/mono/issues"),
            None
        );
        assert_eq!(github_repository("https://gitlab.com/acme/a"), None);
    }
}

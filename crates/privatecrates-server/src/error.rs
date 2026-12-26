//! Every error the registry returns, each with a stable code and HTTP status.
//!
//! Responses use Cargo's format, `{"errors":[{"detail":"…","code":"…"}]}`, with the message as the detail: Cargo
//! shows only that, so each message says what happened and what to do. The website uses the code.

use std::sync::Arc;

use apollo_errors::Error;
use axum::{
    Json,
    http::HeaderValue,
    response::{IntoResponse, Response},
};
use miette::Diagnostic;

use crate::{
    billing::BillingError,
    github::GitHubError,
    kms::KmsError,
    oidc::OidcError,
    records::RecordsError,
    registry_token::RegistryTokenError,
    tenant::{DiscoveryError, NotDiscovered, RefreshError},
};

/// The inbox the launch checklist watches: the one address every message of the server names.
pub const CONTACT_EMAIL: &str = "contact@privatecrates.dev";

/// Clone, so that every request waiting on one cache fill gets its error: the sources that are not Clone are shared.
#[derive(Debug, Clone, Error, Diagnostic)]
pub enum ApiError {
    // --- Authentication and access ---
    #[error("this registry needs a token; see {login_url}")]
    #[diagnostic(code(auth::token_required))]
    #[http_status(401)]
    TokenRequired {
        #[extension]
        login_url: String,
        /// Tells Cargo where to send the user (RFC 3139).
        #[http_header("WWW-Authenticate")]
        challenge: HeaderValue,
    },

    #[error("GitHub rejected the token; it may have expired. Run `cargo login` for this registry")]
    #[diagnostic(code(auth::token_rejected))]
    #[http_status(401)]
    TokenRejected,

    #[error(
        "the registry token is invalid or has expired; exchange a new GitHub Actions OIDC token for one at \
         /api/v1/oidc/exchange"
    )]
    #[diagnostic(code(auth::registry_token_invalid))]
    #[http_status(401)]
    RegistryTokenInvalid,

    #[error(
        "GitHub Actions OIDC tokens can only be used to publish; exchange one for a registry token at \
         /api/v1/oidc/exchange to read"
    )]
    #[diagnostic(code(auth::oidc_token_for_publishing))]
    #[http_status(401)]
    OidcTokenForPublishing,

    #[error(
        "the OIDC token is invalid: {reason}; request a new one in the job, as the cargo-credential-privatecrates \
         credential provider does, with the audience it uses"
    )]
    #[diagnostic(code(auth::oidc_token_invalid))]
    #[http_status(401)]
    OidcTokenInvalid { reason: String },

    #[error("could not fetch GitHub's OIDC signing keys; please try again")]
    #[diagnostic(code(auth::oidc_keys_unavailable))]
    #[http_status(503)]
    OidcKeysUnavailable {
        /// When to try again, for Cargo, which retries a 503 by itself.
        #[http_header("Retry-After")]
        retry_after: HeaderValue,
        #[source]
        source: Arc<crate::http_error::HttpError>,
    },

    /// Cloud KMS, which signs registry tokens, answered 5xx or could not be reached.
    #[error(
        "a registry token can't be signed right now; please try again in {seconds} seconds. If it keeps failing, see \
         https://status.privatecrates.dev"
    )]
    #[diagnostic(code(auth::token_signing_unavailable))]
    #[http_status(503)]
    TokenSigningUnavailable {
        seconds: u64,
        /// The same, for Cargo, which retries a 503 by itself.
        #[http_header("Retry-After")]
        retry_after: HeaderValue,
        #[source]
        source: KmsError,
    },

    #[error("this needs a GitHub Actions OIDC token; send one in the Authorization header")]
    #[diagnostic(code(auth::oidc_token_required))]
    #[http_status(400)]
    OidcTokenRequired,

    #[error(
        "your GitHub token is not authorised for this organisation's SAML single sign-on. Authorise it at {url} \
         and try again"
    )]
    #[diagnostic(code(auth::sso_required))]
    #[http_status(403)]
    SsoRequired {
        #[extension]
        url: String,
    },

    /// Also what a name with no registry answers, so neither names the organisation (SPEC §6.7).
    #[error(
        "you do not have access to any repository in the GitHub organisation that uses this registry, or there is \
         no registry by this name; check the registry's name, and ask an administrator of the organisation for \
         access to a repository in it"
    )]
    #[diagnostic(code(auth::no_access))]
    #[http_status(403)]
    NoAccess,

    #[error(
        "the workflow's repository is not in the GitHub organisation that uses this registry; run the workflow \
         from a repository in that organisation"
    )]
    #[diagnostic(code(auth::workflow_outside_organisation))]
    #[http_status(403)]
    WorkflowOutsideOrganisation,

    #[error(
        "the OIDC token has no valid repository_id; use a token GitHub Actions issued to a job in a repository \
         of the organisation that uses this registry"
    )]
    #[diagnostic(code(auth::oidc_repository_missing))]
    #[http_status(403)]
    OidcRepositoryMissing,

    #[error(
        "the OIDC token has no valid actor_id; use a token GitHub Actions issued to a job in a repository of the \
         organisation that uses this registry"
    )]
    #[diagnostic(code(auth::oidc_actor_missing))]
    #[http_status(403)]
    OidcActorMissing,

    #[error(
        "a workflow run by {event} may run code from outside its repository, so it gets no registry token; run it \
         on pull_request or push"
    )]
    #[diagnostic(code(auth::oidc_event_refused))]
    #[http_status(403)]
    OidcEventRefused { event: String },

    #[error(
        "{action} needs push access to {repository}; ask an administrator of {repository} for Write access"
    )]
    #[diagnostic(code(auth::push_required))]
    #[http_status(403)]
    PushRequired {
        action: String,
        #[extension]
        repository: String,
    },

    /// Also used for anything the caller may not read, so that its existence is not revealed.
    #[error("not found; check the name, and that you have access to it")]
    #[diagnostic(code(registry::not_found))]
    #[http_status(404)]
    NotFound,

    // --- Publishing: the request ---
    #[error("the publish request body was cut off; run `cargo publish` again")]
    #[diagnostic(code(publish::body_truncated))]
    #[http_status(400)]
    BodyTruncated,

    #[error("the publish metadata is invalid: {reason}; publish with a current stable Cargo")]
    #[diagnostic(code(publish::metadata_invalid))]
    #[http_status(400)]
    MetadataInvalid { reason: String },

    #[error(
        "the .crate file is {size} bytes; the limit is {limit}. Trim the package with `package.include` or \
         `package.exclude` in Cargo.toml; `cargo package --list` shows what goes in"
    )]
    #[diagnostic(code(publish::crate_too_large))]
    #[http_status(413)]
    CrateTooLarge {
        #[extension]
        size: usize,
        #[extension]
        limit: usize,
    },

    #[error("{reason}; rename the crate in Cargo.toml's `package.name`")]
    #[diagnostic(code(publish::name_invalid))]
    #[http_status(400)]
    NameInvalid { reason: String },

    #[error(
        "`{version}` is not a valid semver version: {reason}; set `package.version` in Cargo.toml to one such as \
         1.2.3"
    )]
    #[diagnostic(code(publish::version_invalid))]
    #[http_status(400)]
    VersionInvalid { version: String, reason: String },

    #[error("{reason}; publish a .crate file built by `cargo package` or `cargo publish`")]
    #[diagnostic(code(publish::crate_file_invalid))]
    #[http_status(400)]
    CrateFileInvalid { reason: String },

    #[error(
        "too many publishes by the same person or workflow repository in a minute; please wait a minute"
    )]
    #[diagnostic(code(publish::rate_limited))]
    #[http_status(429)]
    PublishRateLimited,

    // --- Publishing: who may publish ---
    #[error(
        "{name} is published from GitHub Actions only, so every version can be traced to a commit. To publish it: \
         in its repository run `cargo privatecrates init --registry {slug}`, merge the workflow it adds, then push \
         the tag {name}-v{version} (in a workspace) or v{version}. An organisation admin can allow publishing from \
         developers' machines instead, with allow_manual_publish = true in privatecrates.toml in the storage \
         repository. See {base_url}/login#publish"
    )]
    #[diagnostic(code(publish::ci_only))]
    #[http_status(403)]
    CiOnly {
        name: String,
        version: String,
        slug: String,
        base_url: String,
    },

    #[error(
        "{name} {version} was not packaged from a clean git checkout, so it cannot be traced to a commit. Commit \
         your changes and run cargo publish again, without --allow-dirty"
    )]
    #[diagnostic(code(publish::not_clean))]
    #[http_status(403)]
    ManualPublishNotClean { name: String, version: String },

    #[error(
        "the first publish of {name} needs `package.repository` in its Cargo.toml to name its GitHub repository in \
         {org} (found: {declared}); set it to the URL of the crate's repository and publish again"
    )]
    #[diagnostic(code(publish::repository_required))]
    #[http_status(403)]
    ManualPublishRepository {
        name: String,
        org: String,
        declared: String,
    },

    #[error(
        "{reason}. A publish token must be requested for exactly this crate, version and checksum (audience \
         {audience}); use the cargo-credential-privatecrates credential provider"
    )]
    #[diagnostic(code(publish::token_not_bound))]
    #[http_status(403)]
    PublishTokenNotBound {
        reason: String,
        #[extension]
        audience: String,
    },

    #[error("the publishing workflow must be defined in the crate's own repository; move it there")]
    #[diagnostic(code(publish::workflow_elsewhere))]
    #[http_status(403)]
    WorkflowElsewhere,

    #[error(
        "{name} is owned by {owner}; it cannot be published from {repository}. Publish it from {owner}, or ask \
         an administrator to change its owner in its owners file in the storage repository"
    )]
    #[diagnostic(code(publish::not_owning_repository))]
    #[http_status(403)]
    NotOwningRepository {
        name: String,
        owner: String,
        repository: String,
    },

    #[error(
        "the workflow {workflow} is not allowed to publish {name}; allowed: {allowed}. Publish from one of those, \
         or ask an administrator to add it in {owners_file} in the storage repository"
    )]
    #[diagnostic(code(publish::workflow_not_allowed))]
    #[http_status(403)]
    WorkflowNotAllowed {
        workflow: String,
        name: String,
        allowed: String,
        owners_file: String,
    },

    #[error(
        "{name} can only be published from a job in the `{environment}` GitHub environment; add `environment: \
         {environment}` to the publishing job"
    )]
    #[diagnostic(code(publish::environment_required))]
    #[http_status(403)]
    EnvironmentRequired { name: String, environment: String },

    #[error(
        "{name} cannot be published from {git_ref}: {owners_file} allows only {allowed}; publish from one of those \
         refs, or ask an administrator to change publish_refs"
    )]
    #[diagnostic(code(publish::ref_not_allowed))]
    #[http_status(403)]
    RefNotAllowed {
        name: String,
        git_ref: String,
        allowed: String,
        owners_file: String,
    },

    #[error(
        "{name} cannot be published from a workflow triggered by `{event}`: only push, release and \
         workflow_dispatch are allowed, because each needs Write access to the repository. Other events, such as \
         pull_request_target, issue_comment, pull_request, workflow_run, schedule, merge_group and \
         repository_dispatch, can run a workflow for people without it. Trigger the publish workflow by pushing a \
         tag, publishing a release or running it by hand"
    )]
    #[diagnostic(code(publish::trigger_not_allowed))]
    #[http_status(403)]
    TriggerNotAllowed { name: String, event: String },

    #[error(
        "{actor} started this workflow, but publishing {name} needs Write access to {repository} (permission to \
         create releases), and {actor} does not have it. {advice}, or have someone with Write access run the \
         workflow"
    )]
    #[diagnostic(code(publish::actor_cannot_release))]
    #[http_status(403)]
    ActorCannotRelease {
        actor: String,
        name: String,
        #[extension]
        repository: String,
        advice: String,
    },

    #[error(
        "the first publish of {name} must come from the repository in its Cargo.toml `package.repository` \
         ({declared}), but this workflow is in {repository}; set `package.repository` to \
         https://github.com/{repository}, or publish from the repository it names"
    )]
    #[diagnostic(code(publish::first_publish_repository))]
    #[http_status(403)]
    FirstPublishRepository {
        name: String,
        declared: String,
        repository: String,
    },

    #[error(
        "registry tokens from the OIDC exchange are read-only; publish with the cargo-credential-privatecrates \
         credential provider, which requests an OIDC token bound to the crate"
    )]
    #[diagnostic(code(publish::registry_token_read_only))]
    #[http_status(403)]
    RegistryTokenReadOnly,

    // --- Publishing: what is published ---
    #[error(
        "{name} {version} is already published; versions cannot be replaced, even when yanked. Publish a new \
         version"
    )]
    #[diagnostic(code(publish::version_exists))]
    #[http_status(409)]
    VersionExists { name: String, version: String },

    #[error(
        "a crate named {name} exists on crates.io. A dependency that forgets `registry = \"{slug}\"` would get \
         that crate instead of yours. Choose another name, or set name_clash = \"warn\" in privatecrates.toml"
    )]
    #[diagnostic(code(publish::name_on_crates_io))]
    #[http_status(403)]
    NameOnCratesIo { name: String, slug: String },

    #[error(
        "`{name}` is the same crate name as `{existing}` in this registry: Cargo treats - and _ alike. Publish \
         `{existing}` from its owning repository, or choose another name"
    )]
    #[diagnostic(code(publish::name_taken))]
    #[http_status(403)]
    NameTaken { name: String, existing: String },

    #[error("could not check whether this name exists on crates.io; please try again")]
    #[diagnostic(code(publish::crates_io_unavailable))]
    #[http_status(503)]
    CratesIoUnavailable,

    #[error(
        "the dependency {name} is not in this registry; publish it here first, or depend on it from crates.io"
    )]
    #[diagnostic(code(publish::dependency_not_found))]
    #[http_status(400)]
    DependencyNotFound { name: String },

    #[error(
        "the dependency {name} is not in this registry, or this workflow run cannot read it: a run reads its own \
         repository's crates and those of repositories the person who started it can read, and a run a bot starts, \
         such as Dependabot's or Renovate's, reads only its own repository's crates. Publish {name} here first, have \
         someone who can read its repository start the run, or set ci_read = \"organisation\" in privatecrates.toml"
    )]
    #[diagnostic(code(publish::workflow_dependency_not_found))]
    #[http_status(400)]
    WorkflowDependencyNotFound { name: String },

    #[error(
        "the dependency {name} is from another registry ({registry}); only this registry and crates.io are \
         allowed. Publish {name} to this registry, or depend on it from crates.io"
    )]
    #[diagnostic(code(publish::dependency_registry))]
    #[http_status(400)]
    DependencyRegistry { name: String, registry: String },

    // --- Publishing: storage ---
    #[error("{name} was created by another publish at the same moment; try again")]
    #[diagnostic(code(publish::created_concurrently))]
    #[http_status(409)]
    CreatedConcurrently { name: String },

    #[error(
        "{name} {version} was published by another publish at the same moment; if that was yours there is nothing \
         to do, otherwise publish a new version"
    )]
    #[diagnostic(code(publish::published_concurrently))]
    #[http_status(409)]
    PublishedConcurrently { name: String, version: String },

    #[error(
        "{name} {version} already has an immutable release with different contents, left by an earlier publish \
         that did not finish. That version can never be used; publish a new version"
    )]
    #[diagnostic(code(publish::release_conflict))]
    #[http_status(409)]
    ReleaseConflict { name: String, version: String },

    #[error(
        "{name} {version} already has an immutable release holding this .crate but not its provenance, left by an \
         earlier publish that did not finish. A release cannot be changed, so that version can never be published \
         from a workflow; publish a new version"
    )]
    #[diagnostic(code(publish::release_without_provenance))]
    #[http_status(409)]
    ReleaseWithoutProvenance { name: String, version: String },

    #[error(
        "GitHub's checksum of the uploaded .crate does not match; no version was published. Please try again"
    )]
    #[diagnostic(code(publish::digest_mismatch))]
    #[http_status(502)]
    DigestMismatch,

    #[error(
        "immutable releases are not enabled on {repository}, so published crates could be altered. An \
         organisation administrator must enable them (repository Settings → General → Releases), then publish \
         again; no version was published"
    )]
    #[diagnostic(code(publish::immutable_releases_disabled))]
    #[http_status(424)]
    ImmutableReleasesDisabled {
        #[extension]
        repository: String,
    },

    #[error(
        "the index file for {name} was changed outside the registry, so {name} cannot be read, published or yanked; \
         ask an administrator to restore the file to the registry's last commit of it"
    )]
    #[diagnostic(code(registry::index_not_trusted))]
    #[http_status(409)]
    IndexNotTrusted { name: String },

    #[error("the index kept changing; please try again")]
    #[diagnostic(code(registry::index_contention))]
    #[http_status(409)]
    IndexContention,

    // --- Webhooks ---
    #[error("webhooks are not configured on this server: WEBHOOK_SECRET is not set")]
    #[diagnostic(code(webhook::not_configured))]
    #[http_status(503)]
    WebhooksNotConfigured,

    #[error("the webhook's X-Hub-Signature-256 is missing or does not match")]
    #[diagnostic(code(webhook::signature_invalid))]
    #[http_status(401)]
    WebhookSignatureInvalid,

    #[error("the webhook payload is invalid: {reason}")]
    #[diagnostic(code(webhook::payload_invalid))]
    #[http_status(400)]
    WebhookPayloadInvalid { reason: String },
    // --- Billing ---
    #[error(
        "the {org} registry has stopped: the organisation has more members than PrivateCrates' free limit, and \
         its trial or subscription has ended, was cancelled or went unpaid. An organisation admin can subscribe \
         at {account_url}"
    )]
    #[diagnostic(code(billing::subscription_inactive))]
    #[http_status(402)]
    SubscriptionInactive {
        org: String,
        #[extension]
        account_url: String,
    },

    #[error(
        "the {org} registry has stopped: the organisation has more members than PrivateCrates' free limit, and \
         its free trial has not started. An organisation admin can start it, with no card, at {account_url}"
    )]
    #[diagnostic(code(billing::trial_not_started))]
    #[http_status(402)]
    TrialNotStarted {
        org: String,
        #[extension]
        account_url: String,
    },

    #[error(
        "the {org} registry has stopped: the organisation has more members than PrivateCrates' free limit, and an \
         organisation admin must accept the PrivateCrates terms, version {version}, to start its trial or \
         subscribe. Read them at {terms_url}, then accept them at {account_url}"
    )]
    #[diagnostic(code(billing::terms_not_accepted))]
    #[http_status(402)]
    BillingTermsNotAccepted {
        org: String,
        #[extension]
        version: &'static str,
        #[extension]
        terms_url: String,
        #[extension]
        account_url: String,
    },

    #[error(
        "a trial, a subscription or the billing portal for {org} needs an organisation admin to accept the \
         PrivateCrates terms, version {version}, first. Read them at {terms_url}, then accept them at {account_url}"
    )]
    #[diagnostic(code(billing::terms_required))]
    #[http_status(409)]
    BillingTermsRequired {
        org: String,
        #[extension]
        version: &'static str,
        #[extension]
        terms_url: String,
        #[extension]
        account_url: String,
    },

    #[error(
        "publishing to the {org} registry has stopped: its PrivateCrates trial or subscription has ended. Builds can \
         still read its crates until {reads_until}. An organisation admin can subscribe at {account_url}"
    )]
    #[diagnostic(code(billing::publishing_paused))]
    #[http_status(402)]
    PublishingPaused {
        org: String,
        #[extension]
        reads_until: String,
        #[extension]
        account_url: String,
    },

    #[error(
        "billing is not set up on this server, so every registry on it is free; there is nothing to pay"
    )]
    #[diagnostic(code(billing::not_configured))]
    #[http_status(503)]
    BillingNotConfigured,

    #[error("PrivateCrates is free during the preview; there is nothing to pay")]
    #[diagnostic(code(billing::preview))]
    #[http_status(409)]
    BillingPreview,

    #[error("{org} already has a subscription; manage it from the billing portal")]
    #[diagnostic(code(billing::already_subscribed))]
    #[http_status(409)]
    AlreadySubscribed { org: String },

    #[error("{org} has already had its free trial; subscribe with a card instead")]
    #[diagnostic(code(billing::trial_used))]
    #[http_status(409)]
    TrialUsed { org: String },

    #[error(
        "{account} is a personal account, and PrivateCrates is always free for personal accounts; nothing to pay"
    )]
    #[diagnostic(code(billing::personal_account))]
    #[http_status(409)]
    PersonalAccountFree { account: String },

    #[error("{org} has at most {limit} members, so PrivateCrates is free for it; nothing to pay")]
    #[diagnostic(code(billing::free_plan))]
    #[http_status(409)]
    FreePlan {
        org: String,
        #[extension]
        limit: u64,
    },

    #[error("{org} can start a free trial with no card; start that instead")]
    #[diagnostic(code(billing::trial_available))]
    #[http_status(409)]
    TrialAvailable { org: String },

    #[error(
        "starting the trial needs a valid billing email, so that the reminder before the trial ends reaches \
         someone; send one as `billing_email`, such as billing@example.com"
    )]
    #[diagnostic(code(billing::email_invalid))]
    #[http_status(400)]
    BillingEmailInvalid,

    #[error("{org} has no subscription yet; start one first")]
    #[diagnostic(code(billing::no_subscription))]
    #[http_status(409)]
    NoSubscription { org: String },

    #[error(
        "a request to Stripe failed; please try again. If it keeps failing, see https://status.privatecrates.dev"
    )]
    #[diagnostic(code(billing::stripe_failed))]
    #[http_status(502)]
    Stripe {
        #[source]
        source: Arc<BillingError>,
    },

    #[error("the Stripe webhook is invalid: {reason}")]
    #[diagnostic(code(billing::webhook_invalid))]
    #[http_status(400)]
    StripeWebhookInvalid { reason: String },

    // --- The website's account API ---
    #[error("you are not signed in; sign in with GitHub first")]
    #[diagnostic(code(account::sign_in_required))]
    #[http_status(401)]
    SignInRequired,

    #[error(
        "the account API accepts only a PrivateCrates sign-in token (`ghu_…`); other GitHub tokens are refused \
         here, as they are usually far broader than it needs. Run `cargo privatecrates login` for one"
    )]
    #[diagnostic(code(account::token_not_accepted))]
    #[http_status(401)]
    AccountTokenNotAccepted,

    #[error(
        "this request must come from the PrivateCrates website; open the page from the website and try again. A \
         browser extension that rewrites requests can cause this"
    )]
    #[diagnostic(code(account::cross_site_request))]
    #[http_status(403)]
    CrossSiteRequest,

    #[error(
        "this sign-in link has expired or was started in another browser; please sign in again"
    )]
    #[diagnostic(code(account::sign_in_state_invalid))]
    #[http_status(400)]
    SignInStateInvalid,

    #[error("GitHub did not complete the sign-in; please try again")]
    #[diagnostic(code(account::sign_in_failed))]
    #[http_status(400)]
    SignInFailed,

    #[error(
        "you are not a member of a GitHub organisation called {org}, or it has not installed the PrivateCrates \
         reader App; check the name, then install the reader App on {org} from the account page, or ask an owner \
         of {org} to install it"
    )]
    #[diagnostic(code(account::org_not_found))]
    #[http_status(404)]
    OrgNotFound { org: String },

    #[error("only admins of the {org} organisation can do this; ask one of them")]
    #[diagnostic(code(account::admin_required))]
    #[http_status(403)]
    AdminRequired { org: String },

    #[error(
        "a registry name must be 1 to 63 lowercase letters, digits or hyphens, and cannot start or end with a \
         hyphen; choose one that is"
    )]
    #[diagnostic(code(account::slug_invalid))]
    #[http_status(400)]
    SlugInvalid,

    #[error("the registry name {slug} is reserved; choose another")]
    #[diagnostic(code(account::slug_reserved))]
    #[http_status(400)]
    SlugReserved { slug: String },

    #[error(
        "privatecrates.toml already exists in {repository}, so settings are not changed here; open a pull \
         request to that file instead"
    )]
    #[diagnostic(code(account::settings_exist))]
    #[http_status(409)]
    SettingsExist {
        #[extension]
        repository: String,
    },

    #[error(
        "new registries are paused for now; existing registries are unaffected. Write to {CONTACT_EMAIL} to be \
         told when they open"
    )]
    #[diagnostic(code(account::new_registries_paused))]
    #[http_status(403)]
    NewRegistriesPaused,

    #[error(
        "creating a registry needs an organisation admin to accept the PrivateCrates terms; read them at \
         {terms_url}, then send `accept_terms` with the current version, {version}"
    )]
    #[diagnostic(code(account::terms_not_accepted))]
    #[http_status(400)]
    TermsNotAccepted {
        #[extension]
        version: &'static str,
        #[extension]
        terms_url: String,
    },

    #[error("{org} has no registry yet; set it up from the account page, which accepts its terms")]
    #[diagnostic(code(account::not_set_up))]
    #[http_status(409)]
    NotSetUp { org: String },

    #[error(
        "the storage App is not installed on the storage repository of {org} alone; in the installation's \
         settings choose Only select repositories, select the storage repository, then set up the registry again"
    )]
    #[diagnostic(code(account::storage_not_ready))]
    #[http_status(409)]
    StorageNotReady { org: String },

    // --- The compliance dashboard ---
    #[error(
        "{org} has no registry yet, so there is nothing to report; set one up at {account_url}"
    )]
    #[diagnostic(code(compliance::not_set_up))]
    #[http_status(404)]
    ComplianceNotSetUp {
        org: String,
        #[extension]
        account_url: String,
    },

    #[error("too many sign-ins with new tokens at once; please try again in {seconds} seconds")]
    #[diagnostic(code(auth::too_many_new_tokens))]
    #[http_status(429)]
    TooManyNewTokens {
        seconds: u64,
        #[http_header("Retry-After")]
        retry_after: HeaderValue,
    },

    // --- The request itself ---
    #[error(
        "PrivateCrates has just started and is still loading its registries; please try again in a second"
    )]
    #[diagnostic(code(server::starting))]
    #[http_status(503)]
    Starting {
        #[http_header("Retry-After")]
        retry_after: HeaderValue,
    },

    #[error("the server is busy; please try again in a second")]
    #[diagnostic(code(request::overloaded))]
    #[http_status(503)]
    Overloaded {
        #[http_header("Retry-After")]
        retry_after: HeaderValue,
    },

    #[error("the request took more than {seconds} seconds, so it was stopped; please try again")]
    #[diagnostic(code(request::timeout))]
    #[http_status(504)]
    RequestTimeout { seconds: u64 },

    #[error(
        "the request body is larger than the limit of {limit} bytes; send a smaller one. For a .crate file, trim \
         the package with `package.include` or `package.exclude` in Cargo.toml"
    )]
    #[diagnostic(code(request::body_too_large))]
    #[http_status(413)]
    BodyTooLarge {
        #[extension]
        limit: u64,
    },

    #[error(
        "no part of the request body arrived for {seconds} seconds, so the request was stopped; please try again"
    )]
    #[diagnostic(code(request::body_stalled))]
    #[http_status(408)]
    BodyStalled { seconds: u64 },

    #[error("compressed request bodies are not accepted; send the body without a Content-Encoding")]
    #[diagnostic(code(request::compressed_body))]
    #[http_status(415)]
    CompressedBody,

    // --- GitHub and internal ---
    #[error("GitHub's rate limit was reached; please try again in {seconds} seconds")]
    #[diagnostic(code(github::rate_limited))]
    #[http_status(503)]
    GitHubRateLimited {
        seconds: u64,
        /// The same, for Cargo, which retries a 503 by itself.
        #[http_header("Retry-After")]
        retry_after: HeaderValue,
    },

    /// GitHub answered 5xx or could not be reached: [`GitHubError::is_unavailable`].
    #[error(
        "GitHub is not answering right now; please try again in {seconds} seconds. If it keeps failing, see \
         https://status.privatecrates.dev"
    )]
    #[diagnostic(code(github::unavailable))]
    #[http_status(503)]
    GitHubUnavailable {
        seconds: u64,
        /// The same, for Cargo, which retries a 503 by itself.
        #[http_header("Retry-After")]
        retry_after: HeaderValue,
        #[source]
        source: GitHubError,
    },

    #[error(
        "a request to GitHub failed; please try again. If it keeps failing, see https://status.privatecrates.dev"
    )]
    #[diagnostic(code(github::request_failed))]
    #[http_status(502)]
    GitHub {
        #[source]
        source: GitHubError,
    },

    /// A file in the storage repository past the most the server reads of one ([`GitHubError::TooLarge`]): the same
    /// request meets the same file, so it is a 4xx, which Cargo and browsers do not retry.
    #[error(
        "a file in the organisation's storage repository is larger than the {max_bytes} bytes PrivateCrates reads, so \
         this can't be answered; trying again won't help. An administrator of the organisation can remove or shrink \
         the file"
    )]
    #[diagnostic(code(github::too_large))]
    #[http_status(422)]
    StorageFileTooLarge {
        #[extension]
        max_bytes: u64,
    },

    /// GitHub refuses one of our Apps, or tenants are not discovered yet. Never says which App: that is for the
    /// log, not the caller.
    #[error("PrivateCrates can't reach GitHub with its App right now; try again in a few minutes")]
    #[diagnostic(code(github::app_unavailable))]
    #[http_status(503)]
    GitHubAppUnavailable,

    #[error("our records are unavailable, so nothing was changed; please try again")]
    #[diagnostic(code(records::unavailable))]
    #[http_status(503)]
    Records {
        #[source]
        source: Arc<RecordsError>,
    },

    /// The log shows what failed, as the error's source; the caller never sees it.
    #[error(
        "internal error; please try again. If it keeps failing, see https://status.privatecrates.dev"
    )]
    #[diagnostic(code(registry::internal))]
    Internal {
        #[source]
        source: InternalReason,
    },
}

impl ApiError {
    pub fn token_required(login_url: String) -> Self {
        let challenge = HeaderValue::from_str(&format!("Cargo login_url=\"{login_url}\""))
            .unwrap_or_else(|_| HeaderValue::from_static("Cargo"));
        Self::TokenRequired {
            login_url,
            challenge,
        }
    }

    pub fn internal(reason: &'static str) -> Self {
        Self::Internal {
            source: InternalReason(reason),
        }
    }
}

/// What failed inside, in fixed words: the type refuses a crate's or an organisation's name, so the log can't carry
/// one.
#[derive(Debug, Clone)]
pub struct InternalReason(&'static str);

impl std::fmt::Display for InternalReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for InternalReason {}

/// How long a caller is asked to wait when GitHub is down, its OIDC signing keys can't be fetched, or Cloud KMS can't
/// sign a registry token. Neither gives a time when it is down; 30 s lets Cargo's own retries try again within a CI
/// job.
const GITHUB_UNAVAILABLE_RETRY_SECS: u64 = 30;

impl From<GitHubError> for ApiError {
    fn from(e: GitHubError) -> Self {
        match e {
            GitHubError::Sso { url } => Self::SsoRequired { url },
            GitHubError::Unauthorized => Self::TokenRejected,
            GitHubError::AppRefused { .. } => Self::GitHubAppUnavailable,
            GitHubError::RateLimited { retry_after } => Self::GitHubRateLimited {
                seconds: retry_after,
                retry_after: HeaderValue::from(retry_after),
            },
            GitHubError::TooLarge { max_bytes } => Self::StorageFileTooLarge { max_bytes },
            source if source.is_unavailable() => Self::GitHubUnavailable {
                seconds: GITHUB_UNAVAILABLE_RETRY_SECS,
                retry_after: HeaderValue::from(GITHUB_UNAVAILABLE_RETRY_SECS),
                source,
            },
            source => Self::GitHub { source },
        }
    }
}

/// Before tenants are discovered no answer about an organisation or a registry can be trusted, and every name
/// answers the same, so none can be probed. A request reaches this while discovering only once its wait for the
/// first discovery ran out, so it is asked to come back shortly.
impl From<NotDiscovered> for ApiError {
    fn from(reason: NotDiscovered) -> Self {
        match reason {
            NotDiscovered::Discovering => Self::Starting {
                retry_after: HeaderValue::from(1u64),
            },
            NotDiscovered::Refused(_) | NotDiscovered::Failed => Self::GitHubAppUnavailable,
        }
    }
}

impl From<DiscoveryError> for ApiError {
    fn from(e: DiscoveryError) -> Self {
        match e {
            DiscoveryError::GitHub { source } => source.into(),
            DiscoveryError::Records { source } => Self::Records { source },
        }
    }
}

impl From<RefreshError> for ApiError {
    fn from(e: RefreshError) -> Self {
        match e {
            RefreshError::GitHub { source } => source.into(),
            RefreshError::Truncated => Self::internal("the storage tree is too large to list"),
            RefreshError::ArchiveUnreadable { .. } => {
                Self::internal("the storage repository's archive is not a readable tar.gz")
            }
        }
    }
}

impl From<BillingError> for ApiError {
    fn from(source: BillingError) -> Self {
        Self::Stripe {
            source: Arc::new(source),
        }
    }
}

impl From<RecordsError> for ApiError {
    fn from(source: RecordsError) -> Self {
        Self::Records {
            source: Arc::new(source),
        }
    }
}

/// KMS being down is worth a retry; anything else about the key is ours to fix, and the log says what.
impl From<RegistryTokenError> for ApiError {
    fn from(e: RegistryTokenError) -> Self {
        match e {
            RegistryTokenError::Kms { source } if source.is_unavailable() => {
                Self::TokenSigningUnavailable {
                    seconds: GITHUB_UNAVAILABLE_RETRY_SECS,
                    retry_after: HeaderValue::from(GITHUB_UNAVAILABLE_RETRY_SECS),
                    source,
                }
            }
            e => {
                log::error!(error:% = crate::log_chain::LogChain(&e); "signing a registry token failed");
                Self::internal("signing a registry token failed")
            }
        }
    }
}

impl From<OidcError> for ApiError {
    fn from(e: OidcError) -> Self {
        match e {
            OidcError::Invalid { reason } => Self::OidcTokenInvalid { reason },
            OidcError::Keys { source } => Self::OidcKeysUnavailable {
                retry_after: HeaderValue::from(GITHUB_UNAVAILABLE_RETRY_SECS),
                source: Arc::new(source),
            },
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = self.http_status();
        let code = self.code().map(|c| c.to_string());
        if status.is_server_error() {
            log::error!(code:? = code, status = status.as_u16(), error:% = crate::log_chain::LogChain(&self); "request failed");
        }
        let body =
            Json(serde_json::json!({ "errors": [{ "detail": self.to_string(), "code": code }] }));
        let mut response = (status, body).into_response();
        response.headers_mut().extend(self.http_headers());
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log_chain::LogChain;
    use axum::http::{StatusCode, header};

    #[tokio::test]
    async fn responses_use_cargos_format() {
        let response =
            ApiError::token_required("https://acme.privatecrates.dev/login".into()).into_response();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response.headers()[header::WWW_AUTHENTICATE],
            "Cargo login_url=\"https://acme.privatecrates.dev/login\""
        );
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            body["errors"][0]["detail"],
            "this registry needs a token; see https://acme.privatecrates.dev/login"
        );
        assert_eq!(body["errors"][0]["code"], "auth::token_required");
    }

    #[test]
    fn the_paused_message_names_the_contact_address() {
        assert!(
            ApiError::NewRegistriesPaused
                .to_string()
                .contains(CONTACT_EMAIL)
        );
    }

    #[test]
    fn github_errors_map_to_specific_errors() {
        let sso: ApiError = GitHubError::Sso { url: "u".into() }.into();
        assert!(matches!(sso, ApiError::SsoRequired { .. }));
        assert_eq!(sso.http_status(), StatusCode::FORBIDDEN);
        let other: ApiError = GitHubError::NotFound.into();
        assert_eq!(other.http_status(), StatusCode::BAD_GATEWAY);
        assert!(
            other
                .into_response()
                .headers()
                .get(header::RETRY_AFTER)
                .is_none()
        );
        let down: ApiError = GitHubError::Status {
            status: StatusCode::SERVICE_UNAVAILABLE,
            request_id: crate::github::RequestId::from_header(
                &header::HeaderMap::new(),
                "x-github-request-id",
            ),
        }
        .into();
        assert!(matches!(
            down,
            ApiError::GitHubUnavailable { seconds: 30, .. }
        ));
        let response = down.into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()[header::RETRY_AFTER], "30");
    }

    #[test]
    fn a_storage_file_too_large_is_not_retryable() {
        let too_large = ApiError::from(GitHubError::TooLarge { max_bytes: 5 });
        assert!(matches!(
            too_large,
            ApiError::StorageFileTooLarge { max_bytes: 5 }
        ));
        assert_eq!(
            too_large.code().map(|c| c.to_string()).as_deref(),
            Some("github::too_large")
        );
        let response = too_large.into_response();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert!(response.headers().get(header::RETRY_AFTER).is_none());
    }

    #[test]
    fn not_discovered_answers_starting_or_app_unavailable() {
        for (reason, code, retry_after) in [
            (NotDiscovered::Discovering, "server::starting", Some("1")),
            (
                NotDiscovered::Refused(crate::github::AppKind::Reader),
                "github::app_unavailable",
                None,
            ),
            (NotDiscovered::Failed, "github::app_unavailable", None),
        ] {
            let error = ApiError::from(reason);
            assert_eq!(
                error.code().map(|c| c.to_string()).as_deref(),
                Some(code),
                "{reason:?}"
            );
            let response = error.into_response();
            assert_eq!(
                response.status(),
                StatusCode::SERVICE_UNAVAILABLE,
                "{reason:?}"
            );
            let header = response.headers().get(header::RETRY_AFTER);
            assert_eq!(
                header.map(|h| h.to_str().unwrap()),
                retry_after,
                "{reason:?}"
            );
        }
    }

    #[test]
    fn only_kms_being_down_asks_for_a_retry_of_token_signing() {
        for (source, status, retry_after) in [
            (
                KmsError::Sign {
                    status: StatusCode::SERVICE_UNAVAILABLE,
                },
                StatusCode::SERVICE_UNAVAILABLE,
                Some("30"),
            ),
            (
                KmsError::Sign {
                    status: StatusCode::FORBIDDEN,
                },
                StatusCode::INTERNAL_SERVER_ERROR,
                None,
            ),
            (
                KmsError::Malformed { reason: "r" },
                StatusCode::INTERNAL_SERVER_ERROR,
                None,
            ),
        ] {
            let shown = format!("{source:?}");
            let response = ApiError::from(RegistryTokenError::Kms { source }).into_response();
            assert_eq!(response.status(), status, "{shown}");
            assert_eq!(
                response
                    .headers()
                    .get(header::RETRY_AFTER)
                    .map(|h| h.to_str().unwrap()),
                retry_after,
                "{shown}"
            );
        }
    }

    #[tokio::test]
    async fn oidc_keys_unavailable_says_when_to_retry() {
        let source =
            crate::http_error::HttpError::from(crate::http_error::tests::refused_request().await);
        let response = ApiError::from(OidcError::Keys { source }).into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()[header::RETRY_AFTER], "30");
    }

    #[tokio::test]
    async fn the_5xx_log_names_no_repository() {
        use crate::http_error::tests::{refused_request, undecodable_answer};
        let logged =
            |e: reqwest::Error| LogChain(&ApiError::from(GitHubError::from(e))).to_string();
        assert_eq!(
            logged(undecodable_answer().await),
            "a request to GitHub failed; please try again. If it keeps failing, see \
             https://status.privatecrates.dev: request failed: the answer did not have the expected shape"
        );
        let refused = logged(refused_request().await);
        assert!(
            refused.starts_with(
                "GitHub is not answering right now; please try again in 30 seconds. If it keeps failing, see \
                 https://status.privatecrates.dev: request failed: error sending request: "
            ),
            "{refused}"
        );
        assert_eq!(
            refused.matches("error sending request").count(),
            1,
            "{refused}"
        );
        assert!(!refused.contains("sentinel"), "{refused}");
    }

    /// Codes only a machine reads, so no person acts on their message.
    const EXEMPT: &[(&str, &str)] = &[
        (
            "webhook::not_configured",
            "answers GitHub's webhook delivery",
        ),
        (
            "webhook::signature_invalid",
            "answers GitHub's webhook delivery",
        ),
        (
            "webhook::payload_invalid",
            "answers GitHub's webhook delivery",
        ),
        (
            "billing::webhook_invalid",
            "answers Stripe's webhook delivery",
        ),
    ];

    fn api_errors() -> Vec<(String, String)> {
        apollo_errors::error_catalog()
            .into_iter()
            .filter(|e| e.type_name == "ApiError")
            .flat_map(|e| e.variants)
            .map(|v| (v.code.default.to_string(), v.message.to_string()))
            .collect()
    }

    #[test]
    fn every_error_names_a_next_step() {
        let errors = api_errors();
        for (code, _) in EXEMPT {
            assert!(
                errors.iter().any(|(c, _)| c == code),
                "{code} is exempt but no longer in the catalog; remove it from EXEMPT"
            );
        }
        let missing: Vec<String> = errors
            .iter()
            .filter(|(code, _)| !EXEMPT.iter().any(|(c, _)| c == code))
            .filter_map(|(code, message)| {
                privatecrates_testkit::next_step(message)
                    .err()
                    .map(|why| format!("{code}: {why}: \"{message}\""))
            })
            .collect();
        assert!(
            missing.is_empty(),
            "these errors say what happened but not what to do next; add \"; <instruction>\" to each:\n{}",
            missing.join("\n")
        );
    }

    #[test]
    fn an_internal_error_logs_its_reason() {
        assert_eq!(
            LogChain(&ApiError::internal("an index file is corrupt")).to_string(),
            "internal error; please try again. If it keeps failing, see https://status.privatecrates.dev: an index \
             file is corrupt"
        );
    }
}

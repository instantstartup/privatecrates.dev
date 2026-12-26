//! The layout of a tenant's storage repository (SPEC §5), shared by the server and the verifier.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const SETTINGS_PATH: &str = "privatecrates.toml";
pub const INDEX_DIR: &str = "index/";
pub const OWNERS_DIR: &str = "owners/";

/// `owners/{name}.toml`: the repository that governs a crate (SPEC §6.2).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Owner {
    pub repository_id: u64,
    pub repository: String,
    /// The workflow files in the owning repository that may publish. Empty (a crate first published from a
    /// developer's machine) means any of them.
    #[serde(default)]
    pub publish_workflows: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publish_environment: Option<String>,
    /// The git refs a workflow run may publish from, such as `refs/tags/*`. Empty means any. An entry ending in `*`
    /// matches every ref starting with what comes before it; any other entry matches only itself.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub publish_refs: Vec<String>,
    #[serde(default)]
    pub allow_manual_publish: bool,
    /// GitHub App bots, such as `release-please[bot]`, whose workflow runs may publish although a bot cannot be
    /// given Write access to the repository, each matched by its account id. Every other actor needs it, and
    /// `github-actions[bot]` cannot be listed (SPEC §6.4).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub publish_bots: Vec<PublishBot>,
}

/// A bot in `publish_bots`: `login` is for people reading the file, `id` decides.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PublishBot {
    pub login: String,
    pub id: u64,
}

/// The account id of `github-actions[bot]`, which acts for every workflow run of every repository.
pub const GITHUB_ACTIONS_BOT_ID: u64 = 41898282;

/// What a workflow run's actor is to the publish rule (SPEC §6.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BotStanding {
    /// Not a bot: it needs Write access.
    Person,
    /// `github-actions[bot]`, which no owners file can allow.
    Shared,
    /// A bot whose id the owners file lists.
    Listed,
    /// A bot whose id the owners file does not list, or a crate with no owners file yet.
    NotListed,
}

/// Whether `actor`, account `actor_id`, may publish as a bot `owner` lists. The id alone decides: a login can be
/// taken again by another account.
pub fn bot_standing(owner: Option<&Owner>, actor: &str, actor_id: u64) -> BotStanding {
    if !actor.ends_with("[bot]") {
        BotStanding::Person
    } else if actor_id == GITHUB_ACTIONS_BOT_ID {
        BotStanding::Shared
    } else if owner.is_some_and(|o| o.publish_bots.iter().any(|bot| bot.id == actor_id)) {
        BotStanding::Listed
    } else {
        BotStanding::NotListed
    }
}

impl Owner {
    /// Whether a workflow file of the owning repository may publish (SPEC §6.2).
    pub fn allows_workflow(&self, workflow: &str) -> bool {
        self.publish_workflows.is_empty() || self.publish_workflows.iter().any(|w| w == workflow)
    }

    /// Whether a workflow run on `git_ref` may publish (SPEC §6.2). Git refs are case-sensitive.
    pub fn allows_ref(&self, git_ref: &str) -> bool {
        self.publish_refs.is_empty()
            || self
                .publish_refs
                .iter()
                .any(|pattern| match pattern.strip_suffix('*') {
                    Some(prefix) => git_ref.starts_with(prefix),
                    None => git_ref == pattern,
                })
    }
}

pub fn owner_path(name: &str) -> String {
    format!("{OWNERS_DIR}{}.toml", name.to_ascii_lowercase())
}

/// The crate an owners file path is for, lowercased.
pub fn owner_name(path: &str) -> Option<String> {
    path.strip_prefix(OWNERS_DIR)?
        .strip_suffix(".toml")
        .filter(|n| !n.is_empty() && !n.contains('/'))
        .map(str::to_ascii_lowercase)
}

pub fn index_path(name: &str) -> String {
    format!("{INDEX_DIR}{}", crate::index::path(name))
}

pub fn release_tag(name: &str, version: &str) -> String {
    format!("{}-{version}", name.to_ascii_lowercase())
}

pub fn crate_asset_name(name: &str, version: &str) -> String {
    format!("{}.crate", release_tag(name, version))
}

pub fn provenance_asset_name(name: &str, version: &str) -> String {
    format!("{}.provenance.jwt", release_tag(name, version))
}

/// A repository's own settings in `privatecrates.toml` (`[repositories.<name>]`), overriding the defaults.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RepositorySettings {
    pub allow_manual_publish: Option<bool>,
}

/// Whether crates in a repository may be published from a developer's machine (SPEC §6.4): the setting of the first
/// of `names` (`owner/name`: the current name, then earlier ones) that has its own, else the default. A key is a
/// repository's name, with or without the organisation.
pub fn manual_publish_allowed(
    default: bool,
    repositories: &BTreeMap<String, RepositorySettings>,
    names: &[&str],
) -> bool {
    names
        .iter()
        .find_map(|full_name| {
            let name = full_name.rsplit('/').next().unwrap_or(full_name);
            repositories
                .iter()
                .find(|(key, _)| {
                    key.eq_ignore_ascii_case(full_name) || key.eq_ignore_ascii_case(name)
                })
                .and_then(|(_, settings)| settings.allow_manual_publish)
        })
        .unwrap_or(default)
}

/// The publishing settings of `privatecrates.toml`, read leniently (other settings are ignored), for the verifier.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct PublishSettings {
    #[serde(default)]
    pub allow_manual_publish: bool,
    #[serde(default)]
    pub repositories: BTreeMap<String, RepositorySettings>,
}

impl PublishSettings {
    pub fn allows_manual_publish(&self, names: &[&str]) -> bool {
        manual_publish_allowed(self.allow_manual_publish, &self.repositories, names)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_and_names() {
        assert_eq!(owner_path("Story_Engine"), "owners/story_engine.toml");
        assert_eq!(
            owner_name("owners/story_engine.toml").as_deref(),
            Some("story_engine")
        );
        assert_eq!(owner_name("owners/x/y.toml"), None);
        assert_eq!(owner_name("owners/.toml"), None);
        assert_eq!(index_path("story_engine"), "index/st/or/story_engine");
        assert_eq!(release_tag("Story_Engine", "0.2.0"), "story_engine-0.2.0");
        assert_eq!(crate_asset_name("a", "1.0.0"), "a-1.0.0.crate");
        assert_eq!(
            provenance_asset_name("a", "1.0.0"),
            "a-1.0.0.provenance.jwt"
        );
    }

    #[test]
    fn allowed_workflows() {
        let mut owner: Owner =
            serde_json::from_str(r#"{"repository_id":5,"repository":"acme/a"}"#).unwrap();
        assert!(owner.allows_workflow("anything.yml"));
        owner.publish_workflows = vec!["release.yml".into()];
        assert!(owner.allows_workflow("release.yml"));
        assert!(!owner.allows_workflow("anything.yml"));
    }

    #[test]
    fn allowed_refs() {
        let mut owner: Owner =
            serde_json::from_str(r#"{"repository_id":5,"repository":"acme/a"}"#).unwrap();
        assert!(owner.allows_ref("refs/heads/feature"));
        assert!(
            !serde_json::to_string(&owner)
                .unwrap()
                .contains("publish_refs")
        );
        owner.publish_refs = vec!["refs/tags/*".into(), "refs/heads/main".into()];
        assert!(owner.allows_ref("refs/tags/v1"));
        assert!(owner.allows_ref("refs/heads/main"));
        assert!(!owner.allows_ref("refs/heads/main2"));
        assert!(!owner.allows_ref("refs/heads/feature"));
        assert!(!owner.allows_ref("refs/tags"));
        assert!(!owner.allows_ref("refs/Tags/v1"));
        let parsed: Owner = serde_json::from_str(&serde_json::to_string(&owner).unwrap()).unwrap();
        assert_eq!(parsed, owner);
        owner.publish_refs = vec!["*".into()];
        assert!(owner.allows_ref("refs/heads/anything"));
    }

    #[test]
    fn bot_standing_matches_by_id() {
        let owner: Owner = toml::from_str(
            "repository_id = 5\nrepository = \"acme/a\"\npublish_bots = [{ login = \"release-please[bot]\", id = 7 }, \
             { login = \"github-actions[bot]\", id = 41898282 }]\n",
        )
        .unwrap();
        for (owner, actor, id, standing) in [
            (Some(&owner), "release-please[bot]", 7, BotStanding::Listed),
            (
                Some(&owner),
                "release-please[bot]",
                8,
                BotStanding::NotListed,
            ),
            (Some(&owner), "Release-Please[bot]", 7, BotStanding::Listed),
            (
                Some(&owner),
                "github-actions[bot]",
                41898282,
                BotStanding::Shared,
            ),
            (None, "github-actions[bot]", 41898282, BotStanding::Shared),
            (Some(&owner), "renovate[bot]", 9, BotStanding::NotListed),
            (Some(&owner), "alice", 7, BotStanding::Person),
            (None, "release-please[bot]", 7, BotStanding::NotListed),
        ] {
            assert_eq!(
                bot_standing(owner, actor, id),
                standing,
                "{actor} {id} {}",
                owner.is_some()
            );
        }
        let bare: Owner =
            serde_json::from_str(r#"{"repository_id":5,"repository":"acme/a"}"#).unwrap();
        assert!(bare.publish_bots.is_empty());
        assert!(
            !serde_json::to_string(&bare)
                .unwrap()
                .contains("publish_bots")
        );
    }
}

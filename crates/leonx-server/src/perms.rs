//! Permissions, dans l'esprit des ACE de FiveM.
//!
//! Une permission est un nom à points : `command.kick`, `leonx.admin.noclip`…
//! Un motif l'accorde s'il est égal, s'il en est un préfixe complet
//! (`command` accorde `command.kick`) ou s'il vaut `*`.
//!
//! Les joueurs (par identifiant `license:…`) appartiennent à des groupes ;
//! un groupe peut hériter d'autres groupes. Tout le monde est dans `everyone`.
//! Un `deny` l'emporte toujours sur un `allow`.
//!
//! ```toml
//! [permissions.groups.moderator]
//! allow = ["command.kick", "command.tp"]
//!
//! [permissions.groups.admin]
//! inherits = ["moderator"]
//! allow = ["*"]
//!
//! [permissions.players]
//! "license:0123…" = ["admin"]
//! ```
//!
//! Les groupes donnés en jeu (`group add` dans la console) sont enregistrés
//! en base et s'ajoutent à ceux de `server.toml`.

use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

pub const EVERYONE: &str = "everyone";

#[derive(Deserialize, Debug, Clone, Default)]
#[serde(default, deny_unknown_fields)]
pub struct PermissionsConfig {
    pub groups: BTreeMap<String, GroupConfig>,
    /// Identifiant → groupes.
    pub players: BTreeMap<String, Vec<String>>,
}

#[derive(Deserialize, Debug, Clone, Default)]
#[serde(default, deny_unknown_fields)]
pub struct GroupConfig {
    pub inherits: Vec<String>,
    pub allow: Vec<String>,
    pub deny: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Permissions {
    groups: BTreeMap<String, GroupConfig>,
    /// Membres déclarés dans `server.toml` (non modifiables en jeu).
    config_members: BTreeMap<String, BTreeSet<String>>,
    /// Membres enregistrés en base (console `group add`).
    stored_members: BTreeMap<String, BTreeSet<String>>,
    /// Joueurs connectés avec un compte : identifiant du PC → compte.
    links: BTreeMap<String, String>,
}

/// `pattern` accorde-t-il `ace` ?
pub fn ace_matches(pattern: &str, ace: &str) -> bool {
    pattern == "*"
        || pattern.eq_ignore_ascii_case(ace)
        || (ace.len() > pattern.len()
            && ace.is_char_boundary(pattern.len())
            && ace[..pattern.len()].eq_ignore_ascii_case(pattern)
            && ace[pattern.len()..].starts_with('.'))
}

impl Permissions {
    pub fn new(cfg: &PermissionsConfig) -> Self {
        let mut groups = cfg.groups.clone();
        groups.entry(EVERYONE.to_string()).or_default();
        for (group, def) in &groups {
            for parent in &def.inherits {
                if !groups.contains_key(parent) {
                    tracing::warn!("permissions : le groupe `{group}` hérite de `{parent}`, qui n'existe pas");
                }
            }
        }
        let mut config_members: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (license, list) in &cfg.players {
            if !leonx_protocol::auth::is_license(license) && !leonx_protocol::account::is_account(license) {
                tracing::warn!("permissions : `{license}` n'est pas un identifiant valide (license:<40 hex> ou account:<32 hex>)");
            }
            for g in list {
                if !groups.contains_key(g) {
                    tracing::warn!("permissions : groupe `{g}` inconnu pour {license}");
                }
                config_members.entry(license.clone()).or_default().insert(g.clone());
            }
        }
        Self { groups, config_members, stored_members: BTreeMap::new(), links: BTreeMap::new() }
    }

    pub fn group_exists(&self, group: &str) -> bool {
        self.groups.contains_key(group)
    }

    pub fn group_names(&self) -> impl Iterator<Item = &String> {
        self.groups.keys()
    }

    /// Remplace les membres enregistrés en base (au démarrage).
    pub fn set_stored(&mut self, members: impl IntoIterator<Item = (String, String)>) {
        self.stored_members.clear();
        for (license, group) in members {
            self.stored_members.entry(license).or_default().insert(group);
        }
    }

    pub fn add_stored(&mut self, license: &str, group: &str) -> bool {
        self.stored_members.entry(license.to_string()).or_default().insert(group.to_string())
    }

    pub fn remove_stored(&mut self, license: &str, group: &str) -> bool {
        let removed = self.stored_members.get_mut(license).is_some_and(|s| s.remove(group));
        if self.stored_members.get(license).is_some_and(BTreeSet::is_empty) {
            self.stored_members.remove(license);
        }
        removed
    }

    pub fn in_config(&self, license: &str, group: &str) -> bool {
        self.config_members.get(license).is_some_and(|s| s.contains(group))
    }

    /// Le joueur `license` (connecté) a le compte `account` : il a aussi
    /// les groupes du compte.
    pub fn link(&mut self, license: &str, account: &str) {
        self.links.insert(license.to_string(), account.to_string());
    }

    pub fn unlink(&mut self, license: &str) {
        self.links.remove(license);
    }

    /// Groupes directs du joueur (ceux de son identifiant et de son compte),
    /// `everyone` compris.
    pub fn groups_of(&self, license: &str) -> BTreeSet<String> {
        let mut set = BTreeSet::from([EVERYONE.to_string()]);
        let ids = [Some(license), self.links.get(license).map(String::as_str)];
        for members in [&self.config_members, &self.stored_members] {
            for id in ids.iter().flatten() {
                if let Some(g) = members.get(*id) {
                    set.extend(g.iter().cloned());
                }
            }
        }
        set
    }

    /// Tous les membres connus (pour la console).
    pub fn members(&self) -> BTreeMap<String, BTreeSet<String>> {
        let mut all = self.config_members.clone();
        for (license, groups) in &self.stored_members {
            all.entry(license.clone()).or_default().extend(groups.iter().cloned());
        }
        all
    }

    /// Groupes du joueur avec leurs parents (un cycle d'héritage est ignoré).
    fn resolve(&self, license: &str) -> Vec<&GroupConfig> {
        let mut seen = BTreeSet::new();
        let mut stack: Vec<String> = self.groups_of(license).into_iter().collect();
        let mut out = Vec::new();
        while let Some(name) = stack.pop() {
            if !seen.insert(name.clone()) {
                continue;
            }
            if let Some(g) = self.groups.get(&name) {
                out.push(g);
                stack.extend(g.inherits.iter().cloned());
            }
        }
        out
    }

    pub fn is_allowed(&self, license: &str, ace: &str) -> bool {
        let groups = self.resolve(license);
        let denied = groups.iter().any(|g| g.deny.iter().any(|p| ace_matches(p, ace)));
        !denied && groups.iter().any(|g| g.allow.iter().any(|p| ace_matches(p, ace)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALICE: &str = "license:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const BOB: &str = "license:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn perms() -> Permissions {
        let cfg: PermissionsConfig = toml::from_str(
            r#"
            [groups.everyone]
            allow = ["command.help"]
            [groups.moderator]
            allow = ["command.kick", "command.tp"]
            [groups.admin]
            inherits = ["moderator", "admin"]
            allow = ["*"]
            deny = ["command.dangerous"]
            [players]
            "license:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" = ["admin"]
            "#,
        )
        .unwrap();
        Permissions::new(&cfg)
    }

    #[test]
    fn matching() {
        assert!(ace_matches("command", "command.kick"));
        assert!(ace_matches("command.kick", "command.kick"));
        assert!(!ace_matches("command.kick", "command.kickall"));
        assert!(!ace_matches("command.kick", "command"));
        assert!(ace_matches("*", "anything.at.all"));
    }

    #[test]
    fn account_groups_follow_the_player() {
        const ACC: &str = "account:cccccccccccccccccccccccccccccccc";
        let mut p = perms();
        assert!(!p.is_allowed(BOB, "command.tp"));
        p.add_stored(ACC, "moderator");
        assert!(!p.is_allowed(BOB, "command.tp"), "pas encore lié");
        p.link(BOB, ACC);
        assert!(p.is_allowed(BOB, "command.tp"), "les groupes du compte, sur ce PC");
        assert!(p.is_allowed(ACC, "command.tp"));
        p.unlink(BOB);
        assert!(!p.is_allowed(BOB, "command.tp"));
    }

    #[test]
    fn groups_inheritance_and_deny() {
        let mut p = perms();
        assert!(p.is_allowed(BOB, "command.help"));
        assert!(!p.is_allowed(BOB, "command.kick"));
        // Héritage (le cycle admin → admin est ignoré) et joker.
        assert!(p.is_allowed(ALICE, "command.kick"));
        assert!(p.is_allowed(ALICE, "leonx.anything"));
        assert!(!p.is_allowed(ALICE, "command.dangerous"));

        assert!(p.add_stored(BOB, "moderator"));
        assert!(p.is_allowed(BOB, "command.tp"));
        assert!(!p.is_allowed(BOB, "command.setjob"));
        assert!(p.remove_stored(BOB, "moderator"));
        assert!(!p.is_allowed(BOB, "command.tp"));
        // Les groupes de server.toml ne se retirent pas en jeu.
        assert!(!p.remove_stored(ALICE, "admin"));
        assert!(p.in_config(ALICE, "admin"));
    }
}

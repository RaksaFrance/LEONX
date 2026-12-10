//! Entités réseau : véhicules, objets, PNJ.
//!
//! Principes (et causes de crash FiveM évitées) :
//! - **Création par le serveur uniquement.** Un client ne peut pas faire
//!   apparaître d'entité : il le demande à un script, qui décide. C'est
//!   l'équivalent du mode `entity lockdown strict` de FiveM, sans lequel un
//!   tricheur peut remplir le monde d'objets et faire planter tout le monde.
//! - **Quotas** : nombre total d'entités et nombre par resource.
//! - **Modèles validés** : nom bien formé et, si la liste est remplie, présent
//!   dans la liste blanche de `server.toml`.
//! - **Propriété réseau** : un seul client simule une entité (le conducteur,
//!   sinon le joueur le plus proche) ; seules ses positions sont acceptées, et
//!   leur vitesse est contrôlée.
//! - **Portée** : un joueur ne reçoit que les entités à moins de
//!   `cull_distance` mètres.
//! - **State bags** répliqués par le serveur, en lecture seule côté client,
//!   avec des tailles bornées.

use crate::grid;
use leonx_protocol::{EntityId, EntityInfo, EntityKind, PlayerId, Vec3};
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

pub const MAX_KEY_LEN: usize = 64;
pub const MAX_VALUE_LEN: usize = 16 * 1024;
pub const MAX_KEYS: usize = 128;
pub const MAX_MODEL_LEN: usize = 64;
pub const MAX_SEATS: u8 = 16;
pub const DEFAULT_SEATS: u8 = 4;
/// Après une téléportation par le serveur, la vitesse n'est pas contrôlée.
pub const TELEPORT_GRACE: Duration = Duration::from_secs(2);

#[derive(Deserialize, Debug, Clone)]
#[serde(default, deny_unknown_fields)]
pub struct EntityConfig {
    /// Entités au maximum sur le serveur.
    pub max_entities: usize,
    /// Entités au maximum par resource (protège d'un script qui boucle).
    pub max_per_resource: usize,
    /// Liste blanche des modèles (vide = tous les noms bien formés).
    pub models: Vec<String>,
    /// Vitesse maximale d'un véhicule, en m/s.
    pub max_vehicle_speed: f32,
    /// Distance maximale pour monter dans un véhicule, en mètres.
    pub enter_distance: f32,
}

impl Default for EntityConfig {
    fn default() -> Self {
        Self {
            max_entities: 4096,
            max_per_resource: 1024,
            models: Vec::new(),
            max_vehicle_speed: 120.0,
            enter_distance: 10.0,
        }
    }
}

/// Données répliquées : clé → valeur JSON.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StateBag(BTreeMap<String, String>);

impl StateBag {
    /// Modifie une clé (`None` : la supprime). Renvoie `true` si la valeur a changé.
    pub fn set(&mut self, key: &str, value: Option<String>) -> Result<bool, String> {
        if key.is_empty() || key.len() > MAX_KEY_LEN || key.chars().any(char::is_control) {
            return Err(format!("clé de state bag invalide (1 à {MAX_KEY_LEN} caractères)"));
        }
        match value {
            None => Ok(self.0.remove(key).is_some()),
            Some(v) => {
                if v.len() > MAX_VALUE_LEN {
                    return Err(format!("valeur de `{key}` trop grande ({} octets, maximum {MAX_VALUE_LEN})", v.len()));
                }
                if !self.0.contains_key(key) && self.0.len() >= MAX_KEYS {
                    return Err(format!("state bag plein ({MAX_KEYS} clés maximum)"));
                }
                Ok(self.0.insert(key.to_string(), v.clone()).as_ref() != Some(&v))
            }
        }
    }

    pub fn get(&self, key: &str) -> Option<&String> {
        self.0.get(key)
    }

    pub fn to_vec(&self) -> Vec<(String, String)> {
        self.0.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &String)> {
        self.0.iter()
    }
}

pub struct Entity {
    pub id: EntityId,
    pub kind: EntityKind,
    pub model: String,
    pub pos: Vec3,
    pub heading: f32,
    pub owner: Option<PlayerId>,
    pub seats: Vec<Option<PlayerId>>,
    pub state: StateBag,
    /// Resource qui l'a créée : l'entité disparaît quand la resource s'arrête.
    pub resource: String,
    pub last_move: Instant,
    pub move_grace_until: Instant,
}

impl Entity {
    pub fn info(&self) -> EntityInfo {
        EntityInfo {
            id: self.id,
            kind: self.kind,
            model: self.model.clone(),
            pos: self.pos,
            heading: self.heading,
            owner: self.owner,
            seats: self.seats.clone(),
            state: self.state.to_vec(),
        }
    }

    /// Verrouillé : state bag `locked` à `true` (posé par un script).
    pub fn locked(&self) -> bool {
        self.state.get("locked").is_some_and(|v| v == "true")
    }

    pub fn driver(&self) -> Option<PlayerId> {
        self.seats.first().copied().flatten()
    }

    pub fn occupants(&self) -> impl Iterator<Item = PlayerId> + '_ {
        self.seats.iter().filter_map(|s| *s)
    }
}

pub fn valid_model(model: &str) -> bool {
    !model.is_empty()
        && model.len() <= MAX_MODEL_LEN
        && model.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

#[derive(Default)]
pub struct Entities {
    map: BTreeMap<EntityId, Entity>,
    /// Joueur → (véhicule, place).
    seated: HashMap<PlayerId, (EntityId, u8)>,
    next_id: EntityId,
}

pub struct NewEntity<'a> {
    pub resource: &'a str,
    pub kind: EntityKind,
    pub model: &'a str,
    pub pos: Vec3,
    pub heading: f32,
    /// Places (véhicules seulement) ; par défaut 4.
    pub seats: Option<u8>,
}

impl Entities {
    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn get(&self, id: EntityId) -> Option<&Entity> {
        self.map.get(&id)
    }

    pub fn get_mut(&mut self, id: EntityId) -> Option<&mut Entity> {
        self.map.get_mut(&id)
    }

    pub fn iter(&self) -> impl Iterator<Item = &Entity> {
        self.map.values()
    }

    pub fn create(&mut self, cfg: &EntityConfig, n: NewEntity) -> Result<EntityId, String> {
        if !valid_model(n.model) {
            return Err(format!("modèle invalide `{}` (a-z, 0-9, _ ; {MAX_MODEL_LEN} caractères maximum)", n.model));
        }
        if !cfg.models.is_empty() && !cfg.models.iter().any(|m| m == n.model) {
            return Err(format!("modèle `{}` absent de la liste blanche (server.toml, [entities] models)", n.model));
        }
        if !n.pos.is_finite() || !n.heading.is_finite() {
            return Err("position invalide".into());
        }
        if self.map.len() >= cfg.max_entities {
            return Err(format!("limite d'entités atteinte ({})", cfg.max_entities));
        }
        let mine = self.map.values().filter(|e| e.resource == n.resource).count();
        if mine >= cfg.max_per_resource {
            return Err(format!("limite d'entités par resource atteinte ({})", cfg.max_per_resource));
        }
        let seats = match n.kind {
            EntityKind::Vehicle => n.seats.unwrap_or(DEFAULT_SEATS).clamp(1, MAX_SEATS),
            _ => 0,
        };
        let id = self.allocate_id();
        let now = Instant::now();
        self.map.insert(
            id,
            Entity {
                id,
                kind: n.kind,
                model: n.model.to_string(),
                pos: n.pos,
                heading: n.heading,
                owner: None,
                seats: vec![None; seats as usize],
                state: StateBag::default(),
                resource: n.resource.to_string(),
                last_move: now,
                move_grace_until: now + TELEPORT_GRACE,
            },
        );
        Ok(id)
    }

    fn allocate_id(&mut self) -> EntityId {
        loop {
            self.next_id = self.next_id.wrapping_add(1).max(1);
            if !self.map.contains_key(&self.next_id) {
                return self.next_id;
            }
        }
    }

    /// Supprime une entité. Les occupants sont libérés (voir `seated_in`).
    pub fn remove(&mut self, id: EntityId) -> Option<Entity> {
        let e = self.map.remove(&id)?;
        for p in e.occupants() {
            self.seated.remove(&p);
        }
        Some(e)
    }

    pub fn ids_of_resource(&self, resource: &str) -> Vec<EntityId> {
        self.map.values().filter(|e| e.resource == resource).map(|e| e.id).collect()
    }

    pub fn seat_of(&self, player: PlayerId) -> Option<(EntityId, u8)> {
        self.seated.get(&player).copied()
    }

    /// Fait asseoir `player`. `checks` : vérifie distance et verrou (demande
    /// d'un joueur) ; un script peut s'en passer.
    pub fn enter(
        &mut self,
        cfg: &EntityConfig,
        player: PlayerId,
        player_pos: Vec3,
        vehicle: EntityId,
        seat: u8,
        checks: bool,
    ) -> Result<(), String> {
        if self.seated.contains_key(&player) {
            return Err("déjà dans un véhicule".into());
        }
        let e = self.map.get_mut(&vehicle).ok_or("véhicule introuvable")?;
        if e.kind != EntityKind::Vehicle {
            return Err("ce n'est pas un véhicule".into());
        }
        match e.seats.get(seat as usize) {
            None => return Err("place inexistante".into()),
            Some(Some(_)) => return Err("place occupée".into()),
            Some(None) => {}
        }
        if checks {
            if e.locked() {
                return Err("véhicule verrouillé".into());
            }
            if e.pos.distance(player_pos) > cfg.enter_distance {
                return Err("trop loin du véhicule".into());
            }
        }
        e.seats[seat as usize] = Some(player);
        if seat == 0 {
            // Le conducteur simule le véhicule.
            e.owner = Some(player);
        }
        self.seated.insert(player, (vehicle, seat));
        Ok(())
    }

    /// Fait descendre `player`. Renvoie le véhicule et la place libérée.
    pub fn leave(&mut self, player: PlayerId) -> Option<(EntityId, u8)> {
        let (vehicle, seat) = self.seated.remove(&player)?;
        if let Some(slot) = self.map.get_mut(&vehicle).and_then(|e| e.seats.get_mut(seat as usize)) {
            *slot = None;
        }
        Some((vehicle, seat))
    }

    /// Un joueur part : il ne possède plus rien.
    pub fn forget_owner(&mut self, player: PlayerId) {
        for e in self.map.values_mut() {
            if e.owner == Some(player) {
                e.owner = None;
            }
        }
    }

    /// Choisit le propriétaire réseau de chaque entité : le conducteur, sinon
    /// le propriétaire actuel s'il est encore à portée, sinon le joueur le plus
    /// proche à portée, sinon personne (le serveur garde la position).
    /// Renvoie les changements.
    pub fn choose_owners(&mut self, players: &[(PlayerId, Vec3)], radius: f32) -> Vec<(EntityId, Option<PlayerId>)> {
        let mut changes = Vec::new();
        let points: Vec<Vec3> = self.map.values().map(|e| e.pos).collect();
        // Pour chaque entité, les joueurs proches (grille, pas de O(n·m)).
        let centers: Vec<Vec3> = players.iter().map(|p| p.1).collect();
        let near_players = grid::points_near(&points, &centers, radius);
        for (e, near) in self.map.values_mut().zip(near_players) {
            let wanted = if let Some(driver) = e.driver() {
                Some(driver)
            } else if e.owner.is_some_and(|o| near.iter().any(|&i| players[i].0 == o)) {
                e.owner
            } else {
                near.iter()
                    .min_by(|&&a, &&b| {
                        players[a].1.distance(e.pos).total_cmp(&players[b].1.distance(e.pos))
                    })
                    .map(|&i| players[i].0)
            };
            if wanted != e.owner {
                e.owner = wanted;
                changes.push((e.id, wanted));
            }
        }
        changes
    }

    /// Pour chaque joueur, les entités à portée.
    pub fn scope(&self, players: &[(PlayerId, Vec3)], radius: f32) -> Vec<Vec<EntityId>> {
        let ids: Vec<EntityId> = self.map.keys().copied().collect();
        let points: Vec<Vec3> = self.map.values().map(|e| e.pos).collect();
        let centers: Vec<Vec3> = players.iter().map(|p| p.1).collect();
        grid::points_near(&centers, &points, radius)
            .into_iter()
            .map(|near| near.into_iter().map(|i| ids[i]).collect())
            .collect()
    }

    /// Position envoyée par un client : acceptée seulement de son
    /// propriétaire, finie, et à une vitesse plausible.
    pub fn client_move(
        &mut self,
        cfg: &EntityConfig,
        max_speed_on_foot: f32,
        from: PlayerId,
        id: EntityId,
        pos: Vec3,
        heading: f32,
    ) -> Result<(), MoveError> {
        let e = self.map.get_mut(&id).ok_or(MoveError::Ignored)?;
        if e.owner != Some(from) || !pos.is_finite() || !heading.is_finite() {
            return Err(MoveError::Ignored);
        }
        let now = Instant::now();
        if now >= e.move_grace_until {
            let max_speed = if e.kind == EntityKind::Vehicle { cfg.max_vehicle_speed } else { max_speed_on_foot };
            let dt = now.saturating_duration_since(e.last_move).as_secs_f32().max(0.05);
            if pos.distance(e.pos) > max_speed * dt + 5.0 {
                e.move_grace_until = now + Duration::from_secs(1);
                return Err(MoveError::TooFast { back: e.pos, heading: e.heading });
            }
        }
        e.pos = pos;
        e.heading = heading;
        e.last_move = now;
        Ok(())
    }
}

#[derive(Debug, PartialEq)]
pub enum MoveError {
    /// Pas propriétaire, entité inconnue, valeurs invalides : ignoré.
    Ignored,
    /// Déplacement impossible : l'entité est renvoyée à sa dernière position.
    TooFast { back: Vec3, heading: f32 },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn veh(es: &mut Entities, cfg: &EntityConfig, res: &str, pos: Vec3) -> Result<EntityId, String> {
        es.create(
            cfg,
            NewEntity { resource: res, kind: EntityKind::Vehicle, model: "sultan", pos, heading: 0.0, seats: None },
        )
    }

    #[test]
    fn quotas_and_models() {
        let cfg = EntityConfig { max_entities: 3, max_per_resource: 2, models: vec!["sultan".into()], ..Default::default() };
        let mut es = Entities::default();
        let o = Vec3::default();
        assert!(veh(&mut es, &cfg, "a", o).is_ok());
        assert!(veh(&mut es, &cfg, "a", o).is_ok());
        assert!(veh(&mut es, &cfg, "a", o).unwrap_err().contains("par resource"));
        assert!(veh(&mut es, &cfg, "b", o).is_ok());
        assert!(veh(&mut es, &cfg, "c", o).unwrap_err().contains("limite d'entités atteinte"));

        let mut es = Entities::default();
        fn bad(model: &str) -> NewEntity<'_> {
            NewEntity { resource: "a", kind: EntityKind::Object, model, pos: Vec3::default(), heading: 0.0, seats: None }
        }
        assert!(es.create(&cfg, bad("adder")).unwrap_err().contains("liste blanche"));
        assert!(es.create(&cfg, bad("../../x")).unwrap_err().contains("invalide"));
        assert!(es.create(&cfg, bad(&"a".repeat(65))).is_err());
        let nan = NewEntity { resource: "a", kind: EntityKind::Vehicle, model: "sultan", pos: Vec3::new(f32::NAN, 0.0, 0.0), heading: 0.0, seats: None };
        assert!(es.create(&cfg, nan).is_err());
    }

    #[test]
    fn seats_and_ownership() {
        let cfg = EntityConfig::default();
        let mut es = Entities::default();
        let v = veh(&mut es, &cfg, "a", Vec3::default()).unwrap();
        let near = Vec3::new(3.0, 0.0, 0.0);
        let far = Vec3::new(50.0, 0.0, 0.0);

        assert_eq!(es.enter(&cfg, 1, far, v, 0, true).unwrap_err(), "trop loin du véhicule");
        es.get_mut(v).unwrap().state.set("locked", Some("true".into())).unwrap();
        assert_eq!(es.enter(&cfg, 1, near, v, 0, true).unwrap_err(), "véhicule verrouillé");
        // Un script peut passer outre.
        es.enter(&cfg, 1, far, v, 0, false).unwrap();
        assert_eq!(es.get(v).unwrap().owner, Some(1), "le conducteur devient propriétaire");
        es.get_mut(v).unwrap().state.set("locked", None).unwrap();
        assert_eq!(es.enter(&cfg, 2, near, v, 0, true).unwrap_err(), "place occupée");
        assert_eq!(es.enter(&cfg, 2, near, v, 9, true).unwrap_err(), "place inexistante");
        es.enter(&cfg, 2, near, v, 1, true).unwrap();
        assert_eq!(es.enter(&cfg, 2, near, v, 2, true).unwrap_err(), "déjà dans un véhicule");

        assert_eq!(es.leave(1), Some((v, 0)));
        assert_eq!(es.leave(1), None);
        // Suppression : les occupants sont libérés.
        es.remove(v);
        assert_eq!(es.seat_of(2), None);
    }

    #[test]
    fn owner_is_driver_then_nearest_in_range() {
        let cfg = EntityConfig::default();
        let mut es = Entities::default();
        let v = veh(&mut es, &cfg, "a", Vec3::default()).unwrap();
        let players = vec![(1, Vec3::new(100.0, 0.0, 0.0)), (2, Vec3::new(10.0, 0.0, 0.0))];
        assert_eq!(es.choose_owners(&players, 500.0), vec![(v, Some(2))]);
        assert!(es.choose_owners(&players, 500.0).is_empty(), "stable");
        // Hors de portée de tous : plus de propriétaire.
        assert_eq!(es.choose_owners(&players, 5.0), vec![(v, None)]);
        // Conducteur prioritaire.
        es.enter(&cfg, 1, Vec3::default(), v, 0, false).unwrap();
        assert!(es.choose_owners(&players, 500.0).is_empty(), "déjà propriétaire en montant");
        assert_eq!(es.get(v).unwrap().owner, Some(1));
    }

    #[test]
    fn only_owner_moves_at_plausible_speed() {
        let cfg = EntityConfig::default();
        let mut es = Entities::default();
        let v = veh(&mut es, &cfg, "a", Vec3::default()).unwrap();
        es.enter(&cfg, 1, Vec3::default(), v, 0, false).unwrap();
        es.get_mut(v).unwrap().move_grace_until = Instant::now();
        let p = Vec3::new(1.0, 0.0, 0.0);
        assert_eq!(es.client_move(&cfg, 10.0, 2, v, p, 0.0), Err(MoveError::Ignored), "pas propriétaire");
        assert_eq!(es.client_move(&cfg, 10.0, 1, v, Vec3::new(f32::NAN, 0.0, 0.0), 0.0), Err(MoveError::Ignored));
        assert_eq!(es.client_move(&cfg, 10.0, 1, v, p, 0.0), Ok(()));
        let far = Vec3::new(5000.0, 0.0, 0.0);
        assert!(matches!(es.client_move(&cfg, 10.0, 1, v, far, 0.0), Err(MoveError::TooFast { .. })));
        assert_eq!(es.get(v).unwrap().pos, p);
    }

    #[test]
    fn state_bag_limits() {
        let mut b = StateBag::default();
        assert_eq!(b.set("fuel", Some("100".into())), Ok(true));
        assert_eq!(b.set("fuel", Some("100".into())), Ok(false), "même valeur : rien à envoyer");
        assert!(b.set("", Some("1".into())).is_err());
        assert!(b.set("big", Some("x".repeat(MAX_VALUE_LEN + 1))).is_err());
        for i in 0..MAX_KEYS - 1 {
            b.set(&format!("k{i}"), Some("1".into())).unwrap();
        }
        assert!(b.set("one_more", Some("1".into())).unwrap_err().contains("plein"));
        assert_eq!(b.set("fuel", None), Ok(true));
    }

    #[test]
    fn scope_by_distance() {
        let cfg = EntityConfig::default();
        let mut es = Entities::default();
        let a = veh(&mut es, &cfg, "r", Vec3::new(0.0, 0.0, 0.0)).unwrap();
        let b = veh(&mut es, &cfg, "r", Vec3::new(1000.0, 0.0, 0.0)).unwrap();
        let scope = es.scope(&[(1, Vec3::new(10.0, 0.0, 0.0)), (2, Vec3::new(990.0, 0.0, 0.0))], 100.0);
        assert_eq!(scope, vec![vec![a], vec![b]]);
        assert_eq!(es.ids_of_resource("r").len(), 2);
    }
}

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
use leonx_protocol::ped::{self, Brain, PedInfo, PedTask};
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
/// Déplacement toléré d'un coup au-delà de la vitesse maximale (gigue du réseau)…
const MOVE_SLACK: f32 = 5.0;
/// …et rafale tolérée, en secondes de vitesse maximale.
const MOVE_BURST_SECS: f32 = 0.5;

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
    /// PNJ au maximum sur le serveur (ils coûtent plus cher à simuler).
    pub max_peds: usize,
    /// Vitesse maximale d'un PNJ, en m/s.
    pub max_ped_speed: f32,
    /// Santé d'un PNJ à sa création.
    pub ped_health: u16,
    /// Dégâts des véhicules (`[entities.vehicles]`).
    pub vehicles: crate::vehicles::VehicleDamageConfig,
}

impl Default for EntityConfig {
    fn default() -> Self {
        Self {
            max_entities: 4096,
            max_per_resource: 1024,
            models: Vec::new(),
            max_vehicle_speed: 120.0,
            enter_distance: 10.0,
            max_peds: 512,
            max_ped_speed: 12.0,
            ped_health: 200,
            vehicles: Default::default(),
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
    /// Distance que l'entité peut encore parcourir (contrôle de vitesse).
    pub move_budget: f32,
    /// PNJ seulement.
    pub ped: Option<PedState>,
    /// Véhicules seulement : santé, décidée par le serveur.
    pub vehicle: Option<crate::vehicles::VehicleState>,
    /// Choc mesuré sur ses positions, pas encore traité : perte de vitesse
    /// au-delà du seuil (avant, après) pour le choc en cours.
    pub impact: Option<(f32, f32)>,
    /// Choc terminé, pas encore traité : perte totale (pour les occupants).
    pub crash_settled: Option<f32>,
}

/// État d'un PNJ, décidé par le serveur.
pub struct PedState {
    pub health: u16,
    pub max_health: u16,
    pub task: PedTask,
    /// Position quand la tâche a été donnée (contrôle des déplacements).
    pub anchor: Vec3,
    /// Simulation par le serveur quand personne n'est à portée.
    pub brain: Brain,
}

impl PedState {
    pub fn info(&self) -> PedInfo {
        PedInfo { health: self.health, max_health: self.max_health, task: self.task.clone() }
    }

    pub fn is_dead(&self) -> bool {
        self.health == 0
    }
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
            ped: self.ped.as_ref().map(PedState::info),
            vehicle: self.vehicle.as_ref().map(|v| v.info()),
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
        if n.kind == EntityKind::Ped && self.map.values().filter(|e| e.ped.is_some()).count() >= cfg.max_peds {
            return Err(format!("limite de PNJ atteinte ({})", cfg.max_peds));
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
                move_budget: MOVE_SLACK,
                ped: (n.kind == EntityKind::Ped).then(|| PedState {
                    health: cfg.ped_health.max(1),
                    max_health: cfg.ped_health.max(1),
                    task: PedTask::Idle,
                    anchor: n.pos,
                    brain: Brain::new(id as u64),
                }),
                vehicle: (n.kind == EntityKind::Vehicle).then(|| crate::vehicles::VehicleState::new(&cfg.vehicles)),
                impact: None,
                crash_settled: None,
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
        if e.vehicle.as_ref().is_some_and(|v| v.destroyed) {
            return Err("véhicule détruit".into());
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
    /// propriétaire, finie, à une vitesse plausible et, pour un PNJ,
    /// compatible avec sa tâche. `follow` : position d'un joueur (tâche
    /// « suivre »). Renvoie `true` si le PNJ vient d'atteindre sa destination.
    pub fn client_move(
        &mut self,
        cfg: &EntityConfig,
        max_speed_on_foot: f32,
        from: PlayerId,
        id: EntityId,
        pos: Vec3,
        heading: f32,
        follow: impl Fn(PlayerId) -> Option<Vec3>,
    ) -> Result<bool, MoveError> {
        let e = self.map.get_mut(&id).ok_or(MoveError::Ignored)?;
        if e.owner != Some(from) || !pos.is_finite() || !heading.is_finite() {
            return Err(MoveError::Ignored);
        }
        let now = Instant::now();
        // Position impossible : le client est corrigé. Pendant la correction
        // (ou juste après une téléportation par le serveur), les positions
        // encore en route sont ignorées sans nouvelle correction ; elles ne
        // sont jamais acceptées sans contrôle.
        let refused = |e: &mut Entity| {
            if now < e.move_grace_until {
                return MoveError::Ignored;
            }
            e.move_grace_until = now + Duration::from_secs(1);
            MoveError::Refused { back: e.pos, heading: e.heading }
        };
        if let Some(p) = &e.ped {
            if p.is_dead() {
                return Err(MoveError::Ignored); // un mort ne bouge plus
            }
            if !ped::allows(&p.task, p.anchor, pos, follow_target(&p.task, &follow)) {
                return Err(refused(e));
            }
        }
        if e.vehicle.as_ref().is_some_and(|v| v.destroyed) {
            return Err(MoveError::Ignored); // une épave ne roule plus
        }
        {
            let max_speed = match e.kind {
                EntityKind::Vehicle if e.vehicle.as_ref().is_some_and(|v| v.engine_dead()) => {
                    cfg.vehicles.dead_engine_speed.min(cfg.max_vehicle_speed)
                }
                EntityKind::Vehicle => cfg.max_vehicle_speed,
                EntityKind::Ped => cfg.max_ped_speed,
                EntityKind::Object => max_speed_on_foot,
            };
            // Budget de distance : il se remplit à la vitesse maximale et
            // tolère une rafale (gigue du réseau), mais une marge par message
            // ne s'additionne pas : 20 messages par seconde ne donnent pas
            // 20 fois la marge.
            let dt = now.saturating_duration_since(e.last_move).as_secs_f32();
            let cap = max_speed * MOVE_BURST_SECS + MOVE_SLACK;
            let budget = (e.move_budget + max_speed * dt).min(cap);
            let d = pos.distance(e.pos);
            if d > budget {
                e.move_budget = cap;
                return Err(refused(e));
            }
            e.move_budget = budget - d;
        }
        e.pos = pos;
        e.heading = heading;
        e.last_move = now;
        if let Some(v) = e.vehicle.as_mut() {
            if now < e.move_grace_until {
                v.motion.reset(); // téléporté : pas de vitesse à mesurer
            } else if cfg.vehicles.enabled {
                let added = v.motion.observe(pos, now, cfg.vehicles.crash_delta_v);
                if added > 0.0 {
                    let after = v.motion.episode();
                    e.impact = Some((e.impact.map_or(after - added, |(before, _)| before), after));
                }
                if let Some(total) = v.motion.settled() {
                    e.crash_settled = Some(total);
                }
            }
        }
        Ok(e.ped.as_mut().is_some_and(|p| finish_if_arrived(p, pos)))
    }

    /// Donne une tâche à un PNJ (vivant).
    pub fn set_task(&mut self, id: EntityId, task: PedTask) -> Result<(), String> {
        let e = self.map.get_mut(&id).ok_or("entité introuvable")?;
        let pos = e.pos;
        let p = e.ped.as_mut().ok_or("ce n'est pas un PNJ")?;
        if p.is_dead() {
            return Err("ce PNJ est mort".into());
        }
        p.task = task;
        p.anchor = pos;
        p.brain = Brain::new(id as u64 ^ pos.x.to_bits() as u64);
        Ok(())
    }

    /// Change la santé d'un PNJ (bornée à sa santé maximale). Renvoie `true`
    /// s'il vient de mourir : il s'arrête là où il est.
    pub fn set_health(&mut self, id: EntityId, health: u16) -> Result<bool, String> {
        let e = self.map.get_mut(&id).ok_or("entité introuvable")?;
        let pos = e.pos;
        let p = e.ped.as_mut().ok_or("ce n'est pas un PNJ")?;
        let was_dead = p.is_dead();
        p.health = health.min(p.max_health);
        if p.is_dead() {
            p.task = PedTask::Idle;
            p.anchor = pos;
        }
        Ok(p.is_dead() && !was_dead)
    }

    /// Simule les PNJ que personne ne simule (aucun joueur à portée) :
    /// ils continuent leur tâche au lieu de se figer. Renvoie ceux qui
    /// viennent d'arriver à destination.
    pub fn simulate_orphans(&mut self, dt: f32, follow: impl Fn(PlayerId) -> Option<Vec3>) -> Vec<EntityId> {
        let mut arrived = Vec::new();
        for e in self.map.values_mut().filter(|e| e.owner.is_none()) {
            let Some(p) = e.ped.as_mut().filter(|p| !p.is_dead() && p.task != PedTask::Idle) else { continue };
            let target = follow_target(&p.task, &follow);
            let (pos, heading) = ped::step(&p.task, &mut p.brain, e.pos, e.heading, dt, target);
            e.pos = pos;
            e.heading = heading;
            if finish_if_arrived(p, pos) {
                arrived.push(e.id);
            }
        }
        arrived
    }

    /// Le joueur part : les PNJ qui le suivaient s'arrêtent. Renvoie ces PNJ.
    pub fn stop_following(&mut self, player: PlayerId) -> Vec<EntityId> {
        let mut stopped = Vec::new();
        for e in self.map.values_mut() {
            let pos = e.pos;
            if let Some(p) = e.ped.as_mut() {
                if matches!(p.task, PedTask::FollowPlayer { player: f, .. } if f == player) {
                    p.task = PedTask::Idle;
                    p.anchor = pos;
                    stopped.push(e.id);
                }
            }
        }
        stopped
    }
}

/// Position du joueur suivi, si la tâche en suit un.
fn follow_target(task: &PedTask, follow: &impl Fn(PlayerId) -> Option<Vec3>) -> Option<Vec3> {
    match *task {
        PedTask::FollowPlayer { player, .. } => follow(player),
        _ => None,
    }
}

/// `GoTo` atteint : le PNJ reste à destination (tâche `Idle`).
fn finish_if_arrived(p: &mut PedState, pos: Vec3) -> bool {
    if ped::arrived(&p.task, pos) {
        p.task = PedTask::Idle;
        p.anchor = pos;
        true
    } else {
        false
    }
}

#[derive(Debug, PartialEq)]
pub enum MoveError {
    /// Pas propriétaire, entité inconnue, valeurs invalides : ignoré.
    Ignored,
    /// Déplacement impossible (trop rapide, ou hors de la tâche du PNJ) :
    /// l'entité est renvoyée à sa dernière position.
    Refused { back: Vec3, heading: f32 },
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
        assert_eq!(es.client_move(&cfg, 10.0, 2, v, p, 0.0, |_| None), Err(MoveError::Ignored), "pas propriétaire");
        assert_eq!(es.client_move(&cfg, 10.0, 1, v, Vec3::new(f32::NAN, 0.0, 0.0), 0.0, |_| None), Err(MoveError::Ignored));
        assert_eq!(es.client_move(&cfg, 10.0, 1, v, p, 0.0, |_| None), Ok(false));
        let far = Vec3::new(5000.0, 0.0, 0.0);
        assert!(matches!(es.client_move(&cfg, 10.0, 1, v, far, 0.0, |_| None), Err(MoveError::Refused { .. })));
        assert_eq!(es.get(v).unwrap().pos, p);
        // Pendant la correction, une position impossible n'est pas acceptée
        // pour autant (autrefois : une seconde sans aucun contrôle).
        assert_eq!(es.client_move(&cfg, 10.0, 1, v, far, 0.0, |_| None), Err(MoveError::Ignored));
        assert_eq!(es.get(v).unwrap().pos, p);

        // Moteur détruit : au pas ; épave : immobile, et personne n'y monte.
        let e = es.get_mut(v).unwrap();
        e.move_grace_until = Instant::now();
        e.vehicle.as_mut().unwrap().set(None, Some(0));
        let mut x = 1.0;
        let mut refused = false;
        for _ in 0..40 {
            x += 2.0; // 40 m/s demandés, 5 m/s permis
            refused |= es.client_move(&cfg, 10.0, 1, v, Vec3::new(x, 0.0, 0.0), 0.0, |_| None).is_err();
        }
        assert!(refused, "un moteur mort ne roule pas à 40 m/s");
        es.leave(1);
        es.get_mut(v).unwrap().vehicle.as_mut().unwrap().set(Some(0), None);
        assert_eq!(es.enter(&cfg, 2, Vec3::default(), v, 0, false), Err("véhicule détruit".into()));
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

    fn ped(es: &mut Entities, cfg: &EntityConfig, pos: Vec3) -> Result<EntityId, String> {
        es.create(cfg, NewEntity { resource: "r", kind: EntityKind::Ped, model: "a_m_y_hipster", pos, heading: 0.0, seats: None })
    }

    #[test]
    fn peds_follow_their_task() {
        let cfg = EntityConfig { max_peds: 2, ..Default::default() };
        let mut es = Entities::default();
        let o = Vec3::default();
        let a = ped(&mut es, &cfg, o).unwrap();
        ped(&mut es, &cfg, o).unwrap();
        assert!(ped(&mut es, &cfg, o).unwrap_err().contains("PNJ"));
        assert_eq!(es.get(a).unwrap().info().ped.unwrap().health, 200);

        // Propriétaire : le joueur 1. Un vendeur (`Idle`) ne se laisse pas emmener.
        es.choose_owners(&[(1, o)], 100.0);
        es.get_mut(a).unwrap().move_grace_until = Instant::now();
        let away = Vec3::new(4.0, 0.0, 0.0);
        assert!(matches!(es.client_move(&cfg, 10.0, 1, a, away, 0.0, |_| None), Err(MoveError::Refused { .. })));

        // Avec une tâche `GoTo`, il peut y aller ; arrivé, il repasse en `Idle`.
        let target = Vec3::new(3.0, 0.0, 0.0);
        es.set_task(a, PedTask::GoTo { target, speed: 2.0 }).unwrap();
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(es.client_move(&cfg, 10.0, 1, a, Vec3::new(1.0, 0.0, 0.0), 0.0, |_| None), Ok(false));
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(es.client_move(&cfg, 10.0, 1, a, Vec3::new(2.5, 0.0, 0.0), 0.0, |_| None), Ok(true));
        assert_eq!(es.get(a).unwrap().ped.as_ref().unwrap().task, PedTask::Idle);

        // Mort : immobile, plus de tâche.
        assert_eq!(es.set_health(a, 0), Ok(true));
        assert_eq!(es.set_health(a, 0), Ok(false), "déjà mort");
        assert!(es.set_task(a, PedTask::Idle).is_err());
        assert_eq!(es.client_move(&cfg, 10.0, 1, a, Vec3::new(2.0, 0.0, 0.0), 0.0, |_| None), Err(MoveError::Ignored));
    }

    #[test]
    fn orphan_peds_keep_walking_and_followers_stop() {
        let cfg = EntityConfig::default();
        let mut es = Entities::default();
        let a = ped(&mut es, &cfg, Vec3::default()).unwrap();
        let b = ped(&mut es, &cfg, Vec3::default()).unwrap();
        es.set_task(a, PedTask::GoTo { target: Vec3::new(4.0, 0.0, 0.0), speed: 2.0 }).unwrap();
        es.set_task(b, PedTask::FollowPlayer { player: 7, distance: 2.0, speed: 4.0 }).unwrap();
        // Personne à portée : le serveur simule.
        let player = |p| (p == 7).then_some(Vec3::new(0.0, 20.0, 0.0));
        assert!(es.simulate_orphans(0.5, player).is_empty());
        assert_eq!(es.get(a).unwrap().pos, Vec3::new(1.0, 0.0, 0.0));
        assert!(es.get(b).unwrap().pos.y > 1.9);
        assert!(es.simulate_orphans(0.5, player).is_empty());
        assert_eq!(es.simulate_orphans(1.0, player), vec![a]);
        assert_eq!(es.stop_following(7), vec![b]);
        assert_eq!(es.get(b).unwrap().ped.as_ref().unwrap().task, PedTask::Idle);
    }
}

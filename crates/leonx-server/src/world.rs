use crate::config::Config;
use crate::entities::{Entities, StateBag};
use leonx_protocol::{Bag, ClientResource, EntityId, PlayerId, ServerMsg, Vec3, VoiceTarget};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::mpsc::Sender;

pub struct Player {
    pub id: PlayerId,
    pub name: String,
    /// Identifiant stable (`license:…`), prouvé par signature à la connexion.
    pub license: String,
    /// Compte LEONX (`account:…`), prouvé par ticket du service de comptes.
    pub account: Option<String>,
    pub addr: SocketAddr,
    pub pos: Vec3,
    pub heading: f32,
    /// Dernière position acceptée (pour le contrôle de vitesse).
    pub last_move: Instant,
    /// Jusqu'à cet instant, la vitesse n'est pas contrôlée (apparition,
    /// téléportation par le serveur).
    pub move_grace_until: Instant,
    pub tx: Sender<ServerMsg>,
    /// File d'envoi pleine : le joueur va être déconnecté.
    pub overflowed: bool,
    /// State bag du joueur (répliqué à tous).
    pub state: StateBag,
    /// Entités que son client connaît (à portée).
    pub known: HashSet<EntityId>,
    /// Santé (0 = mort) et armure, tenues par le serveur seul.
    pub health: u16,
    pub armor: u16,
    pub loadout: crate::combat::Loadout,
    pub voice: crate::voice::VoiceState,
}

impl Player {
    pub fn is_dead(&self) -> bool {
        self.health == 0
    }

    pub fn grant_move_grace(&mut self, d: Duration) {
        self.move_grace_until = Instant::now() + d;
    }
}

/// État partagé de la partie. Le verrou (parking_lot : jamais « empoisonné »)
/// n'est tenu que brièvement : jamais pendant l'exécution d'un script (les
/// natives le prennent elles-mêmes).
pub struct World {
    pub config: Arc<Config>,
    pub players: BTreeMap<PlayerId, Player>,
    /// Resources démarrées, dans l'ordre.
    pub resources: Vec<String>,
    /// Scripts client publiés, servis sur `/client/<nom>.wasm`.
    pub client_files: BTreeMap<String, ClientFile>,
    /// Fichiers streamés des resources démarrées.
    pub assets: crate::streaming::Assets,
    pub started: Instant,
    /// Joueurs à déconnecter, traités par la boucle de jeu (les scripts ne
    /// peuvent pas déclencher `playerDropped` pendant leur propre exécution).
    pub pending_drops: Vec<(PlayerId, String)>,
    pub perms: crate::perms::Permissions,
    pub entities: Entities,
    pub global_state: StateBag,
    /// Événements pour les scripts, déclenchés par la boucle de jeu après
    /// l'appel en cours (une native ne rappelle jamais un script).
    pub pending_events: Vec<(String, Value)>,
    /// Appels vocaux en cours.
    pub calls: crate::voice::Calls,
    next_id: PlayerId,
}

impl World {
    pub fn new(config: Arc<Config>) -> Self {
        let perms = crate::perms::Permissions::new(&config.permissions);
        Self {
            config,
            players: BTreeMap::new(),
            resources: Vec::new(),
            client_files: BTreeMap::new(),
            assets: Default::default(),
            started: Instant::now(),
            pending_drops: Vec::new(),
            perms,
            entities: Entities::default(),
            global_state: StateBag::default(),
            pending_events: Vec::new(),
            calls: Default::default(),
            next_id: 1,
        }
    }

    pub fn allocate_id(&mut self) -> PlayerId {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }

    pub fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    /// Envoi fiable : si la file du joueur est pleine (connexion trop lente ou
    /// client qui ne lit plus), il est déconnecté au lieu de faire gonfler la
    /// mémoire du serveur.
    pub fn send(&mut self, id: PlayerId, msg: ServerMsg) {
        if let Some(p) = self.players.get_mut(&id) {
            if let Err(TrySendError::Full(_)) = p.tx.try_send(msg) {
                if !p.overflowed {
                    p.overflowed = true;
                    self.pending_drops.push((id, "connexion trop lente (file d'envoi pleine)".into()));
                }
            }
        }
    }

    pub fn broadcast(&mut self, msg: ServerMsg) {
        let ids: Vec<PlayerId> = self.players.keys().copied().collect();
        for id in ids {
            self.send(id, msg.clone());
        }
    }

    /// Envoi non fiable (synchronisation) : abandonné si la file du joueur est
    /// déjà à moitié pleine. Le prochain état remplacera celui-ci.
    pub fn send_unreliable(&self, id: PlayerId, msg: ServerMsg) {
        if let Some(p) = self.players.get(&id) {
            if p.tx.capacity() > p.tx.max_capacity() / 2 {
                let _ = p.tx.try_send(msg);
            }
        }
    }

    /// Liste des scripts client à envoyer aux joueurs.
    pub fn resource_list_msg(&self) -> ServerMsg {
        let resources = self
            .resources
            .iter()
            .filter_map(|name| {
                self.client_files.get(name).map(|f| ClientResource {
                    name: name.clone(),
                    hash: f.hash.clone(),
                    size: f.bytes.len() as u64,
                })
            })
            .collect();
        let assets = self.resources.iter().flat_map(|r| self.assets.of(r)).map(|f| f.to_msg()).collect();
        ServerMsg::Resources { http_port: self.config.http_port(), resources, assets }
    }
}

/// Script client publié par le serveur.
pub struct ClientFile {
    pub hash: String,
    pub bytes: Arc<Vec<u8>>,
}

impl ClientFile {
    pub fn new(bytes: Vec<u8>) -> Self {
        let hash = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
        Self { hash, bytes: Arc::new(bytes) }
    }
}

/// Entités, sièges et state bags.
impl World {
    /// Santé ou tâche d'un PNJ modifiée : prévient les joueurs qui le voient.
    pub fn ped_changed(&mut self, id: EntityId) {
        if let Some(ped) = self.entities.get(id).and_then(|e| e.ped.as_ref()).map(|p| p.info()) {
            self.send_to_knowers(id, ServerMsg::PedUpdate { id, ped });
        }
    }

    /// Un PNJ est arrivé à destination : événement serveur `pedTaskDone`.
    pub fn ped_task_done(&mut self, id: EntityId) {
        self.ped_changed(id);
        self.pending_events.push(("pedTaskDone".into(), json!({ "ped": id })));
    }

    /// Position d'un joueur (pour les PNJ qui le suivent).
    pub fn player_pos(&self, id: PlayerId) -> Option<Vec3> {
        self.players.get(&id).map(|p| p.pos)
    }

    /// Envoie `msg` aux joueurs qui connaissent l'entité.
    pub fn send_to_knowers(&mut self, id: EntityId, msg: ServerMsg) {
        let ids: Vec<PlayerId> = self.players.values().filter(|p| p.known.contains(&id)).map(|p| p.id).collect();
        for p in ids {
            self.send(p, msg.clone());
        }
    }

    /// S'assure que le client de `player` connaît l'entité (avant de lui en parler).
    fn make_known(&mut self, player: PlayerId, id: EntityId) {
        let Some(info) = self.entities.get(id).map(|e| e.info()) else { return };
        if self.players.get_mut(&player).is_some_and(|p| p.known.insert(id)) {
            self.send(player, ServerMsg::EntityCreated { entity: info });
        }
    }

    pub fn set_state(&mut self, bag: Bag, key: &str, value: Option<String>) -> Result<(), String> {
        let changed = match bag {
            Bag::Global => self.global_state.set(key, value.clone())?,
            Bag::Player(id) => {
                self.players.get_mut(&id).ok_or(format!("joueur {id} introuvable"))?.state.set(key, value.clone())?
            }
            Bag::Entity(id) => {
                self.entities.get_mut(id).ok_or(format!("entité {id} introuvable"))?.state.set(key, value.clone())?
            }
        };
        if changed {
            let msg = ServerMsg::StateBag { bag, key: key.to_string(), value };
            match bag {
                Bag::Global | Bag::Player(_) => self.broadcast(msg),
                Bag::Entity(id) => self.send_to_knowers(id, msg),
            }
        }
        Ok(())
    }

    pub fn get_state(&self, bag: Bag, key: &str) -> Result<Option<String>, String> {
        let b = match bag {
            Bag::Global => &self.global_state,
            Bag::Player(id) => &self.players.get(&id).ok_or(format!("joueur {id} introuvable"))?.state,
            Bag::Entity(id) => &self.entities.get(id).ok_or(format!("entité {id} introuvable"))?.state,
        };
        Ok(b.get(key).cloned())
    }

    /// State bags à envoyer à un joueur qui arrive (global et autres joueurs).
    pub fn initial_state_msgs(&self, except: PlayerId) -> Vec<ServerMsg> {
        let mut out: Vec<ServerMsg> = self
            .global_state
            .iter()
            .map(|(k, v)| ServerMsg::StateBag { bag: Bag::Global, key: k.clone(), value: Some(v.clone()) })
            .collect();
        for p in self.players.values().filter(|p| p.id != except) {
            for (k, v) in p.state.iter() {
                out.push(ServerMsg::StateBag { bag: Bag::Player(p.id), key: k.clone(), value: Some(v.clone()) });
            }
        }
        out
    }

    /// Fait monter un joueur. `checks` : demande du joueur (distance, verrou
    /// vérifiés) ; `false` pour un script.
    pub fn seat(&mut self, player: PlayerId, vehicle: EntityId, seat: u8, checks: bool) -> Result<(), String> {
        let pos = self.players.get(&player).ok_or(format!("joueur {player} introuvable"))?.pos;
        let cfg = self.config.entities.clone();
        self.entities.enter(&cfg, player, pos, vehicle, seat, checks)?;
        self.make_known(player, vehicle);
        let vpos = self.entities.get(vehicle).map(|e| e.pos).unwrap_or(pos);
        if let Some(p) = self.players.get_mut(&player) {
            p.pos = vpos;
            p.last_move = Instant::now();
        }
        self.send_to_knowers(vehicle, ServerMsg::Seat { vehicle, seat, player: Some(player) });
        if seat == 0 {
            self.send_to_knowers(vehicle, ServerMsg::EntityOwner { id: vehicle, owner: Some(player) });
        }
        self.pending_events
            .push(("enteredVehicle".into(), json!({ "source": player, "vehicle": vehicle, "seat": seat })));
        Ok(())
    }

    /// Fait descendre un joueur. Renvoie le véhicule et la place.
    pub fn unseat(&mut self, player: PlayerId) -> Option<(EntityId, u8)> {
        let (vehicle, seat) = self.entities.leave(player)?;
        if let Some(p) = self.players.get_mut(&player) {
            p.grant_move_grace(Duration::from_secs(2));
        }
        let msg = ServerMsg::Seat { vehicle, seat, player: None };
        self.send_to_knowers(vehicle, msg.clone());
        if self.players.get(&player).is_some_and(|p| !p.known.contains(&vehicle)) {
            self.send(player, msg);
        }
        self.pending_events
            .push(("leftVehicle".into(), json!({ "source": player, "vehicle": vehicle, "seat": seat })));
        Some((vehicle, seat))
    }

    /// Supprime une entité : occupants descendus, clients prévenus.
    pub fn delete_entity(&mut self, id: EntityId) -> bool {
        let Some(occupants) = self.entities.get(id).map(|e| e.occupants().collect::<Vec<_>>()) else {
            return false;
        };
        for p in occupants {
            self.unseat(p);
        }
        self.entities.remove(id);
        self.send_to_knowers(id, ServerMsg::EntityRemoved { id });
        for p in self.players.values_mut() {
            p.known.remove(&id);
        }
        true
    }

    /// Déplace une entité (script) ; ses occupants suivent.
    pub fn teleport_entity(&mut self, id: EntityId, pos: Vec3, heading: Option<f32>) -> Result<(), String> {
        if !pos.is_finite() || heading.is_some_and(|h| !h.is_finite()) {
            return Err("position invalide".into());
        }
        let e = self.entities.get_mut(id).ok_or(format!("entité {id} introuvable"))?;
        e.pos = pos;
        if let Some(h) = heading {
            e.heading = h;
        }
        e.move_grace_until = Instant::now() + crate::entities::TELEPORT_GRACE;
        let heading = e.heading;
        if let Some(p) = e.ped.as_mut() {
            p.anchor = pos; // sa tâche repart d'ici
        }
        let occupants: Vec<PlayerId> = e.occupants().collect();
        self.move_occupants(&occupants, pos);
        self.send_to_knowers(id, ServerMsg::EntityTeleport { id, pos, heading });
        Ok(())
    }

    /// Les occupants d'un véhicule sont là où il est.
    pub fn move_occupants(&mut self, occupants: &[PlayerId], pos: Vec3) {
        let now = Instant::now();
        for o in occupants {
            if let Some(p) = self.players.get_mut(o) {
                p.pos = pos;
                p.last_move = now;
            }
        }
    }
}

/// Combat : santé, armes, morts.
impl World {
    pub fn send_loadout(&mut self, id: PlayerId) {
        let Some(p) = self.players.get(&id) else { return };
        let msg = ServerMsg::Loadout { current: p.loadout.current().to_string(), weapons: p.loadout.slots() };
        self.send(id, msg);
    }

    /// Santé d'un joueur : envoyée à lui et, s'il y en a un, à son agresseur.
    pub fn send_health(&mut self, id: PlayerId, also: Option<PlayerId>) {
        let Some(p) = self.players.get(&id) else { return };
        let msg = ServerMsg::Health { player: id, health: p.health, armor: p.armor };
        if let Some(o) = also.filter(|&o| o != id) {
            self.send(o, msg.clone());
        }
        self.send(id, msg);
    }

    /// Change la santé (bornée par `combat.player_health`). À 0, le joueur
    /// meurt : il descend de son véhicule et `playerDied` est déclenché. Au-dessus
    /// de 0, un mort revient à la vie là où il est. Renvoie `true` s'il vient de mourir.
    pub fn set_player_health(
        &mut self,
        id: PlayerId,
        health: u16,
        armor: Option<u16>,
        killer: Option<PlayerId>,
        weapon: Option<&str>,
    ) -> Result<bool, String> {
        let (max_health, max_armor) = (self.config.combat.player_health.max(1), self.config.combat.max_armor);
        let p = self.players.get_mut(&id).ok_or(format!("joueur {id} introuvable"))?;
        let was_dead = p.is_dead();
        p.health = health.min(max_health);
        if let Some(a) = armor {
            p.armor = a.min(max_armor);
        }
        if was_dead && !p.is_dead() {
            // Pas de « téléportation » permise par le temps passé à terre.
            p.last_move = Instant::now();
        }
        let died = p.is_dead() && !was_dead;
        self.send_health(id, killer);
        if died {
            self.unseat(id);
            self.pending_events
                .push(("playerDied".into(), json!({ "player": id, "killer": killer, "weapon": weapon })));
        }
        Ok(died)
    }

    /// Joueurs à moins de `radius` mètres de `pos`.
    pub fn players_near(&self, pos: Vec3, radius: f32) -> Vec<PlayerId> {
        self.players.values().filter(|p| p.pos.distance(pos) <= radius).map(|p| p.id).collect()
    }
}

/// Explosions en chaîne au maximum par explosion (un parking plein de
/// véhicules abîmés ne peut pas geler le tick).
const MAX_CHAIN: usize = 32;

/// Dégâts des véhicules et explosions (toujours décidés par le serveur).
impl World {
    pub fn vehicle_changed(&mut self, id: EntityId) {
        if let Some(vehicle) = self.entities.get(id).and_then(|e| e.vehicle.as_ref()).map(|v| v.info()) {
            self.send_to_knowers(id, ServerMsg::VehicleUpdate { id, vehicle });
        }
    }

    /// Abîme un véhicule ; s'il est détruit, il explose (et peut en faire
    /// exploser d'autres). `cause` : arme, `collision`, `explosion`, `script`.
    pub fn damage_vehicle(&mut self, id: EntityId, amount: u16, attacker: Option<PlayerId>, cause: &str) {
        if let Some(pos) = self.hurt_vehicle(id, amount, attacker, cause) {
            let (radius, damage) = (self.config.entities.vehicles.explosion_radius, self.config.entities.vehicles.explosion_damage);
            self.explode(pos, radius, damage, attacker);
        }
    }

    /// Applique les dégâts sans faire exploser ; renvoie la position si le
    /// véhicule vient d'être détruit.
    fn hurt_vehicle(&mut self, id: EntityId, amount: u16, attacker: Option<PlayerId>, cause: &str) -> Option<Vec3> {
        let share = self.config.entities.vehicles.engine_share;
        let e = self.entities.get_mut(id)?;
        let pos = e.pos;
        let v = e.vehicle.as_mut()?;
        if v.destroyed || v.invincible || amount == 0 {
            return None;
        }
        let destroyed = v.damage(amount, share);
        let (body, engine) = (v.body, v.engine);
        self.vehicle_changed(id);
        self.pending_events.push((
            "vehicleDamaged".into(),
            json!({ "vehicle": id, "damage": amount, "attacker": attacker, "cause": cause, "body": body, "engine": engine }),
        ));
        if destroyed {
            self.vehicle_destroyed(id, attacker);
            return Some(pos);
        }
        None
    }

    /// Véhicule détruit : ses occupants descendent (l'explosion les touche),
    /// événement `vehicleDestroyed`.
    pub fn vehicle_destroyed(&mut self, id: EntityId, attacker: Option<PlayerId>) {
        let occupants: Vec<PlayerId> = self.entities.get(id).map(|e| e.occupants().collect()).unwrap_or_default();
        for p in occupants {
            self.unseat(p);
        }
        self.pending_events.push(("vehicleDestroyed".into(), json!({ "vehicle": id, "attacker": attacker })));
    }

    /// Explosion : blesse joueurs, PNJ et véhicules dans le rayon (dégâts
    /// décroissant jusqu'au bord). Un véhicule détruit explose à son tour.
    pub fn explode(&mut self, pos: Vec3, radius: f32, damage: u16, attacker: Option<PlayerId>) {
        let cfg = self.config.entities.vehicles.clone();
        let cull = self.config.cull_distance;
        let mut queue = vec![pos];
        let mut done = 0;
        while let Some(at) = queue.pop() {
            done += 1;
            if done > MAX_CHAIN {
                tracing::warn!("explosions en chaîne : limite de {MAX_CHAIN} atteinte");
                break;
            }
            for o in self.players_near(at, cull) {
                self.send(o, ServerMsg::Explosion { pos: at, radius });
            }
            self.pending_events.push(("explosion".into(), json!({ "pos": at, "radius": radius, "attacker": attacker })));

            let hit_players: Vec<(PlayerId, u16)> = self
                .players
                .values()
                .filter(|p| !p.is_dead())
                .map(|p| (p.id, cfg.explosion_at(radius, damage, p.pos.distance(at))))
                .filter(|(_, d)| *d > 0)
                .collect();
            for (id, d) in hit_players {
                let Some(p) = self.players.get(&id) else { continue };
                let (health, armor) = crate::combat::apply_damage(p.health, p.armor, d);
                let _ = self.set_player_health(id, health, Some(armor), attacker, Some("explosion"));
            }

            let hit_entities: Vec<(EntityId, u16)> = self
                .entities
                .iter()
                .map(|e| (e.id, cfg.explosion_at(radius, damage, e.pos.distance(at))))
                .filter(|(_, d)| *d > 0)
                .collect();
            for (id, d) in hit_entities {
                let Some(e) = self.entities.get(id) else { continue };
                if let Some(health) = e.ped.as_ref().filter(|p| !p.is_dead()).map(|p| p.health) {
                    if let Ok(died) = self.entities.set_health(id, health.saturating_sub(d)) {
                        self.ped_changed(id);
                        if died {
                            self.pending_events
                                .push(("pedDied".into(), json!({ "ped": id, "killer": attacker, "weapon": "explosion" })));
                        }
                    }
                } else if e.vehicle.is_some() {
                    let amount = (d as f32 * cfg.explosion_vehicle_factor).min(u16::MAX as f32) as u16;
                    if let Some(p) = self.hurt_vehicle(id, amount, attacker, "explosion") {
                        queue.push(p);
                    }
                }
            }
        }
    }
}

/// Chat vocal : état des joueurs et routage (voir `voice.rs`).
impl World {
    pub fn send_voice_config(&mut self, id: PlayerId) {
        let Some(p) = self.players.get(&id) else { return };
        let msg = ServerMsg::VoiceConfig {
            ranges: self.config.voice.ranges.clone(),
            level: p.voice.level,
            radio: p.voice.radio,
            call: p.voice.call,
            muted: p.voice.muted,
        };
        self.send(id, msg);
    }

    /// Relaie une trame audio aux joueurs que le serveur a choisis.
    pub fn relay_voice(&self, from: PlayerId, seq: u32, target: VoiceTarget, data: Vec<u8>) -> usize {
        let cfg = &self.config.voice;
        let Some(p) = self.players.get(&from) else { return 0 };
        if crate::voice::can_speak(cfg, &p.voice, p.is_dead(), target).is_err() {
            return 0;
        }
        let speaker = crate::voice::Listener { id: from, pos: p.pos, state: &p.voice };
        let others = self.players.values().map(|o| crate::voice::Listener { id: o.id, pos: o.pos, state: &o.voice });
        let to = crate::voice::recipients(cfg, &speaker, target, others);
        for (id, gain) in &to {
            self.send_unreliable(*id, ServerMsg::Voice { from, seq, target, gain: *gain, data: data.clone() });
        }
        to.len()
    }

    pub fn set_voice_level(&mut self, id: PlayerId, level: u8) {
        let max = self.config.voice.ranges.len();
        if let Some(p) = self.players.get_mut(&id) {
            if (level as usize) < max {
                p.voice.level = level;
            }
        }
        // Renvoyé même si refusé : le client se resynchronise.
        self.send_voice_config(id);
    }

    pub fn set_radio(&mut self, id: PlayerId, channel: Option<u32>) -> Result<(), String> {
        if channel.is_some_and(|c| c == 0 || c > self.config.voice.max_radio_channel) {
            return Err(format!("canal radio invalide (1 à {})", self.config.voice.max_radio_channel));
        }
        let p = self.players.get_mut(&id).ok_or("joueur introuvable")?;
        p.voice.radio = channel;
        self.send_voice_config(id);
        Ok(())
    }

    pub fn set_voice_muted(&mut self, id: PlayerId, muted: bool) -> Result<(), String> {
        let p = self.players.get_mut(&id).ok_or("joueur introuvable")?;
        p.voice.muted = muted;
        self.send_voice_config(id);
        Ok(())
    }

    pub fn start_call(&mut self, players: &[PlayerId]) -> Result<u32, String> {
        if let Some(missing) = players.iter().find(|p| !self.players.contains_key(p)) {
            return Err(format!("joueur #{missing} introuvable"));
        }
        let (call, ended) = self.calls.start(players, self.config.voice.max_call_size)?;
        for (old, rest) in ended {
            self.call_ended(old, &rest);
        }
        let members = self.calls.members(call).map(<[PlayerId]>::to_vec).unwrap_or_default();
        for id in &members {
            if let Some(p) = self.players.get_mut(id) {
                p.voice.call = Some(call);
            }
            self.send_voice_config(*id);
        }
        self.pending_events.push(("callStarted".into(), json!({ "call": call, "players": members })));
        Ok(call)
    }

    pub fn end_call(&mut self, call: u32) -> bool {
        match self.calls.end(call) {
            Some(members) => {
                self.call_ended(call, &members);
                true
            }
            None => false,
        }
    }

    /// Le joueur raccroche (ou se déconnecte).
    pub fn leave_call(&mut self, id: PlayerId) {
        if let Some(p) = self.players.get_mut(&id) {
            if p.voice.call.take().is_some() {
                self.send_voice_config(id);
            }
        }
        if let Some((call, rest)) = self.calls.leave(id) {
            self.call_ended(call, &rest);
        }
    }

    fn call_ended(&mut self, call: u32, members: &[PlayerId]) {
        for id in members {
            if let Some(p) = self.players.get_mut(id) {
                if p.voice.call == Some(call) {
                    p.voice.call = None;
                }
            }
            self.send_voice_config(*id);
        }
        self.pending_events.push(("callEnded".into(), json!({ "call": call, "players": members })));
    }
}

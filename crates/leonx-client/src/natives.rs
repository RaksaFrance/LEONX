//! Natives des scripts client.
//!
//! Elles agissent ici sur un joueur simulé. Le futur client GTA VI fournira
//! les mêmes natives, branchées sur le moteur du jeu.

use leonx_protocol::{Bag, ClientMsg, EntityId, EntityInfo, EntityKind, PlayerId, StreamAsset, Target, Vec3, VehicleInfo, WeaponSlot, VoiceTarget};
use leonx_protocol::ped::{PedInfo, TaskJson};
use leonx_script_host::Natives;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::mpsc::UnboundedSender;

pub struct RemotePlayer {
    pub name: String,
    /// Connecté avec un compte LEONX.
    pub verified: bool,
    pub pos: Vec3,
    pub heading: f32,
    /// Présent dans la dernière synchronisation (donc à portée).
    pub visible: bool,
}

/// Entité connue du client (à portée).
pub struct ClientEntity {
    pub kind: EntityKind,
    pub model: String,
    pub pos: Vec3,
    pub heading: f32,
    pub owner: Option<PlayerId>,
    pub seats: Vec<Option<PlayerId>>,
    pub state: BTreeMap<String, String>,
    /// PNJ seulement : santé et tâche.
    pub ped: Option<PedInfo>,
    /// Véhicules seulement : santé.
    pub vehicle: Option<VehicleInfo>,
}

impl ClientEntity {
    pub fn new(e: EntityInfo) -> Self {
        Self {
            kind: e.kind,
            model: e.model,
            pos: e.pos,
            heading: e.heading,
            owner: e.owner,
            seats: e.seats,
            state: e.state.into_iter().collect(),
            ped: e.ped,
            vehicle: e.vehicle,
        }
    }

    pub fn to_json(&self, id: EntityId) -> Value {
        json!({ "id": id, "kind": self.kind, "model": self.model, "pos": self.pos, "heading": self.heading,
                "owner": self.owner, "seats": self.seats,
                "ped": self.ped.as_ref().map(|p| json!({ "health": p.health, "max_health": p.max_health, "dead": p.is_dead(), "task": TaskJson::from(&p.task) })),
                "vehicle": self.vehicle })
    }
}

/// Fichier streamé annoncé par le serveur.
pub struct AssetEntry {
    pub asset: StreamAsset,
    /// Présent et vérifié dans le cache.
    pub ready: bool,
}

/// Taille maximale d'un panneau d'interface (JSON).
const MAX_PANEL_BYTES: usize = 64 * 1024;

/// Taille maximale d'un fichier lu par un script (`ReadAsset`).
const MAX_SCRIPT_READ: u64 = 1024 * 1024;

pub struct ClientState {
    pub local_id: u32,
    pub pos: Vec3,
    pub heading: f32,
    /// Centre du déplacement simulé.
    pub center: Vec3,
    pub players: BTreeMap<u32, RemotePlayer>,
    pub out: UnboundedSender<ClientMsg>,
    pub started: Instant,
    /// Limite les événements envoyés par les scripts (en dessous de celle du
    /// serveur, pour ne pas se faire expulser).
    pub server_events: TokenBucket,
    pub entities: BTreeMap<EntityId, ClientEntity>,
    /// Véhicule et place du joueur local.
    pub vehicle: Option<(EntityId, u8)>,
    pub global_state: BTreeMap<String, String>,
    pub player_states: BTreeMap<PlayerId, BTreeMap<String, String>>,
    pub assets: Vec<AssetEntry>,
    /// Santé et armes du joueur local, telles que le serveur les a envoyées
    /// (le chargeur est décompté localement à chaque tir).
    pub health: u16,
    pub armor: u16,
    pub weapon: String,
    pub weapons: Vec<WeaponSlot>,
    /// Interface : panneaux affichés.
    pub ui: leonx_ui::Ui,
    /// Dernier avertissement « trop de mises à jour » par resource.
    pub ui_warned: BTreeMap<String, Instant>,
    /// Chat vocal : état envoyé par le serveur.
    pub voice: LocalVoice,
    /// Joueurs entendus en ce moment.
    pub talking: BTreeMap<PlayerId, Talker>,
    /// Audio du chat vocal (micro, Opus, haut-parleur), partagé avec la boucle audio.
    pub audio: std::sync::Arc<Mutex<crate::audio::VoiceIo>>,
}

/// État vocal du joueur local (message `VoiceConfig`).
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct LocalVoice {
    pub ranges: Vec<f32>,
    pub level: u8,
    pub radio: Option<u32>,
    pub call: Option<u32>,
    pub muted: bool,
}

/// Un joueur qui parle : il « se tait » après `TALK_TIMEOUT` sans trame.
pub struct Talker {
    pub last: Instant,
    pub target: VoiceTarget,
    pub gain: u8,
    pub frames: u64,
}

pub fn target_name(t: VoiceTarget) -> &'static str {
    match t {
        VoiceTarget::Proximity => "proximity",
        VoiceTarget::Radio => "radio",
        VoiceTarget::Call => "call",
    }
}

/// Seau à jetons : débit moyen avec rafales.
pub struct TokenBucket {
    rate: f64,
    burst: f64,
    tokens: f64,
    last: Instant,
}

impl TokenBucket {
    pub fn new(per_sec: f64, burst: f64) -> Self {
        Self { rate: per_sec, burst, tokens: burst, last: Instant::now() }
    }

    pub fn take(&mut self) -> bool {
        let now = Instant::now();
        self.tokens = (self.tokens + now.duration_since(self.last).as_secs_f64() * self.rate).min(self.burst);
        self.last = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

impl ClientState {
    pub fn loadout_json(&self) -> Value {
        json!({ "current": self.weapon, "weapons": self.weapons })
    }

    /// Décompte local d'une munition (le serveur fait le sien, qui fait foi).
    pub fn fire_locally(&mut self) {
        if let Some(w) = self.weapons.iter_mut().find(|w| w.name == self.weapon) {
            w.clip = w.clip.saturating_sub(1);
        }
    }

    pub fn teleport(&mut self, pos: Vec3) {
        self.center = pos;
        self.pos = pos;
        let _ = self.out.send(ClientMsg::Position { pos, heading: self.heading });
    }
}

#[derive(Clone)]
pub struct ClientNatives {
    state: Arc<Mutex<ClientState>>,
}

impl ClientNatives {
    pub fn new(state: Arc<Mutex<ClientState>>) -> Self {
        Self { state }
    }
}

fn args<T: DeserializeOwned>(v: Value) -> Result<T, String> {
    serde_json::from_value(v).map_err(|e| format!("arguments invalides : {e}"))
}

/// Acoustique d'une pièce : un préréglage (`piece`, `salle_de_bain`,
/// `couloir`, `garage`, `entrepot`, `tunnel`, `eglise`) ou
/// `{ "rt60": 1.2, "wet": -10, "damping": 5000, "predelay": 10, "size": 1, "reflect": 0.6 }`.
fn parse_acoustics(v: &Value) -> Result<leonx_voice::Acoustics, String> {
    match v {
        Value::String(s) => leonx_voice::Acoustics::preset(s).ok_or_else(|| format!("acoustique inconnue : {s}")),
        Value::Object(o) => {
            let get = |k: &str, d: f32| o.get(k).map_or(Some(d), |v| v.as_f64().map(|v| v as f32)).ok_or(format!("`{k}` invalide"));
            leonx_voice::Acoustics::custom(get("rt60", 1.0)?, get("wet", -10.0)?, get("damping", 5000.0)?, get("predelay", 10.0)?, get("size", 1.0)?)?
                .with_reflectivity(get("reflect", 0.6)?)
        }
        _ => Err("acoustique : un nom ou { rt60, wet, damping, predelay, size }".into()),
    }
}

/// Matière d'un mur : un nom (`verre`, `vehicule`, `bois`, `placo`, `beton`,
/// ou en anglais) ou `{ "db": -15, "cutoff": 900 }`.
fn parse_material(v: &Value) -> Result<leonx_voice::Material, String> {
    match v {
        Value::String(s) => leonx_voice::Material::parse(s).ok_or_else(|| format!("matière inconnue : {s}")),
        Value::Object(o) => {
            let get = |k: &str| o.get(k).and_then(Value::as_f64).map(|v| v as f32).ok_or(format!("`{k}` manquant"));
            leonx_voice::Material::custom(get("db")?, get("cutoff")?)
        }
        _ => Err("matière : un nom ou { db, cutoff }".into()),
    }
}

#[derive(Deserialize)]
struct Text {
    text: String,
}

impl Natives for ClientNatives {
    fn call(&mut self, resource: &str, name: &str, a: Value) -> Result<Value, String> {
        let mut s = self.state.lock().map_err(|_| "état du client corrompu".to_string())?;
        match name {
            "GetLocalPlayerId" => Ok(json!(s.local_id)),
            "GetLocalPosition" => Ok(json!(s.pos)),
            "SetLocalPosition" => {
                #[derive(Deserialize)]
                struct A {
                    pos: Vec3,
                }
                let A { pos } = args(a)?;
                if !pos.is_finite() {
                    return Err("position invalide".into());
                }
                s.teleport(pos);
                Ok(Value::Null)
            }
            "GetNearbyPlayers" => Ok(json!(s
                .players
                .iter()
                .filter(|(_, p)| p.visible)
                .map(|(id, p)| json!({ "id": id, "name": p.name, "verified": p.verified, "pos": p.pos, "heading": p.heading }))
                .collect::<Vec<_>>())),
            "TriggerServerEvent" => {
                #[derive(Deserialize)]
                struct A {
                    name: String,
                    payload: Value,
                }
                let A { name, payload } = args(a)?;
                if !s.server_events.take() {
                    return Err("trop d'événements envoyés au serveur (limite de débit)".into());
                }
                s.out.send(ClientMsg::ServerEvent { name, payload: payload.to_string() }).map_err(|_| "déconnecté".to_string())?;
                Ok(Value::Null)
            }
            "SendChatMessage" => {
                let Text { text } = args(a)?;
                s.out.send(ClientMsg::Chat { text }).map_err(|_| "déconnecté".to_string())?;
                Ok(Value::Null)
            }
            "AddChatMessage" => {
                let Text { text } = args(a)?;
                println!("* {text}");
                Ok(Value::Null)
            }
            "ShowNotification" => {
                let Text { text } = args(a)?;
                println!("[notification] {text}");
                Ok(Value::Null)
            }
            "GetGameTimer" => Ok(json!(s.started.elapsed().as_millis() as u64)),
            "GetEntities" => {
                #[derive(Deserialize)]
                struct A {
                    kind: Option<EntityKind>,
                }
                let A { kind } = args(a)?;
                Ok(json!(s
                    .entities
                    .iter()
                    .filter(|(_, e)| kind.is_none_or(|k| e.kind == k))
                    .map(|(id, e)| e.to_json(*id))
                    .collect::<Vec<_>>()))
            }
            "GetEntity" => {
                #[derive(Deserialize)]
                struct A {
                    id: EntityId,
                }
                let A { id } = args(a)?;
                Ok(s.entities.get(&id).map(|e| e.to_json(id)).unwrap_or(Value::Null))
            }
            "GetState" => {
                #[derive(Deserialize)]
                struct A {
                    bag: Bag,
                    key: String,
                }
                let A { bag, key } = args(a)?;
                let value = match bag {
                    Bag::Global => s.global_state.get(&key),
                    Bag::Player(id) => s.player_states.get(&id).and_then(|b| b.get(&key)),
                    Bag::Entity(id) => s.entities.get(&id).and_then(|e| e.state.get(&key)),
                };
                Ok(value.and_then(|v| serde_json::from_str(v).ok()).unwrap_or(Value::Null))
            }
            "SetState" => Err("les state bags sont en lecture seule côté client : passez par un événement serveur".into()),
            "EnterVehicle" => {
                #[derive(Deserialize)]
                struct A {
                    id: EntityId,
                    #[serde(default)]
                    seat: u8,
                }
                let A { id, seat } = args(a)?;
                s.out.send(ClientMsg::EnterVehicle { id, seat }).map_err(|_| "déconnecté".to_string())?;
                Ok(Value::Null)
            }
            "LeaveVehicle" => {
                s.out.send(ClientMsg::LeaveVehicle).map_err(|_| "déconnecté".to_string())?;
                Ok(Value::Null)
            }
            "GetAssets" => {
                #[derive(Deserialize)]
                struct A {
                    resource: Option<String>,
                }
                let a: A = args(a)?;
                Ok(Value::Array(
                    s.assets
                        .iter()
                        .filter(|e| a.resource.as_deref().is_none_or(|r| r == e.asset.resource))
                        .map(|e| json!({ "resource": e.asset.resource, "name": e.asset.name, "size": e.asset.size, "ready": e.ready }))
                        .collect(),
                ))
            }
            // Équivalent de `LoadResourceFile` pour les fichiers streamés (texte).
            "ReadAsset" => {
                #[derive(Deserialize)]
                struct A {
                    resource: String,
                    name: String,
                }
                let a: A = args(a)?;
                let entry = s
                    .assets
                    .iter_mut()
                    .find(|e| e.asset.resource == a.resource && e.asset.name == a.name)
                    .ok_or_else(|| format!("`{}/{}` n'est pas streamé par le serveur", a.resource, a.name))?;
                if !entry.ready {
                    return Err("pas encore téléchargé (attendez l'événement assetsReady)".into());
                }
                match crate::assets::read_verified(&entry.asset, MAX_SCRIPT_READ) {
                    Ok(bytes) => String::from_utf8(bytes).map(Value::String).map_err(|_| "fichier binaire : seuls les fichiers texte se lisent depuis un script".into()),
                    Err(e) => {
                        entry.ready = false;
                        tracing::warn!("{}/{} : {e:#}", a.resource, a.name);
                        Err(format!("{e:#}"))
                    }
                }
            }
            "GetLocalVoice" => Ok(json!(s.voice)),
            "GetVoiceAudio" => {
                let io = s.audio.lock().unwrap();
                Ok(json!({
                    "mode": io.engine.mode.name(),
                    "push_to_talk": io.engine.ptt,
                    "target": target_name(io.target),
                    "transmitting": io.engine.is_transmitting(),
                    "input_level": io.engine.input_level(),
                    "microphone": io.devices.as_ref().and_then(|d| d.input.as_ref()).map(|i| i.name.clone()),
                    "speaker": io.devices.as_ref().and_then(|d| d.output.as_ref()).map(|o| o.name.clone()),
                    "spatial": io.engine.effects.spatial,
                    "radio_effects": io.engine.effects.radio,
                    "radio_volume": io.engine.radio_volume,
                    "echo_cancel": io.engine.processing().echo,
                    "noise_suppression": io.engine.processing().noise.name(),
                    "auto_gain": io.engine.processing().gain,
                    "processing_active": io.engine.processing_active(),
                    "occlusion": io.engine.effects.occlusion,
                    "walls": io.engine.world.len(),
                    "reverb": io.engine.effects.reverb,
                    "reflections": io.engine.effects.reflections,
                    "reflection_order": io.engine.effects.reflection_order,
                    "rooms": io.engine.world.room_count(),
                    "doors": io.engine.world.door_count(),
                    "corridors": io.engine.world.corridor_count(),
                    "junctions": io.engine.world.junction_count(),
                    "stairs": io.engine.world.stairs_count(),
                    "stairwells": io.engine.world.stairwell_count(),
                }))
            }
            "SetVoiceInputMode" => {
                #[derive(Deserialize)]
                struct A {
                    mode: String,
                }
                let A { mode } = args(a)?;
                let mode = leonx_voice::InputMode::parse(&mode).ok_or("mode inconnu (off, ptt, vad)")?;
                s.audio.lock().unwrap().engine.mode = mode;
                Ok(Value::Null)
            }
            "SetVoicePushToTalk" => {
                #[derive(Deserialize)]
                struct A {
                    pressed: bool,
                    target: Option<String>,
                }
                let A { pressed, target } = args(a)?;
                let target = match target.as_deref() {
                    None | Some("proximity") => VoiceTarget::Proximity,
                    Some("radio") => VoiceTarget::Radio,
                    Some("call") => VoiceTarget::Call,
                    Some(_) => return Err("canal inconnu (proximity, radio, call)".into()),
                };
                let mut io = s.audio.lock().unwrap();
                io.engine.ptt = pressed;
                if pressed {
                    io.target = target;
                }
                Ok(Value::Null)
            }
            "SetVoiceEffects" => {
                #[derive(Deserialize)]
                struct A {
                    spatial: Option<bool>,
                    radio: Option<bool>,
                    occlusion: Option<bool>,
                    reverb: Option<bool>,
                    reflections: Option<bool>,
                    reflection_order: Option<u8>,
                }
                let A { spatial, radio, occlusion, reverb, reflections, reflection_order } = args(a)?;
                if let Some(o) = reflection_order {
                    if !(1..=leonx_voice::early::MAX_ORDER).contains(&o) {
                        return Err(format!("ordre des réflexions : 1 à {}", leonx_voice::early::MAX_ORDER));
                    }
                }
                let mut io = s.audio.lock().unwrap();
                if let Some(v) = spatial {
                    io.engine.effects.spatial = v;
                }
                if let Some(v) = radio {
                    io.engine.effects.radio = v;
                }
                if let Some(v) = occlusion {
                    io.engine.effects.occlusion = v;
                }
                if let Some(v) = reverb {
                    io.engine.effects.reverb = v;
                }
                if let Some(v) = reflections {
                    io.engine.effects.reflections = v;
                }
                if let Some(v) = reflection_order {
                    io.engine.effects.reflection_order = v;
                }
                Ok(Value::Null)
            }
            // Murs de la voix (voir leonx_voice::occlusion). Chaque resource ne
            // retire que les siens ; ils disparaissent avec elle.
            "AddVoiceWall" => {
                #[derive(Deserialize)]
                struct A {
                    center: Vec3,
                    size: Vec3,
                    #[serde(default)]
                    heading: f32,
                    material: Value,
                }
                let A { center, size, heading, material } = args(a)?;
                let wall = leonx_voice::Wall::new(
                    [center.x, center.y, center.z],
                    [size.x, size.y, size.z],
                    heading,
                    parse_material(&material)?,
                )?;
                let id = s.audio.lock().unwrap().engine.world.add(resource, wall)?;
                Ok(json!(id))
            }
            // Portes : une ouverture dans un mur, plus ou moins ouverte (la voix
            // passe tout droit, ou contourne le bord).
            "AddVoiceDoor" => {
                #[derive(Deserialize)]
                struct A {
                    center: Vec3,
                    size: Vec3,
                    #[serde(default)]
                    heading: f32,
                    material: Option<Value>,
                    open: Option<f32>,
                }
                let A { center, size, heading, material, open } = args(a)?;
                let material = match material {
                    Some(m) => parse_material(&m)?,
                    None => leonx_voice::Material::Wood,
                };
                let wall = leonx_voice::Wall::new([center.x, center.y, center.z], [size.x, size.y, size.z], heading, material)?;
                let door = leonx_voice::Door::new(wall, open.unwrap_or(1.0))?;
                let id = s.audio.lock().unwrap().engine.world.add_door(resource, door)?;
                Ok(json!(id))
            }
            // Couloirs : ils guident la voix, et elle en passe les angles.
            "AddVoiceCorridor" => {
                #[derive(Deserialize)]
                struct A {
                    points: Vec<[f32; 2]>,
                    z: f32,
                    width: f32,
                    height: Option<f32>,
                    reflect: Option<f32>,
                }
                let A { points, z, width, height, reflect } = args(a)?;
                let c = leonx_voice::occlusion::Corridor::new(points, z, width, height.unwrap_or(3.0), reflect.unwrap_or(0.65))?;
                let id = s.audio.lock().unwrap().engine.world.add_corridor(resource, c)?;
                Ok(json!(id))
            }
            // Escaliers : paliers au sol, la cage perce les dalles.
            "AddVoiceStairs" => {
                #[derive(Deserialize)]
                struct A {
                    bottom: Vec3,
                    top: Vec3,
                    width: Option<f32>,
                    reflect: Option<f32>,
                    acoustics: Option<Value>,
                }
                let A { bottom, top, width, reflect, acoustics } = args(a)?;
                let mut st = leonx_voice::occlusion::Stairs::new(
                    [bottom.x, bottom.y, bottom.z],
                    [top.x, top.y, top.z],
                    width.unwrap_or(1.5),
                    reflect.unwrap_or(0.6),
                )?;
                if let Some(v) = acoustics.filter(|v| !v.is_null()) {
                    st = st.with_acoustics(parse_acoustics(&v)?);
                }
                let id = s.audio.lock().unwrap().engine.world.add_stairs(resource, st)?;
                Ok(json!(id))
            }
            // Cage d'escalier : un puits au sol et les niveaux des étages.
            "AddVoiceStairwell" => {
                #[derive(Deserialize)]
                struct A {
                    center: [f32; 2],
                    size: [f32; 2],
                    heading: Option<f32>,
                    floors: Vec<f32>,
                    reflect: Option<f32>,
                    acoustics: Option<Value>,
                }
                let A { center, size, heading, floors, reflect, acoustics } = args(a)?;
                if floors.len() > leonx_voice::occlusion::MAX_WELL_FLOORS {
                    return Err("trop d'étages".into());
                }
                let mut w = leonx_voice::occlusion::Stairwell::new(center, size, heading.unwrap_or(0.0), floors, reflect.unwrap_or(0.6))?;
                if let Some(v) = acoustics.filter(|v| !v.is_null()) {
                    w = w.with_acoustics(parse_acoustics(&v)?);
                }
                let id = s.audio.lock().unwrap().engine.world.add_stairwell(resource, w)?;
                Ok(json!(id))
            }
            "SetVoiceDoor" => {
                #[derive(Deserialize)]
                struct A {
                    id: u32,
                    open: f32,
                }
                let A { id, open } = args(a)?;
                Ok(json!(s.audio.lock().unwrap().engine.world.set_door_open(resource, id, open)))
            }
            // Pièces : zones de réverbération (ne bloquent pas le son).
            "AddVoiceRoom" => {
                #[derive(Deserialize)]
                struct A {
                    center: Vec3,
                    size: Vec3,
                    #[serde(default)]
                    heading: f32,
                    acoustics: Value,
                }
                let A { center, size, heading, acoustics } = args(a)?;
                let room = leonx_voice::Room::new(
                    [center.x, center.y, center.z],
                    [size.x, size.y, size.z],
                    heading,
                    parse_acoustics(&acoustics)?,
                )?;
                let id = s.audio.lock().unwrap().engine.world.add_room(resource, room)?;
                Ok(json!(id))
            }
            "GetVoiceRoom" => {
                let io = s.audio.lock().unwrap();
                Ok(match io.engine.listener_room().and_then(|id| io.engine.world.room(id).map(|r| (id, r))) {
                    Some((id, r)) => json!({ "id": id, "name": r.acoustics.name, "rt60": r.acoustics.rt60 }),
                    None => Value::Null,
                })
            }
            "RemoveVoiceRoom" | "RemoveVoiceWall" | "RemoveVoiceDoor" | "RemoveVoiceCorridor" | "RemoveVoiceStairs" | "RemoveVoiceStairwell" => {
                #[derive(Deserialize)]
                struct A {
                    id: u32,
                }
                let A { id } = args(a)?;
                Ok(json!(s.audio.lock().unwrap().engine.world.remove(resource, id)))
            }
            "ClearVoiceWalls" => Ok(json!(s.audio.lock().unwrap().engine.world.remove_owner(resource))),
            "SetPlayerOcclusion" => {
                #[derive(Deserialize)]
                struct A {
                    player: PlayerId,
                    material: Option<Value>,
                }
                let A { player, material } = args(a)?;
                let m = material.as_ref().map(parse_material).transpose()?.map(|m| m.muffle());
                s.audio.lock().unwrap().engine.set_script_muffle(resource, player, m);
                Ok(Value::Null)
            }
            "GetVoiceOcclusion" => {
                #[derive(Deserialize)]
                struct A {
                    player: PlayerId,
                }
                let A { player } = args(a)?;
                let io = s.audio.lock().unwrap();
                Ok(match io.engine.occlusion(player) {
                    Some(p) => json!({
                        "db": p.muffle.db,
                        "cutoff": p.muffle.cutoff,
                        "walls": p.walls,
                        "via": p.via.map(|v| json!({
                            "door": v.door(),
                            "doors": v.doors().collect::<Vec<u32>>(),
                            "hops": v.hops().map(|h| match h {
                                leonx_voice::occlusion::Hop::Door(d) => json!({ "door": d }),
                                leonx_voice::occlusion::Hop::Corner { corridor, vertex } => json!({ "corridor": corridor, "corner": vertex }),
                                leonx_voice::occlusion::Hop::Junction(j) => json!({ "junction": j }),
                                leonx_voice::occlusion::Hop::Stairs { stairs, up } => json!({ "stairs": stairs, "up": up }),
                                leonx_voice::occlusion::Hop::Well { well, from, to } => json!({ "stairwell": well, "from": from, "to": to }),
                            }).collect::<Vec<Value>>(),
                            "point": { "x": v.point[0], "y": v.point[1], "z": v.point[2] },
                            "angle": v.angle,
                            "extra": v.extra,
                        })),
                    }),
                    None => Value::Null,
                })
            }
            "SetVoiceProcessing" => {
                #[derive(Deserialize)]
                struct A {
                    echo: Option<bool>,
                    noise: Option<String>,
                    gain: Option<bool>,
                }
                let A { echo, noise, gain } = args(a)?;
                let noise = match noise {
                    Some(n) => Some(
                        leonx_voice::NoiseLevel::parse(&n).ok_or("niveau de bruit inconnu (off, low, moderate, high, very_high)")?,
                    ),
                    None => None,
                };
                let mut io = s.audio.lock().unwrap();
                let mut p = io.engine.processing();
                p.echo = echo.unwrap_or(p.echo);
                p.noise = noise.unwrap_or(p.noise);
                p.gain = gain.unwrap_or(p.gain);
                io.engine.set_processing(p);
                Ok(Value::Null)
            }
            "SetRadioVolume" => {
                #[derive(Deserialize)]
                struct A {
                    volume: u8,
                }
                let A { volume } = args(a)?;
                s.audio.lock().unwrap().engine.radio_volume = volume.min(200);
                Ok(Value::Null)
            }
            "SetPlayerVoiceVolume" => {
                #[derive(Deserialize)]
                struct A {
                    player: PlayerId,
                    volume: u8,
                }
                let A { player, volume } = args(a)?;
                s.audio.lock().unwrap().engine.set_volume(player, volume);
                Ok(Value::Null)
            }
            "GetTalkingPlayers" => Ok(json!(s.talking.keys().collect::<Vec<_>>())),
            "SetVoiceRange" => {
                #[derive(Deserialize)]
                struct A {
                    level: u8,
                }
                let A { level } = args(a)?;
                if level as usize >= s.voice.ranges.len() {
                    return Err(format!("portée inconnue (0 à {})", s.voice.ranges.len().saturating_sub(1)));
                }
                s.out.send(ClientMsg::VoiceRange { level }).map_err(|_| "déconnecté".to_string())?;
                Ok(Value::Null)
            }
            "GetLocalWeapons" => Ok(s.loadout_json()),
            "GetLocalHealth" => Ok(json!({ "health": s.health, "armor": s.armor, "dead": s.health == 0 })),
            "SelectWeapon" => {
                #[derive(Deserialize)]
                struct A {
                    weapon: String,
                }
                let A { weapon } = args(a)?;
                s.out.send(ClientMsg::SelectWeapon { weapon }).map_err(|_| "déconnecté".to_string())?;
                Ok(Value::Null)
            }
            "Shoot" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "lowercase")]
                enum T {
                    Player(PlayerId),
                    Entity(EntityId),
                }
                #[derive(Deserialize)]
                struct A {
                    target: Option<T>,
                    hit: Vec3,
                    #[serde(default)]
                    headshot: bool,
                }
                let A { target, hit, headshot } = args(a)?;
                let target = target.map(|t| match t {
                    T::Player(p) => Target::Player(p),
                    T::Entity(e) => Target::Entity(e),
                });
                s.fire_locally();
                s.out.send(ClientMsg::Shoot { target, hit, headshot }).map_err(|_| "déconnecté".to_string())?;
                Ok(Value::Null)
            }
            "Reload" => {
                s.out.send(ClientMsg::Reload).map_err(|_| "déconnecté".to_string())?;
                Ok(Value::Null)
            }
            "UiShow" => {
                if serde_json::to_vec(&a).map(|b| b.len()).unwrap_or(usize::MAX) > MAX_PANEL_BYTES {
                    return Err(format!("panneau trop gros ({} Ko maximum)", MAX_PANEL_BYTES / 1024));
                }
                #[derive(Deserialize)]
                struct A {
                    panel: leonx_ui::Panel,
                }
                let A { panel } = args(a)?;
                panel.validate(|r, n| s.assets.iter().any(|e| e.asset.resource == r && e.asset.name == n))?;
                let (id, focus) = (panel.id.clone(), panel.focus);
                let now = Instant::now();
                match s.ui.show(resource, panel, now)? {
                    leonx_ui::Shown::New => {
                        println!("[ui] {resource}/{id} affiché{}", if focus { " (focus)" } else { "" });
                        Ok(json!(true))
                    }
                    leonx_ui::Shown::Updated | leonx_ui::Shown::Unchanged => Ok(json!(true)),
                    leonx_ui::Shown::Throttled => {
                        // Averti au plus une fois par seconde : pas de journal noyé.
                        let warned = s.ui_warned.get(resource).is_some_and(|t| now.duration_since(*t).as_secs() < 1);
                        if !warned {
                            println!("[ui] {resource} : trop de mises à jour de l'interface, certaines sont ignorées");
                            s.ui_warned.insert(resource.to_string(), now);
                        }
                        Ok(json!(false))
                    }
                }
            }
            "UiHide" => {
                #[derive(Deserialize)]
                struct A {
                    id: String,
                }
                let A { id } = args(a)?;
                let hidden = s.ui.hide(resource, &id);
                if hidden {
                    println!("[ui] {resource}/{id} fermé");
                }
                Ok(json!(hidden))
            }
            "UiPanels" => Ok(json!(s.ui.ids_of(resource))),
            "GetLocalVehicle" => Ok(match s.vehicle {
                Some((vehicle, seat)) => json!({ "vehicle": vehicle, "seat": seat }),
                None => Value::Null,
            }),
            other => Err(format!("native inconnue `{other}`")),
        }
    }
}

//! Mode interactif : boucle de jeu du client avec scripts.

use crate::natives::{target_name, ClientNatives, ClientState, RemotePlayer, Talker, TokenBucket};
use crate::assets::{self, AssetEvent, Downloader};
use crate::natives::AssetEntry;
use crate::{connect, resources, Session};
use leonx_protocol::auth::Identity;
use crate::natives::ClientEntity;
use leonx_protocol::ped::{self, Brain, PedTask, TaskJson};
use leonx_protocol::{
    Bag, ClientMsg, ClientResource, EntityId, EntityPos, ServerMsg, StreamAsset, Target, Vec3, MAX_ENTITY_POSITIONS, VoiceTarget,
};
use leonx_script_host::{CompiledModule, Limits, Manifest, ScriptHost};
use serde_json::json;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// Limites des scripts client : un script ne doit jamais geler le jeu.
const CLIENT_LIMITS: Limits = Limits {
    timeout: Duration::from_millis(200),
    memory_bytes: 64 * 1024 * 1024,
    slow_call: Duration::from_millis(5),
};
const TICK: Duration = Duration::from_millis(50);
/// Propriétaire des murs posés depuis la console de test.
const CONSOLE: &str = "console";

/// Sans trame pendant ce temps, un joueur a fini de parler.
const TALK_TIMEOUT: Duration = Duration::from_millis(300);

/// Outil de test `!inonder` : trames brutes (pas de l'Opus), comme un client modifié.
struct Speaking {
    target: VoiceTarget,
    /// Intervalle entre deux trames (20 ms ; moins pour simuler un flood).
    interval: Duration,
    next: Instant,
    until: Instant,
    sent: u64,
}

/// Compteurs du chat vocal (`!voix`).
#[derive(Default)]
struct VoiceStats {
    seq: u32,
    received: u64,
}

/// Script client téléchargé et compilé en arrière-plan.
struct Prepared {
    name: String,
    hash: String,
    module: anyhow::Result<CompiledModule>,
}

struct Game {
    account: AccountCtx,
    identity: Identity,
    /// La fenêtre (`--fenetre`) et la version des panneaux qu'elle a vue.
    window: Option<(Arc<Mutex<crate::window::Shared>>, u64)>,
    window_label: String,
    state: Arc<Mutex<ClientState>>,
    scripts: ScriptHost<ClientNatives>,
    /// Scripts chargés : nom → empreinte.
    loaded: HashMap<String, String>,
    /// Dernière liste envoyée par le serveur : nom → empreinte.
    wanted: HashMap<String, String>,
    /// Scripts en cours de téléchargement / compilation : nom → empreinte.
    pending: HashMap<String, String>,
    ready_tx: mpsc::UnboundedSender<Prepared>,
    /// Chargement initial des scripts en cours : la saisie est mise en attente.
    loading: bool,
    queued: Vec<String>,
    /// Événements serveur reçus pendant qu'un script se charge : livrés une
    /// fois le chargement fini, dans l'ordre (sinon ils seraient perdus).
    deferred: Vec<(String, String)>,
    http_host: String,
    start: Instant,
    license: String,
    /// Dernier tick de snapshot appliqué.
    last_tick: u64,
    /// Événements locaux (assets prêts…) mis de côté pendant le chargement des scripts.
    local_deferred: Vec<(String, serde_json::Value)>,
    asset_tx: mpsc::UnboundedSender<AssetEvent>,
    downloader: Option<Downloader>,
    /// Téléchargement d'assets en cours.
    download: Option<DownloadStats>,
    /// Simulation des PNJ dont ce client est propriétaire.
    brains: HashMap<EntityId, Brain>,
    /// Outil de test : déplacement en ligne droite à cette vitesse (m/s) au
    /// lieu du cercle (`!foncer`, `!stop`, `!cercle`).
    drive: Option<f32>,
    /// Outil de test `!placer` : marche vers ce point, puis s'arrête avec ce cap.
    goto: Option<(Vec3, f32)>,
    last_tick_at: Instant,
    /// Dernier nettoyage des panneaux d'interface.
    ui_cleanup: Instant,
    speaking: Option<Speaking>,
    voice_stats: VoiceStats,
}

/// Avancement des téléchargements d'assets.
struct DownloadStats {
    /// Empreintes encore attendues.
    pending: HashSet<String>,
    files: usize,
    bytes_total: u64,
    bytes_done: u64,
    failed: usize,
    started: Instant,
    last_print: Instant,
}

/// Le compte LEONX du profil (voir `crate::account`).
pub struct AccountCtx {
    pub profile: String,
    /// Service de comptes connu (`--comptes` ou retenu avec le compte).
    pub url: Option<String>,
    /// Ticket pour cette connexion.
    pub ticket: Option<leonx_protocol::account::SignedTicket>,
}

/// La fenêtre (`--fenetre`) vue de la boucle du client.
pub struct Window {
    pub shared: Arc<Mutex<crate::window::Shared>>,
    pub rx: mpsc::UnboundedReceiver<crate::window::WinMsg>,
}

/// Taille maximale d'une image streamée montrée dans la fenêtre.
const MAX_WINDOW_IMAGE: u64 = 8 * 1024 * 1024;

pub async fn run(server: &str, name: &str, identity: &Identity, password: Option<&str>, audio: bool, account: AccountCtx, window: Option<Window>) -> anyhow::Result<()> {
    let Session { incoming: mut srv_rx, out, player_id, server_name, link, name: given } =
        connect(server, name, identity, password, true, account.ticket.clone()).await?;
    println!("Connecté à « {server_name} » ({server}) en tant que {given} (#{player_id}). Tapez !help.");
    if given != name {
        println!("(pseudo « {name} » remplacé par le nom de votre compte LEONX)");
    }
    println!("Votre identifiant : {} (!id pour le revoir)", identity.license());

    let state = Arc::new(Mutex::new(ClientState {
        local_id: player_id,
        pos: Vec3::default(),
        heading: 0.0,
        center: Vec3::default(),
        players: BTreeMap::new(),
        out: out.clone(),
        started: Instant::now(),
        server_events: TokenBucket::new(15.0, 30.0),
        entities: BTreeMap::new(),
        vehicle: None,
        global_state: BTreeMap::new(),
        player_states: BTreeMap::new(),
        assets: Vec::new(),
        health: 0,
        armor: 0,
        weapon: "unarmed".into(),
        weapons: Vec::new(),
        ui: Default::default(),
        ui_warned: BTreeMap::new(),
        voice: Default::default(),
        talking: BTreeMap::new(),
        audio: Default::default(),
    }));
    let voice_io = state.lock().unwrap().audio.clone();
    crate::audio::spawn(voice_io.clone(), out.clone());
    if audio {
        open_audio(&voice_io);
    }
    let (ready_tx, mut ready_rx) = mpsc::unbounded_channel::<Prepared>();
    let (asset_tx, mut asset_rx) = mpsc::unbounded_channel::<AssetEvent>();
    let mut game = Game {
        state,
        scripts: ScriptHost::new(CLIENT_LIMITS)?,
        loaded: HashMap::new(),
        wanted: HashMap::new(),
        pending: HashMap::new(),
        ready_tx,
        loading: true,
        queued: Vec::new(),
        deferred: Vec::new(),
        http_host: server.rsplit_once(':').map(|(h, _)| h).unwrap_or(server).to_string(),
        start: Instant::now(),
        license: identity.license(),
        last_tick: 0,
        local_deferred: Vec::new(),
        asset_tx,
        downloader: None,
        download: None,
        brains: HashMap::new(),
        drive: None,
        goto: None,
        last_tick_at: Instant::now(),
        ui_cleanup: Instant::now(),
        speaking: None,
        voice_stats: VoiceStats::default(),
        window: None,
        account,
        identity: Identity::from_secret(identity.secret()),
        window_label: format!("{name} sur « {server_name} » ({server})"),
    };
    let mut win_rx = match window {
        Some(Window { shared, rx }) => {
            game.window = Some((shared, u64::MAX));
            Some(rx)
        }
        None => None,
    };

    let mut lines = spawn_stdin();
    let mut ticker = tokio::time::interval(TICK);

    loop {
        tokio::select! {
            _ = ticker.tick() => game.on_tick(),
            msg = srv_rx.recv() => match msg {
                Some(msg) => if !game.on_server(msg) || !game.flush_queued() { break },
                None => break,
            },
            Some(prepared) = ready_rx.recv() => {
                game.on_prepared(prepared);
                if !game.flush_queued() { break }
            }
            Some(event) = asset_rx.recv() => {
                game.on_asset(event);
                if !game.flush_queued() { break }
            }
            Some(msg) = async {
                match win_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                if !game.on_window(msg) { break }
            }
            line = lines.recv() => match line {
                // Pendant le chargement initial, la saisie attend (comme un écran de chargement).
                Some(line) if game.loading => game.queued.push(line),
                Some(line) => if !game.on_line(line.trim()) { break },
                None => break,
            },
        }
    }
    if let Some((shared, _)) = &game.window {
        shared.lock().unwrap().closed = true;
    }
    match Session::end_reason(&link) {
        Some(reason) if reason != "déconnexion" => println!("Déconnecté : {reason}."),
        _ => println!("Déconnecté."),
    }
    link.close().await;
    Ok(())
}

impl Game {
    fn natives(&self) -> ClientNatives {
        ClientNatives::new(self.state.clone())
    }

    /// Position sur le cercle du déplacement simulé, relative à son centre.
    fn circle(&self) -> (f32, Vec3) {
        let t = self.start.elapsed().as_secs_f32() * 0.2;
        (t, Vec3::new(t.cos() * 10.0, t.sin() * 10.0, 0.0))
    }

    fn on_tick(&mut self) {
        self.cleanup_ui();
        self.publish_ui();
        self.voice_tick();
        // Déplacement simulé en cercle (remplacé par le vrai personnage dans le jeu).
        {
            let mut s = self.state.lock().unwrap();
            let now = Instant::now();
            let dt = now.saturating_duration_since(self.last_tick_at).as_secs_f32().min(0.25);
            self.last_tick_at = now;
            // Cap : convention GTA (0 = nord, 90 = ouest).
            if let Some((target, heading)) = self.goto {
                let (dx, dy) = (target.x - s.pos.x, target.y - s.pos.y);
                let dist = (dx * dx + dy * dy).sqrt();
                let step = 15.0 * dt;
                if dist <= step {
                    s.pos = target;
                    s.center = target;
                    s.heading = heading;
                    self.drive = Some(0.0);
                    self.goto = None;
                    println!("[test] arrivé en ({:.1}, {:.1}), cap {heading}", target.x, target.y);
                } else {
                    s.pos = Vec3::new(s.pos.x + dx / dist * step, s.pos.y + dy / dist * step, target.z);
                    s.center = s.pos;
                    s.heading = (dy.atan2(dx).to_degrees() - 90.0).rem_euclid(360.0);
                }
            } else if let Some(v) = self.drive {
                s.center.x += v * dt;
                s.pos = s.center;
                if v != 0.0 {
                    s.heading = 270.0; // vers l'est
                }
            } else {
                let (t, off) = self.circle();
                let c = s.center;
                s.pos = Vec3::new(c.x + off.x, c.y + off.y, c.z);
                // Tangente du cercle parcouru dans le sens trigonométrique.
                s.heading = t.to_degrees().rem_euclid(360.0);
            }
            let (pos, heading) = (s.pos, s.heading);
            // Voix 3D : où est le joueur local, où sont les autres.
            {
                let mut io = s.audio.lock().unwrap();
                io.engine.listener = Some(leonx_voice::Listener { pos: [pos.x, pos.y, pos.z], heading });
                for (id, p) in &s.players {
                    io.engine.set_position(*id, [p.pos.x, p.pos.y, p.pos.z]);
                }
                // Habitacles fermés : un joueur dans un autre véhicule que le
                // mien (ou moi dans un véhicule, lui dehors) est étouffé.
                let cabin = |vehicle: Option<leonx_protocol::EntityId>| {
                    vehicle.and_then(|v| s.entities.get(&v)).is_some_and(|e| e.state.get("windowsOpen").map(String::as_str) != Some("true"))
                };
                let mine = s.vehicle.map(|(v, _)| v);
                for id in s.players.keys() {
                    let theirs = s.entities.iter().find(|(_, e)| e.seats.contains(&Some(*id))).map(|(v, _)| *v);
                    let mut m = leonx_voice::Muffle::CLEAR;
                    if theirs != mine {
                        for v in [mine, theirs] {
                            if cabin(v) {
                                m.add(leonx_voice::Material::Vehicle.muffle());
                            }
                        }
                    }
                    io.engine.set_auto_muffle(*id, Some(m));
                }
            }
            // Positions des entités que ce client simule, envoyées en un message.
            let mut owned: Vec<EntityPos> = Vec::new();
            match s.vehicle {
                // Au volant : le client simule le véhicule et en envoie la position.
                Some((vehicle, 0)) => {
                    if let Some(e) = s.entities.get_mut(&vehicle) {
                        e.pos = pos;
                        e.heading = heading;
                    }
                    owned.push(EntityPos { id: vehicle, pos, heading });
                }
                // Passager : on est là où est le véhicule.
                Some((vehicle, _)) => {
                    if let Some(p) = s.entities.get(&vehicle).map(|e| e.pos) {
                        s.pos = p;
                    }
                }
                None => {
                    let _ = s.out.send(ClientMsg::Position { pos, heading });
                }
            }

            // PNJ dont ce client est propriétaire : il exécute leur tâche (le
            // serveur vérifie que les positions restent compatibles avec elle).
            let local = s.local_id;
            let me = s.pos;
            let dt = TICK.as_secs_f32();
            let simulated: Vec<(EntityId, PedTask)> = s
                .entities
                .iter()
                .filter(|(_, e)| e.owner == Some(local))
                .filter_map(|(id, e)| e.ped.as_ref().filter(|p| !p.is_dead()).map(|p| (*id, p.task.clone())))
                .filter(|(_, task)| *task != PedTask::Idle)
                .collect();
            for (id, task) in simulated {
                let follow = match task {
                    PedTask::FollowPlayer { player, .. } if player == local => Some(me),
                    PedTask::FollowPlayer { player, .. } => {
                        s.players.get(&player).filter(|p| p.visible).map(|p| p.pos)
                    }
                    _ => None,
                };
                let brain = self.brains.entry(id).or_insert_with(|| Brain::new(id as u64));
                let Some(e) = s.entities.get_mut(&id) else { continue };
                let (pos, heading) = ped::step(&task, brain, e.pos, e.heading, dt, follow);
                if pos != e.pos || heading != e.heading {
                    e.pos = pos;
                    e.heading = heading;
                    owned.push(EntityPos { id, pos, heading });
                }
            }
            for chunk in owned.chunks(MAX_ENTITY_POSITIONS) {
                let _ = s.out.send(ClientMsg::EntityPositions { list: chunk.to_vec() });
            }
        }
        let now_ms = self.start.elapsed().as_millis() as u64;
        self.scripts.trigger("tick", &json!({ "now_ms": now_ms }));
    }

    /// Renvoie `false` pour quitter.
    fn on_server(&mut self, msg: ServerMsg) -> bool {
        match msg {
            ServerMsg::Chat { from, text } => {
                let name = from.clone().unwrap_or_default();
                let cancelled =
                    self.scripts.trigger("chatMessage", &json!({ "source": 0, "name": name, "text": text }));
                if !cancelled {
                    match &from {
                        Some(from) => println!("[{from}] {text}"),
                        None => println!("* {text}"),
                    }
                    let kind = if from.is_some() { crate::chat::Kind::Player } else { crate::chat::Kind::System };
                    self.push_chat(from, text, kind);
                }
            }
            ServerMsg::PlayerJoined { id, name, verified } => {
                println!("→ {name}{} (#{id}) est là", if verified { " ✓" } else { "" });
                self.state.lock().unwrap().players.insert(
                    id,
                    RemotePlayer { name: name.clone(), verified, pos: Vec3::default(), heading: 0.0, visible: false },
                );
                self.scripts.trigger("playerJoined", &json!({ "id": id, "name": name, "verified": verified }));
            }
            ServerMsg::PlayerLeft { id } => {
                let removed = {
                    let mut s = self.state.lock().unwrap();
                    s.player_states.remove(&id);
                    s.audio.lock().unwrap().engine.forget(id);
                    s.players.remove(&id)
                };
                let name = removed.map(|p| p.name).unwrap_or_else(|| format!("#{id}"));
                println!("← {name} est parti");
                self.scripts.trigger("playerLeft", &json!({ "id": id, "name": name }));
            }
            ServerMsg::Snapshot { tick, players, entities } => {
                // Datagrammes : un snapshot peut arriver en retard (on l'ignore) ou
                // en plusieurs morceaux portant le même tick.
                if tick < self.last_tick {
                    return true;
                }
                let new_tick = tick > self.last_tick;
                self.last_tick = tick;
                let mut s = self.state.lock().unwrap();
                let local = s.local_id;
                for e in entities {
                    if let Some(known) = s.entities.get_mut(&e.id) {
                        // Le propriétaire est la référence pour ses propres entités.
                        if known.owner != Some(local) {
                            known.pos = e.pos;
                            known.heading = e.heading;
                        }
                    }
                }
                if new_tick {
                    for p in s.players.values_mut() {
                        p.visible = false;
                    }
                }
                for p in players {
                    if let Some(r) = s.players.get_mut(&p.id) {
                        r.pos = p.pos;
                        r.heading = p.heading;
                        r.visible = true;
                    }
                }
            }
            ServerMsg::EntityCreated { entity } => {
                let id = entity.id;
                let e = ClientEntity::new(entity);
                let data = e.to_json(id);
                self.state.lock().unwrap().entities.insert(id, e);
                self.scripts.trigger("entityStreamIn", &data);
            }
            ServerMsg::EntityRemoved { id } => {
                self.brains.remove(&id);
                self.state.lock().unwrap().entities.remove(&id);
                self.scripts.trigger("entityStreamOut", &json!({ "id": id }));
            }
            ServerMsg::EntityOwner { id, owner } => {
                self.brains.remove(&id);
                let mut s = self.state.lock().unwrap();
                let local = s.local_id;
                if let Some(e) = s.entities.get_mut(&id) {
                    if owner == Some(local) && e.owner != Some(local) {
                        println!("[réseau] vous simulez maintenant l'entité #{id} ({})", e.model);
                    }
                    e.owner = owner;
                }
                drop(s);
                self.scripts.trigger("entityOwnerChanged", &json!({ "id": id, "owner": owner }));
            }
            ServerMsg::EntityTeleport { id, pos, heading } => {
                let mut s = self.state.lock().unwrap();
                if let Some(e) = s.entities.get_mut(&id) {
                    e.pos = pos;
                    e.heading = heading;
                }
                if s.vehicle.is_some_and(|(v, _)| v == id) {
                    s.center = pos;
                    s.pos = pos;
                }
            }
            ServerMsg::Seat { vehicle, seat, player } => self.on_seat(vehicle, seat, player),
            ServerMsg::PedUpdate { id, ped } => {
                // Nouvelle tâche : la simulation repart de zéro.
                self.brains.remove(&id);
                let data = json!({ "id": id, "health": ped.health, "dead": ped.is_dead(), "task": TaskJson::from(&ped.task) });
                if let Some(e) = self.state.lock().unwrap().entities.get_mut(&id) {
                    e.ped = Some(ped);
                }
                self.scripts.trigger("pedUpdated", &data);
            }
            ServerMsg::StateBag { bag, key, value } => {
                let parsed: serde_json::Value =
                    value.as_deref().and_then(|v| serde_json::from_str(v).ok()).unwrap_or(serde_json::Value::Null);
                {
                    let mut s = self.state.lock().unwrap();
                    let map = match bag {
                        Bag::Global => Some(&mut s.global_state),
                        Bag::Player(id) => Some(s.player_states.entry(id).or_default()),
                        Bag::Entity(id) => s.entities.get_mut(&id).map(|e| &mut e.state),
                    };
                    if let Some(map) = map {
                        match value {
                            Some(v) => map.insert(key.clone(), v),
                            None => map.remove(&key),
                        };
                    }
                }
                self.scripts.trigger("stateBagChanged", &json!({ "bag": bag, "key": key, "value": parsed }));
            }
            ServerMsg::ClientEvent { name, payload } => {
                if self.pending.is_empty() {
                    self.deliver_client_event(&name, &payload);
                } else {
                    self.deferred.push((name, payload));
                }
            }
            ServerMsg::Teleport { pos } => {
                self.state.lock().unwrap().teleport(pos);
                self.scripts.trigger("teleported", &json!({ "pos": pos }));
            }
            ServerMsg::Resources { http_port, resources, assets } => {
                self.sync_resources(http_port, resources);
                self.sync_assets(http_port, assets);
            }
            ServerMsg::Pong { t } => {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(t);
                println!("ping : {} ms", now.saturating_sub(t));
            }
            ServerMsg::Loadout { current, weapons } => {
                let list: Vec<String> = weapons
                    .iter()
                    .map(|w| if w.clip == 0 && w.ammo == 0 { w.name.clone() } else { format!("{} {}/{}", w.name, w.clip, w.ammo) })
                    .collect();
                println!("[armes] en main : {current} — {}", list.join(", "));
                let data = {
                    let mut s = self.state.lock().unwrap();
                    s.weapon = current;
                    s.weapons = weapons;
                    s.loadout_json()
                };
                self.emit_local("loadoutChanged", data);
            }
            ServerMsg::Health { player, health, armor } => {
                let local = {
                    let mut s = self.state.lock().unwrap();
                    if player == s.local_id {
                        s.health = health;
                        s.armor = armor;
                        true
                    } else {
                        false
                    }
                };
                match (local, health) {
                    (true, 0) => println!("[santé] Vous êtes mort."),
                    (true, _) => println!("[santé] {health} (armure {armor})"),
                    (false, 0) => println!("[touché] #{player} est mort"),
                    (false, _) => println!("[touché] #{player} : santé {health} (armure {armor})"),
                }
                self.emit_local("healthChanged", json!({ "player": player, "health": health, "armor": armor }));
            }
            ServerMsg::Shot { shooter, weapon, hit } => {
                self.scripts.trigger("shotFired", &json!({ "shooter": shooter, "weapon": weapon, "hit": hit }));
            }
            ServerMsg::VehicleUpdate { id, vehicle } => {
                let state = if vehicle.destroyed {
                    " — détruit".to_string()
                } else if vehicle.engine == 0 {
                    " — moteur hors service".to_string()
                } else {
                    String::new()
                };
                println!("[véhicule] #{id} carrosserie {} moteur {}{state}", vehicle.body, vehicle.engine);
                if let Some(e) = self.state.lock().unwrap().entities.get_mut(&id) {
                    e.vehicle = Some(vehicle);
                }
                self.scripts.trigger(
                    "vehicleUpdated",
                    &json!({ "id": id, "body": vehicle.body, "engine": vehicle.engine, "destroyed": vehicle.destroyed }),
                );
            }
            ServerMsg::Explosion { pos, radius } => {
                println!("[explosion] ({:.1}, {:.1}, {:.1}) rayon {radius:.0} m", pos.x, pos.y, pos.z);
                self.scripts.trigger("explosion", &json!({ "pos": pos, "radius": radius }));
            }
            ServerMsg::Voice { from, seq, target, gain, data } => self.on_voice(from, seq, target, gain, data),
            ServerMsg::VoiceConfig { ranges, level, radio, call, muted } => {
                let voice = crate::natives::LocalVoice { ranges, level, radio, call, muted };
                let range = voice.ranges.get(level as usize).copied().unwrap_or(0.0);
                println!(
                    "[voix] portée {range} m (niveau {level}), radio {}, appel {}{}",
                    radio.map_or("aucune".into(), |r| r.to_string()),
                    call.map_or("aucun".into(), |c| format!("#{c}")),
                    if muted { ", MUET (imposé par le serveur)" } else { "" }
                );
                let data = serde_json::to_value(&voice).unwrap_or_default();
                self.state.lock().unwrap().voice = voice;
                self.emit_local("voiceConfig", data);
            }
            ServerMsg::Kicked { reason } => {
                println!("Expulsé : {reason}");
                return false;
            }
            ServerMsg::Welcome { .. } | ServerMsg::Rejected { .. } | ServerMsg::Challenge { .. } => {}
        }
        true
    }

    /// Aligne les scripts chargés sur la liste du serveur : arrête tout de
    /// suite ceux qui ont disparu ou changé, et lance en arrière-plan le
    /// téléchargement et la compilation des nouveaux (la boucle de jeu
    /// continue pendant ce temps ; voir [`on_prepared`](Self::on_prepared)).
    fn sync_resources(&mut self, http_port: u16, list: Vec<ClientResource>) {
        self.wanted = list.iter().map(|r| (r.name.clone(), r.hash.clone())).collect();
        let stale: Vec<String> = self
            .loaded
            .iter()
            .filter(|(name, hash)| self.wanted.get(*name) != Some(*hash))
            .map(|(name, _)| name.clone())
            .collect();
        for name in stale {
            self.scripts.unload(&name);
            self.loaded.remove(&name);
        }

        for res in list {
            if self.loaded.contains_key(&res.name) || self.pending.get(&res.name) == Some(&res.hash) {
                continue;
            }
            self.pending.insert(res.name.clone(), res.hash.clone());
            let host = self.http_host.clone();
            let compiler = self.scripts.compiler();
            let ready = self.ready_tx.clone();
            tokio::task::spawn_blocking(move || {
                let module = resources::fetch(&host, http_port, &res)
                    .and_then(|bytes| compiler.compile(&bytes).map_err(|e| anyhow::anyhow!("{e:?}")));
                let _ = ready.send(Prepared { name: res.name, hash: res.hash, module });
            });
        }
    }

    /// Termine le chargement initial quand plus rien n'est en attente, puis
    /// rejoue la saisie mise de côté. Renvoie `false` pour quitter.
    /// Place d'un véhicule occupée ou libérée.
    fn on_seat(&mut self, vehicle: leonx_protocol::EntityId, seat: u8, player: Option<u32>) {
        // Centre du déplacement simulé : en ligne droite (`!foncer`, `!placer`),
        // c'est la position ; en cercle, la position moins le rayon.
        let off = if self.drive.is_some() { Vec3::new(0.0, 0.0, 0.0) } else { self.circle().1 };
        let event = {
            let mut s = self.state.lock().unwrap();
            let local = s.local_id;
            let (model, vpos) = match s.entities.get_mut(&vehicle) {
                Some(e) => {
                    if let Some(slot) = e.seats.get_mut(seat as usize) {
                        *slot = player;
                    }
                    (e.model.clone(), Some(e.pos))
                }
                None => (format!("#{vehicle}"), None),
            };
            if player == Some(local) {
                s.vehicle = Some((vehicle, seat));
                if let Some(vpos) = vpos {
                    // Le déplacement simulé repart de la position du véhicule.
                    s.center = Vec3::new(vpos.x - off.x, vpos.y - off.y, vpos.z);
                    s.pos = vpos;
                }
                let place = if seat == 0 { "au volant".to_string() } else { format!("place {seat}") };
                println!("[véhicule] vous êtes dans {model} (#{vehicle}), {place}");
                Some("enteredVehicle")
            } else if player.is_none() && s.vehicle == Some((vehicle, seat)) {
                s.vehicle = None;
                s.center = Vec3::new(s.pos.x - off.x, s.pos.y - off.y, s.pos.z);
                println!("[véhicule] vous êtes descendu de {model} (#{vehicle})");
                Some("leftVehicle")
            } else {
                None
            }
        };
        if let Some(event) = event {
            self.scripts.trigger(event, &json!({ "vehicle": vehicle, "seat": seat }));
        }
    }

    fn deliver_client_event(&mut self, name: &str, payload: &str) {
        let event = format!("net:{name}");
        if self.scripts.has_subscriber(&event) {
            let data: serde_json::Value = serde_json::from_str(payload).unwrap_or(serde_json::Value::Null);
            self.scripts.trigger(&event, &data);
        } else {
            println!("[événement non géré] {name} {payload}");
        }
    }

    /// Événement d'interface : livré à la seule resource propriétaire du panneau.
    fn ui_event(&mut self, resource: &str, event: &leonx_ui::UiEvent) {
        let data = serde_json::to_value(event).unwrap_or_default();
        self.scripts.trigger_resource(resource, "ui", &data);
    }

    /// Ferme les panneaux des resources arrêtées ou en défaut : un script
    /// planté ne laisse jamais un menu bloqué à l'écran.
    /// `!compte …` : créer un compte, lier ce PC à un compte, gérer ses PC.
    fn account_command(&mut self, rest: &str) {
        use crate::account as acc;
        let Some(url) = self.account.url.clone() else {
            println!("[compte] aucun service de comptes : relancez avec --comptes http://hôte:port");
            return;
        };
        let parts: Vec<&str> = rest.split_whitespace().collect();
        let id = &self.identity;
        let profile = self.account.profile.clone();
        let result: anyhow::Result<()> = (|| {
            match parts[..] {
                [] => {
                    let v = acc::devices(&url, id)?;
                    let saved = acc::Saved { url: url.clone(), account: v["account"].as_str().unwrap_or_default().into(), name: v["name"].as_str().unwrap_or_default().into() };
                    acc::save(&profile, &saved)?;
                    println!("[compte] {} ({}), appareils :", saved.name, saved.account);
                    for d in v["devices"].as_array().into_iter().flatten() {
                        let me = if d["id"] == v["current"] { " (ce PC)" } else { "" };
                        println!(
                            "  {}{me} : ajouté le {}, dernier ticket {}",
                            d["id"].as_str().unwrap_or("?"),
                            acc::date(d["added"].as_u64().unwrap_or(0)),
                            acc::date(d["last_used"].as_u64().unwrap_or(0))
                        );
                    }
                }
                ["creer", name] => {
                    let (saved, rescue) = acc::create(&url, id, name)?;
                    acc::save(&profile, &saved)?;
                    let path = acc::save_rescue(&saved.name, &rescue)?;
                    println!("[compte] compte {} créé ({}).", saved.name, saved.account);
                    println!("[compte] CLÉ DE SECOURS : {}", path.display());
                    println!("[compte] Copiez ce fichier hors de ce PC (clé USB, papier), puis effacez-le d'ici : lui seul permet de reprendre le compte si vos PC sont perdus ou volés.");
                    println!("[compte] Reconnectez-vous pour jouer avec ce compte.");
                }
                ["demande"] => {
                    let code = acc::request(&url, id)?;
                    // Le service est retenu : une fois le code accepté, le
                    // prochain lancement prend son ticket tout seul.
                    if acc::load(&profile).is_none() {
                        acc::save(&profile, &acc::Saved { url: url.clone(), account: String::new(), name: String::new() })?;
                    }
                    println!("[compte] code : {code} (10 minutes). Sur un PC déjà lié à votre compte : !compte accepter {code}");
                    println!("[compte] Puis reconnectez-vous ici.");
                }
                ["accepter", code] => {
                    let added = acc::accept(&url, id, code)?;
                    println!("[compte] appareil {added} ajouté au compte");
                }
                ["retirer", target] => {
                    acc::remove(&url, id, target)?;
                    println!("[compte] appareil {target} retiré du compte");
                }
                ["secours", name, key] => {
                    let account = acc::recover(&url, id, name, key)?;
                    acc::save(&profile, &acc::Saved { url: url.clone(), account: account.clone(), name: name.to_string() })?;
                    println!("[compte] compte {name} ({account}) repris : ce PC est le seul lié, les autres sont retirés. Reconnectez-vous.");
                }
                _ => println!("usage : !compte | !compte creer <nom> | !compte demande | !compte accepter <code> | !compte retirer <license:…> | !compte secours <nom> <clé ou fichier>"),
            }
            Ok(())
        })();
        if let Err(e) = result {
            println!("[compte] {e:#}");
        }
    }

    /// Fenêtre : applique un clic, une saisie ou Échap comme `!clic`,
    /// `!saisir` et `!echap`. Faux : la fenêtre est fermée, on quitte.
    fn on_window(&mut self, msg: crate::window::WinMsg) -> bool {
        use leonx_ui::draw::Action;
        match msg {
            crate::window::WinMsg::Closed => return false,
            crate::window::WinMsg::Chat(line) => {
                // Comme une ligne du terminal (gardée pendant le chargement).
                if self.loading {
                    self.queued.push(line);
                } else if !self.on_line(&line) {
                    return false;
                }
            }
            crate::window::WinMsg::Action(Action::Click(id)) => {
                let clicked = self.state.lock().unwrap().ui.click(&id);
                match clicked {
                    Ok((resource, event)) => {
                        println!("[ui] clic sur {id} ({resource}/{})", event.panel);
                        self.ui_event(&resource, &event);
                    }
                    Err(e) => println!("[ui] {e}"),
                }
            }
            crate::window::WinMsg::Action(Action::Type { input, text }) => {
                if let Err(e) = self.state.lock().unwrap().ui.type_text(&input, &text) {
                    println!("[ui] {e}");
                }
            }
            crate::window::WinMsg::Action(Action::Escape) => {
                let closed = self.state.lock().unwrap().ui.escape();
                if let Some((resource, event)) = closed {
                    println!("[ui] {resource}/{} fermé (Échap)", event.panel);
                    self.ui_event(&resource, &event);
                }
            }
        }
        self.publish_ui();
        true
    }

    /// Fenêtre : ajoute un message au chat.
    fn push_chat(&self, from: Option<String>, text: String, kind: crate::chat::Kind) {
        if let Some((shared, _)) = &self.window {
            shared.lock().unwrap().push_chat(from, text, kind);
        }
    }

    /// Fenêtre : publie les panneaux s'ils ont changé, avec leurs images, et
    /// la ligne d'état.
    fn publish_ui(&mut self) {
        let Some((shared, seen)) = &mut self.window else { return };
        let s = self.state.lock().unwrap();
        let mut w = shared.lock().unwrap();
        w.status = format!("LEONX — {} — position ({:.1}, {:.1}, {:.1}) — T : chat — Échap ferme le menu", self.window_label, s.pos.x, s.pos.y, s.pos.z);
        if *seen == s.ui.version() {
            return;
        }
        *seen = s.ui.version();
        w.views = s.ui.views();
        w.version += 1;
        // Images montrées : lues (vérifiées) dans le cache une fois.
        let mut wanted = Vec::new();
        for v in &w.views {
            collect_images(&v.panel.nodes, &mut wanted);
        }
        w.images.retain(|k, _| wanted.contains(k));
        for (r, n) in wanted {
            if w.images.contains_key(&(r.clone(), n.clone())) {
                continue;
            }
            let bytes = s
                .assets
                .iter()
                .find(|e| e.ready && e.asset.resource == r && e.asset.name == n)
                .and_then(|e| crate::assets::read_verified(&e.asset, MAX_WINDOW_IMAGE).ok());
            if let Some(b) = bytes {
                w.images.insert((r, n), b);
            }
        }
    }

    fn cleanup_ui(&mut self) {
        if self.ui_cleanup.elapsed() < leonx_ui::CLEANUP_EVERY {
            return;
        }
        self.ui_cleanup = Instant::now();
        let alive: HashSet<String> =
            self.scripts.resources().into_iter().filter(|r| !r.faulted).map(|r| r.name).collect();
        let mut s = self.state.lock().unwrap();
        for r in s.ui.resources() {
            if !alive.contains(&r) {
                let n = s.ui.remove_resource(&r);
                println!("[ui] {n} panneau(x) de {r} fermé(s) : resource arrêtée ou en défaut");
            }
        }
        // Murs de la voix posés par une resource arrêtée : retirés aussi.
        let mut io = s.audio.lock().unwrap();
        for r in io.engine.occlusion_owners() {
            if r != CONSOLE && !alive.contains(&r) {
                let n = io.engine.remove_owner(&r);
                println!("[voix] {n} mur(s) de {r} retiré(s) : resource arrêtée ou en défaut");
            }
        }
    }

    /// Trame audio reçue : au tampon de gigue (la boucle audio la décode et
    /// la joue au volume `gain` décidé par le serveur).
    fn on_voice(&mut self, from: u32, seq: u32, target: VoiceTarget, gain: u8, data: Vec<u8>) {
        self.voice_stats.received += 1;
        let len = data.len();
        let started = {
            let mut s = self.state.lock().unwrap();
            s.audio.lock().unwrap().receive(from, seq, target, gain, data);
            let now = Instant::now();
            match s.talking.get_mut(&from) {
                Some(t) => {
                    t.last = now;
                    t.target = target;
                    t.gain = gain;
                    t.frames += 1;
                    false
                }
                None => {
                    s.talking.insert(from, Talker { last: now, target, gain, frames: 1 });
                    true
                }
            }
        };
        if started {
            let name = self.state.lock().unwrap().players.get(&from).map(|p| p.name.clone()).unwrap_or_default();
            println!("[voix] #{from} {name} parle ({}, volume {gain}, {len} octets/trame)", target_name(target));
            self.emit_local("voiceTalking", json!({ "player": from, "talking": true, "target": target_name(target) }));
        }
    }

    /// Envoi des trames du joueur local et fin de parole des autres.
    fn voice_tick(&mut self) {
        let now = Instant::now();
        if let Some(sp) = &mut self.speaking {
            let out = self.state.lock().unwrap().out.clone();
            while sp.next <= now && sp.next < sp.until {
                self.voice_stats.seq = self.voice_stats.seq.wrapping_add(1);
                // Trame synthétique de la taille d'une trame Opus 20 ms (~32 kb/s).
                let mut data = vec![0u8; 80];
                data[..4].copy_from_slice(&self.voice_stats.seq.to_be_bytes());
                let _ = out.send(ClientMsg::Voice { seq: self.voice_stats.seq, target: sp.target, data });
                sp.next += sp.interval;
                sp.sent += 1;
            }
            if now >= sp.until {
                println!("[voix] fin de la parole ({} trames envoyées)", sp.sent);
                self.speaking = None;
            }
        }
        let ended: Vec<(u32, Talker)> = {
            let mut s = self.state.lock().unwrap();
            let done: Vec<u32> =
                s.talking.iter().filter(|(_, t)| now.duration_since(t.last) > TALK_TIMEOUT).map(|(id, _)| *id).collect();
            done.into_iter().filter_map(|id| s.talking.remove(&id).map(|t| (id, t))).collect()
        };
        for (id, t) in ended {
            println!("[voix] #{id} se tait ({} trames reçues)", t.frames);
            self.emit_local("voiceTalking", json!({ "player": id, "talking": false, "target": target_name(t.target) }));
        }
    }

    /// Déclenche un événement local, ou le garde de côté si des scripts sont
    /// en cours de chargement (ils ne le rateront pas).
    fn emit_local(&mut self, name: &str, data: serde_json::Value) {
        if self.pending.is_empty() {
            self.scripts.trigger(name, &data);
        } else {
            self.local_deferred.push((name.to_string(), data));
        }
    }

    /// Aligne les assets sur la liste du serveur : ceux qui manquent dans le
    /// cache sont téléchargés en arrière-plan.
    fn sync_assets(&mut self, http_port: u16, list: Vec<StreamAsset>) {
        let mut missing: Vec<StreamAsset> = Vec::new();
        let mut seen = HashSet::new();
        let entries: Vec<AssetEntry> = list
            .iter()
            .map(|a| {
                let ready = assets::is_cached(a);
                if ready {
                    assets::touch(&a.hash);
                } else if seen.insert(a.hash.clone()) {
                    missing.push(a.clone());
                }
                AssetEntry { asset: a.clone(), ready }
            })
            .collect();
        self.state.lock().unwrap().assets = entries;

        let total: u64 = list.iter().map(|a| a.size).sum();
        if missing.is_empty() {
            if let Some(d) = &self.downloader {
                d.set_queue(Vec::new());
            }
            self.download = None;
            if !list.is_empty() {
                println!("[assets] {} fichier(s) prêts ({}), depuis le cache", list.len(), mb(total));
                self.emit_local("assetsReady", json!({ "count": list.len(), "bytes": total, "downloaded": 0 }));
            }
            return;
        }

        // Petits fichiers d'abord : les données et les textures légères sont
        // vite prêtes, les gros modèles suivent.
        missing.sort_by_key(|a| a.size);
        let bytes_total: u64 = missing.iter().map(|a| a.size).sum();
        println!(
            "[assets] {} fichier(s) à télécharger ({}), {} déjà en cache",
            missing.len(),
            mb(bytes_total),
            list.len() - missing.len()
        );
        let now = Instant::now();
        self.download = Some(DownloadStats {
            pending: missing.iter().map(|a| a.hash.clone()).collect(),
            files: missing.len(),
            bytes_total,
            bytes_done: 0,
            failed: 0,
            started: now,
            last_print: now,
        });
        let base_url = format!("http://{}:{http_port}", self.http_host);
        let tx = self.asset_tx.clone();
        self.downloader.get_or_insert_with(|| Downloader::new(base_url, tx)).set_queue(missing);
    }

    fn on_asset(&mut self, event: AssetEvent) {
        let Some(dl) = self.download.as_mut() else { return };
        match event {
            AssetEvent::Progress(n) => {
                dl.bytes_done += n;
                if dl.last_print.elapsed() >= Duration::from_secs(1) {
                    dl.last_print = Instant::now();
                    let secs = dl.started.elapsed().as_secs_f64().max(0.001);
                    println!(
                        "[assets] {} / {} ({:.0} %), {}/s",
                        mb(dl.bytes_done),
                        mb(dl.bytes_total),
                        dl.bytes_done as f64 * 100.0 / dl.bytes_total.max(1) as f64,
                        mb((dl.bytes_done as f64 / secs) as u64)
                    );
                }
                return;
            }
            AssetEvent::Done { asset, resumed } => {
                if !dl.pending.remove(&asset.hash) {
                    return; // d'une liste précédente
                }
                if resumed > 0 {
                    println!("[assets] {} : reprise à {} au lieu de tout retélécharger", asset.name, mb(resumed));
                    dl.bytes_done += resumed;
                }
                let names: Vec<(String, String)> = {
                    let mut s = self.state.lock().unwrap();
                    s.assets
                        .iter_mut()
                        .filter(|e| e.asset.hash == asset.hash)
                        .map(|e| {
                            e.ready = true;
                            (e.asset.resource.clone(), e.asset.name.clone())
                        })
                        .collect()
                };
                for (resource, name) in names {
                    self.emit_local("assetReady", json!({ "resource": resource, "name": name }));
                }
            }
            AssetEvent::Failed { asset, error } => {
                if !dl.pending.remove(&asset.hash) {
                    return;
                }
                dl.failed += 1;
                println!("[assets] échec pour {}/{} : {error}", asset.resource, asset.name);
            }
        }

        let Some(dl) = self.download.as_ref().filter(|d| d.pending.is_empty()) else { return };
        let secs = dl.started.elapsed().as_secs_f64();
        let (files, bytes, failed) = (dl.files, dl.bytes_total, dl.failed);
        println!(
            "[assets] terminé : {} fichier(s), {} en {secs:.1} s{}",
            files - failed,
            mb(bytes),
            if failed > 0 { format!(", {failed} échec(s)") } else { String::new() }
        );
        self.download = None;
        let (count, keep): (usize, HashSet<String>) = {
            let s = self.state.lock().unwrap();
            (s.assets.len(), s.assets.iter().map(|e| e.asset.hash.clone()).collect())
        };
        self.emit_local("assetsReady", json!({ "count": count, "bytes": bytes, "downloaded": files - failed, "failed": failed }));
        // Nettoyage du cache, hors de la boucle de jeu.
        std::thread::spawn(move || {
            let freed = assets::evict(&keep, assets::CACHE_LIMIT);
            if freed > 0 {
                println!("[assets] cache nettoyé : {} libérés", mb(freed));
            }
        });
    }

    /// Livre les événements mis de côté une fois tous les scripts chargés,
    /// termine le chargement initial puis rejoue la saisie. `false` = quitter.
    fn flush_queued(&mut self) -> bool {
        if self.pending.is_empty() {
            for (name, payload) in std::mem::take(&mut self.deferred) {
                self.deliver_client_event(&name, &payload);
            }
            for (name, data) in std::mem::take(&mut self.local_deferred) {
                self.scripts.trigger(&name, &data);
            }
        }
        if !self.loading || !self.pending.is_empty() {
            return true;
        }
        self.loading = false;
        if !self.loaded.is_empty() {
            println!("Scripts chargés : {}", self.loaded.keys().cloned().collect::<Vec<_>>().join(", "));
        }
        for line in std::mem::take(&mut self.queued) {
            if !self.on_line(line.trim()) {
                return false;
            }
        }
        true
    }

    /// Démarre un script prêt, s'il est toujours demandé par le serveur dans
    /// cette version (la liste a pu changer pendant le téléchargement).
    fn on_prepared(&mut self, p: Prepared) {
        if self.pending.get(&p.name) == Some(&p.hash) {
            self.pending.remove(&p.name);
        }
        if self.wanted.get(&p.name) != Some(&p.hash) || self.loaded.contains_key(&p.name) {
            return;
        }
        let module = match p.module {
            Ok(module) => module,
            Err(e) => {
                tracing::error!("script client `{}` : {e:#}", p.name);
                return;
            }
        };
        let manifest =
            Manifest { name: p.name.clone(), client: Some(format!("{}.wasm", p.hash)), ..Default::default() };
        match self.scripts.load_module(manifest, resources::cache_dir(), module, self.natives()) {
            Ok(()) => {
                self.loaded.insert(p.name, p.hash);
            }
            Err(e) => tracing::error!("script client `{}` : {e:?}", p.name),
        }
    }

    /// Renvoie `false` pour quitter.
    fn on_line(&mut self, text: &str) -> bool {
        if text.is_empty() {
            return true;
        }
        let out = self.state.lock().unwrap().out.clone();
        let msg = match text {
            "!quit" => return false,
            "!joueurs" => {
                let s = self.state.lock().unwrap();
                println!("{} autre(s) joueur(s) (✓ : compte LEONX) :", s.players.len());
                for (id, p) in &s.players {
                    println!("  #{id} {}{}", p.name, if p.verified { " ✓" } else { "" });
                }
                return true;
            }
            "!help" => {
                println!("texte → chat | /cmd → commande | !event nom {{json}} → événement serveur | !scripts | !assets | !ping | !entities | !armes | !arme <nom> | !tirer … | !rafale … | !recharger | !foncer <m/s> | !stop | !cercle | !ui | !capture <f.png> | !clic <bouton> | !saisir <champ> <texte> | !echap | !chat ouvrir|fermer|haut|bas | !parler <s> [radio|appel] [Hz|voix] | !parler-wav <f> | !micro-simule <s> [voix|rien] [bruit] [écho] | !traitement [on|off] | !echo on|off | !bruit <niveau> | !gain on|off | !enregistrer <f> <s> | !micro on|off|liste|ptt|vad | !ptt [canal] | !perte <%> | !volume <id> <%> | !placer <x> <y> [cap] [z] | !effets 3d|radio|murs|reverb|reflexions on|off | !effets ordre 1|2 | !mur <x1> <y1> <x2> <y2> [matière] | !porte <x1> <y1> <x2> <y2> [ouverture %] [matière] | !porte <id> <ouverture %> | !couloir <largeur> <x1> <y1> <x2> <y2> [<x3> <y3> …] | !escalier <x1> <y1> <z1> <x2> <y2> <z2> [largeur] | !dalle <x1> <y1> <x2> <y2> <z> | !cage <x> <y> <largeur> <longueur> <cap> <sol1> <sol2> [<sol3> …] | !piece <x1> <y1> <x2> <y2> <acoustique> | !murs [effacer] | !volradio <%> | !portee <n> | !voix | !id | !joueurs | !compte [creer <nom>|demande|accepter <code>|retirer <license>|secours <nom> <clé>] | !quit");
                return true;
            }
            // Outil de test : envoie une fausse position, comme un tricheur. Le
            // serveur doit la refuser si elle sort de ce que la tâche permet.
            _ if text.starts_with("!forcer ") => {
                let n: Vec<f32> = text.split_whitespace().skip(1).filter_map(|a| a.parse().ok()).collect();
                if let [id, x, y] = n[..] {
                    let pos = Vec3::new(x, y, 0.0);
                    let _ = out.send(ClientMsg::EntityPositions { list: vec![EntityPos { id: id as u32, pos, heading: 0.0 }] });
                    println!("[test] position forcée envoyée pour #{id}");
                } else {
                    println!("usage : !forcer <id> <x> <y>");
                }
                return true;
            }
            // Outils de test de conduite : ligne droite à v m/s, arrêt net
            // (un choc pour le serveur), retour au cercle.
            _ if text.starts_with("!foncer ") => {
                match text[8..].trim().parse::<f32>() {
                    Ok(v) if v.is_finite() => {
                        let mut s = self.state.lock().unwrap();
                        s.center = s.pos;
                        self.drive = Some(v);
                        println!("[test] en ligne droite à {v} m/s");
                    }
                    _ => println!("usage : !foncer <m/s>"),
                }
                return true;
            }
            "!stop" => {
                let mut s = self.state.lock().unwrap();
                s.center = s.pos;
                self.drive = Some(0.0);
                println!("[test] arrêt net");
                return true;
            }
            "!cercle" => {
                let (_, off) = self.circle();
                let mut s = self.state.lock().unwrap();
                s.center = Vec3::new(s.pos.x - off.x, s.pos.y - off.y, s.pos.z);
                self.drive = None;
                return true;
            }
            // Interface : affichage texte des panneaux et actions du joueur
            // (dans le jeu : souris, clavier, touche Échap).
            "!ui" => {
                let s = self.state.lock().unwrap();
                let text = s.ui.render_text();
                print!("{}", if text.is_empty() { "Aucun panneau affiché.\n".to_string() } else { text });
                return true;
            }
            _ if text.starts_with("!capture") => {
                let path = text["!capture".len()..].trim();
                match (&self.window, path.is_empty()) {
                    (None, _) => println!("[ui] pas de fenêtre (lancez le client avec --fenetre)"),
                    (_, true) => println!("usage : !capture <fichier.png>"),
                    (Some((shared, _)), false) => shared.lock().unwrap().capture = Some(path.into()),
                }
                return true;
            }
            // Outil de test : piloter le chat de la fenêtre sans clavier.
            _ if text == "!chat" || text.starts_with("!chat ") => {
                let cmd = match text[5..].trim() {
                    "ouvrir" => Some(crate::chat::Command::Open),
                    "fermer" => Some(crate::chat::Command::Close),
                    "haut" => Some(crate::chat::Command::PageUp),
                    "bas" => Some(crate::chat::Command::PageDown),
                    _ => None,
                };
                match (&self.window, cmd) {
                    (None, _) => println!("[ui] pas de fenêtre (lancez le client avec --fenetre)"),
                    (_, None) => println!("usage : !chat ouvrir|fermer|haut|bas"),
                    (Some((shared, _)), Some(c)) => shared.lock().unwrap().chat_commands.push(c),
                }
                return true;
            }
            "!echap" => {
                let closed = self.state.lock().unwrap().ui.escape();
                match closed {
                    Some((resource, event)) => {
                        println!("[ui] {resource}/{} fermé (Échap)", event.panel);
                        self.ui_event(&resource, &event);
                    }
                    None => println!("[ui] aucun panneau n'a le focus"),
                }
                return true;
            }
            _ if text.starts_with("!clic ") => {
                let clicked = self.state.lock().unwrap().ui.click(text[6..].trim());
                match clicked {
                    Ok((resource, event)) => self.ui_event(&resource, &event),
                    Err(e) => println!("[ui] {e}"),
                }
                return true;
            }
            _ if text.starts_with("!saisir ") => {
                let rest = text[8..].trim();
                let (input, value) = rest.split_once(' ').unwrap_or((rest, ""));
                if let Err(e) = self.state.lock().unwrap().ui.type_text(input, value) {
                    println!("[ui] {e}");
                }
                return true;
            }
            // Chat vocal. Sans micro (`--audio` ou `!micro on`), on parle avec
            // une sinusoïde ou un fichier WAV, encodés en Opus comme la voix.
            _ if text.starts_with("!parler ") => {
                let mut parts = text.split_whitespace().skip(1);
                let secs = parts.next().and_then(|s| s.parse::<f32>().ok()).filter(|s| s.is_finite() && *s > 0.0);
                let target = parse_target(parts.next());
                let sound = parts.next();
                if sound == Some("voix") {
                    match (secs, target) {
                        (Some(secs), Some(target)) => {
                            self.state.lock().unwrap().audio.lock().unwrap().speak_speech(secs, target);
                            println!("[voix] je parle pendant {secs} s ({}, voix synthétique encodée en Opus)", target_name(target));
                        }
                        _ => println!("usage : !parler <secondes> [proximite|radio|appel] [Hz|voix]"),
                    }
                    return true;
                }
                let hz = sound.map_or(Some(440.0), |h| h.parse::<f32>().ok().filter(|h| (50.0..=8000.0).contains(h)));
                match (secs, target, hz) {
                    (Some(secs), Some(target), Some(hz)) => {
                        self.state.lock().unwrap().audio.lock().unwrap().speak_tone(secs, hz, target);
                        println!("[voix] je parle pendant {secs} s ({}, son de {hz} Hz encodé en Opus)", target_name(target));
                    }
                    _ => println!("usage : !parler <secondes> [proximite|radio|appel] [Hz|voix]"),
                }
                return true;
            }
            // Outil de test : micro d'un joueur sans casque, dans une pièce
            // bruyante. `voix` : il parle ; `rien` : on n'entend que l'écho et
            // le bruit. Le son passe par le nettoyage, comme un vrai micro.
            _ if text.starts_with("!micro-simule ") => {
                let p: Vec<&str> = text.split_whitespace().skip(1).collect();
                let secs = p.first().and_then(|s| s.parse::<f32>().ok()).filter(|s| s.is_finite() && *s > 0.0);
                let voice = match p.get(1).copied() {
                    None | Some("voix") => Some(true),
                    Some("rien") => Some(false),
                    _ => None,
                };
                let pct = |i: usize, d: u8| p.get(i).map_or(Some(d), |s| s.parse::<u8>().ok().filter(|v| *v <= 100));
                match (secs, voice, pct(2, 20), pct(3, 50)) {
                    (Some(secs), Some(voice), Some(noise), Some(echo)) => {
                        self.state.lock().unwrap().audio.lock().unwrap().simulate_microphone(
                            secs,
                            voice,
                            noise as f32 / 100.0 * 0.2,
                            echo as f32 / 100.0,
                            VoiceTarget::Proximity,
                        );
                        println!(
                            "[test] micro simulé pendant {secs} s : {}, bruit {noise} %, écho {echo} % (80 ms)",
                            if voice { "je parle" } else { "je me tais" }
                        );
                    }
                    _ => println!("usage : !micro-simule <secondes> [voix|rien] [bruit 0-100] [écho 0-100]"),
                }
                return true;
            }
            // Nettoyage du micro.
            _ if text == "!traitement" || text.starts_with("!traitement ") || text.starts_with("!echo ") || text.starts_with("!bruit ") || text.starts_with("!gain ") => {
                let p: Vec<&str> = text.split_whitespace().collect();
                let io = self.state.lock().unwrap().audio.clone();
                let mut io = io.lock().unwrap();
                let mut s = io.engine.processing();
                let ok = match (p[0], p.get(1).copied()) {
                    ("!traitement", None) => true,
                    ("!traitement", Some("on")) => {
                        s = leonx_voice::Processing::default();
                        true
                    }
                    ("!traitement", Some("off")) => {
                        s = leonx_voice::Processing::OFF;
                        true
                    }
                    ("!echo", Some(v @ ("on" | "off"))) => {
                        s.echo = v == "on";
                        true
                    }
                    ("!gain", Some(v @ ("on" | "off"))) => {
                        s.gain = v == "on";
                        true
                    }
                    ("!bruit", Some(v)) => match leonx_voice::NoiseLevel::parse(v) {
                        Some(n) => {
                            s.noise = n;
                            true
                        }
                        None => false,
                    },
                    _ => false,
                };
                if !ok {
                    println!("usage : !traitement [on|off] | !echo on|off | !bruit off|faible|moyen|fort|max | !gain on|off");
                    return true;
                }
                io.engine.set_processing(s);
                println!(
                    "[voix] nettoyage du micro : écho {}, bruit {}, gain auto {}{}",
                    on_off(s.echo),
                    s.noise.name(),
                    on_off(s.gain),
                    if s.any() && !io.engine.processing_active() { " (EN PANNE : son brut)" } else { "" }
                );
                return true;
            }
            _ if text.starts_with("!parler-wav ") => {
                let mut parts = text.split_whitespace().skip(1);
                let (Some(path), Some(target)) = (parts.next(), parse_target(parts.next())) else {
                    println!("usage : !parler-wav <fichier.wav> [proximite|radio|appel]");
                    return true;
                };
                let r = self.state.lock().unwrap().audio.lock().unwrap().speak_wav(path, target);
                match r {
                    Ok(secs) => println!("[voix] j'envoie {path} ({secs:.1} s, {})", target_name(target)),
                    Err(e) => println!("[voix] {e}"),
                }
                return true;
            }
            _ if text.starts_with("!enregistrer ") => {
                let mut parts = text.split_whitespace().skip(1);
                match (parts.next(), parts.next().and_then(|s| s.parse::<f32>().ok()).filter(|s| s.is_finite() && *s > 0.0)) {
                    (Some(path), Some(secs)) => {
                        self.state.lock().unwrap().audio.lock().unwrap().record(path, secs);
                        println!("[voix] j'enregistre ce que j'entends pendant {secs} s → {path}");
                    }
                    _ => println!("usage : !enregistrer <fichier.wav> <secondes>"),
                }
                return true;
            }
            _ if text == "!micro" || text.starts_with("!micro ") => {
                let arg = text.split_whitespace().nth(1).unwrap_or("");
                let io = self.state.lock().unwrap().audio.clone();
                match arg {
                    "on" => open_audio(&io),
                    "off" => {
                        io.lock().unwrap().devices = None;
                        println!("[voix] micro et haut-parleur fermés");
                    }
                    "liste" => {
                        let (inputs, outputs) = leonx_voice::device::list();
                        println!("Micros : {}", if inputs.is_empty() { "aucun".into() } else { inputs.join(" | ") });
                        println!("Sorties : {}", if outputs.is_empty() { "aucune".into() } else { outputs.join(" | ") });
                    }
                    mode => match leonx_voice::InputMode::parse(mode) {
                        Some(m) => {
                            io.lock().unwrap().engine.mode = m;
                            println!("[voix] mode du micro : {}", m.name());
                        }
                        None => println!("usage : !micro on|off|liste|ptt|vad|off"),
                    },
                }
                return true;
            }
            // Touche « parler » (dans le jeu : maintenue ; ici : bascule).
            _ if text == "!ptt" || text.starts_with("!ptt ") => {
                let Some(target) = parse_target(text.split_whitespace().nth(1)) else {
                    println!("usage : !ptt [proximite|radio|appel]");
                    return true;
                };
                let io = self.state.lock().unwrap().audio.clone();
                let mut io = io.lock().unwrap();
                io.engine.ptt = !io.engine.ptt;
                io.target = target;
                println!("[voix] touche parler {} ({})", if io.engine.ptt { "enfoncée" } else { "relâchée" }, target_name(target));
                return true;
            }
            // Outil de test : marcher jusqu'à un point et s'y arrêter, tourné vers `cap`.
            _ if text.starts_with("!placer ") => {
                let n: Vec<f32> = text.split_whitespace().skip(1).filter_map(|a| a.parse().ok()).collect();
                match n[..] {
                    [x, y] | [x, y, _] | [x, y, _, _] if x.is_finite() && y.is_finite() => {
                        let heading = n.get(2).copied().unwrap_or(0.0).rem_euclid(360.0);
                        let z = n.get(3).copied().filter(|z| z.is_finite()).unwrap_or(0.0);
                        self.goto = Some((Vec3::new(x, y, z), heading));
                        println!("[test] je vais en ({x}, {y}, {z}), cap {heading}");
                    }
                    _ => println!("usage : !placer <x> <y> [cap en degrés, 0 = nord] [z]"),
                }
                return true;
            }
            // Outil de test : mur vertical de (x1, y1) à (x2, y2), 4 m de haut
            // sous les pieds du joueur local, 30 cm d'épaisseur.
            _ if text.starts_with("!mur ") => {
                let p: Vec<&str> = text.split_whitespace().skip(1).collect();
                let n: Vec<f32> = p.iter().take(4).filter_map(|a| a.parse().ok()).collect();
                let material = p.get(4).map_or(Some(leonx_voice::Material::Concrete), |m| leonx_voice::Material::parse(m));
                let (n, Some(material)) = (n, material) else {
                    println!("usage : !mur <x1> <y1> <x2> <y2> [verre|vehicule|bois|placo|beton]");
                    return true;
                };
                if n.len() != 4 {
                    println!("usage : !mur <x1> <y1> <x2> <y2> [verre|vehicule|bois|placo|beton]");
                    return true;
                }
                let s = self.state.lock().unwrap();
                let z = s.pos.z - 1.5;
                let r = leonx_voice::Wall::segment([n[0], n[1]], [n[2], n[3]], z, 4.0, 0.3, material)
                    .and_then(|w| s.audio.lock().unwrap().engine.world.add(CONSOLE, w));
                match r {
                    Ok(id) => println!("[voix] mur #{id} ({}) de ({}, {}) à ({}, {})", material.name(), n[0], n[1], n[2], n[3]),
                    Err(e) => println!("[voix] {e}"),
                }
                return true;
            }
            // Outil de test : porte dans un mur posé par !mur (même hauteur de
            // base, un peu plus épaisse), ou ouverture d'une porte existante.
            _ if text.starts_with("!porte ") => {
                let p: Vec<&str> = text.split_whitespace().skip(1).collect();
                const USAGE: &str = "usage : !porte <x1> <y1> <x2> <y2> [ouverture %] [matière], ou !porte <id> <ouverture %>";
                let s = self.state.lock().unwrap();
                let mut io = s.audio.lock().unwrap();
                if let [id, pct] = p[..] {
                    let (Ok(id), Ok(pct)) = (id.parse::<u32>(), pct.trim_end_matches('%').parse::<f32>()) else {
                        println!("{USAGE}");
                        return true;
                    };
                    if io.engine.world.set_door_open(CONSOLE, id, pct / 100.0) {
                        println!("[voix] porte #{id} ouverte à {:.0} %", pct.clamp(0.0, 100.0));
                    } else {
                        println!("[voix] pas de porte #{id} posée par la console");
                    }
                    return true;
                }
                let n: Vec<f32> = p.iter().take(4).filter_map(|a| a.parse().ok()).collect();
                let pct = p.get(4).map_or(Some(100.0), |v| v.trim_end_matches('%').parse::<f32>().ok());
                let material = p.get(5).map_or(Some(leonx_voice::Material::Wood), |m| leonx_voice::Material::parse(m));
                let (4, Some(pct), Some(material)) = (n.len(), pct, material) else {
                    println!("{USAGE}");
                    return true;
                };
                let z = s.pos.z - 1.5;
                let r = leonx_voice::Wall::segment([n[0], n[1]], [n[2], n[3]], z, 3.6, 0.5, material)
                    .and_then(|w| leonx_voice::Door::new(w, pct / 100.0))
                    .and_then(|d| io.engine.world.add_door(CONSOLE, d));
                match r {
                    Ok(id) => println!("[voix] porte #{id} ({}, ouverte à {:.0} %) de ({}, {}) à ({}, {})", material.name(), pct.clamp(0.0, 100.0), n[0], n[1], n[2], n[3]),
                    Err(e) => println!("[voix] {e}"),
                }
                return true;
            }
            // Outil de test : escalier d'un palier (au sol) à l'autre.
            _ if text.starts_with("!escalier ") => {
                let n: Vec<f32> = text.split_whitespace().skip(1).filter_map(|a| a.parse().ok()).collect();
                if !(6..=7).contains(&n.len()) {
                    println!("usage : !escalier <x1> <y1> <z1> <x2> <y2> <z2> [largeur] (paliers au sol, le premier en bas)");
                    return true;
                }
                let s = self.state.lock().unwrap();
                let r = leonx_voice::occlusion::Stairs::new([n[0], n[1], n[2]], [n[3], n[4], n[5]], n.get(6).copied().unwrap_or(1.5), 0.6)
                    .and_then(|st| s.audio.lock().unwrap().engine.world.add_stairs(CONSOLE, st));
                match r {
                    Ok(id) => println!("[voix] escalier #{id} de ({}, {}, {}) à ({}, {}, {})", n[0], n[1], n[2], n[3], n[4], n[5]),
                    Err(e) => println!("[voix] {e}"),
                }
                return true;
            }
            // Outil de test : cage d'escalier sur plusieurs étages.
            _ if text.starts_with("!cage ") => {
                let n: Vec<f32> = text.split_whitespace().skip(1).filter_map(|a| a.parse().ok()).collect();
                if n.len() < 7 {
                    println!("usage : !cage <x> <y> <largeur> <longueur> <cap> <sol1> <sol2> [<sol3> …] (niveaux des sols, du plus bas au plus haut)");
                    return true;
                }
                let s = self.state.lock().unwrap();
                let r = leonx_voice::occlusion::Stairwell::new([n[0], n[1]], [n[2], n[3]], n[4], n[5..].to_vec(), 0.6)
                    .and_then(|w| s.audio.lock().unwrap().engine.world.add_stairwell(CONSOLE, w));
                match r {
                    Ok(id) => println!("[voix] cage d'escalier #{id} en ({}, {}), {} étages", n[0], n[1], n.len() - 5),
                    Err(e) => println!("[voix] {e}"),
                }
                return true;
            }
            // Outil de test : dalle de béton de 30 cm, de (x1, y1) à (x2, y2),
            // dessus à l'altitude z (le sol de l'étage).
            _ if text.starts_with("!dalle ") => {
                let n: Vec<f32> = text.split_whitespace().skip(1).filter_map(|a| a.parse().ok()).collect();
                let [x1, y1, x2, y2, z] = n[..] else {
                    println!("usage : !dalle <x1> <y1> <x2> <y2> <z>");
                    return true;
                };
                let s = self.state.lock().unwrap();
                let wall = leonx_voice::Wall::new([(x1 + x2) / 2.0, (y1 + y2) / 2.0, z - 0.15], [(x2 - x1).abs(), (y2 - y1).abs(), 0.3], 0.0, leonx_voice::Material::Concrete);
                match wall.and_then(|w| s.audio.lock().unwrap().engine.world.add(CONSOLE, w)) {
                    Ok(id) => println!("[voix] dalle #{id} de ({x1}, {y1}) à ({x2}, {y2}), dessus à {z} m"),
                    Err(e) => println!("[voix] {e}"),
                }
                return true;
            }
            // Outil de test : couloir (ligne brisée), sol 1,5 m sous les pieds
            // du joueur local comme !mur, 4 m de haut.
            _ if text.starts_with("!couloir ") => {
                let n: Vec<f32> = text.split_whitespace().skip(1).filter_map(|a| a.parse().ok()).collect();
                if n.len() < 5 || n.len() % 2 == 0 || n.len() != text.split_whitespace().count() - 1 {
                    println!("usage : !couloir <largeur> <x1> <y1> <x2> <y2> [<x3> <y3> …]");
                    return true;
                }
                let points: Vec<[f32; 2]> = n[1..].chunks_exact(2).map(|c| [c[0], c[1]]).collect();
                let s = self.state.lock().unwrap();
                let r = leonx_voice::occlusion::Corridor::new(points.clone(), s.pos.z - 1.5, n[0], 4.0, 0.65)
                    .and_then(|c| s.audio.lock().unwrap().engine.world.add_corridor(CONSOLE, c));
                match r {
                    Ok(id) => println!("[voix] couloir #{id} de {} m de large, {} points", n[0], points.len()),
                    Err(e) => println!("[voix] {e}"),
                }
                return true;
            }
            // Outil de test : pièce rectangulaire de (x1, y1) à (x2, y2), 4 m de
            // haut sous les pieds du joueur local, avec une acoustique.
            _ if text.starts_with("!piece ") => {
                let p: Vec<&str> = text.split_whitespace().skip(1).collect();
                let n: Vec<f32> = p.iter().take(4).filter_map(|a| a.parse().ok()).collect();
                let acoustics = p.get(4).and_then(|a| leonx_voice::Acoustics::preset(a));
                let (4, Some(acoustics)) = (n.len(), acoustics) else {
                    println!("usage : !piece <x1> <y1> <x2> <y2> <piece|salle_de_bain|couloir|garage|entrepot|tunnel|eglise>");
                    return true;
                };
                let s = self.state.lock().unwrap();
                let center = [(n[0] + n[2]) / 2.0, (n[1] + n[3]) / 2.0, s.pos.z + 0.5];
                let size = [(n[2] - n[0]).abs(), (n[3] - n[1]).abs(), 4.0];
                let name = acoustics.name.clone();
                let r = leonx_voice::Room::new(center, size, 0.0, acoustics)
                    .and_then(|room| s.audio.lock().unwrap().engine.world.add_room(CONSOLE, room));
                match r {
                    Ok(id) => println!("[voix] pièce #{id} ({name}) de ({}, {}) à ({}, {})", n[0], n[1], n[2], n[3]),
                    Err(e) => println!("[voix] {e}"),
                }
                return true;
            }
            _ if text == "!murs" || text == "!murs effacer" => {
                let s = self.state.lock().unwrap();
                let mut io = s.audio.lock().unwrap();
                if text == "!murs effacer" {
                    let n = io.engine.remove_owner(CONSOLE);
                    println!("[voix] {n} mur(s), porte(s) ou pièce(s) de la console effacé(s)");
                    return true;
                }
                println!("[voix] {} mur(s) ou volume(s) :", io.engine.world.len());
                println!("[voix] {} pièce(s) :", io.engine.world.room_count());
                for (id, owner, r) in io.engine.world.rooms().take(30) {
                    let w = &r.area;
                    println!(
                        "  #{id} ({owner}) centre ({:.1}, {:.1}, {:.1}), taille {:.1} × {:.1} × {:.1}, cap {:.0}, {} (RT60 {:.1} s)",
                        w.center[0], w.center[1], w.center[2], w.half[0] * 2.0, w.half[1] * 2.0, w.half[2] * 2.0, w.heading, r.acoustics.name, r.acoustics.rt60
                    );
                }
                for (id, owner, w) in io.engine.world.walls().take(30) {
                    println!(
                        "  #{id} ({owner}) centre ({:.1}, {:.1}, {:.1}), taille {:.1} × {:.1} × {:.1}, cap {:.0}, {}",
                        w.center[0], w.center[1], w.center[2], w.half[0] * 2.0, w.half[1] * 2.0, w.half[2] * 2.0, w.heading, w.material.name()
                    );
                }
                println!("[voix] {} couloir(s) :", io.engine.world.corridor_count());
                for (id, owner, c) in io.engine.world.corridors().take(30) {
                    let pts: Vec<String> = c.points.iter().map(|p| format!("({:.1}, {:.1})", p[0], p[1])).collect();
                    println!("  #{id} ({owner}) {} m de large, {} m de haut, réflectivité {:.2} : {}", c.width, c.height, c.reflectivity, pts.join(" → "));
                }
                println!("[voix] {} escalier(s) :", io.engine.world.stairs_count());
                for (id, owner, st) in io.engine.world.all_stairs().take(30) {
                    println!(
                        "  #{id} ({owner}) de ({:.1}, {:.1}, {:.1}) à ({:.1}, {:.1}, {:.1}), {} m de large",
                        st.bottom[0], st.bottom[1], st.bottom[2], st.top[0], st.top[1], st.top[2], st.width
                    );
                }
                println!("[voix] {} cage(s) d'escalier :", io.engine.world.stairwell_count());
                for (id, owner, w) in io.engine.world.stairwells().take(30) {
                    println!(
                        "  #{id} ({owner}) en ({:.1}, {:.1}), {:.1} × {:.1} m, cap {:.0}, sols : {:?}",
                        w.center[0], w.center[1], w.size[0], w.size[1], w.heading, w.floors
                    );
                }
                println!("[voix] {} croisement(s) de couloirs :", io.engine.world.junction_count());
                for (id, j) in io.engine.world.junctions().take(30) {
                    let arms: Vec<String> = j.arms.iter().map(|(c, n, _)| format!("#{c} ({n} branche(s))")).collect();
                    println!("  croisement #{id} en ({:.1}, {:.1}) : {}", j.point[0], j.point[1], arms.join(", "));
                }
                println!("[voix] {} porte(s) :", io.engine.world.door_count());
                for (id, owner, d) in io.engine.world.doors().take(30) {
                    let w = &d.opening;
                    println!(
                        "  #{id} ({owner}) centre ({:.1}, {:.1}, {:.1}), largeur {:.1}, hauteur {:.1}, cap {:.0}, {}, ouverte à {:.0} %",
                        w.center[0], w.center[1], w.center[2], w.half[0] * 2.0, w.half[2] * 2.0, w.heading, w.material.name(), d.open * 100.0
                    );
                }
                return true;
            }
            _ if text.starts_with("!effets ") => {
                let parts: Vec<&str> = text.split_whitespace().skip(1).collect();
                let io = self.state.lock().unwrap().audio.clone();
                let mut io = io.lock().unwrap();
                match parts[..] {
                    ["3d", v] if v == "on" || v == "off" => io.engine.effects.spatial = v == "on",
                    ["radio", v] if v == "on" || v == "off" => io.engine.effects.radio = v == "on",
                    ["murs", v] if v == "on" || v == "off" => io.engine.effects.occlusion = v == "on",
                    ["reverb", v] if v == "on" || v == "off" => io.engine.effects.reverb = v == "on",
                    ["reflexions" | "echos", v] if v == "on" || v == "off" => io.engine.effects.reflections = v == "on",
                    ["ordre", v] if v == "1" || v == "2" => io.engine.effects.reflection_order = if v == "1" { 1 } else { 2 },
                    _ => {
                        println!("usage : !effets 3d|radio|murs|reverb|reflexions on|off, ou !effets ordre 1|2");
                        return true;
                    }
                }
                println!(
                    "[voix] voix 3D : {}, effets radio et téléphone : {}, murs : {}, réverbération : {}, premières réflexions : {} (ordre {})",
                    on_off(io.engine.effects.spatial),
                    on_off(io.engine.effects.radio),
                    on_off(io.engine.effects.occlusion),
                    on_off(io.engine.effects.reverb),
                    on_off(io.engine.effects.reflections),
                    io.engine.effects.reflection_order
                );
                return true;
            }
            _ if text.starts_with("!volradio ") => {
                match text[10..].trim().parse::<u8>() {
                    Ok(v) if v <= 200 => {
                        self.state.lock().unwrap().audio.lock().unwrap().engine.radio_volume = v;
                        println!("[voix] volume radio et téléphone : {v} %");
                    }
                    _ => println!("usage : !volradio <0-200>"),
                }
                return true;
            }
            _ if text.starts_with("!perte ") => {
                match text[7..].trim().parse::<u8>() {
                    Ok(p) if p <= 100 => {
                        self.state.lock().unwrap().audio.lock().unwrap().loss = p;
                        println!("[test] {p} % des trames reçues seront perdues");
                    }
                    _ => println!("usage : !perte <0-100>"),
                }
                return true;
            }
            _ if text.starts_with("!volume ") => {
                let n: Vec<u32> = text.split_whitespace().skip(1).filter_map(|a| a.parse().ok()).collect();
                match n[..] {
                    [id, pct] if pct <= 200 => {
                        self.state.lock().unwrap().audio.lock().unwrap().engine.set_volume(id, pct as u8);
                        println!("[voix] volume de #{id} : {pct} %");
                    }
                    _ => println!("usage : !volume <joueur> <0-200>"),
                }
                return true;
            }
            // Outil de test : client modifié qui envoie bien plus que 50 trames/s
            // pendant 3 s. Le serveur doit jeter l'excédent puis l'expulser.
            _ if text.starts_with("!inonder ") => {
                match text[9..].trim().parse::<u32>() {
                    Ok(rate) if (1..=2000).contains(&rate) => {
                        let now = Instant::now();
                        let interval = Duration::from_secs_f64(1.0 / rate as f64);
                        let until = now + Duration::from_secs(3);
                        self.speaking = Some(Speaking { target: VoiceTarget::Proximity, interval, next: now, until, sent: 0 });
                        println!("[test] {rate} trames/s pendant 3 s");
                    }
                    _ => println!("usage : !inonder <trames par seconde>"),
                }
                return true;
            }
            "!voix" => {
                let s = self.state.lock().unwrap();
                let v = &s.voice;
                let ranges: Vec<String> = v.ranges.iter().map(|r| format!("{r}")).collect();
                println!(
                    "Voix : portée {} m (niveau {} parmi {} m), radio {:?}, appel {:?}, muet {}",
                    v.ranges.get(v.level as usize).copied().unwrap_or(0.0), v.level, ranges.join("/"), v.radio, v.call, v.muted
                );
                let io = s.audio.lock().unwrap();
                let st = io.engine.stats();
                let kbps = if st.frames_sent > 0 { st.bytes_sent as f64 * 8.0 / (st.frames_sent as f64 * 0.02) / 1000.0 } else { 0.0 };
                println!(
                    "  micro : mode {}, touche {}, {}",
                    io.engine.mode.name(),
                    if io.engine.ptt { "enfoncée" } else { "relâchée" },
                    match io.devices.as_ref().and_then(|d| d.input.as_ref()) {
                        Some(i) => format!("{} ({} Hz, {} canaux)", i.name, i.sample_rate, i.channels),
                        None => "aucun périphérique ouvert".into(),
                    }
                );
                println!(
                    "  effets : voix 3D : {}, radio et téléphone : {} (volume radio {} %)",
                    on_off(io.engine.effects.spatial),
                    on_off(io.engine.effects.radio),
                    io.engine.radio_volume
                );
                let p = io.engine.processing();
                let e = io.engine.echo_stats();
                println!(
                    "  nettoyage : écho {}{}, bruit {}, gain auto {}, pannes {}",
                    on_off(p.echo),
                    match (e.erle_db, e.delay_ms) {
                        (Some(erle), Some(d)) => format!(" (atténué de {erle:.0} dB, retard estimé {d} ms)"),
                        (Some(erle), None) => format!(" (atténué de {erle:.0} dB)"),
                        _ => String::new(),
                    },
                    p.noise.name(),
                    on_off(p.gain),
                    st.processing_failures
                );
                println!("  envoyé : {} trames Opus, {} octets ({kbps:.1} kb/s)", st.frames_sent, st.bytes_sent);
                println!(
                    "  reçu : {} trames, jouées {}, reconstruites (FEC) {}, masquées {}, en retard {}, jetées {}, invalides {}",
                    st.received, st.played, st.recovered, st.concealed, st.late, st.dropped, st.invalid
                );
                if let Some(d) = &io.devices {
                    let (errors, underruns) = d.problems();
                    println!("  haut-parleur : {} ms en attente, {underruns} trous, {errors} erreurs", d.queued_ms());
                }
                println!(
                    "  murs : {}, portes : {}, couloirs : {}, escaliers : {}, cages : {} ({})",
                    io.engine.world.len(),
                    io.engine.world.door_count(),
                    io.engine.world.corridor_count(),
                    io.engine.world.stairs_count(),
                    io.engine.world.stairwell_count(),
                    on_off(io.engine.effects.occlusion)
                );
                let room = io.engine.listener_room().and_then(|id| io.engine.world.room(id)).map(|r| r.acoustics.name.clone());
                println!(
                    "  réverbération : {} ; pièces : {}, je suis {}, {} pièce(s) qui sonnent",
                    on_off(io.engine.effects.reverb),
                    io.engine.world.room_count(),
                    room.map_or("dehors".to_string(), |n| format!("dans : {n}")),
                    io.engine.active_rooms()
                );
                for (id, t) in &s.talking {
                    let occl = match io.engine.occlusion(*id) {
                        Some(p) if !p.muffle.is_clear() || p.via.is_some() => {
                            let via = p.via.map_or(String::new(), |v| {
                                let chain: Vec<String> = v
                                    .hops()
                                    .map(|h| match h {
                                        leonx_voice::occlusion::Hop::Door(d) => format!("porte #{d}"),
                                        leonx_voice::occlusion::Hop::Corner { corridor, vertex } => format!("angle {vertex} du couloir #{corridor}"),
                                        leonx_voice::occlusion::Hop::Junction(j) => format!("croisement #{j}"),
                                        leonx_voice::occlusion::Hop::Well { well, from, to } => {
                                            format!("cage d'escalier #{well} (de l'étage {from} à l'étage {to})")
                                        }
                                        leonx_voice::occlusion::Hop::Stairs { stairs, up } => {
                                            format!("escalier #{stairs} ({})", if up { "vers le haut" } else { "vers le bas" })
                                        }
                                    })
                                    .collect();
                                format!(
                                    ", par {} (arrive par ({:.1}, {:.1})) : virages de {:.0}° en tout, {:.1} m de plus",
                                    chain.join(" ← "),
                                    v.point[0],
                                    v.point[1],
                                    v.angle,
                                    v.extra
                                )
                            });
                            let what = if p.muffle.db > 0.0 { "porte mieux (couloir)" } else { "étouffé" };
                            format!(", {what} : {:+.0} dB, aigus coupés à {:.0} Hz, {} paroi(s){via}", p.muffle.db, p.muffle.cutoff, p.walls)
                        }
                        Some(_) => ", à l'air libre".into(),
                        None => String::new(),
                    };
                    println!("  #{id} parle ({}, volume {}{occl})", target_name(t.target), t.gain);
                    let taps = io.engine.reflections(*id);
                    if !taps.is_empty() {
                        let list: Vec<String> = taps
                            .iter()
                            .map(|t| format!("{:.1} ms {:.0} dB", t.delay_ms(), 20.0 * t.gain().max(1e-6).log10()))
                            .collect();
                        let second = taps.iter().filter(|t| t.order >= 2).count();
                        println!("    {} échos ({} du premier ordre, {} du second) : {}", taps.len(), taps.len() - second, second, list.join(", "));
                    }
                }
                drop(io);
                return true;
            }
            _ if text.starts_with("!portee ") => match text[8..].trim().parse::<u8>() {
                Ok(level) => ClientMsg::VoiceRange { level },
                Err(_) => {
                    println!("usage : !portee <niveau>");
                    return true;
                }
            },
            "!armes" => {
                let s = self.state.lock().unwrap();
                println!("Santé {} (armure {}) — en main : {}", s.health, s.armor, s.weapon);
                for w in &s.weapons {
                    println!("  {} chargeur {} réserve {}", w.name, w.clip, w.ammo);
                }
                return true;
            }
            "!recharger" => ClientMsg::Reload,
            _ if text.starts_with("!arme ") => ClientMsg::SelectWeapon { weapon: text[6..].trim().to_string() },
            // Tir sur un joueur ou un PNJ, à la position où ce client le voit.
            // `!rafale` envoie plusieurs tirs d'un coup, comme un client
            // modifié : le serveur doit refuser ceux qui sont trop rapides.
            _ if text.starts_with("!tirer ") || text.starts_with("!rafale ") => {
                let parts: Vec<&str> = text.split_whitespace().collect();
                let burst = parts[0] == "!rafale";
                let (kind, id) = (parts.get(1).copied().unwrap_or(""), parts.get(2).and_then(|n| n.parse::<u32>().ok()));
                let headshot = parts.iter().any(|p| *p == "tete");
                let count = if burst { parts.get(3).and_then(|n| n.parse().ok()).unwrap_or(10) } else { 1 };
                let mut s = self.state.lock().unwrap();
                let (target, hit) = match (kind, id) {
                    ("joueur", Some(id)) => match s.players.get(&id) {
                        Some(p) => (Some(Target::Player(id)), p.pos),
                        None => {
                            println!("joueur #{id} inconnu ou hors de portée");
                            return true;
                        }
                    },
                    ("pnj" | "vehicule", Some(id)) => match s.entities.get(&id) {
                        Some(e) => (Some(Target::Entity(id)), e.pos),
                        None => {
                            println!("entité #{id} inconnue ou hors de portée");
                            return true;
                        }
                    },
                    ("air", _) => (None, Vec3::new(s.pos.x + 10.0, s.pos.y, s.pos.z + 2.0)),
                    _ => {
                        println!("usage : !tirer joueur|pnj|vehicule <id> [tete] | !tirer air | !rafale joueur|pnj|vehicule <id> <n>");
                        return true;
                    }
                };
                for _ in 0..count {
                    s.fire_locally();
                    let _ = out.send(ClientMsg::Shoot { target, hit, headshot });
                }
                return true;
            }
            "!assets" => {
                let s = self.state.lock().unwrap();
                if s.assets.is_empty() {
                    println!("Aucun fichier streamé sur ce serveur.");
                }
                for e in &s.assets {
                    let state = if e.ready { "prêt" } else { "en attente" };
                    println!("  {}/{} {} {state}", e.asset.resource, e.asset.name, mb(e.asset.size));
                }
                println!("Cache : {}", assets::dir().display());
                return true;
            }
            "!entities" => {
                let s = self.state.lock().unwrap();
                if s.entities.is_empty() {
                    println!("Aucune entité à portée.");
                }
                for (id, e) in &s.entities {
                    let owner = e.owner.map(|o| format!("#{o}")).unwrap_or_else(|| "serveur".into());
                    let state: Vec<String> = e.state.iter().map(|(k, v)| format!("{k}={v}")).collect();
                    let ped = e.ped.as_ref().map(|p| format!(" santé {}/{} tâche {:?}", p.health, p.max_health, p.task)).unwrap_or_default();
                    let ped = ped + &e.vehicle.map(|v| format!(" carrosserie {} moteur {}{}", v.body, v.engine, if v.destroyed { " (épave)" } else { "" })).unwrap_or_default();
                    println!(
                        "  #{id} {:?} {} ({:.1}, {:.1}, {:.1}) simulé par {owner} places {:?}{ped} {}",
                        e.kind, e.model, e.pos.x, e.pos.y, e.pos.z, e.seats, state.join(" ")
                    );
                }
                return true;
            }
            "!id" => {
                println!("Votre identifiant : {}", self.license);
                if let Some(s) = crate::account::load(&self.account.profile) {
                    println!("Votre compte LEONX : {} ({})", s.name, s.account);
                }
                return true;
            }
            _ if text == "!compte" || text.starts_with("!compte ") => {
                self.account_command(text["!compte".len()..].trim());
                return true;
            }
            "!scripts" => {
                for r in self.scripts.resources() {
                    let state = if r.faulted { "EN DÉFAUT" } else { "ok" };
                    println!("  {} [{state}] commandes : {}", r.name, r.commands.join(", "));
                }
                return true;
            }
            "!ping" => {
                let t = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                ClientMsg::Ping { t }
            }
            _ => {
                if let Some(rest) = text.strip_prefix("!event ") {
                    let (name, json) = rest.split_once(' ').unwrap_or((rest, "null"));
                    match serde_json::from_str(json) {
                        Ok::<serde_json::Value, _>(payload) => {
                            ClientMsg::ServerEvent { name: name.to_string(), payload: payload.to_string() }
                        }
                        Err(e) => {
                            println!("JSON invalide : {e}");
                            return true;
                        }
                    }
                } else if let Some(cmd) = text.strip_prefix('/') {
                    // Les commandes des scripts client passent en premier,
                    // les autres partent au serveur.
                    let mut parts = cmd.split_whitespace();
                    let name = parts.next().unwrap_or_default();
                    if self.scripts.has_command(name) {
                        let args: Vec<&str> = parts.collect();
                        let local_id = self.state.lock().unwrap().local_id;
                        self.scripts.run_command(
                            name,
                            &json!({ "source": local_id, "args": args, "raw": cmd, "local": true }),
                        );
                        return true;
                    }
                    ClientMsg::Chat { text: text.to_string() }
                } else {
                    ClientMsg::Chat { text: text.to_string() }
                }
            }
        };
        out.send(msg).is_ok()
    }
}

/// Les images (resource, nom) d'une liste d'éléments de panneau.
fn collect_images(nodes: &[leonx_ui::Node], out: &mut Vec<(String, String)>) {
    for n in nodes {
        match n {
            leonx_ui::Node::Image { resource, name } => out.push((resource.clone(), name.clone())),
            leonx_ui::Node::Row { children } => collect_images(children, out),
            _ => {}
        }
    }
}

fn spawn_stdin() -> mpsc::UnboundedReceiver<String> {
    let (tx, rx) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut line = String::new();
        while stdin.read_line(&mut line).map(|n| n > 0).unwrap_or(false) {
            if tx.send(std::mem::take(&mut line)).is_err() {
                break;
            }
        }
    });
    rx
}

/// Taille lisible : `512 Ko`, `12,3 Mo`.
fn mb(bytes: u64) -> String {
    if bytes < 1024 * 1024 {
        format!("{} Ko", bytes.div_ceil(1024))
    } else {
        format!("{:.1} Mo", bytes as f64 / (1024.0 * 1024.0)).replace('.', ",")
    }
}

fn parse_target(arg: Option<&str>) -> Option<VoiceTarget> {
    match arg {
        None | Some("proximite") => Some(VoiceTarget::Proximity),
        Some("radio") => Some(VoiceTarget::Radio),
        Some("appel") => Some(VoiceTarget::Call),
        _ => None,
    }
}

/// Ouvre le micro et le haut-parleur par défaut. Le micro n'émet que touche
/// enfoncée (`!ptt`), sauf si le joueur choisit la détection de voix.
fn open_audio(io: &Arc<Mutex<crate::audio::VoiceIo>>) {
    match leonx_voice::device::Devices::open(true, true) {
        Ok(d) => {
            let describe = |i: &Option<leonx_voice::device::DeviceInfo>| {
                i.as_ref().map_or("aucun".into(), |i| format!("{} ({} Hz, {} canaux)", i.name, i.sample_rate, i.channels))
            };
            println!("[voix] micro : {} ; haut-parleur : {}", describe(&d.input), describe(&d.output));
            for w in &d.warnings {
                println!("[voix] {w}");
            }
            let mut io = io.lock().unwrap();
            println!("[voix] mode du micro : {} (!ptt pour parler, !micro vad pour la détection de voix)", io.engine.mode.name());
            io.devices = Some(d);
        }
        Err(e) => println!("[voix] audio indisponible : {e}"),
    }
}

fn on_off(b: bool) -> &'static str {
    if b {
        "oui"
    } else {
        "non"
    }
}

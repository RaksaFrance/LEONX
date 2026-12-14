//! Serveur dédié LEONX.
//!
//! `leonx-server [chemin/vers/server.toml]`

mod access;
mod combat;
mod config;
mod db;
mod entities;
mod grid;
mod natives;
mod net;
mod perms;
mod ratelimit;
mod streaming;
mod vehicles;
mod voice;
mod world;

use config::Config;
use db::Database;
use leonx_protocol::{auth, ClientMsg, EntityId, EntityPos, PlayerId, PlayerState, ServerMsg, Target as ShotTarget};
use leonx_script_host::{Manifest, ScriptHost};
use natives::ServerNatives;
use net::GameEvent;
use parking_lot::{Mutex, MutexGuard};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use world::{ClientFile, Player, World};

const MAX_NAME_LEN: usize = 32;
const MAX_CHAT_LEN: usize = 256;
/// Délai sans contrôle de vitesse après l'apparition.
const SPAWN_GRACE: Duration = Duration::from_secs(5);
/// Gabarit toléré autour d'un véhicule visé (m), en plus de `hit_tolerance`.
const VEHICLE_SIZE: f32 = 3.0;
/// Tolérance de déplacement (mètres) pour la gigue réseau.
const MOVE_TOLERANCE: f32 = 5.0;
/// Les propriétaires réseau sont réévalués tous les N ticks.
const OWNER_EVERY_TICKS: u64 = 10;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,wasmtime=warn,cranelift=warn".into()),
        )
        .with_target(false)
        .init();

    let config_path = std::env::args().nth(1).map(PathBuf::from).unwrap_or_else(|| "server.toml".into());
    let mut config = Config::load(&config_path)?;
    let (server_id, created) = leonx_net::ServerIdentity::load_or_create(&config.server_key)?;
    config.fingerprint = leonx_net::to_hex(&server_id.fingerprint);
    if created {
        tracing::info!("clé du serveur créée : {} (à conserver)", config.server_key.display());
    }
    tracing::info!("empreinte du serveur : {}", config.fingerprint);
    let config = Arc::new(config);
    let world = Arc::new(Mutex::new(World::new(config.clone())));
    let db = Database::open(&config.database, Duration::from_millis(config.db_timeout_ms.max(1)))
        .map_err(|e| anyhow::anyhow!("base de données {} : {e}", config.database.display()))?;
    access::init(&db).map_err(|e| anyhow::anyhow!("base de données : {e}"))?;
    world.lock().perms.set_stored(access::load_groups(&db).map_err(|e| anyhow::anyhow!("groupes : {e}"))?);
    if !config.password.is_empty() {
        tracing::info!("serveur protégé par mot de passe");
    }
    if config.whitelist {
        tracing::info!("liste blanche active : permission `leonx.join` requise");
    }

    let mut server = Server {
        scripts: ScriptHost::new(config.script_limits()).map_err(|e| anyhow::anyhow!("{e:?}"))?,
        world: world.clone(),
        db: Arc::new(Mutex::new(db)),
        config: config.clone(),
        manifests: HashMap::new(),
        tick: 0,
        last_hitch_warning: None,
        hash_cache: Default::default(),
    };
    for name in &config.resources {
        server.start_resource(name);
    }

    let (events_tx, mut events) = mpsc::unbounded_channel();
    let game_addr = format!("{}:{}", config.bind, config.port);
    let udp_addr = tokio::net::lookup_host(&game_addr)
        .await?
        .next()
        .ok_or_else(|| anyhow::anyhow!("adresse invalide : {game_addr}"))?;
    let endpoint = leonx_net::server_endpoint(udp_addr, &server_id)?;
    tokio::spawn(net::accept_loop(endpoint.clone(), events_tx, config.clone()));

    let http_addr = format!("{}:{}", config.bind, config.http_port());
    let http_listener = tokio::net::TcpListener::bind(&http_addr).await?;
    let http_config = config.streaming.clone();
    tokio::spawn(async move {
        if let Err(e) = axum::serve(
            http_listener,
            net::http_router(world, &http_config).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        ).await {
            tracing::error!("HTTP : {e}");
        }
    });

    let mut console = spawn_console();
    let mut console_open = true;

    tracing::info!("« {} » prêt — jeu {game_addr} (UDP), HTTP http://{http_addr}/info.json", config.name);
    tracing::info!("tapez `help` pour la liste des commandes console");

    let tick_budget = Duration::from_secs_f64(1.0 / config.tick_rate as f64);
    let mut ticker = tokio::time::interval(tick_budget);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                let start = Instant::now();
                guarded("tick", || server.on_tick());
                server.check_hitch(start.elapsed(), tick_budget);
            }
            Some(ev) = events.recv() => guarded("événement réseau", || server.on_event(ev)),
            line = console.recv(), if console_open => match line {
                Some(line) => {
                    let mut keep = true;
                    guarded("commande console", || keep = server.on_console(&line));
                    if !keep { break }
                }
                None => console_open = false, // stdin fermé (service, Docker…)
            },
            _ = &mut ctrl_c => break,
        }
        guarded("déconnexions", || server.process_pending());
    }

    tracing::info!("arrêt du serveur");
    server.shutdown();
    // Laisse partir les derniers messages (`Kicked`), puis prévient chaque client
    // que la connexion est fermée (sinon il attendrait la fin du délai d'inactivité).
    tokio::time::sleep(Duration::from_millis(300)).await;
    endpoint.close(leonx_net::quinn::VarInt::from_u32(0), "arrêt du serveur".as_bytes());
    let _ = tokio::time::timeout(Duration::from_secs(2), endpoint.wait_idle()).await;
    Ok(())
}

/// Exécute `f` ; un bug (panique) dans le code du serveur est journalisé au
/// lieu d'arrêter le serveur pour tous les joueurs.
fn guarded(what: &str, f: impl FnOnce()) {
    if let Err(panic) = std::panic::catch_unwind(AssertUnwindSafe(f)) {
        let msg = panic
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| panic.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "panique".into());
        tracing::error!("bug interne pendant {what} : {msg} — le serveur continue");
    }
}

struct Server {
    scripts: ScriptHost<ServerNatives>,
    world: Arc<Mutex<World>>,
    db: Arc<Mutex<Database>>,
    config: Arc<Config>,
    /// Manifestes des resources démarrées.
    manifests: HashMap<String, Manifest>,
    tick: u64,
    last_hitch_warning: Option<Instant>,
    /// Empreintes des fichiers streamés déjà calculées.
    hash_cache: streaming::HashCache,
}

impl Server {
    fn world(&self) -> MutexGuard<'_, World> {
        self.world.lock()
    }

    fn natives(&self) -> ServerNatives {
        ServerNatives::new(self.world.clone(), self.db.clone())
    }

    fn is_started(&self, name: &str) -> bool {
        self.manifests.contains_key(name)
    }

    /// Démarre une resource et, d'abord, ses dépendances.
    fn start_resource(&mut self, name: &str) -> bool {
        self.start_with_deps(name, &mut Vec::new())
    }

    fn start_with_deps(&mut self, name: &str, stack: &mut Vec<String>) -> bool {
        if self.is_started(name) {
            return true;
        }
        if stack.iter().any(|s| s == name) {
            tracing::error!("dépendance circulaire : {} → {name}", stack.join(" → "));
            return false;
        }
        if name.is_empty() || name.contains(['/', '\\', '.']) {
            tracing::error!("nom de resource invalide : `{name}`");
            return false;
        }
        let dir = self.config.resources_dir.join(name);
        let manifest = match Manifest::read(&dir) {
            Ok(m) => m,
            Err(e) => {
                tracing::error!("impossible de démarrer `{name}` : {e}");
                if !dir.exists() {
                    tracing::error!("  → {} n'existe pas. Avez-vous lancé `cargo xtask build-resources` ?", dir.display());
                }
                return false;
            }
        };

        stack.push(name.to_string());
        for dep in &manifest.dependencies {
            if !self.start_with_deps(dep, stack) {
                tracing::error!("`{name}` non démarrée : sa dépendance `{dep}` n'a pas pu démarrer");
                stack.pop();
                return false;
            }
        }
        stack.pop();

        let client = match &manifest.client {
            Some(file) => match std::fs::read(dir.join(file)) {
                Ok(bytes) => Some(ClientFile::new(bytes)),
                Err(e) => {
                    tracing::error!("`{name}` : script client {} illisible : {e}", dir.join(file).display());
                    return false;
                }
            },
            None => None,
        };
        let assets = match streaming::scan(&dir.join("stream"), name, &self.config.streaming, &mut self.hash_cache) {
            Ok(files) => files,
            Err(e) => {
                tracing::error!("`{name}` non démarrée, dossier stream/ refusé : {e}");
                return false;
            }
        };

        // Le script client est publié AVANT le démarrage du script serveur :
        // les joueurs commencent à le charger, et les événements que le script
        // serveur leur envoie dès son démarrage (ex. `playerLoaded`) arrivent
        // après la liste ; le client les garde de côté jusqu'à la fin du
        // chargement au lieu de les perdre.
        {
            let mut w = self.world();
            let (count, size) = (assets.len(), assets.iter().map(|f| f.size).sum::<u64>());
            if let Err(e) = w.assets.add(name, assets, &self.config.streaming) {
                tracing::error!("`{name}` non démarrée : {e}");
                return false;
            }
            if count > 0 {
                tracing::info!("`{name}` : {count} fichier(s) streamé(s), {}", streaming::human(size));
            }
            if let Some(file) = client {
                tracing::info!("script client de `{name}` publié ({} Ko)", file.bytes.len() / 1024);
                w.client_files.insert(name.to_string(), file);
            }
            w.resources.push(name.to_string());
        }
        self.broadcast_resource_list();

        if manifest.server.is_some() {
            if let Err(e) = self.scripts.load(&dir, self.natives()) {
                tracing::error!("impossible de démarrer `{name}` : {e:?}");
                {
                    let mut w = self.world();
                    w.client_files.remove(name);
                    w.assets.remove(name);
                    w.resources.retain(|r| r != name);
                }
                self.broadcast_resource_list();
                return false;
            }
        }
        self.manifests.insert(name.to_string(), manifest);
        true
    }

    /// Arrête une resource et celles qui dépendent d'elle. Renvoie les
    /// resources arrêtées, dépendances en dernier.
    fn stop_resource(&mut self, name: &str) -> Vec<String> {
        if !self.is_started(name) {
            return Vec::new();
        }
        let mut stopped = Vec::new();
        let dependents: Vec<String> = self
            .manifests
            .iter()
            .filter(|(_, m)| m.dependencies.iter().any(|d| d == name))
            .map(|(n, _)| n.clone())
            .collect();
        for dependent in dependents {
            tracing::info!("arrêt de `{dependent}` (dépend de `{name}`)");
            stopped.extend(self.stop_resource(&dependent));
        }
        self.scripts.unload(name);
        // Les entités créées par la resource disparaissent avec elle.
        {
            let mut w = self.world();
            for id in w.entities.ids_of_resource(name) {
                w.delete_entity(id);
            }
        }
        self.manifests.remove(name);
        {
            let mut w = self.world();
            w.client_files.remove(name);
            w.assets.remove(name);
            w.resources.retain(|r| r != name);
        }
        self.broadcast_resource_list();
        stopped.push(name.to_string());
        stopped
    }

    /// Envoie à tous les joueurs la liste des scripts client : ceux dont
    /// l'empreinte a changé sont rechargés à chaud chez eux.
    fn broadcast_resource_list(&self) {
        let mut w = self.world();
        let msg = w.resource_list_msg();
        w.broadcast(msg);
    }

    fn on_tick(&mut self) {
        self.tick += 1;
        let cull = self.config.cull_distance;
        let now_ms = {
            let mut guard = self.world();
            let w = &mut *guard;
            let states: Vec<PlayerState> =
                w.players.values().map(|p| PlayerState { id: p.id, pos: p.pos, heading: p.heading }).collect();
            let positions: Vec<(PlayerId, leonx_protocol::Vec3)> = states.iter().map(|s| (s.id, s.pos)).collect();

            // Portée des entités : chaque client apprend celles qui arrivent
            // près de lui et oublie celles qui s'éloignent.
            let scope = w.entities.scope(&positions, cull);
            let mut reliable = Vec::new();
            for ((pid, _), visible) in positions.iter().zip(&scope) {
                let Some(p) = w.players.get_mut(pid) else { continue };
                let now_visible: HashSet<EntityId> = visible.iter().copied().collect();
                let gone: Vec<EntityId> = p.known.difference(&now_visible).copied().collect();
                for id in gone {
                    p.known.remove(&id);
                    reliable.push((*pid, ServerMsg::EntityRemoved { id }));
                }
                for &id in visible {
                    if p.known.insert(id) {
                        if let Some(e) = w.entities.get(id) {
                            reliable.push((*pid, ServerMsg::EntityCreated { entity: e.info() }));
                        }
                    }
                }
            }
            for (pid, msg) in reliable {
                w.send(pid, msg);
            }
            if self.tick % OWNER_EVERY_TICKS == 0 {
                for (id, owner) in w.entities.choose_owners(&positions, cull) {
                    w.send_to_knowers(id, ServerMsg::EntityOwner { id, owner });
                }
                // PNJ sans joueur à portée : le serveur les fait avancer.
                let dt = OWNER_EVERY_TICKS as f32 / self.config.tick_rate as f32;
                let w2 = &mut *w;
                let players = &w2.players;
                let arrived = w2.entities.simulate_orphans(dt, |p| players.get(&p).map(|pl| pl.pos));
                for id in arrived {
                    w.ped_task_done(id);
                }
            }

            let visible = grid::visible_sets(&states, cull);
            for (i, s) in states.iter().enumerate() {
                let players = visible[i].iter().map(|&j| states[j].clone()).collect();
                let entities = scope[i]
                    .iter()
                    .filter_map(|&id| w.entities.get(id))
                    .map(|e| EntityPos { id: e.id, pos: e.pos, heading: e.heading })
                    .collect();
                w.send_unreliable(s.id, ServerMsg::Snapshot { tick: self.tick, players, entities });
            }
            w.now_ms()
        };
        self.scripts.trigger("tick", &json!({ "tick": self.tick, "now_ms": now_ms }));
    }

    /// Signale un tick trop long (équivalent des « hitch warnings » de FiveM).
    fn check_hitch(&mut self, elapsed: Duration, budget: Duration) {
        if elapsed <= budget {
            return;
        }
        let now = Instant::now();
        if self.last_hitch_warning.is_some_and(|t| now - t < Duration::from_secs(5)) {
            return;
        }
        self.last_hitch_warning = Some(now);
        tracing::warn!(
            "tick lent : {:.1} ms (budget {:.1} ms). Tapez `perf` pour voir les resources les plus coûteuses.",
            elapsed.as_secs_f64() * 1000.0,
            budget.as_secs_f64() * 1000.0
        );
    }

    fn on_event(&mut self, ev: GameEvent) {
        match ev {
            GameEvent::Join { name, license, account, addr, tx, reply } => {
                let name = name.trim().to_string();
                // Bannissement : identifiant ou IP. En cas d'erreur de la base,
                // on refuse plutôt que de laisser entrer un joueur banni.
                let ban = access::find(&self.db.lock(), &license, account.as_deref(), addr.ip());
                // Pseudo d'un compte LEONX déjà venu : réservé à ce compte.
                let owner = match &account {
                    Some(_) => None,
                    None => access::account_name_owner(&self.db.lock(), &name).unwrap_or_else(|e| {
                        tracing::error!("pseudos des comptes illisibles : {e}");
                        None
                    }),
                };
                // Un joueur sans compte qui porte le nom de ce compte : il cède la place.
                let impostor = account.as_ref().and_then(|_| {
                    self.world().players.values().find(|p| p.account.is_none() && p.name.eq_ignore_ascii_case(&name)).map(|p| p.id)
                });
                let check = {
                    let w = self.world();
                    if let Err(e) = &ban {
                        tracing::error!("vérification des bannissements impossible : {e}");
                        Err("erreur du serveur, réessayez plus tard".to_string())
                    } else if let Ok(Some(b)) = &ban {
                        tracing::info!("{name} ({license}) refusé : banni ({}, par {})", b.reason, b.banned_by);
                        Err(b.message())
                    } else if self.config.whitelist
                        && !w.perms.is_allowed(&license, "leonx.join")
                        && !account.as_ref().is_some_and(|a| w.perms.is_allowed(a, "leonx.join"))
                    {
                        Err(format!("ce serveur est sur liste blanche. Votre identifiant : {license}"))
                    } else if w.players.values().any(|p| p.license == license) {
                        Err("cet identifiant est déjà connecté".to_string())
                    } else if account.is_some() && w.players.values().any(|p| p.account == account) {
                        Err("ce compte LEONX est déjà connecté (depuis un autre PC)".to_string())
                    } else if name.is_empty()
                        || name.chars().count() > MAX_NAME_LEN
                        || name.chars().any(|c| c.is_control() || matches!(c, '<' | '>'))
                    {
                        Err(format!("pseudo invalide (1 à {MAX_NAME_LEN} caractères, sans caractères spéciaux)"))
                    } else if owner.is_some() {
                        Err(format!("le pseudo « {name} » est celui d'un compte LEONX : choisissez-en un autre, ou connectez-vous avec ce compte"))
                    } else if (w.players.len() - usize::from(impostor.is_some())) as u32 >= self.config.max_players {
                        Err("serveur plein".to_string())
                    } else if w.players.values().any(|p| p.name.eq_ignore_ascii_case(&name) && Some(p.id) != impostor) {
                        Err("ce pseudo est déjà utilisé".to_string())
                    } else {
                        Ok(())
                    }
                };
                if let Err(reason) = check {
                    tracing::info!("{addr} refusé : {reason}");
                    let _ = reply.send(Err(reason));
                    return;
                }

                if let Some(other) = impostor {
                    tracing::info!("#{other} cède le pseudo « {name} » à son compte LEONX");
                    self.drop_player(other, &format!("le pseudo « {name} » est celui d'un compte LEONX qui vient de se connecter"), true);
                }
                if let Some(a) = &account {
                    if let Err(e) = access::remember_account_name(&self.db.lock(), &name, a) {
                        tracing::error!("pseudo du compte non retenu : {e}");
                    }
                }
                let id = {
                    let mut w = self.world();
                    let id = w.allocate_id();
                    if let Some(a) = &account {
                        w.perms.link(&license, a);
                    }
                    let now = Instant::now();
                    w.players.insert(
                        id,
                        Player {
                            id,
                            name: name.clone(),
                            license: license.clone(),
                            account: account.clone(),
                            addr,
                            pos: Default::default(),
                            heading: 0.0,
                            last_move: now,
                            move_grace_until: now + SPAWN_GRACE,
                            tx,
                            overflowed: false,
                            state: Default::default(),
                            known: HashSet::new(),
                            health: self.config.combat.player_health.max(1),
                            armor: 0,
                            loadout: Default::default(),
                            voice: crate::voice::VoiceState::new(&self.config.voice),
                        },
                    );
                    w.send(
                        id,
                        ServerMsg::Welcome {
                            player_id: id,
                            server_name: self.config.name.clone(),
                            tick_rate: self.config.tick_rate,
                            name: name.clone(),
                        },
                    );
                    let list = w.resource_list_msg();
                    w.send(id, list);
                    for msg in w.initial_state_msgs(id) {
                        w.send(id, msg);
                    }
                    w.send_loadout(id);
                    w.send_health(id, None);
                    w.send_voice_config(id);
                    let others: Vec<(PlayerId, String, bool)> =
                        w.players.values().filter(|p| p.id != id).map(|p| (p.id, p.name.clone(), p.account.is_some())).collect();
                    for (other, other_name, other_verified) in others {
                        w.send(id, ServerMsg::PlayerJoined { id: other, name: other_name, verified: other_verified });
                        w.send(other, ServerMsg::PlayerJoined { id, name: name.clone(), verified: account.is_some() });
                    }
                    id
                };
                let _ = reply.send(Ok(id));
                tracing::info!("{name} (#{id}, {license}) connecté depuis {addr}");
                self.scripts.trigger("playerJoining", &json!({ "id": id, "name": name, "license": license, "account": account }));
            }

            GameEvent::Message { id, msg } => self.on_message(id, msg),

            GameEvent::Abuse { id, reason } => {
                tracing::warn!("joueur #{id} expulsé : {reason}");
                self.drop_player(id, &reason, true);
            }

            GameEvent::Left { id, reason } => self.drop_player(id, &reason, false),
        }
    }

    fn on_message(&mut self, id: PlayerId, msg: ClientMsg) {
        match msg {
            ClientMsg::Hello { .. } | ClientMsg::Auth { .. } => {} // seulement pendant la connexion
            ClientMsg::Ping { t } => self.world().send(id, ServerMsg::Pong { t }),
            ClientMsg::Position { pos, heading } => self.on_position(id, pos, heading),
            ClientMsg::EntityPositions { list } => {
                // Au-delà de la limite, le reste est ignoré (message forgé).
                for e in list.into_iter().take(leonx_protocol::MAX_ENTITY_POSITIONS) {
                    self.on_entity_position(id, e.id, e.pos, e.heading);
                }
            }
            ClientMsg::EnterVehicle { id: vehicle, seat } => {
                let mut w = self.world();
                if w.players.get(&id).is_some_and(Player::is_dead) {
                    return;
                }
                if let Err(e) = w.seat(id, vehicle, seat, true) {
                    w.send(id, ServerMsg::Chat { from: None, text: format!("Impossible de monter : {e}") });
                }
            }
            ClientMsg::LeaveVehicle => {
                self.world().unseat(id);
            }
            ClientMsg::SelectWeapon { weapon } => self.on_select_weapon(id, &weapon),
            ClientMsg::Shoot { target, hit, headshot } => self.on_shoot(id, target, hit, headshot),
            ClientMsg::Voice { seq, target, data } => {
                self.world().relay_voice(id, seq, target, data);
            }
            ClientMsg::VoiceRange { level } => self.world().set_voice_level(id, level),
            ClientMsg::Reload => {
                let mut w = self.world();
                let Some(p) = w.players.get_mut(&id) else { return };
                let Some(def) = self.config.combat.weapon(p.loadout.current()) else { return };
                if !p.is_dead() && p.loadout.reload(&def, Instant::now()) {
                    w.send_loadout(id);
                }
            }
            ClientMsg::Chat { text } => {
                let text: String = text.trim().chars().filter(|c| !c.is_control()).take(MAX_CHAT_LEN).collect();
                if text.is_empty() {
                    return;
                }
                let Some(name) = self.world().players.get(&id).map(|p| p.name.clone()) else { return };
                if let Some(cmd) = text.strip_prefix('/') {
                    self.run_command(id, cmd);
                    return;
                }
                tracing::info!("[chat] {name} : {text}");
                let cancelled =
                    self.scripts.trigger("chatMessage", &json!({ "source": id, "name": name, "text": text }));
                if !cancelled {
                    self.world().broadcast(ServerMsg::Chat { from: Some(name), text });
                }
            }
            ClientMsg::ServerEvent { name, payload } => {
                let event = format!("net:{name}");
                // Seuls les événements déclarés avec `on_net` sont livrés.
                if !self.scripts.has_subscriber(&event) {
                    tracing::debug!("#{id} : événement réseau non déclaré `{name}` ignoré");
                    return;
                }
                let Ok(data) = serde_json::from_str::<Value>(&payload) else {
                    tracing::debug!("#{id} : données invalides pour `{name}`");
                    return;
                };
                self.scripts.trigger(&event, &json!({ "source": id, "data": data }));
            }
        }
    }

    /// Tir refusé : compté s'il est suspect (expulsion au-delà du seuil), et
    /// le client reçoit ses vraies armes pour se resynchroniser.
    fn refuse_shot(&mut self, id: PlayerId, why: &str, suspicious: bool) {
        let max = self.config.combat.max_invalid_shots;
        let mut w = self.world();
        let Some(p) = w.players.get_mut(&id) else { return };
        if suspicious {
            let n = p.loadout.record_invalid(Instant::now());
            // Journal limité : un tricheur ne doit pas pouvoir le noyer.
            if n <= 3 || n % 10 == 0 {
                tracing::warn!("{} (#{id}) : tir refusé ({why}), {n} sur la dernière minute", p.name);
            }
            if n > max && !w.pending_drops.iter().any(|(d, _)| *d == id) {
                w.pending_drops.push((id, "tirs impossibles (triche suspectée)".into()));
            }
        } else {
            tracing::debug!("#{id} : tir refusé ({why})");
        }
        w.send_loadout(id);
    }

    fn on_select_weapon(&mut self, id: PlayerId, weapon: &str) {
        let ok = {
            let mut w = self.world();
            let Some(p) = w.players.get_mut(&id) else { return };
            if p.is_dead() {
                return;
            }
            p.loadout.select(weapon)
        };
        if ok {
            self.world().send_loadout(id);
        } else {
            self.refuse_shot(id, "arme non possédée sélectionnée", true);
        }
    }

    /// Tir d'un joueur : tout est vérifié ici, puis `weaponDamage` (annulable)
    /// est déclenché avant d'appliquer les dégâts calculés par le serveur.
    fn on_shoot(&mut self, id: PlayerId, target: Option<ShotTarget>, hit: leonx_protocol::Vec3, headshot: bool) {
        let combat = &self.config.combat;
        let cull = self.config.cull_distance;
        let checked = {
            let mut guard = self.world();
            let w = &mut *guard;
            let Some(p) = w.players.get_mut(&id) else { return };
            if p.is_dead() {
                return;
            }
            let weapon = p.loadout.current().to_string();
            let Some(def) = combat.weapon(&weapon) else {
                drop(guard);
                return self.refuse_shot(id, "arme inconnue", true);
            };
            if let Err(e) = p.loadout.try_fire(&def, Instant::now()) {
                drop(guard);
                return self.refuse_shot(id, e.describe(), e.suspicious());
            }
            let shooter = p.pos;
            // Effets pour les joueurs proches (pas pour la mêlée).
            if !def.is_melee() && hit.is_finite() {
                for o in w.players_near(shooter, cull) {
                    if o != id {
                        w.send(o, ServerMsg::Shot { shooter: id, weapon: weapon.clone(), hit });
                    }
                }
            }
            let Some(target) = target else { return }; // raté
            let target_pos = match target {
                ShotTarget::Player(t) if t == id => Err("tir sur soi-même".to_string()),
                ShotTarget::Player(_) if !combat.pvp => return,
                ShotTarget::Player(t) => match w.players.get(&t) {
                    Some(v) if !v.is_dead() => Ok((v.pos, 0.0)),
                    _ => return, // déjà mort ou parti : tir perdu, sans soupçon
                },
                ShotTarget::Entity(e) => match w.entities.get(e) {
                    Some(ent) if ent.ped.as_ref().is_some_and(|p| !p.is_dead()) => Ok((ent.pos, 0.0)),
                    // Un véhicule est plus grand qu'un piéton : on tolère son gabarit.
                    Some(ent) if ent.vehicle.as_ref().is_some_and(|v| !v.destroyed) => Ok((ent.pos, VEHICLE_SIZE)),
                    _ => return, // objets et épaves : pas de dégâts
                },
            };
            // Pas de « tête » sur un véhicule (ni dans les statistiques de visée).
            let headshot = headshot && !matches!(target_pos, Ok((_, extra)) if extra > 0.0);
            let tolerance = combat.hit_tolerance;
            match target_pos.and_then(|(t, extra)| combat::validate_hit(&def, shooter, t, hit, tolerance + extra)) {
                Ok(()) => {
                    let p = w.players.get_mut(&id).expect("vérifié ci-dessus");
                    if let Some(ratio) = p.loadout.record_hit(headshot && !def.is_melee(), combat) {
                        tracing::warn!(
                            "{} (#{id}) : {:.0} % de tirs à la tête, visée assistée possible",
                            p.name,
                            ratio * 100.0
                        );
                    }
                    Ok((target, weapon, def.damage(headshot), headshot))
                }
                Err(e) => Err(e),
            }
        };
        let (target, weapon, damage, headshot) = match checked {
            Ok(c) => c,
            Err(why) => return self.refuse_shot(id, &why, true),
        };

        let is_vehicle = matches!(target, ShotTarget::Entity(e)
            if self.world().entities.get(e).is_some_and(|x| x.vehicle.is_some()));
        let (victim, ped, vehicle) = match target {
            ShotTarget::Player(t) => (Some(t), None, None),
            ShotTarget::Entity(e) if is_vehicle => (None, None, Some(e)),
            ShotTarget::Entity(e) => (None, Some(e), None),
        };
        let payload = json!({
            "attacker": id, "victim": victim, "ped": ped, "vehicle": vehicle, "weapon": weapon, "damage": damage,
            "headshot": headshot,
        });
        if self.scripts.trigger("weaponDamage", &payload) {
            return; // annulé par un script (zone protégée…)
        }

        let mut w = self.world();
        match target {
            ShotTarget::Player(t) => {
                let Some(v) = w.players.get(&t) else { return };
                if v.is_dead() {
                    return;
                }
                let (health, armor) = combat::apply_damage(v.health, v.armor, damage);
                let _ = w.set_player_health(t, health, Some(armor), Some(id), Some(&weapon));
            }
            ShotTarget::Entity(e) if is_vehicle => w.damage_vehicle(e, damage, Some(id), &weapon),
            ShotTarget::Entity(e) => {
                let Some(health) = w.entities.get(e).and_then(|x| x.ped.as_ref()).map(|p| p.health) else { return };
                if health == 0 {
                    return;
                }
                if let Ok(died) = w.entities.set_health(e, health.saturating_sub(damage)) {
                    w.ped_changed(e);
                    if died {
                        w.pending_events
                            .push(("pedDied".into(), json!({ "ped": e, "killer": id, "weapon": weapon })));
                    }
                }
            }
        }
    }

    /// Accepte une position si elle est plausible ; sinon renvoie le joueur
    /// à sa dernière position valide (anti-téléportation).
    fn on_position(&mut self, id: PlayerId, pos: leonx_protocol::Vec3, heading: f32) {
        if !pos.is_finite() || !heading.is_finite() {
            return;
        }
        // Mort : le corps reste où il est tombé.
        if self.world().players.get(&id).is_some_and(Player::is_dead) {
            return;
        }
        // En véhicule, le joueur est là où est le véhicule.
        if self.world().entities.seat_of(id).is_some() {
            return;
        }
        let max_speed = self.config.max_speed;
        let mut w = self.world();
        let Some(p) = w.players.get_mut(&id) else { return };
        let now = Instant::now();
        let dt = now.saturating_duration_since(p.last_move).as_secs_f32().max(0.05);
        let allowed = max_speed * dt + MOVE_TOLERANCE;
        if pos.distance(p.pos) > allowed {
            // Correction en cours (ou téléportation par le serveur) : les
            // positions encore en route sont ignorées, jamais acceptées sans contrôle.
            if now < p.move_grace_until {
                return;
            }
            let back = p.pos;
            p.grant_move_grace(Duration::from_secs(1));
            tracing::warn!(
                "{} (#{id}) : déplacement impossible ({:.0} m en {:.2} s), position corrigée",
                p.name,
                pos.distance(back),
                dt
            );
            w.send(id, ServerMsg::Teleport { pos: back });
            return;
        }
        p.pos = pos;
        p.heading = heading;
        p.last_move = now;
    }

    /// Position d'une entité envoyée par son propriétaire réseau.
    fn on_entity_position(&mut self, from: PlayerId, id: EntityId, pos: leonx_protocol::Vec3, heading: f32) {
        let max_speed = self.config.max_speed;
        let cfg = self.config.entities.clone();
        let mut guard = self.world();
        let w = &mut *guard;
        let players = &w.players;
        match w.entities.client_move(&cfg, max_speed, from, id, pos, heading, |p| players.get(&p).map(|pl| pl.pos)) {
            Ok(arrived) => {
                let occupants: Vec<PlayerId> = w.entities.get(id).map(|e| e.occupants().collect()).unwrap_or_default();
                w.move_occupants(&occupants, pos);
                if arrived {
                    w.ped_task_done(id);
                }
                // Choc mesuré par le serveur sur les positions du véhicule.
                // Le véhicule encaisse au fur et à mesure…
                if let Some((before, after)) = w.entities.get_mut(id).and_then(|e| e.impact.take()) {
                    tracing::debug!("véhicule #{id} : choc ({after:.1} m/s au-delà du seuil)");
                    w.damage_vehicle(id, cfg.vehicles.crash(before, after), None, "collision");
                }
                // …les occupants une fois le choc terminé, d'un coup.
                if let Some(total) = w.entities.get_mut(id).and_then(|e| e.crash_settled.take()) {
                    let to_occupants = cfg.vehicles.crash_occupants(total);
                    let still_inside: Vec<PlayerId> =
                        w.entities.get(id).map(|e| e.occupants().collect()).unwrap_or_default();
                    for o in still_inside {
                        let Some(p) = w.players.get(&o).filter(|p| !p.is_dead()) else { continue };
                        if to_occupants > 0 {
                            let (health, armor) = combat::apply_damage(p.health, p.armor, to_occupants);
                            let _ = w.set_player_health(o, health, Some(armor), None, Some("collision"));
                        }
                    }
                }
            }
            Err(entities::MoveError::Ignored) => {}
            Err(entities::MoveError::Refused { back, heading }) => {
                tracing::warn!("#{from} : déplacement impossible de l'entité #{id}, position corrigée");
                w.send(from, ServerMsg::EntityTeleport { id, pos: back, heading });
            }
        }
    }

    /// Exécute `/commande args` (source 0 = console).
    fn run_command(&mut self, source: PlayerId, line: &str) -> bool {
        let mut parts = line.split_whitespace();
        let Some(name) = parts.next() else { return false };
        let args: Vec<String> = parts.map(str::to_string).collect();
        if source != 0 && self.scripts.command_restricted(name) {
            let ace = format!("command.{name}");
            let mut w = self.world();
            let allowed = w.players.get(&source).is_some_and(|p| w.perms.is_allowed(&p.license, &ace));
            if !allowed {
                tracing::info!("#{source} : /{name} refusée (permission `{ace}` manquante)");
                w.send(source, ServerMsg::Chat { from: None, text: format!("Permission refusée : /{name}") });
                return true;
            }
        }
        let payload = json!({ "source": source, "args": args, "raw": line });
        let handled = self.scripts.run_command(name, &payload);
        if !handled && source != 0 {
            self.world().send(source, ServerMsg::Chat { from: None, text: format!("Commande inconnue : /{name}") });
        }
        handled
    }

    fn drop_player(&mut self, id: PlayerId, reason: &str, kicked: bool) {
        let removed = {
            let mut w = self.world();
            w.unseat(id);
            w.leave_call(id);
            w.entities.forget_owner(id);
            for ped in w.entities.stop_following(id) {
                w.ped_changed(ped);
            }
            let removed = w.players.remove(&id);
            if let Some(p) = &removed {
                w.perms.unlink(&p.license);
                if kicked {
                    let _ = p.tx.try_send(ServerMsg::Kicked { reason: reason.to_string() });
                }
                w.broadcast(ServerMsg::PlayerLeft { id });
            }
            removed
        };
        if let Some(p) = removed {
            tracing::info!("{} (#{id}) déconnecté : {reason}", p.name);
            self.scripts.trigger(
                "playerDropped",
                &json!({ "id": id, "name": p.name, "license": p.license, "account": p.account, "reason": reason, "pos": p.pos }),
            );
        }
    }

    /// Déconnexions et événements demandés pendant un appel de script.
    fn process_pending(&mut self) {
        // Borné : un script qui réagirait à chaque événement en en créant un
        // autre ne peut pas bloquer la boucle.
        for _ in 0..64 {
            let (drops, events) = {
                let mut w = self.world();
                (std::mem::take(&mut w.pending_drops), std::mem::take(&mut w.pending_events))
            };
            if drops.is_empty() && events.is_empty() {
                return;
            }
            for (name, data) in events {
                self.scripts.trigger(&name, &data);
            }
            for (id, reason) in drops {
                self.drop_player(id, &reason, true);
            }
        }
    }

    fn print_perf(&self) {
        let mut stats = self.scripts.stats();
        stats.sort_by(|a, b| b.total.cmp(&a.total));
        tracing::info!("{:<20} {:>8} {:>10} {:>9}  {:<24} {:>8}", "resource", "appels", "total ms", "max ms", "appel le plus long", "mémoire");
        for s in stats {
            let state = if s.faulted { " EN DÉFAUT" } else { "" };
            tracing::info!(
                "{:<20} {:>8} {:>10.1} {:>9.2}  {:<24} {:>6.1} Mo{state}",
                s.name,
                s.calls,
                s.total.as_secs_f64() * 1000.0,
                s.max.as_secs_f64() * 1000.0,
                s.max_event,
                s.memory_bytes as f64 / (1024.0 * 1024.0)
            );
        }
    }

    /// Renvoie `false` pour arrêter le serveur.
    fn on_console(&mut self, line: &str) -> bool {
        let line = line.trim();
        let (cmd, rest) = line.split_once(' ').map(|(c, r)| (c, r.trim())).unwrap_or((line, ""));
        match cmd {
            "" => {}
            "quit" | "exit" | "stop" if rest.is_empty() => return false,
            "help" => {
                tracing::info!("console : status, say <texte>, kick <id> [raison], start/stop/restart <resource>,");
                tracing::info!("          resources, perf [reset], quit");
                tracing::info!("accès  : ban <id|license> [raison], tempban <id|license> <30m|2h|7d> [raison],");
                tracing::info!("          unban <license>, bans, group add|remove <id|license> <groupe>, groups,");
                tracing::info!("          perms <id|license> [permission]");
                let mut extra: Vec<String> =
                    self.scripts.resources().into_iter().flat_map(|r| r.commands).collect();
                extra.sort();
                if !extra.is_empty() {
                    tracing::info!("commandes des scripts : {}", extra.join(", "));
                }
            }
            "status" => {
                let w = self.world();
                tracing::info!("{} joueur(s) sur {}", w.players.len(), self.config.max_players);
                tracing::info!("{} entité(s) sur {} au maximum", w.entities.len(), self.config.entities.max_entities);
                let (n, size) = w.assets.totals();
                tracing::info!("{n} fichier(s) streamé(s), {}", streaming::human(size));
                for p in w.players.values() {
                    tracing::info!(
                        "  #{} {} {} {} ({:.1}, {:.1}, {:.1})",
                        p.id,
                        p.name,
                        p.license,
                        p.addr,
                        p.pos.x,
                        p.pos.y,
                        p.pos.z
                    );
                }
            }
            "resources" => {
                let scripts = self.scripts.resources();
                let w = self.world();
                for name in &w.resources {
                    let info = scripts.iter().find(|r| &r.name == name);
                    let server = match info {
                        Some(r) if r.faulted => "serveur EN DÉFAUT",
                        Some(_) => "serveur ok",
                        None => "pas de serveur",
                    };
                    let client = if w.client_files.contains_key(name) { "client ok" } else { "pas de client" };
                    let exports = info.map(|r| r.exports.join(", ")).unwrap_or_default();
                    let deps = self.manifests.get(name).map(|m| m.dependencies.join(", ")).unwrap_or_default();
                    tracing::info!("  {name} [{server}, {client}] dépendances : {deps} | exports : {exports}");
                }
            }
            "perf" if rest == "reset" => {
                self.scripts.reset_stats();
                tracing::info!("mesures remises à zéro");
            }
            "perf" => self.print_perf(),
            "say" => self.world().broadcast(ServerMsg::Chat { from: Some("console".into()), text: rest.to_string() }),
            "kick" => {
                let (id, reason) = rest.split_once(' ').unwrap_or((rest, "expulsé par la console"));
                match id.parse::<PlayerId>() {
                    Ok(id) => self.world().pending_drops.push((id, reason.to_string())),
                    Err(_) => tracing::warn!("usage : kick <id> [raison]"),
                }
            }
            "ban" => self.console_ban(rest, false),
            "tempban" => self.console_ban(rest, true),
            "unban" => match access::remove(&self.db.lock(), rest) {
                Ok(true) => tracing::info!("{rest} n'est plus banni"),
                Ok(false) => tracing::warn!("{rest} n'est pas banni (usage : unban <license:…|account:…>)"),
                Err(e) => tracing::error!("unban : {e}"),
            },
            "bans" => self.console_bans(),
            "group" => self.console_group(rest),
            "groups" => self.console_groups(),
            "perms" => self.console_perms(rest),
            "start" | "ensure" => {
                self.start_resource(rest);
            }
            "stop" => {
                if self.stop_resource(rest).is_empty() {
                    tracing::warn!("resource `{rest}` non démarrée");
                }
            }
            "restart" => {
                // Redémarre aussi les resources qui en dépendent.
                let stopped = self.stop_resource(rest);
                if stopped.is_empty() {
                    self.start_resource(rest);
                }
                for name in stopped.iter().rev() {
                    self.start_resource(name);
                }
            }
            _ => {
                if !self.run_command(0, line) {
                    tracing::warn!("commande inconnue `{cmd}` (tapez help)");
                }
            }
        }
        true
    }

    /// `#id` d'un joueur connecté, identifiant `license:…` ou compte
    /// `account:…` (connecté ou non).
    fn find_target(&self, s: &str) -> Option<Target> {
        let w = self.world();
        if let Ok(id) = s.parse::<PlayerId>() {
            return w.players.get(&id).map(|p| Target {
                license: p.license.clone(),
                account: p.account.clone(),
                name: p.name.clone(),
                id: Some(id),
                ip: Some(p.addr.ip()),
            });
        }
        let online = if auth::is_license(s) {
            w.players.values().find(|p| p.license == s)
        } else if leonx_protocol::account::is_account(s) {
            w.players.values().find(|p| p.account.as_deref() == Some(s))
        } else {
            return None;
        };
        Some(Target {
            license: online.map(|p| p.license.clone()).unwrap_or_else(|| s.to_string()),
            account: online.and_then(|p| p.account.clone()).or_else(|| leonx_protocol::account::is_account(s).then(|| s.to_string())),
            name: online.map(|p| p.name.clone()).unwrap_or_default(),
            id: online.map(|p| p.id),
            ip: online.map(|p| p.addr.ip()),
        })
    }

    fn console_ban(&mut self, rest: &str, temporary: bool) {
        let usage = if temporary {
            "usage : tempban <id|license|account> <durée : 30m, 2h, 7d…> [raison]"
        } else {
            "usage : ban <id|license|account> [raison]"
        };
        let mut parts = rest.splitn(if temporary { 3 } else { 2 }, ' ');
        let Some(target) = parts.next().and_then(|t| self.find_target(t)) else {
            return tracing::warn!("{usage} (joueur introuvable)");
        };
        let duration = if temporary {
            match parts.next().and_then(access::parse_duration) {
                Some(d) => Some(d),
                None => return tracing::warn!("{usage}"),
            }
        } else {
            None
        };
        let reason = parts.next().map(str::trim).filter(|r| !r.is_empty()).unwrap_or("banni par un administrateur");
        // Le PC et, s'il en a un, le compte (tous ses PC).
        let keys: Vec<&String> = std::iter::once(&target.license).chain(target.account.as_ref()).filter(|k| auth::is_license(k) || leonx_protocol::account::is_account(k)).collect();
        for key in &keys {
            let ban = access::NewBan { license: key, name: &target.name, ip: target.ip, reason, by: "console", duration_secs: duration };
            if let Err(e) = access::add(&self.db.lock(), ban) {
                return tracing::error!("ban : {e}");
            }
        }
        let how_long = duration.map(access::format_duration).unwrap_or_else(|| "définitivement".into());
        let ids: Vec<&str> = keys.iter().map(|k| k.as_str()).collect();
        tracing::info!("{} {} banni {how_long} : {reason}", target.name, ids.join(" et "));
        if let Some(id) = target.id {
            let msg = match duration {
                Some(d) => format!("banni pour {} : {reason}", access::format_duration(d)),
                None => format!("banni : {reason}"),
            };
            self.world().pending_drops.push((id, msg));
        }
    }

    fn console_bans(&self) {
        match access::list(&self.db.lock()) {
            Ok(bans) if bans.is_empty() => tracing::info!("aucun bannissement en cours"),
            Ok(bans) => {
                for b in bans {
                    let left = match b.expires {
                        Some(t) => format!("encore {}", access::format_duration((t - access::now()).max(0) as u64)),
                        None => "définitif".into(),
                    };
                    tracing::info!("  {} {} [{left}] par {} : {}", b.license, b.name, b.banned_by, b.reason);
                }
            }
            Err(e) => tracing::error!("bans : {e}"),
        }
    }

    fn console_group(&mut self, rest: &str) {
        let parts: Vec<&str> = rest.split_whitespace().collect();
        let [action @ ("add" | "remove"), who, group] = parts[..] else {
            return tracing::warn!("usage : group add|remove <id|license> <groupe>");
        };
        let Some(target) = self.find_target(who) else {
            return tracing::warn!("joueur `{who}` introuvable (id d'un joueur connecté, license:… ou account:…)");
        };
        // Les groupes d'un joueur qui a un compte vont à son compte (tous ses PC).
        let target = Target { license: target.account.clone().unwrap_or(target.license), ..target };
        if !self.world().perms.group_exists(group) {
            let known: Vec<String> = self.world().perms.group_names().cloned().collect();
            return tracing::warn!("groupe `{group}` inconnu (groupes : {})", known.join(", "));
        }
        let db = self.db.lock();
        let mut w = self.world.lock();
        if action == "add" {
            if let Err(e) = access::add_group(&db, &target.license, group) {
                return tracing::error!("group : {e}");
            }
            w.perms.add_stored(&target.license, group);
            tracing::info!("{} {} ajouté au groupe `{group}`", target.name, target.license);
        } else {
            if w.perms.in_config(&target.license, group) {
                tracing::warn!("{} est dans `{group}` par server.toml : retirez-le du fichier", target.license);
            }
            if let Err(e) = access::remove_group(&db, &target.license, group) {
                return tracing::error!("group : {e}");
            }
            w.perms.remove_stored(&target.license, group);
            tracing::info!("{} {} retiré du groupe `{group}`", target.name, target.license);
        }
    }

    fn console_groups(&self) {
        let w = self.world();
        let members = w.perms.members();
        for group in w.perms.group_names() {
            let list: Vec<String> = members
                .iter()
                .filter(|(_, g)| g.contains(group))
                .map(|(license, _)| {
                    match w.players.values().find(|p| &p.license == license) {
                        Some(p) => format!("{license} ({}, #{})", p.name, p.id),
                        None => license.clone(),
                    }
                })
                .collect();
            let shown = if group == perms::EVERYONE { "tous les joueurs".to_string() } else { list.join(", ") };
            tracing::info!("  {group} : {shown}");
        }
    }

    fn console_perms(&self, rest: &str) {
        let (who, ace) = rest.split_once(' ').map(|(a, b)| (a, Some(b.trim()))).unwrap_or((rest, None));
        let Some(target) = self.find_target(who) else {
            return tracing::warn!("usage : perms <id|license> [permission]");
        };
        let w = self.world();
        let groups: Vec<String> = w.perms.groups_of(&target.license).into_iter().collect();
        tracing::info!("{} {} : groupes {}", target.name, target.license, groups.join(", "));
        if let Some(ace) = ace {
            let verdict = if w.perms.is_allowed(&target.license, ace) { "autorisé" } else { "refusé" };
            tracing::info!("  {ace} : {verdict}");
        }
    }

    fn shutdown(&mut self) {
        let ids: Vec<PlayerId> = self.world().players.keys().copied().collect();
        for id in ids {
            self.drop_player(id, "arrêt du serveur", true);
        }
        let names = self.world().resources.clone();
        for name in names.iter().rev() {
            self.stop_resource(name);
        }
    }
}

/// Cible d'une commande d'administration.
struct Target {
    /// Identifiant du PC (ou celui donné, `license:…` ou `account:…`).
    license: String,
    /// Compte LEONX du joueur, s'il en a un.
    account: Option<String>,
    name: String,
    id: Option<PlayerId>,
    ip: Option<std::net::IpAddr>,
}

/// Lit la console dans un thread dédié (stdin est bloquant).
fn spawn_console() -> mpsc::UnboundedReceiver<String> {
    let (tx, rx) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut line = String::new();
        loop {
            line.clear();
            match stdin.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if tx.send(line.clone()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    rx
}

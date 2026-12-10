//! Serveur dédié LEONX.
//!
//! `leonx-server [chemin/vers/server.toml]`

mod config;
mod natives;
mod net;
mod world;

use config::Config;
use natives::ServerNatives;
use net::GameEvent;
use serde_json::json;
use leonx_protocol::{ClientMsg, PlayerId, PlayerState, ServerMsg, PROTOCOL_VERSION};
use leonx_script_host::{Manifest, ScriptHost};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use world::{ClientFile, Player, World};

const MAX_NAME_LEN: usize = 32;
const MAX_CHAT_LEN: usize = 256;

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
    let config = Arc::new(Config::load(&config_path)?);
    let world = Arc::new(Mutex::new(World::new(config.clone())));

    let mut server = Server {
        scripts: ScriptHost::new(config.script_fuel).map_err(|e| anyhow::anyhow!("{e:?}"))?,
        world: world.clone(),
        config: config.clone(),
        tick: 0,
    };
    for name in &config.resources {
        server.start_resource(name);
    }

    let (events_tx, mut events) = mpsc::unbounded_channel();
    let game_addr = format!("{}:{}", config.bind, config.port);
    let listener = tokio::net::TcpListener::bind(&game_addr).await?;
    tokio::spawn(net::accept_loop(listener, events_tx));

    let http_addr = format!("{}:{}", config.bind, config.http_port());
    let http_listener = tokio::net::TcpListener::bind(&http_addr).await?;
    tokio::spawn(async move {
        if let Err(e) = axum::serve(http_listener, net::http_router(world)).await {
            tracing::error!("HTTP : {e}");
        }
    });

    let mut console = spawn_console();
    let mut console_open = true;

    tracing::info!("« {} » prêt — jeu {game_addr}, HTTP http://{http_addr}/info.json", config.name);
    tracing::info!("commandes console : help, status, say <texte>, kick <id> [raison], restart <resource>, quit");

    let mut ticker = tokio::time::interval(Duration::from_secs_f64(1.0 / config.tick_rate as f64));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = ticker.tick() => server.on_tick(),
            Some(ev) = events.recv() => server.on_event(ev),
            line = console.recv(), if console_open => match line {
                Some(line) => if !server.on_console(&line) { break },
                None => console_open = false, // stdin fermé (service, Docker…)
            },
            _ = tokio::signal::ctrl_c() => break,
        }
        server.process_pending_drops();
    }

    tracing::info!("arrêt du serveur");
    server.shutdown();
    Ok(())
}

struct Server {
    scripts: ScriptHost<ServerNatives>,
    world: Arc<Mutex<World>>,
    config: Arc<Config>,
    tick: u64,
}

impl Server {
    fn world(&self) -> std::sync::MutexGuard<'_, World> {
        self.world.lock().expect("état du monde corrompu")
    }

    fn natives(&self) -> ServerNatives {
        ServerNatives::new(self.world.clone())
    }

    fn is_started(&self, name: &str) -> bool {
        self.world().resources.iter().any(|r| r == name)
    }

    /// Démarre le script serveur et publie le script client d'une resource.
    fn start_resource(&mut self, name: &str) {
        if self.is_started(name) {
            tracing::warn!("resource `{name}` déjà démarrée (utilisez restart)");
            return;
        }
        let dir = self.config.resources_dir.join(name);
        let manifest = match Manifest::read(&dir) {
            Ok(m) => m,
            Err(e) => {
                tracing::error!("impossible de démarrer `{name}` : {e}");
                if !dir.exists() {
                    tracing::error!("  → {} n'existe pas. Avez-vous lancé `cargo xtask build-resources` ?", dir.display());
                }
                return;
            }
        };

        // Le fichier client est lu avant le démarrage du script serveur : un
        // `onResourceStart` côté serveur peut ainsi compter dessus.
        let client = match &manifest.client {
            Some(file) => match std::fs::read(dir.join(file)) {
                Ok(bytes) => Some(ClientFile::new(bytes)),
                Err(e) => {
                    tracing::error!("`{name}` : script client {} illisible : {e}", dir.join(file).display());
                    return;
                }
            },
            None => None,
        };
        if manifest.server.is_some() {
            if let Err(e) = self.scripts.load(&dir, self.natives()) {
                tracing::error!("impossible de démarrer `{name}` : {e:?}");
                return;
            }
        }
        {
            let mut w = self.world();
            if let Some(file) = client {
                tracing::info!("script client de `{name}` publié ({} Ko)", file.bytes.len() / 1024);
                w.client_files.insert(name.to_string(), file);
            }
            w.resources.push(name.to_string());
        }
        self.broadcast_resource_list();
    }

    fn stop_resource(&mut self, name: &str) -> bool {
        if !self.is_started(name) {
            return false;
        }
        self.scripts.unload(name);
        {
            let mut w = self.world();
            w.client_files.remove(name);
            w.resources.retain(|r| r != name);
        }
        self.broadcast_resource_list();
        true
    }

    /// Envoie à tous les joueurs la liste des scripts client : ceux dont
    /// l'empreinte a changé sont rechargés à chaud chez eux.
    fn broadcast_resource_list(&self) {
        let w = self.world();
        let msg = w.resource_list_msg();
        w.broadcast(msg);
    }

    fn on_tick(&mut self) {
        self.tick += 1;
        let now_ms = {
            let w = self.world();
            let cull = self.config.cull_distance;
            let states: Vec<PlayerState> =
                w.players.values().map(|p| PlayerState { id: p.id, pos: p.pos, heading: p.heading }).collect();
            for p in w.players.values() {
                let visible: Vec<PlayerState> =
                    states.iter().filter(|s| s.id != p.id && s.pos.distance(p.pos) <= cull).cloned().collect();
                let _ = p.tx.send(ServerMsg::Snapshot { tick: self.tick, players: visible });
            }
            w.now_ms()
        };
        self.scripts.trigger("tick", &json!({ "tick": self.tick, "now_ms": now_ms }));
    }

    fn on_event(&mut self, ev: GameEvent) {
        match ev {
            GameEvent::Join { name, protocol, addr, tx, reply } => {
                let name = name.trim().to_string();
                let check = {
                    let w = self.world();
                    if protocol != PROTOCOL_VERSION {
                        Err(format!("version du protocole incompatible (serveur {PROTOCOL_VERSION}, client {protocol})"))
                    } else if name.is_empty() || name.chars().count() > MAX_NAME_LEN || name.chars().any(char::is_control) {
                        Err(format!("pseudo invalide (1 à {MAX_NAME_LEN} caractères)"))
                    } else if w.players.len() as u32 >= self.config.max_players {
                        Err("serveur plein".to_string())
                    } else if w.players.values().any(|p| p.name.eq_ignore_ascii_case(&name)) {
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

                let id = {
                    let mut w = self.world();
                    let id = w.allocate_id();
                    let _ = tx.send(ServerMsg::Welcome {
                        player_id: id,
                        server_name: self.config.name.clone(),
                        tick_rate: self.config.tick_rate,
                    });
                    let _ = tx.send(w.resource_list_msg());
                    for p in w.players.values() {
                        let _ = tx.send(ServerMsg::PlayerJoined { id: p.id, name: p.name.clone() });
                    }
                    w.broadcast(ServerMsg::PlayerJoined { id, name: name.clone() });
                    w.players.insert(
                        id,
                        Player { id, name: name.clone(), addr, pos: Default::default(), heading: 0.0, tx },
                    );
                    id
                };
                let _ = reply.send(Ok(id));
                tracing::info!("{name} (#{id}) connecté depuis {addr}");
                self.scripts.trigger("playerJoining", &json!({ "id": id, "name": name }));
            }

            GameEvent::Message { id, msg } => self.on_message(id, msg),

            GameEvent::Left { id, reason } => self.drop_player(id, &reason, false),
        }
    }

    fn on_message(&mut self, id: PlayerId, msg: ClientMsg) {
        match msg {
            ClientMsg::Hello { .. } => {}
            ClientMsg::Ping { t } => self.world().send(id, ServerMsg::Pong { t }),
            ClientMsg::Position { pos, heading } => {
                // Validation minimale ; l'anti-triche (vitesse max, etc.) viendra ici.
                if pos.is_finite() && heading.is_finite() {
                    if let Some(p) = self.world().players.get_mut(&id) {
                        p.pos = pos;
                        p.heading = heading;
                    }
                }
            }
            ClientMsg::Chat { text } => {
                let text: String = text.trim().chars().take(MAX_CHAT_LEN).collect();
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
                // Seuls les événements déclarés avec `on_net` sont livrés.
                self.scripts.trigger(&format!("net:{name}"), &json!({ "source": id, "data": payload }));
            }
        }
    }

    /// Exécute `/commande args` (source 0 = console).
    fn run_command(&mut self, source: PlayerId, line: &str) -> bool {
        let mut parts = line.split_whitespace();
        let Some(name) = parts.next() else { return false };
        let args: Vec<String> = parts.map(str::to_string).collect();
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
            let removed = w.players.remove(&id);
            if let Some(p) = &removed {
                if kicked {
                    let _ = p.tx.send(ServerMsg::Kicked { reason: reason.to_string() });
                }
                w.broadcast(ServerMsg::PlayerLeft { id });
            }
            removed
        };
        if let Some(p) = removed {
            tracing::info!("{} (#{id}) déconnecté : {reason}", p.name);
            self.scripts.trigger("playerDropped", &json!({ "id": id, "name": p.name, "reason": reason }));
        }
    }

    fn process_pending_drops(&mut self) {
        loop {
            let drops = std::mem::take(&mut self.world().pending_drops);
            if drops.is_empty() {
                break;
            }
            for (id, reason) in drops {
                self.drop_player(id, &reason, true);
            }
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
                let mut extra: Vec<String> =
                    self.scripts.resources().into_iter().flat_map(|r| r.commands).collect();
                extra.sort();
                tracing::info!("console : status, say <texte>, kick <id> [raison], start/stop/restart <resource>, resources, quit");
                if !extra.is_empty() {
                    tracing::info!("commandes des scripts : {}", extra.join(", "));
                }
            }
            "status" => {
                let w = self.world();
                tracing::info!("{} joueur(s) sur {}", w.players.len(), self.config.max_players);
                for p in w.players.values() {
                    tracing::info!("  #{} {} {} ({:.1}, {:.1}, {:.1})", p.id, p.name, p.addr, p.pos.x, p.pos.y, p.pos.z);
                }
            }
            "resources" => {
                let scripts = self.scripts.resources();
                let w = self.world();
                for name in &w.resources {
                    let server = match scripts.iter().find(|r| &r.name == name) {
                        Some(r) if r.faulted => "serveur EN DÉFAUT",
                        Some(_) => "serveur ok",
                        None => "pas de serveur",
                    };
                    let client = if w.client_files.contains_key(name) { "client ok" } else { "pas de client" };
                    tracing::info!("  {name} [{server}, {client}]");
                }
            }
            "say" => self.world().broadcast(ServerMsg::Chat { from: Some("console".into()), text: rest.to_string() }),
            "kick" => {
                let (id, reason) = rest.split_once(' ').unwrap_or((rest, "expulsé par la console"));
                match id.parse::<PlayerId>() {
                    Ok(id) => self.world().pending_drops.push((id, reason.to_string())),
                    Err(_) => tracing::warn!("usage : kick <id> [raison]"),
                }
            }
            "start" => self.start_resource(rest),
            "stop" => {
                if !self.stop_resource(rest) {
                    tracing::warn!("resource `{rest}` non démarrée");
                }
            }
            "restart" | "ensure" => {
                self.stop_resource(rest);
                self.start_resource(rest);
            }
            _ => {
                if !self.run_command(0, line) {
                    tracing::warn!("commande inconnue `{cmd}` (tapez help)");
                }
            }
        }
        true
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

use crate::config::Config;
use leonx_protocol::{ClientResource, PlayerId, ServerMsg, Vec3};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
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
}

impl Player {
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
    pub started: Instant,
    /// Joueurs à déconnecter, traités par la boucle de jeu (les scripts ne
    /// peuvent pas déclencher `playerDropped` pendant leur propre exécution).
    pub pending_drops: Vec<(PlayerId, String)>,
    pub perms: crate::perms::Permissions,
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
            started: Instant::now(),
            pending_drops: Vec::new(),
            perms,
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
        ServerMsg::Resources { http_port: self.config.http_port(), resources }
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

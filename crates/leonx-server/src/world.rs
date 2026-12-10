use crate::config::Config;
use leonx_protocol::{PlayerId, ServerMsg, Vec3};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::mpsc::UnboundedSender;

pub struct Player {
    pub id: PlayerId,
    pub name: String,
    pub addr: SocketAddr,
    pub pos: Vec3,
    pub heading: f32,
    pub tx: UnboundedSender<ServerMsg>,
}

/// État partagé de la partie. Le verrou n'est tenu que brièvement : jamais
/// pendant l'exécution d'un script (les natives le prennent elles-mêmes).
pub struct World {
    pub config: Arc<Config>,
    pub players: BTreeMap<PlayerId, Player>,
    pub resources: Vec<String>,
    pub started: Instant,
    /// Joueurs à déconnecter, traités par la boucle de jeu (les scripts ne
    /// peuvent pas déclencher `playerDropped` pendant leur propre exécution).
    pub pending_drops: Vec<(PlayerId, String)>,
    next_id: PlayerId,
}

impl World {
    pub fn new(config: Arc<Config>) -> Self {
        Self {
            config,
            players: BTreeMap::new(),
            resources: Vec::new(),
            started: Instant::now(),
            pending_drops: Vec::new(),
            next_id: 1,
        }
    }

    pub fn allocate_id(&mut self) -> PlayerId {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    pub fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    pub fn send(&self, id: PlayerId, msg: ServerMsg) {
        if let Some(p) = self.players.get(&id) {
            let _ = p.tx.send(msg);
        }
    }

    pub fn broadcast(&self, msg: ServerMsg) {
        for p in self.players.values() {
            let _ = p.tx.send(msg.clone());
        }
    }
}

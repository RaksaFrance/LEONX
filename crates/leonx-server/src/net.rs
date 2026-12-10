//! Connexions TCP des joueurs et API HTTP.
//!
//! Protections appliquées ici, avant que quoi que ce soit n'atteigne la
//! boucle de jeu :
//! - délai maximal pour le handshake ;
//! - nombre de connexions simultanées par IP ;
//! - taille maximale des messages des clients ;
//! - limite de débit par joueur (messages, événements réseau, chat) ;
//!   un client qui insiste est expulsé ;
//! - file d'envoi bornée par joueur.

use crate::config::{Config, RateLimit};
use crate::ratelimit::TokenBucket;
use crate::world::World;
use axum::extract::{Path, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use leonx_protocol::{
    read_msg, write_msg, ClientMsg, PlayerId, PlayerListEntry, ServerInfo, ServerMsg, MAX_CLIENT_FRAME_LEN,
    PROTOCOL_VERSION,
};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Ce que les tâches réseau transmettent à la boucle de jeu.
pub enum GameEvent {
    Join {
        name: String,
        protocol: u32,
        addr: SocketAddr,
        tx: mpsc::Sender<ServerMsg>,
        reply: oneshot::Sender<Result<PlayerId, String>>,
    },
    Message {
        id: PlayerId,
        msg: ClientMsg,
    },
    /// Le joueur a dépassé les limites : à expulser.
    Abuse {
        id: PlayerId,
        reason: String,
    },
    Left {
        id: PlayerId,
        reason: String,
    },
}

/// Compte les connexions par IP ; la place est rendue quand le garde est détruit.
#[derive(Clone, Default)]
struct IpCounter(Arc<Mutex<HashMap<IpAddr, u32>>>);

struct IpGuard {
    counter: IpCounter,
    ip: IpAddr,
}

impl IpCounter {
    fn acquire(&self, ip: IpAddr, max: u32) -> Option<IpGuard> {
        let mut map = self.0.lock();
        let n = map.entry(ip).or_insert(0);
        if !ip.is_loopback() && *n >= max {
            return None;
        }
        *n += 1;
        Some(IpGuard { counter: self.clone(), ip })
    }
}

impl Drop for IpGuard {
    fn drop(&mut self) {
        let mut map = self.counter.0.lock();
        if let Some(n) = map.get_mut(&self.ip) {
            *n -= 1;
            if *n == 0 {
                map.remove(&self.ip);
            }
        }
    }
}

pub async fn accept_loop(listener: TcpListener, events: mpsc::UnboundedSender<GameEvent>, config: Arc<Config>) {
    let counter = IpCounter::default();
    loop {
        match listener.accept().await {
            Ok((stream, addr)) => {
                let Some(guard) = counter.acquire(addr.ip(), config.max_connections_per_ip) else {
                    tracing::warn!("{addr} refusé : trop de connexions depuis cette IP");
                    continue; // `stream` est fermé ici
                };
                let events = events.clone();
                let config = config.clone();
                tokio::spawn(async move {
                    let _guard = guard;
                    if let Err(e) = handle_connection(stream, addr, events, config).await {
                        tracing::debug!("{addr} : {e}");
                    }
                });
            }
            Err(e) => {
                tracing::warn!("accept : {e}");
                // Évite de boucler à 100 % CPU si le système manque de sockets.
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

/// Limites de débit d'une connexion.
struct Limiter {
    all: TokenBucket,
    events: TokenBucket,
    chat: TokenBucket,
    violations: u32,
    cfg: RateLimit,
}

impl Limiter {
    fn new(cfg: &RateLimit) -> Self {
        Self {
            all: TokenBucket::new(cfg.messages_per_sec, cfg.messages_burst),
            events: TokenBucket::new(cfg.events_per_sec, cfg.events_burst),
            chat: TokenBucket::new(cfg.chat_per_sec, cfg.chat_burst),
            violations: 0,
            cfg: cfg.clone(),
        }
    }

    /// `Ok(true)` : message accepté ; `Ok(false)` : ignoré ;
    /// `Err` : trop d'abus, le joueur doit être expulsé.
    fn check(&mut self, msg: &ClientMsg) -> Result<bool, String> {
        let ok = self.all.take()
            && match msg {
                ClientMsg::ServerEvent { payload, .. } => {
                    payload.len() <= self.cfg.max_event_payload && self.events.take()
                }
                ClientMsg::Chat { .. } => self.chat.take(),
                _ => true,
            };
        if ok {
            return Ok(true);
        }
        self.violations += 1;
        if self.violations >= self.cfg.violations_before_kick {
            Err("flood : trop de messages".into())
        } else {
            Ok(false)
        }
    }
}

async fn handle_connection(
    stream: TcpStream,
    addr: SocketAddr,
    events: mpsc::UnboundedSender<GameEvent>,
    config: Arc<Config>,
) -> anyhow::Result<()> {
    stream.set_nodelay(true)?;
    let (mut rd, mut wr) = stream.into_split();

    let hello = tokio::time::timeout(HANDSHAKE_TIMEOUT, read_msg::<ClientMsg, _>(&mut rd, MAX_CLIENT_FRAME_LEN)).await??;
    let Some(ClientMsg::Hello { protocol, name }) = hello else {
        anyhow::bail!("premier message attendu : hello");
    };

    let (tx, mut out_rx) = mpsc::channel::<ServerMsg>(config.send_queue);
    let (reply_tx, reply_rx) = oneshot::channel();
    events.send(GameEvent::Join { name, protocol, addr, tx, reply: reply_tx })?;
    let id = match reply_rx.await? {
        Ok(id) => id,
        Err(reason) => {
            write_msg(&mut wr, &ServerMsg::Rejected { reason }).await?;
            return Ok(());
        }
    };

    // Écriture : vide la file du joueur jusqu'à sa fermeture ou un kick.
    let writer = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            let kicked = matches!(msg, ServerMsg::Kicked { .. });
            if write_msg(&mut wr, &msg).await.is_err() || kicked {
                break;
            }
        }
    });

    let mut limiter = Limiter::new(&config.rate_limit);
    let reason = loop {
        match read_msg::<ClientMsg, _>(&mut rd, MAX_CLIENT_FRAME_LEN).await {
            Ok(Some(msg)) => match limiter.check(&msg) {
                Ok(true) => {
                    if events.send(GameEvent::Message { id, msg }).is_err() {
                        break "arrêt du serveur".to_string();
                    }
                }
                Ok(false) => {}
                Err(reason) => {
                    let _ = events.send(GameEvent::Abuse { id, reason: reason.clone() });
                    break reason;
                }
            },
            Ok(None) => break "déconnexion".to_string(),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
                ) =>
            {
                break "déconnexion".to_string()
            }
            Err(e) => break format!("erreur réseau : {e}"),
        }
    };
    let _ = events.send(GameEvent::Left { id, reason });
    // Laisse au writer le temps d'envoyer un éventuel `Kicked`.
    let _ = tokio::time::timeout(Duration::from_secs(2), writer).await;
    Ok(())
}

pub fn http_router(world: Arc<Mutex<World>>) -> Router {
    Router::new()
        .route("/info.json", get(info))
        .route("/players.json", get(players))
        .route("/client/{file}", get(client_file))
        .with_state(world)
}

async fn info(State(world): State<Arc<Mutex<World>>>) -> Json<ServerInfo> {
    let w = world.lock();
    Json(ServerInfo {
        name: w.config.name.clone(),
        players: w.players.len() as u32,
        max_players: w.config.max_players,
        resources: w.resources.clone(),
        protocol: PROTOCOL_VERSION,
        version: env!("CARGO_PKG_VERSION").to_string(),
    })
}

async fn players(State(world): State<Arc<Mutex<World>>>) -> Json<Vec<PlayerListEntry>> {
    let w = world.lock();
    Json(w.players.values().map(|p| PlayerListEntry { id: p.id, name: p.name.clone() }).collect())
}

/// Sert un script client : `GET /client/<nom>.wasm`.
async fn client_file(State(world): State<Arc<Mutex<World>>>, Path(file): Path<String>) -> Response {
    let Some(name) = file.strip_suffix(".wasm") else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let bytes = match world.lock().client_files.get(name) {
        Some(f) => f.bytes.clone(),
        None => return StatusCode::NOT_FOUND.into_response(),
    };
    ([(header::CONTENT_TYPE, "application/wasm")], (*bytes).clone()).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flood_leads_to_kick() {
        let cfg = RateLimit { chat_per_sec: 0.0, chat_burst: 2.0, violations_before_kick: 3, ..Default::default() };
        let mut l = Limiter::new(&cfg);
        let chat = ClientMsg::Chat { text: "x".into() };
        assert_eq!(l.check(&chat), Ok(true));
        assert_eq!(l.check(&chat), Ok(true));
        assert_eq!(l.check(&chat), Ok(false));
        assert_eq!(l.check(&chat), Ok(false));
        assert!(l.check(&chat).is_err());
    }

    #[test]
    fn oversized_event_is_refused() {
        let cfg = RateLimit { max_event_payload: 10, ..Default::default() };
        let mut l = Limiter::new(&cfg);
        let big = ClientMsg::ServerEvent { name: "x".into(), payload: "x".repeat(11) };
        assert_eq!(l.check(&big), Ok(false));
        let small = ClientMsg::ServerEvent { name: "x".into(), payload: "1".into() };
        assert_eq!(l.check(&small), Ok(true));
    }

    #[test]
    fn ip_limit_except_loopback() {
        let c = IpCounter::default();
        let ip: IpAddr = "203.0.113.7".parse().unwrap();
        let a = c.acquire(ip, 2).unwrap();
        let _b = c.acquire(ip, 2).unwrap();
        assert!(c.acquire(ip, 2).is_none());
        drop(a);
        assert!(c.acquire(ip, 2).is_some());
        let lo: IpAddr = "127.0.0.1".parse().unwrap();
        let guards: Vec<_> = (0..10).map(|_| c.acquire(lo, 2)).collect();
        assert!(guards.iter().all(Option::is_some));
    }
}

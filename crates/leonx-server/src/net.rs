//! Connexions TCP des joueurs et API HTTP.

use crate::world::World;
use axum::extract::{Path, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use leonx_protocol::{read_msg, write_msg, ClientMsg, PlayerId, PlayerListEntry, ServerInfo, ServerMsg, PROTOCOL_VERSION};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};

/// Ce que les tâches réseau transmettent à la boucle de jeu.
pub enum GameEvent {
    Join {
        name: String,
        protocol: u32,
        addr: SocketAddr,
        tx: mpsc::UnboundedSender<ServerMsg>,
        reply: oneshot::Sender<Result<PlayerId, String>>,
    },
    Message {
        id: PlayerId,
        msg: ClientMsg,
    },
    Left {
        id: PlayerId,
        reason: String,
    },
}

pub async fn accept_loop(listener: TcpListener, events: mpsc::UnboundedSender<GameEvent>) {
    loop {
        match listener.accept().await {
            Ok((stream, addr)) => {
                let events = events.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle_connection(stream, addr, events).await {
                        tracing::debug!("{addr} : {e}");
                    }
                });
            }
            Err(e) => tracing::warn!("accept : {e}"),
        }
    }
}

async fn handle_connection(
    stream: TcpStream,
    addr: SocketAddr,
    events: mpsc::UnboundedSender<GameEvent>,
) -> anyhow::Result<()> {
    stream.set_nodelay(true)?;
    let (mut rd, mut wr) = stream.into_split();

    let hello = tokio::time::timeout(Duration::from_secs(10), read_msg::<ClientMsg, _>(&mut rd)).await??;
    let Some(ClientMsg::Hello { protocol, name }) = hello else {
        anyhow::bail!("premier message attendu : hello");
    };

    let (tx, mut out_rx) = mpsc::unbounded_channel::<ServerMsg>();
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

    let reason = loop {
        match read_msg::<ClientMsg, _>(&mut rd).await {
            Ok(Some(msg)) => {
                if events.send(GameEvent::Message { id, msg }).is_err() {
                    break "arrêt du serveur".to_string();
                }
            }
            Ok(None) => break "déconnexion".to_string(),
            Err(e) if matches!(e.kind(), std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted) => {
                break "déconnexion".to_string()
            }
            Err(e) => break format!("erreur réseau : {e}"),
        }
    };
    let _ = events.send(GameEvent::Left { id, reason });
    writer.abort();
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
    let w = world.lock().expect("état du monde corrompu");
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
    let w = world.lock().expect("état du monde corrompu");
    Json(w.players.values().map(|p| PlayerListEntry { id: p.id, name: p.name.clone() }).collect())
}

/// Sert un script client : `GET /client/<nom>.wasm`.
async fn client_file(State(world): State<Arc<Mutex<World>>>, Path(file): Path<String>) -> Response {
    let Some(name) = file.strip_suffix(".wasm") else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let bytes = {
        let w = world.lock().expect("état du monde corrompu");
        match w.client_files.get(name) {
            Some(f) => f.bytes.clone(),
            None => return StatusCode::NOT_FOUND.into_response(),
        }
    };
    ([(header::CONTENT_TYPE, "application/wasm")], (*bytes).clone()).into_response()
}

//! Connexions des joueurs (QUIC sur UDP, voir `leonx-net`) et API HTTP.
//!
//! Protections appliquées ici, avant que quoi que ce soit n'atteigne la
//! boucle de jeu :
//! - adresse vérifiée avant toute connexion (« retry » QUIC) : impossible de
//!   se faire passer pour une autre IP, ni d'utiliser le serveur pour
//!   amplifier une attaque ;
//! - connexion chiffrée (TLS 1.3) ;
//! - authentification : le joueur prouve son identifiant (`license:…`) en
//!   signant un défi aléatoire lié à la session, et donne le mot de passe du
//!   serveur s'il y en a un ;
//! - délai maximal pour la connexion et le handshake ;
//! - nombre de connexions simultanées par IP ;
//! - taille maximale des messages des clients ; un seul flux par client ;
//! - limite de débit par joueur (messages, datagrammes, événements réseau,
//!   chat) ; un client qui insiste est expulsé ;
//! - file d'envoi bornée par joueur.

use crate::config::{Config, RateLimit};
use crate::ratelimit::TokenBucket;
use crate::world::World;
use crate::streaming::StreamingConfig;
use axum::body::Body;
use axum::extract::{ConnectInfo, FromRef, Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use futures_util::StreamExt;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use leonx_net::quinn::{Connection, Endpoint, Incoming, VarInt};
use leonx_net::{client_unreliable, decode_datagram, encode_datagram, split_snapshot, SeqFilter};
use leonx_protocol::{
    auth, read_msg, write_msg, ClientMsg, PlayerId, PlayerListEntry, ServerInfo, ServerMsg, MAX_CLIENT_FRAME_LEN,
    MAX_VOICE_FRAME, PROTOCOL_VERSION,
};
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Messages reçus d'un joueur en attente de traitement : au-delà, la lecture
/// s'arrête et le contrôle de flux de QUIC ralentit le client.
const INBOX: usize = 64;

/// Ce que les tâches réseau transmettent à la boucle de jeu.
pub enum GameEvent {
    Join {
        name: String,
        license: String,
        /// Compte LEONX prouvé par ticket (`account:…`).
        account: Option<String>,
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

pub async fn accept_loop(endpoint: Endpoint, events: mpsc::UnboundedSender<GameEvent>, config: Arc<Config>) {
    let counter = IpCounter::default();
    while let Some(incoming) = endpoint.accept().await {
        let addr = incoming.remote_address();
        // Première tentative : le serveur répond par un jeton que le client
        // doit renvoyer, ce qui prouve qu'il reçoit bien à cette adresse.
        if !incoming.remote_address_validated() {
            if let Err(e) = incoming.retry() {
                e.into_incoming().ignore();
            }
            continue;
        }
        let Some(guard) = counter.acquire(addr.ip(), config.max_connections_per_ip) else {
            tracing::warn!("{addr} refusé : trop de connexions depuis cette IP");
            incoming.refuse();
            continue;
        };
        let events = events.clone();
        let config = config.clone();
        tokio::spawn(async move {
            let _guard = guard;
            if let Err(e) = handle_connection(incoming, addr, events, config).await {
                tracing::debug!("{addr} : {e:#}");
            }
        });
    }
}

/// Limites de débit d'une connexion.
struct Limiter {
    all: TokenBucket,
    events: TokenBucket,
    chat: TokenBucket,
    voice: TokenBucket,
    /// Refus récents : +1 par refus, moins `violations_forgiven_per_sec`
    /// par seconde écoulée.
    violations: f64,
    last_violation: Instant,
    cfg: RateLimit,
}

impl Limiter {
    fn new(cfg: &RateLimit) -> Self {
        Self {
            all: TokenBucket::new(cfg.messages_per_sec, cfg.messages_burst),
            events: TokenBucket::new(cfg.events_per_sec, cfg.events_burst),
            chat: TokenBucket::new(cfg.chat_per_sec, cfg.chat_burst),
            voice: TokenBucket::new(cfg.voice_per_sec, cfg.voice_burst),
            violations: 0.0,
            last_violation: Instant::now(),
            cfg: cfg.clone(),
        }
    }

    /// `Ok(true)` : message accepté ; `Ok(false)` : ignoré ;
    /// `Err` : trop d'abus, le joueur doit être expulsé.
    fn check(&mut self, msg: &ClientMsg) -> Result<bool, String> {
        self.check_at(msg, Instant::now())
    }

    fn check_at(&mut self, msg: &ClientMsg, now: Instant) -> Result<bool, String> {
        // Voix : budget à part (50 trames/s en parlant, plus que tout le
        // reste réuni) ; une trame vide ou trop grosse est un abus.
        if let ClientMsg::Voice { data, .. } = msg {
            if !data.is_empty() && data.len() <= MAX_VOICE_FRAME && self.voice.take_at(now) {
                return Ok(true);
            }
            return self.violation_at(now).map(|_| false);
        }
        let ok = self.all.take_at(now)
            && match msg {
                ClientMsg::ServerEvent { payload, .. } => {
                    payload.len() <= self.cfg.max_event_payload && self.events.take_at(now)
                }
                ClientMsg::Chat { .. } => self.chat.take_at(now),
                _ => true,
            };
        if ok {
            return Ok(true);
        }
        self.violation_at(now).map(|_| false)
    }

    /// Compte un abus (message refusé, datagramme invalide…).
    fn violation(&mut self) -> Result<(), String> {
        self.violation_at(Instant::now())
    }

    fn violation_at(&mut self, now: Instant) -> Result<(), String> {
        let elapsed = now.saturating_duration_since(self.last_violation).as_secs_f64();
        self.last_violation = now;
        self.violations = (self.violations - elapsed * self.cfg.violations_forgiven_per_sec.max(0.0)).max(0.0) + 1.0;
        if self.violations >= self.cfg.violations_before_kick as f64 {
            Err("flood : trop de messages".into())
        } else {
            Ok(())
        }
    }

    /// Plus de la moitié du chemin vers l'expulsion.
    fn near_kick(&self) -> bool {
        self.violations * 2.0 >= self.cfg.violations_before_kick as f64
    }
}

#[derive(Debug, PartialEq)]
struct Refusal {
    reason: String,
    slow_down: bool,
}

impl Refusal {
    fn new(reason: impl Into<String>) -> Self {
        Self { reason: reason.into(), slow_down: false }
    }
}

/// Compare deux secrets sans que le temps de réponse dépende du nombre de
/// caractères corrects.
fn same_secret(a: &str, b: &str) -> bool {
    Sha256::digest(a.as_bytes()) == Sha256::digest(b.as_bytes())
}

/// Un joueur authentifié.
#[derive(Debug, PartialEq)]
struct Authed {
    /// Pseudo (le nom du compte, s'il en a un).
    name: String,
    license: String,
    account: Option<String>,
}

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// `Hello` → `Challenge` → `Auth`. Renvoie le joueur prouvé.
/// `binding` : valeur de la session chiffrée, que le client doit avoir signée.
async fn handshake<R, W>(
    rd: &mut R,
    wr: &mut W,
    password: &str,
    accounts: &crate::config::AccountsConfig,
    binding: &[u8],
) -> anyhow::Result<Result<Authed, Refusal>>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let Some(ClientMsg::Hello { protocol, name }) = read_msg::<ClientMsg, _>(rd, MAX_CLIENT_FRAME_LEN).await? else {
        anyhow::bail!("premier message attendu : hello");
    };
    if protocol != PROTOCOL_VERSION {
        return Ok(Err(Refusal::new(format!(
            "version du protocole incompatible (serveur {PROTOCOL_VERSION}, client {protocol}) : mettez LEONX à jour"
        ))));
    }

    let nonce: [u8; 32] = auth::random_bytes();
    let password_required = !password.is_empty();
    write_msg(wr, &ServerMsg::Challenge { nonce, password: password_required }).await?;

    let Some(ClientMsg::Auth { public_key, signature, password: given, ticket }) =
        read_msg::<ClientMsg, _>(rd, MAX_CLIENT_FRAME_LEN).await?
    else {
        anyhow::bail!("réponse au défi attendue");
    };
    let license = match auth::verify(&public_key, &nonce, binding, &signature) {
        Ok(l) => l,
        Err(e) => return Ok(Err(Refusal::new(format!("authentification refusée : {e}")))),
    };
    if password_required && !same_secret(given.as_deref().unwrap_or(""), password) {
        return Ok(Err(Refusal { reason: "mot de passe incorrect".into(), slow_down: true }));
    }
    // Compte LEONX : le ticket doit être signé par le service, pour la clé
    // qui vient de signer le défi.
    let account = match (accounts.key(), ticket) {
        (Some(key), Some(st)) => match leonx_protocol::account::verify_ticket(&st, &key, &public_key, unix_now()) {
            Ok(t) => Some(t),
            Err(e) => return Ok(Err(Refusal::new(format!("compte LEONX refusé : {e}")))),
        },
        _ => None,
    };
    if accounts.required && account.is_none() {
        let url = if accounts.url.is_empty() { String::new() } else { format!(" (service : {})", accounts.url) };
        return Ok(Err(Refusal::new(format!("ce serveur demande un compte LEONX{url}"))));
    }
    Ok(Ok(match account {
        Some(t) => Authed { name: t.name, license, account: Some(t.account) },
        None => Authed { name, license, account: None },
    }))
}

/// Ce que les tâches de lecture remettent à la boucle de la connexion.
enum Input {
    Msg(ClientMsg),
    /// Datagramme illisible ou d'un type qui doit passer par le flux fiable.
    BadDatagram,
    Closed(String),
}

/// Envoie les derniers messages (`Rejected`, `Kicked`) puis ferme proprement.
async fn finish(conn: &Connection, wr: &mut leonx_net::quinn::SendStream) {
    let _ = wr.finish();
    let _ = tokio::time::timeout(Duration::from_secs(2), wr.stopped()).await;
    conn.close(VarInt::from_u32(0), b"");
}

async fn handle_connection(
    incoming: Incoming,
    addr: SocketAddr,
    events: mpsc::UnboundedSender<GameEvent>,
    config: Arc<Config>,
) -> anyhow::Result<()> {
    let conn = match tokio::time::timeout(HANDSHAKE_TIMEOUT, incoming).await {
        Err(_) => anyhow::bail!("délai de connexion dépassé"),
        Ok(conn) => conn?,
    };
    let binding = leonx_net::channel_binding(&conn)?;
    let (mut wr, mut rd) = match tokio::time::timeout(HANDSHAKE_TIMEOUT, conn.accept_bi()).await {
        Err(_) => anyhow::bail!("délai de connexion dépassé"),
        Ok(streams) => streams?,
    };

    let auth = tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake(&mut rd, &mut wr, &config.password, &config.accounts, &binding)).await;
    let Authed { name, license, account } = match auth {
        Err(_) => anyhow::bail!("délai de connexion dépassé"),
        Ok(Err(e)) => return Err(e),
        Ok(Ok(Ok(v))) => v,
        Ok(Ok(Err(Refusal { reason, slow_down }))) => {
            tracing::info!("{addr} refusé : {reason}");
            if slow_down {
                // Ralentit les essais de mots de passe.
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            write_msg(&mut wr, &ServerMsg::Rejected { reason }).await?;
            finish(&conn, &mut wr).await;
            return Ok(());
        }
    };

    let (tx, mut out_rx) = mpsc::channel::<ServerMsg>(config.send_queue);
    // Pour prévenir le joueur d'un message de chat jeté (anti-spam).
    let notice_tx = tx.clone();
    let (reply_tx, reply_rx) = oneshot::channel();
    events.send(GameEvent::Join { name, license, account, addr, tx, reply: reply_tx })?;
    let id = match reply_rx.await? {
        Ok(id) => id,
        Err(reason) => {
            write_msg(&mut wr, &ServerMsg::Rejected { reason }).await?;
            finish(&conn, &mut wr).await;
            return Ok(());
        }
    };

    // Écriture : snapshots en datagrammes, le reste sur le flux fiable.
    let out_conn = conn.clone();
    let writer = tokio::spawn(async move {
        let mut seq = 0u64;
        while let Some(msg) = out_rx.recv().await {
            match msg {
                ServerMsg::Snapshot { tick, players, entities } => match out_conn.max_datagram_size() {
                    Some(max) => {
                        for part in split_snapshot(tick, players, entities, max) {
                            seq += 1;
                            // Erreur (file pleine…) : sans gravité, le tick suivant remplace.
                            let _ = out_conn.send_datagram(encode_datagram(seq, &part));
                        }
                    }
                    // Le client refuse les datagrammes : flux fiable.
                    None => {
                        if write_msg(&mut wr, &ServerMsg::Snapshot { tick, players, entities }).await.is_err() {
                            break;
                        }
                    }
                },
                // Voix : datagramme seulement. Une trame perdue est moins
                // gênante qu'une trame en retard (le flux fiable attendrait).
                msg @ ServerMsg::Voice { .. } => {
                    if out_conn.max_datagram_size().is_some() {
                        seq += 1;
                        let _ = out_conn.send_datagram(encode_datagram(seq, &msg));
                    }
                }
                msg => {
                    let kicked = matches!(msg, ServerMsg::Kicked { .. });
                    if write_msg(&mut wr, &msg).await.is_err() || kicked {
                        break;
                    }
                }
            }
        }
        // Joueur expulsé ou retiré par la boucle de jeu.
        finish(&out_conn, &mut wr).await;
    });

    // Lecture : le flux et les datagrammes arrivent dans une seule file bornée.
    let (in_tx, mut inbox) = mpsc::channel::<Input>(INBOX);
    let stream_tx = in_tx.clone();
    let stream_conn = conn.clone();
    let stream_reader = tokio::spawn(async move {
        loop {
            let input = match read_msg::<ClientMsg, _>(&mut rd, MAX_CLIENT_FRAME_LEN).await {
                Ok(Some(msg)) => Input::Msg(msg),
                Ok(None) => Input::Closed("déconnexion".into()),
                Err(e) => Input::Closed(match stream_conn.close_reason() {
                    Some(reason) => leonx_net::describe(&reason),
                    None => format!("erreur réseau : {e}"),
                }),
            };
            let closed = matches!(input, Input::Closed(_));
            if stream_tx.send(input).await.is_err() || closed {
                break;
            }
        }
    });
    let dgram_conn = conn.clone();
    let dgram_reader = tokio::spawn(async move {
        let mut order = SeqFilter::default();
        loop {
            let bytes = match dgram_conn.read_datagram().await {
                Ok(b) => b,
                Err(e) => {
                    let _ = in_tx.send(Input::Closed(leonx_net::describe(&e))).await;
                    break;
                }
            };
            let input = match decode_datagram::<ClientMsg>(&bytes) {
                Some((seq, msg)) if client_unreliable(&msg) => {
                    if !order.accept(seq) {
                        continue; // arrivé en retard : une position plus récente est déjà là
                    }
                    Input::Msg(msg)
                }
                _ => Input::BadDatagram,
            };
            // File pleine : on jette (une position perdue est remplacée par la suivante).
            match in_tx.try_send(input) {
                Err(mpsc::error::TrySendError::Closed(_)) => break,
                _ => {}
            }
        }
    });

    let mut limiter = Limiter::new(&config.rate_limit);
    let mut last_notice: Option<Instant> = None;
    let mut repeats = crate::ratelimit::RepeatFilter::new(
        config.rate_limit.chat_repeat_max,
        Duration::from_secs(config.rate_limit.chat_repeat_window_secs.max(1)),
    );
    let reason = loop {
        let msg = match inbox.recv().await {
            Some(Input::Msg(msg)) => msg,
            Some(Input::BadDatagram) => match limiter.violation() {
                Ok(()) => continue,
                Err(reason) => {
                    let _ = events.send(GameEvent::Abuse { id, reason: reason.clone() });
                    break reason;
                }
            },
            Some(Input::Closed(reason)) => break reason,
            None => break "déconnexion".to_string(),
        };
        match limiter.check(&msg) {
            Ok(true) if matches!(&msg, ClientMsg::Chat { text } if !repeats.allow(text, Instant::now())) => {
                // Spam lent : refusé sans compter comme flood.
                if notice_due(&mut last_notice, Instant::now()) {
                    let secs = config.rate_limit.chat_repeat_window_secs.max(1);
                    let when = if secs == 60 { "cette dernière minute".to_string() } else { format!("ces {secs} dernières secondes") };
                    let text = format!("Message non envoyé : vous l'avez déjà envoyé {} fois {when}.", config.rate_limit.chat_repeat_max);
                    let _ = notice_tx.try_send(ServerMsg::Chat { from: None, text });
                }
            }
            Ok(true) => {
                if events.send(GameEvent::Message { id, msg }).is_err() {
                    break "arrêt du serveur".to_string();
                }
            }
            Ok(false) => {
                // Un message de chat jeté : l'auteur le sait (un avis par seconde au plus).
                if matches!(msg, ClientMsg::Chat { .. }) && notice_due(&mut last_notice, Instant::now()) {
                    let mut text = format!(
                        "Message non envoyé : vous écrivez trop vite ({} par seconde au plus).",
                        config.rate_limit.chat_per_sec
                    );
                    if limiter.near_kick() {
                        text.push_str(" Ralentissez, sinon vous serez expulsé pour flood.");
                    }
                    let _ = notice_tx.try_send(ServerMsg::Chat { from: None, text });
                }
            }
            Err(reason) => {
                let _ = events.send(GameEvent::Abuse { id, reason: reason.clone() });
                break reason;
            }
        }
    };
    // Sans cet envoyeur, le writer s'arrête dès que le monde oublie le joueur.
    drop(notice_tx);
    let _ = events.send(GameEvent::Left { id, reason });
    stream_reader.abort();
    dgram_reader.abort();
    // Laisse au writer le temps d'envoyer un éventuel `Kicked`.
    let _ = tokio::time::timeout(Duration::from_secs(3), writer).await;
    conn.close(VarInt::from_u32(0), b"");
    Ok(())
}

/// Un avis au plus par seconde.
fn notice_due(last: &mut Option<Instant>, now: Instant) -> bool {
    if last.is_some_and(|t| now.saturating_duration_since(t) < Duration::from_secs(1)) {
        return false;
    }
    *last = Some(now);
    true
}

/// État partagé des requêtes HTTP.
#[derive(Clone)]
pub struct HttpState {
    world: Arc<Mutex<World>>,
    /// Téléchargements d'assets en cours, pour tout le serveur.
    downloads: Arc<tokio::sync::Semaphore>,
    /// Téléchargements d'assets en cours, par IP.
    per_ip: IpCounter,
    per_ip_max: u32,
}

impl FromRef<HttpState> for Arc<Mutex<World>> {
    fn from_ref(state: &HttpState) -> Self {
        state.world.clone()
    }
}

pub fn http_router(world: Arc<Mutex<World>>, streaming: &StreamingConfig) -> Router {
    let state = HttpState {
        world,
        downloads: Arc::new(tokio::sync::Semaphore::new(streaming.max_downloads.max(1))),
        per_ip: IpCounter::default(),
        per_ip_max: streaming.max_downloads_per_ip.max(1),
    };
    Router::new()
        .route("/info.json", get(info))
        .route("/players.json", get(players))
        .route("/client/{file}", get(client_file))
        .route("/assets/{hash}", get(asset))
        .with_state(state)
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
        password: !w.config.password.is_empty(),
        fingerprint: w.config.fingerprint.clone(),
        accounts_url: if w.config.accounts.key().is_some() { w.config.accounts.url.clone() } else { String::new() },
        accounts_required: w.config.accounts.required,
    })
}

async fn players(State(world): State<Arc<Mutex<World>>>) -> Json<Vec<PlayerListEntry>> {
    let w = world.lock();
    Json(w.players.values().map(|p| PlayerListEntry { id: p.id, name: p.name.clone(), verified: p.account.is_some() }).collect())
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

/// Partie demandée par l'en-tête `Range` : `(début, fin exclue, partiel)`.
/// Seule la forme `bytes=N-` ou `bytes=N-M` est gérée (reprise d'un
/// téléchargement) ; les autres formes donnent le fichier entier.
fn parse_range(header: Option<&str>, size: u64) -> Result<(u64, u64, bool), ()> {
    let full = Ok((0, size, false));
    let Some(spec) = header.and_then(|h| h.trim().strip_prefix("bytes=")) else {
        return full;
    };
    if spec.contains(',') {
        return full;
    }
    let Some((start, end)) = spec.split_once('-') else {
        return full;
    };
    let Ok(start) = start.trim().parse::<u64>() else {
        return full; // `bytes=-500` (fin du fichier) : non géré
    };
    let end = match end.trim() {
        "" => size,
        e => e.parse::<u64>().map_err(|_| ())?.saturating_add(1).min(size),
    };
    if start >= size || end <= start {
        return Err(());
    }
    Ok((start, end, true))
}

/// Sert un fichier streamé : `GET /assets/<empreinte>`, avec reprise
/// (`Range`). Le fichier est lu sur le disque au fil de l'envoi, jamais
/// chargé en entier en mémoire.
async fn asset(
    State(st): State<HttpState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Path(hash): Path<String>,
    headers: HeaderMap,
) -> Response {
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some((path, size)) = st.world.lock().assets.find(&hash).map(|f| (f.path.clone(), f.size)) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    let Ok((start, end, partial)) = parse_range(range, size) else {
        return (StatusCode::RANGE_NOT_SATISFIABLE, [(header::CONTENT_RANGE, format!("bytes */{size}"))])
            .into_response();
    };
    // Trop de téléchargements : le client réessaie un peu plus tard.
    let Some(ip_slot) = st.per_ip.acquire(addr.ip(), st.per_ip_max) else {
        return (StatusCode::TOO_MANY_REQUESTS, [(header::RETRY_AFTER, "1")]).into_response();
    };
    let Ok(slot) = st.downloads.clone().try_acquire_owned() else {
        return (StatusCode::SERVICE_UNAVAILABLE, [(header::RETRY_AFTER, "1")]).into_response();
    };
    let Ok(mut file) = tokio::fs::File::open(&path).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // Fichier modifié depuis sa vérification : on ne sert pas autre chose
    // que ce qui a été annoncé (`restart` de la resource pour le republier).
    if file.metadata().await.map(|m| m.len()).ok() != Some(size) {
        tracing::warn!("{} a changé sur le disque : redémarrez sa resource", path.display());
        return StatusCode::CONFLICT.into_response();
    }
    if start > 0 && file.seek(std::io::SeekFrom::Start(start)).await.is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    // Les places sont rendues quand l'envoi se termine (ou est interrompu).
    let stream = ReaderStream::with_capacity(file.take(end - start), 64 * 1024).map(move |chunk| {
        let _held = (&ip_slot, &slot);
        chunk
    });
    let mut resp = Response::new(Body::from_stream(stream));
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/octet-stream"));
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(end - start));
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    // Adressé par empreinte : le contenu d'une URL ne change jamais.
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=31536000, immutable"));
    if partial {
        *resp.status_mut() = StatusCode::PARTIAL_CONTENT;
        if let Ok(v) = HeaderValue::from_str(&format!("bytes {start}-{}/{size}", end - 1)) {
            resp.headers_mut().insert(header::CONTENT_RANGE, v);
        }
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flood_leads_to_kick() {
        let cfg = RateLimit { chat_per_sec: 0.0, chat_burst: 2.0, violations_before_kick: 3, ..Default::default() };
        let mut l = Limiter::new(&cfg);
        let t = Instant::now();
        assert_eq!(l.check_at(&chat(), t), Ok(true));
        assert_eq!(l.check_at(&chat(), t), Ok(true));
        assert_eq!(l.check_at(&chat(), t), Ok(false));
        assert_eq!(l.check_at(&chat(), t), Ok(false));
        assert!(l.check_at(&chat(), t).is_err());
    }

    fn chat() -> ClientMsg {
        ClientMsg::Chat { text: "x".into() }
    }

    /// Un joueur qui colle 10 lignes d'un coup chaque minute (4 refusées à
    /// chaque fois) pendant 3 heures : jamais expulsé. Avant, il l'était au
    /// bout de 25 minutes (100 refus cumulés).
    #[test]
    fn occasional_bursts_are_forgiven() {
        let mut l = Limiter::new(&RateLimit::default());
        let t0 = Instant::now();
        let mut refused = 0;
        for minute in 0..180u64 {
            let t = t0 + Duration::from_secs(60 * (minute + 1));
            for _ in 0..10 {
                match l.check_at(&chat(), t) {
                    Ok(true) => {}
                    Ok(false) => refused += 1,
                    Err(e) => panic!("expulsé à la minute {minute} : {e}"),
                }
            }
        }
        assert_eq!(refused, 180 * 4);
        assert!(!l.near_kick());
        // Sans pardon (ancien comportement) : expulsé.
        let mut old = Limiter::new(&RateLimit { violations_forgiven_per_sec: 0.0, ..Default::default() });
        let kicked = (0..180u64).find(|m| (0..10).any(|_| old.check_at(&chat(), t0 + Duration::from_secs(60 * (m + 1))).is_err()));
        assert_eq!(kicked, Some(24));
    }

    /// Un robot (1000 messages/s) est expulsé en une fraction de seconde ;
    /// 5 messages/s sans arrêt (aucun humain ne tape ça) en moins d'une minute,
    /// après avoir été prévenu.
    #[test]
    fn real_floods_are_still_kicked() {
        let t0 = Instant::now();
        let mut bot = Limiter::new(&RateLimit::default());
        let n = (0..1000u64).position(|i| bot.check_at(&chat(), t0 + Duration::from_millis(i)).is_err());
        assert!(n.is_some_and(|n| n < 200), "{n:?}");

        let mut fast = Limiter::new(&RateLimit::default());
        let mut warned_at = None;
        let mut kicked_at = None;
        for i in 0..600u64 {
            let t = t0 + Duration::from_millis(200 * i);
            if fast.check_at(&chat(), t).is_err() {
                kicked_at = Some(i / 5);
                break;
            }
            if warned_at.is_none() && fast.near_kick() {
                warned_at = Some(i / 5);
            }
        }
        let (w, k) = (warned_at.expect("prévenu"), kicked_at.expect("expulsé"));
        assert!(w < k && (30..=60).contains(&k), "prévenu à {w} s, expulsé à {k} s");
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
    fn voice_has_its_own_budget() {
        let cfg = RateLimit {
            messages_per_sec: 0.0,
            messages_burst: 1.0,
            voice_per_sec: 0.0,
            voice_burst: 3.0,
            ..Default::default()
        };
        let mut l = Limiter::new(&cfg);
        let frame = |n: usize| ClientMsg::Voice { seq: 1, target: leonx_protocol::VoiceTarget::Proximity, data: vec![0; n] };
        // La voix ne consomme pas le budget général…
        for _ in 0..3 {
            assert_eq!(l.check(&frame(80)), Ok(true));
        }
        assert_eq!(l.check(&ClientMsg::Ping { t: 0 }), Ok(true));
        // …et a sa propre limite. Trame vide ou trop grosse : refusée.
        assert_eq!(l.check(&frame(80)), Ok(false));
        let mut l = Limiter::new(&RateLimit::default());
        assert_eq!(l.check(&frame(0)), Ok(false));
        assert_eq!(l.check(&frame(MAX_VOICE_FRAME + 1)), Ok(false));
        assert_eq!(l.check(&frame(MAX_VOICE_FRAME)), Ok(true));
    }

    #[test]
    fn range_requests() {
        assert_eq!(parse_range(None, 100), Ok((0, 100, false)));
        assert_eq!(parse_range(Some("bytes=40-"), 100), Ok((40, 100, true)));
        assert_eq!(parse_range(Some("bytes=0-9"), 100), Ok((0, 10, true)));
        assert_eq!(parse_range(Some("bytes=90-500"), 100), Ok((90, 100, true)));
        assert_eq!(parse_range(Some("bytes=-20"), 100), Ok((0, 100, false)));
        assert_eq!(parse_range(Some("bytes=0-1,5-6"), 100), Ok((0, 100, false)));
        assert!(parse_range(Some("bytes=100-"), 100).is_err());
        assert!(parse_range(Some("bytes=50-10"), 100).is_err());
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

#[cfg(test)]
mod handshake_tests {
    use super::*;
    use leonx_protocol::auth::Identity;
    use leonx_protocol::MAX_FRAME_LEN;

    /// Valeur de session simulée (en vrai : tirée de la session QUIC).
    const BINDING: [u8; 32] = [7; 32];

    /// Joue le rôle du client et renvoie le résultat de la poignée de main.
    async fn run(
        password: &str,
        protocol: u32,
        answer: impl FnOnce([u8; 32]) -> ClientMsg,
    ) -> Result<Authed, Refusal> {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (mut srd, mut swr) = tokio::io::split(server);
        let (mut crd, mut cwr) = tokio::io::split(client);
        let pw = password.to_string();
        let accounts = ACCOUNTS.with(|a| a.borrow().clone());
        let srv = tokio::spawn(async move { handshake(&mut srd, &mut swr, &pw, &accounts, &BINDING).await.unwrap() });

        write_msg(&mut cwr, &ClientMsg::Hello { protocol, name: "Alice".into() }).await.unwrap();
        if protocol == PROTOCOL_VERSION {
            let Some(ServerMsg::Challenge { nonce, password: required }) =
                read_msg::<ServerMsg, _>(&mut crd, MAX_FRAME_LEN).await.unwrap()
            else {
                panic!("défi attendu")
            };
            assert_eq!(required, !password.is_empty());
            write_msg(&mut cwr, &answer(nonce)).await.unwrap();
        }
        srv.await.unwrap()
    }

    fn signed<'a>(id: &'a Identity, password: Option<&str>) -> impl FnOnce([u8; 32]) -> ClientMsg + 'a {
        let password = password.map(str::to_string);
        move |nonce| ClientMsg::Auth { public_key: id.public_key(), signature: id.sign_challenge(&nonce, &BINDING), password, ticket: None }
    }

    thread_local! {
        /// Configuration des comptes pour le prochain `run` de ce fil.
        static ACCOUNTS: std::cell::RefCell<crate::config::AccountsConfig> = Default::default();
    }

    fn with_ticket<'a>(id: &'a Identity, ticket: Option<leonx_protocol::account::SignedTicket>) -> impl FnOnce([u8; 32]) -> ClientMsg + 'a {
        move |nonce| ClientMsg::Auth { public_key: id.public_key(), signature: id.sign_challenge(&nonce, &BINDING), password: None, ticket }
    }

    /// Un ticket du service : le nom du compte devient le pseudo ; un ticket
    /// d'un autre service, d'un autre appareil ou expiré est refusé ; sans
    /// ticket, refusé seulement si le serveur exige un compte.
    #[tokio::test(flavor = "current_thread")]
    async fn account_tickets() {
        use leonx_protocol::account::{new_account_id, sign_ticket, Ticket};
        let (service, pc) = (Identity::generate(), Identity::generate());
        let now = unix_now();
        let account = new_account_id();
        let t = |device: &Identity, expires: u64| Ticket { account: account.clone(), name: "Alice_92".into(), device: device.public_key(), issued: now - 10, expires };
        ACCOUNTS.with(|a| *a.borrow_mut() = crate::config::AccountsConfig { public_key: leonx_protocol::account::hex(&service.public_key()), required: false, url: "http://comptes".into() });
        let ok = run("", PROTOCOL_VERSION, with_ticket(&pc, Some(sign_ticket(&service, &t(&pc, now + 3600))))).await.unwrap();
        assert_eq!(ok, Authed { name: "Alice_92".into(), license: pc.license(), account: Some(account.clone()) });
        let fake = run("", PROTOCOL_VERSION, with_ticket(&pc, Some(sign_ticket(&Identity::generate(), &t(&pc, now + 3600))))).await.unwrap_err();
        assert!(fake.reason.contains("compte LEONX refusé"), "{}", fake.reason);
        let other = Identity::generate();
        assert!(run("", PROTOCOL_VERSION, with_ticket(&pc, Some(sign_ticket(&service, &t(&other, now + 3600))))).await.is_err(), "ticket d'un autre PC");
        assert!(run("", PROTOCOL_VERSION, with_ticket(&pc, Some(sign_ticket(&service, &t(&pc, now - 1))))).await.is_err(), "expiré");
        assert_eq!(run("", PROTOCOL_VERSION, with_ticket(&pc, None)).await.unwrap().account, None);
        ACCOUNTS.with(|a| a.borrow_mut().required = true);
        let r = run("", PROTOCOL_VERSION, with_ticket(&pc, None)).await.unwrap_err();
        assert!(r.reason.contains("demande un compte LEONX (service : http://comptes)"), "{}", r.reason);
        ACCOUNTS.with(|a| *a.borrow_mut() = Default::default());
    }

    #[tokio::test]
    async fn valid_signature_gives_license() {
        let id = Identity::generate();
        let got = run("", PROTOCOL_VERSION, signed(&id, None)).await;
        assert_eq!(got.map(|a| (a.name, a.license)), Ok(("Alice".to_string(), id.license())));
    }

    #[tokio::test]
    async fn stolen_public_key_is_refused() {
        let victim = Identity::generate();
        let attacker = Identity::generate();
        let got = run("", PROTOCOL_VERSION, |nonce| ClientMsg::Auth {
            public_key: victim.public_key(),
            signature: attacker.sign_challenge(&nonce, &BINDING),
            password: None,
            ticket: None,
        })
        .await;
        assert!(got.unwrap_err().reason.contains("authentification refusée"));
    }

    #[tokio::test]
    async fn relayed_signature_is_refused() {
        // Un intermédiaire relaie le défi : le joueur signe avec la valeur de
        // SA session (avec l'intermédiaire), pas celle du serveur.
        let id = Identity::generate();
        let got = run("", PROTOCOL_VERSION, |nonce| ClientMsg::Auth {
            public_key: id.public_key(),
            signature: id.sign_challenge(&nonce, &[8; 32]),
            password: None,
            ticket: None,
        })
        .await;
        assert!(got.unwrap_err().reason.contains("authentification refusée"));
    }

    #[tokio::test]
    async fn password_is_checked() {
        let id = Identity::generate();
        let bad = run("secret", PROTOCOL_VERSION, signed(&id, Some("devine"))).await.unwrap_err();
        assert!(bad.slow_down);
        assert!(run("secret", PROTOCOL_VERSION, signed(&id, None)).await.is_err());
        assert!(run("secret", PROTOCOL_VERSION, signed(&id, Some("secret"))).await.is_ok());
    }

    #[tokio::test]
    async fn old_protocol_is_refused_before_challenge() {
        let id = Identity::generate();
        let got = run("", 3, signed(&id, None)).await;
        assert!(got.unwrap_err().reason.contains("version du protocole"));
    }

    #[test]
    fn chat_drop_notices_are_throttled() {
        let t0 = Instant::now();
        let mut last = None;
        assert!(notice_due(&mut last, t0));
        assert!(!notice_due(&mut last, t0 + Duration::from_millis(500)));
        assert!(notice_due(&mut last, t0 + Duration::from_millis(1100)));
    }
}

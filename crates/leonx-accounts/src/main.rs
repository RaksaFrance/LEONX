//! Service de comptes LEONX (`leonx-comptes`).
//!
//! Un compte regroupe les clés des appareils d'un joueur ; il n'a pas de mot
//! de passe. Le service délivre aux appareils liés des tickets signés que
//! les serveurs de jeu vérifient avec sa clé publique (voir
//! `leonx_protocol::account`). Toutes les demandes sont signées par
//! l'appareil : rien de secret ne passe sur le réseau.
//!
//! API (JSON, clés et signatures en hexadécimal, `ts` : heure de la demande
//! en secondes depuis 1970) :
//!
//! | Route | Corps | Réponse |
//! |---|---|---|
//! | `GET /v1/cle` | | `public_key` du service |
//! | `POST /v1/creer` | `name`, `device`, `recovery`, `ts`, `signature` | `account`, `name` |
//! | `POST /v1/ticket` | `device`, `ts`, `signature` | `ticket`, `account`, `name`, `expires` |
//! | `POST /v1/demande` | `device`, `ts`, `signature` | `code` (10 minutes) |
//! | `POST /v1/accepter` | `device`, `code`, `ts`, `signature` | `added` |
//! | `POST /v1/appareils` | `device`, `ts`, `signature` | `account`, `name`, `devices` |
//! | `POST /v1/retirer` | `device`, `target`, `ts`, `signature` | |
//! | `POST /v1/secours` | `name`, `device`, `ts`, `signature`, `recovery_signature` | `account` |

mod store;

use anyhow::Context;
use axum::extract::{ConnectInfo, DefaultBodyLimit, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use leonx_protocol::account::{self, key_from_hex};
use leonx_protocol::auth::Identity;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use store::{Refused, Store};

#[derive(Deserialize, Debug, Clone)]
#[serde(default, deny_unknown_fields)]
struct Config {
    bind: String,
    port: u16,
    database: PathBuf,
    /// Clé du service (créée au premier lancement). La garder : les serveurs
    /// de jeu ont sa clé publique dans leur configuration.
    key: PathBuf,
    /// Durée de vie d'un ticket, en heures.
    ticket_hours: u64,
    /// Appareils par compte, au plus.
    max_devices: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bind: "0.0.0.0".into(),
            port: 30200,
            database: "leonx-comptes.db".into(),
            key: "leonx-comptes.key".into(),
            ticket_hours: 24,
            max_devices: 10,
        }
    }
}

/// Demandes par adresse IP : (par heure, réserve).
fn budget(class: &str) -> (f64, f64) {
    match class {
        "creer" | "secours" => (5.0, 5.0),
        "demande" => (20.0, 10.0),
        _ => (7200.0, 60.0),
    }
}

struct App {
    store: Store,
    buckets: Mutex<HashMap<(IpAddr, &'static str), (f64, Instant)>>,
}

impl App {
    /// Limite de débit par adresse et par sorte de demande.
    fn allow(&self, ip: IpAddr, class: &'static str) -> bool {
        let (per_hour, burst) = budget(class);
        let now = Instant::now();
        let mut b = self.buckets.lock().unwrap();
        if b.len() > 100_000 {
            b.retain(|_, (_, t)| now.duration_since(*t).as_secs() < 3600);
        }
        let (tokens, last) = b.entry((ip, class)).or_insert((burst, now));
        *tokens = (*tokens + now.duration_since(*last).as_secs_f64() * per_hour / 3600.0).min(burst);
        *last = now;
        if *tokens < 1.0 {
            return false;
        }
        *tokens -= 1.0;
        true
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

struct Error(Refused);

impl From<Refused> for Error {
    fn from(r: Refused) -> Self {
        Error(r)
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.0.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        (status, Json(json!({ "error": self.0.message }))).into_response()
    }
}

fn bad(message: &str) -> Error {
    Error(Refused { status: 400, message: message.into() })
}

fn key(s: &str) -> Result<[u8; 32], Error> {
    key_from_hex(s).ok_or_else(|| bad("clé invalide (64 caractères hexadécimaux)"))
}

fn sig(s: &str) -> Result<Vec<u8>, Error> {
    account::from_hex(s).filter(|b| b.len() == 64).ok_or_else(|| bad("signature invalide"))
}

type Ctx = (State<Arc<App>>, ConnectInfo<SocketAddr>);

fn gate(app: &App, addr: SocketAddr, class: &'static str) -> Result<(), Error> {
    if app.allow(addr.ip(), class) {
        Ok(())
    } else {
        Err(Error(Refused { status: 429, message: "trop de demandes, réessayez plus tard".into() }))
    }
}

#[derive(Deserialize)]
struct Signed {
    device: String,
    ts: u64,
    signature: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    recovery: String,
    #[serde(default)]
    code: String,
    #[serde(default)]
    target: String,
    #[serde(default)]
    recovery_signature: String,
}

async fn public_key(State(app): State<Arc<App>>) -> Json<Value> {
    Json(json!({ "public_key": account::hex(&app.store.public_key()) }))
}

async fn create((State(app), ConnectInfo(addr)): Ctx, Json(r): Json<Signed>) -> Result<Json<Value>, Error> {
    gate(&app, addr, "creer")?;
    let (id, name) = app.store.create(&r.name, &key(&r.device)?, &key(&r.recovery)?, r.ts, &sig(&r.signature)?, now())?;
    Ok(Json(json!({ "account": id, "name": name })))
}

async fn ticket((State(app), ConnectInfo(addr)): Ctx, Json(r): Json<Signed>) -> Result<Json<Value>, Error> {
    gate(&app, addr, "ticket")?;
    let (st, t) = app.store.ticket(&key(&r.device)?, r.ts, &sig(&r.signature)?, now())?;
    Ok(Json(json!({ "ticket": account::ticket_to_hex(&st), "account": t.account, "name": t.name, "expires": t.expires })))
}

async fn request((State(app), ConnectInfo(addr)): Ctx, Json(r): Json<Signed>) -> Result<Json<Value>, Error> {
    gate(&app, addr, "demande")?;
    let code = app.store.request(&key(&r.device)?, r.ts, &sig(&r.signature)?, now())?;
    Ok(Json(json!({ "code": format!("{}-{}", &code[..4], &code[4..]), "expires_in": store::CODE_SECS })))
}

async fn accept((State(app), ConnectInfo(addr)): Ctx, Json(r): Json<Signed>) -> Result<Json<Value>, Error> {
    gate(&app, addr, "accepter")?;
    let added = app.store.accept(&key(&r.device)?, &r.code, r.ts, &sig(&r.signature)?, now())?;
    Ok(Json(json!({ "added": added })))
}

async fn devices((State(app), ConnectInfo(addr)): Ctx, Json(r): Json<Signed>) -> Result<Json<Value>, Error> {
    gate(&app, addr, "appareils")?;
    let device = key(&r.device)?;
    let (id, name, list) = app.store.devices(&device, r.ts, &sig(&r.signature)?, now())?;
    Ok(Json(json!({ "account": id, "name": name, "current": account::device_id(&device), "devices": list })))
}

async fn remove((State(app), ConnectInfo(addr)): Ctx, Json(r): Json<Signed>) -> Result<Json<Value>, Error> {
    gate(&app, addr, "retirer")?;
    app.store.remove(&key(&r.device)?, &r.target, r.ts, &sig(&r.signature)?, now())?;
    Ok(Json(json!({ "removed": r.target })))
}

async fn recover((State(app), ConnectInfo(addr)): Ctx, Json(r): Json<Signed>) -> Result<Json<Value>, Error> {
    gate(&app, addr, "secours")?;
    let id = app.store.recover(&r.name, &key(&r.device)?, r.ts, &sig(&r.signature)?, &sig(&r.recovery_signature)?, now())?;
    Ok(Json(json!({ "account": id })))
}

fn router(app: Arc<App>) -> Router {
    Router::new()
        .route("/v1/cle", get(public_key))
        .route("/v1/creer", post(create))
        .route("/v1/ticket", post(ticket))
        .route("/v1/demande", post(request))
        .route("/v1/accepter", post(accept))
        .route("/v1/appareils", post(devices))
        .route("/v1/retirer", post(remove))
        .route("/v1/secours", post(recover))
        .layer(DefaultBodyLimit::max(4096))
        .with_state(app)
}

/// Clé du service : 64 caractères hexadécimaux. Créée si absente ; un
/// fichier abîmé n'est jamais remplacé (les serveurs ont la clé publique).
fn load_key(path: &Path) -> anyhow::Result<Identity> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let secret = key_from_hex(text.trim()).with_context(|| format!("{} est abîmé (restaurez votre sauvegarde)", path.display()))?;
            Ok(Identity::from_secret(secret))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let id = Identity::generate();
            let tmp = path.with_extension("tmp");
            std::fs::write(&tmp, account::hex(&id.secret()) + "\n")?;
            std::fs::rename(&tmp, path)?;
            tracing::info!("clé du service créée : {} (à conserver et sauvegarder)", path.display());
            Ok(id)
        }
        Err(e) => Err(e).with_context(|| format!("lecture de {}", path.display())),
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with_target(false)
        .init();
    let path = std::env::args().nth(1).map(PathBuf::from).unwrap_or_else(|| "comptes.toml".into());
    let config: Config = if path.exists() {
        toml::from_str(&std::fs::read_to_string(&path)?).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?
    } else {
        tracing::warn!("{} introuvable, configuration par défaut", path.display());
        Config::default()
    };
    let key = load_key(&config.key)?;
    let db = rusqlite::Connection::open(&config.database).with_context(|| format!("ouverture de {}", config.database.display()))?;
    let store = Store::open(db, key, config.ticket_hours * 3600, config.max_devices)?;
    tracing::info!("clé publique du service (dans server.toml, [accounts] public_key) : {}", account::hex(&store.public_key()));
    let app = Arc::new(App { store, buckets: Mutex::default() });
    let addr: SocketAddr = format!("{}:{}", config.bind, config.port).parse()?;
    let listener = tokio::net::TcpListener::bind(addr).await.with_context(|| format!("port {addr}"))?;
    tracing::info!("service de comptes LEONX sur http://{addr}");
    let stdin_quit = async {
        // `quit` sur l'entrée standard arrête proprement (tests, console).
        let mut lines = tokio::io::AsyncBufReadExt::lines(tokio::io::BufReader::new(tokio::io::stdin()));
        loop {
            match lines.next_line().await {
                Ok(Some(l)) if l.trim() == "quit" => return,
                Ok(Some(_)) => {}
                // Pas de console (service en arrière-plan) : on tourne.
                _ => std::future::pending::<()>().await,
            }
        }
    };
    axum::serve(listener, router(app).into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(async move {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = stdin_quit => {}
            }
        })
        .await?;
    Ok(())
}

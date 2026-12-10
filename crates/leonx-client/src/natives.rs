//! Natives des scripts client.
//!
//! Elles agissent ici sur un joueur simulé. Le futur client GTA VI fournira
//! les mêmes natives, branchées sur le moteur du jeu.

use leonx_protocol::{ClientMsg, Vec3};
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
    pub pos: Vec3,
    pub heading: f32,
    /// Présent dans la dernière synchronisation (donc à portée).
    pub visible: bool,
}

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

#[derive(Deserialize)]
struct Text {
    text: String,
}

impl Natives for ClientNatives {
    fn call(&mut self, _resource: &str, name: &str, a: Value) -> Result<Value, String> {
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
                .map(|(id, p)| json!({ "id": id, "name": p.name, "pos": p.pos, "heading": p.heading }))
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
            other => Err(format!("native inconnue `{other}`")),
        }
    }
}

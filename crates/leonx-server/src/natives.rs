//! Natives serveur exposées aux scripts.

use crate::world::World;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use leonx_protocol::{PlayerId, ServerMsg, Vec3};
use leonx_script_host::Natives;
use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub struct ServerNatives {
    world: Arc<Mutex<World>>,
}

impl ServerNatives {
    pub fn new(world: Arc<Mutex<World>>) -> Self {
        Self { world }
    }
}

fn args<T: DeserializeOwned>(v: Value) -> Result<T, String> {
    serde_json::from_value(v).map_err(|e| format!("arguments invalides : {e}"))
}

#[derive(Deserialize)]
struct Id {
    id: PlayerId,
}

impl Natives for ServerNatives {
    fn call(&mut self, _resource: &str, name: &str, a: Value) -> Result<Value, String> {
        let mut w = self.world.lock().map_err(|_| "état du monde corrompu".to_string())?;
        let player = |w: &World, id: PlayerId| {
            if w.players.contains_key(&id) { Ok(()) } else { Err(format!("joueur {id} introuvable")) }
        };
        match name {
            "GetPlayers" => Ok(json!(w.players.keys().collect::<Vec<_>>())),
            "GetPlayerName" => {
                let Id { id } = args(a)?;
                player(&w, id)?;
                Ok(json!(w.players[&id].name))
            }
            "GetPlayerPosition" => {
                let Id { id } = args(a)?;
                player(&w, id)?;
                Ok(json!(w.players[&id].pos))
            }
            "SetPlayerPosition" => {
                #[derive(Deserialize)]
                struct A {
                    id: PlayerId,
                    pos: Vec3,
                }
                let A { id, pos } = args(a)?;
                player(&w, id)?;
                if !pos.is_finite() {
                    return Err("position invalide".into());
                }
                let p = w.players.get_mut(&id).expect("vérifié ci-dessus");
                p.pos = pos;
                let _ = p.tx.send(ServerMsg::Teleport { pos });
                Ok(Value::Null)
            }
            "SendChat" => {
                #[derive(Deserialize)]
                struct A {
                    target: Option<PlayerId>,
                    text: String,
                }
                let A { target, text } = args(a)?;
                let msg = ServerMsg::Chat { from: None, text };
                match target {
                    Some(id) => {
                        player(&w, id)?;
                        w.send(id, msg)
                    }
                    None => w.broadcast(msg),
                }
                Ok(Value::Null)
            }
            "TriggerClientEvent" => {
                #[derive(Deserialize)]
                struct A {
                    target: Option<PlayerId>,
                    name: String,
                    payload: Value,
                }
                let A { target, name, payload } = args(a)?;
                let msg = ServerMsg::ClientEvent { name, payload };
                match target {
                    Some(id) => {
                        player(&w, id)?;
                        w.send(id, msg)
                    }
                    None => w.broadcast(msg),
                }
                Ok(Value::Null)
            }
            "DropPlayer" => {
                #[derive(Deserialize)]
                struct A {
                    id: PlayerId,
                    reason: String,
                }
                let A { id, reason } = args(a)?;
                player(&w, id)?;
                w.pending_drops.push((id, reason));
                Ok(Value::Null)
            }
            "GetConvar" => {
                #[derive(Deserialize)]
                struct A {
                    name: String,
                    default: String,
                }
                let A { name, default } = args(a)?;
                Ok(json!(w.config.convars.get(&name).cloned().unwrap_or(default)))
            }
            "GetGameTimer" => Ok(json!(w.now_ms())),
            "GetNumPlayers" => Ok(json!(w.players.len())),
            "GetMaxPlayers" => Ok(json!(w.config.max_players)),
            other => Err(format!("native inconnue `{other}`")),
        }
    }
}

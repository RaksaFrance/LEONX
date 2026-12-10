//! Natives serveur exposées aux scripts.
//!
//! Aucune native ne panique sur une entrée de script : les arguments sont
//! décodés et validés, les erreurs sont renvoyées au script.

use crate::db::Database;
use crate::world::World;
use leonx_protocol::{PlayerId, ServerMsg, Vec3};
use leonx_script_host::Natives;
use parking_lot::Mutex;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

/// Taille maximale d'un événement envoyé à un client par un script.
const MAX_CLIENT_EVENT: usize = 256 * 1024;

#[derive(Clone)]
pub struct ServerNatives {
    world: Arc<Mutex<World>>,
    db: Arc<Mutex<Database>>,
}

impl ServerNatives {
    pub fn new(world: Arc<Mutex<World>>, db: Arc<Mutex<Database>>) -> Self {
        Self { world, db }
    }
}

fn args<T: DeserializeOwned>(v: Value) -> Result<T, String> {
    serde_json::from_value(v).map_err(|e| format!("arguments invalides : {e}"))
}

#[derive(Deserialize)]
struct Id {
    id: PlayerId,
}

#[derive(Deserialize)]
struct Sql {
    sql: String,
    #[serde(default)]
    params: Value,
}

fn require(w: &World, id: PlayerId) -> Result<(), String> {
    if w.players.contains_key(&id) {
        Ok(())
    } else {
        Err(format!("joueur {id} introuvable"))
    }
}

impl Natives for ServerNatives {
    fn call(&mut self, _resource: &str, name: &str, a: Value) -> Result<Value, String> {
        // La base de données a son propre verrou : elle ne bloque pas le monde.
        match name {
            "DbExecute" => {
                let Sql { sql, params } = args(a)?;
                return self.db.lock().execute(&sql, &params);
            }
            "DbQuery" => {
                let Sql { sql, params } = args(a)?;
                return self.db.lock().query(&sql, &params);
            }
            _ => {}
        }

        let mut w = self.world.lock();
        match name {
            "GetPlayers" => Ok(json!(w.players.keys().collect::<Vec<_>>())),
            "GetPlayerName" => {
                let Id { id } = args(a)?;
                require(&w, id)?;
                Ok(json!(w.players[&id].name))
            }
            "GetPlayerPosition" => {
                let Id { id } = args(a)?;
                require(&w, id)?;
                Ok(json!(w.players[&id].pos))
            }
            "SetPlayerPosition" => {
                #[derive(Deserialize)]
                struct A {
                    id: PlayerId,
                    pos: Vec3,
                }
                let A { id, pos } = args(a)?;
                require(&w, id)?;
                if !pos.is_finite() {
                    return Err("position invalide".into());
                }
                let p = w.players.get_mut(&id).expect("vérifié ci-dessus");
                p.pos = pos;
                p.grant_move_grace(Duration::from_secs(2));
                w.send(id, ServerMsg::Teleport { pos });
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
                        require(&w, id)?;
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
                let payload = payload.to_string();
                if payload.len() > MAX_CLIENT_EVENT {
                    return Err(format!(
                        "événement `{name}` trop gros ({} Ko, maximum {} Ko)",
                        payload.len() / 1024,
                        MAX_CLIENT_EVENT / 1024
                    ));
                }
                let msg = ServerMsg::ClientEvent { name, payload };
                match target {
                    Some(id) => {
                        require(&w, id)?;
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
                require(&w, id)?;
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

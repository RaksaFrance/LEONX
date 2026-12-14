//! Natives serveur exposées aux scripts.
//!
//! Aucune native ne panique sur une entrée de script : les arguments sont
//! décodés et validés, les erreurs sont renvoyées au script.

use crate::db::Database;
use crate::world::World;
use crate::entities::{Entity, NewEntity};
use leonx_protocol::ped::TaskJson;
use leonx_protocol::{Bag, EntityId, EntityKind, PlayerId, ServerMsg, Vec3};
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
    fn call(&mut self, resource: &str, name: &str, a: Value) -> Result<Value, String> {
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
            "BanPlayer" => return self.ban_player(resource, a),
            "UnbanPlayer" => {
                #[derive(Deserialize)]
                struct A {
                    license: String,
                }
                let A { license } = args(a)?;
                return crate::access::remove(&self.db.lock(), &license).map(|removed| json!(removed));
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
            "GetPlayerLicense" => {
                let Id { id } = args(a)?;
                require(&w, id)?;
                Ok(json!(w.players[&id].license))
            }
            "GetPlayerAccount" => {
                let Id { id } = args(a)?;
                require(&w, id)?;
                Ok(json!(w.players[&id].account))
            }
            "IsPlayerAceAllowed" => {
                #[derive(Deserialize)]
                struct A {
                    id: PlayerId,
                    ace: String,
                }
                let A { id, ace } = args(a)?;
                require(&w, id)?;
                Ok(json!(w.perms.is_allowed(&w.players[&id].license, &ace)))
            }
            "GetPlayerGroups" => {
                let Id { id } = args(a)?;
                require(&w, id)?;
                Ok(json!(w.perms.groups_of(&w.players[&id].license)))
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
                // Téléporter un joueur le fait descendre de son véhicule.
                w.unseat(id);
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
            // --- Entités -------------------------------------------------
            "CreateEntity" => {
                #[derive(Deserialize)]
                struct A {
                    kind: EntityKind,
                    model: String,
                    pos: Vec3,
                    #[serde(default)]
                    heading: f32,
                    seats: Option<u8>,
                }
                let A { kind, model, pos, heading, seats } = args(a)?;
                let cfg = w.config.entities.clone();
                let n = NewEntity { resource, kind, model: &model, pos, heading, seats };
                Ok(json!(w.entities.create(&cfg, n)?))
            }
            "DeleteEntity" => {
                let Id { id } = args(a)?;
                Ok(json!(w.delete_entity(id)))
            }
            "GetEntity" => {
                let Id { id } = args(a)?;
                Ok(w.entities.get(id).map(entity_json).unwrap_or(Value::Null))
            }
            "GetEntities" => {
                #[derive(Deserialize)]
                struct A {
                    kind: Option<EntityKind>,
                }
                let A { kind } = args(a)?;
                let list: Vec<Value> =
                    w.entities.iter().filter(|e| kind.is_none_or(|k| e.kind == k)).map(entity_json).collect();
                Ok(json!(list))
            }
            // --- PNJ -----------------------------------------------------
            "SetPedTask" => {
                #[derive(Deserialize)]
                struct A {
                    id: EntityId,
                    task: TaskJson,
                }
                let A { id, task } = args(a)?;
                let pos = w.entities.get(id).ok_or("entité introuvable")?.pos;
                let task = task.into_task(pos, w.config.entities.max_ped_speed)?;
                w.entities.set_task(id, task)?;
                w.ped_changed(id);
                Ok(Value::Null)
            }
            "GiveWeapon" => {
                #[derive(Deserialize)]
                struct A {
                    id: PlayerId,
                    weapon: String,
                    #[serde(default)]
                    ammo: u32,
                    /// La mettre en main.
                    #[serde(default)]
                    equip: bool,
                }
                let A { id, weapon, ammo, equip } = args(a)?;
                require(&w, id)?;
                let def = w.config.combat.weapon(&weapon).ok_or(format!("arme inconnue : {weapon}"))?;
                let max_ammo = w.config.combat.max_ammo;
                let p = w.players.get_mut(&id).expect("vérifié ci-dessus");
                p.loadout.give(&weapon, &def, ammo, max_ammo);
                if equip {
                    p.loadout.select(&weapon);
                }
                w.send_loadout(id);
                Ok(Value::Null)
            }
            "RemoveWeapon" => {
                #[derive(Deserialize)]
                struct A {
                    id: PlayerId,
                    weapon: String,
                }
                let A { id, weapon } = args(a)?;
                require(&w, id)?;
                let had = w.players.get_mut(&id).expect("vérifié ci-dessus").loadout.remove(&weapon);
                w.send_loadout(id);
                Ok(json!(had))
            }
            "RemoveAllWeapons" => {
                let Id { id } = args(a)?;
                require(&w, id)?;
                w.players.get_mut(&id).expect("vérifié ci-dessus").loadout.clear();
                w.send_loadout(id);
                Ok(Value::Null)
            }
            "GetWeapons" => {
                let Id { id } = args(a)?;
                require(&w, id)?;
                let l = &w.players[&id].loadout;
                Ok(json!({ "current": l.current(), "weapons": l.slots().iter().map(|s| json!({
                    "name": s.name, "clip": s.clip, "ammo": s.ammo,
                })).collect::<Vec<_>>() }))
            }
            "GetWeaponInfo" => {
                #[derive(Deserialize)]
                struct A {
                    weapon: String,
                }
                let A { weapon } = args(a)?;
                Ok(w.config.combat.weapon(&weapon).map(|d| json!(d)).unwrap_or(Value::Null))
            }
            "GetWeaponNames" => Ok(json!(w.config.combat.weapon_names())),
            "GetPlayerHealth" => {
                let Id { id } = args(a)?;
                require(&w, id)?;
                let p = &w.players[&id];
                Ok(json!({
                    "health": p.health, "armor": p.armor, "max_health": w.config.combat.player_health,
                    "dead": p.is_dead(),
                }))
            }
            "SetPlayerHealth" => {
                #[derive(Deserialize)]
                struct A {
                    id: PlayerId,
                    health: u16,
                }
                let A { id, health } = args(a)?;
                Ok(json!(w.set_player_health(id, health, None, None, None)?))
            }
            "SetPlayerArmor" => {
                #[derive(Deserialize)]
                struct A {
                    id: PlayerId,
                    armor: u16,
                }
                let A { id, armor } = args(a)?;
                require(&w, id)?;
                let health = w.players[&id].health;
                w.set_player_health(id, health, Some(armor), None, None)?;
                Ok(Value::Null)
            }
            "RevivePlayer" => {
                #[derive(Deserialize)]
                struct A {
                    id: PlayerId,
                    pos: Option<Vec3>,
                }
                let A { id, pos } = args(a)?;
                require(&w, id)?;
                if pos.is_some_and(|p| !p.is_finite()) {
                    return Err("position invalide".into());
                }
                let max = w.config.combat.player_health;
                w.set_player_health(id, max, None, None, None)?;
                if let Some(pos) = pos {
                    let p = w.players.get_mut(&id).expect("vérifié ci-dessus");
                    p.pos = pos;
                    p.grant_move_grace(Duration::from_secs(2));
                    w.send(id, ServerMsg::Teleport { pos });
                }
                Ok(Value::Null)
            }
            "SetVehicleHealth" => {
                #[derive(Deserialize)]
                struct A {
                    id: EntityId,
                    body: Option<u16>,
                    engine: Option<u16>,
                }
                let A { id, body, engine } = args(a)?;
                let v = w.entities.get_mut(id).and_then(|e| e.vehicle.as_mut()).ok_or("véhicule introuvable")?;
                let destroyed = v.set(body, engine);
                w.vehicle_changed(id);
                if destroyed {
                    // Mis à 0 par un script : il explose comme les autres.
                    let pos = w.entities.get(id).map(|e| e.pos).unwrap_or_default();
                    w.vehicle_destroyed(id, None);
                    let (r, d) = (w.config.entities.vehicles.explosion_radius, w.config.entities.vehicles.explosion_damage);
                    w.explode(pos, r, d, None);
                }
                Ok(json!(destroyed))
            }
            "RepairVehicle" => {
                let Id { id } = args(a)?;
                w.entities.get_mut(id).and_then(|e| e.vehicle.as_mut()).ok_or("véhicule introuvable")?.repair();
                w.vehicle_changed(id);
                Ok(Value::Null)
            }
            "SetVehicleInvincible" => {
                #[derive(Deserialize)]
                struct A {
                    id: EntityId,
                    invincible: bool,
                }
                let A { id, invincible } = args(a)?;
                w.entities.get_mut(id).and_then(|e| e.vehicle.as_mut()).ok_or("véhicule introuvable")?.invincible = invincible;
                Ok(Value::Null)
            }
            "AddExplosion" => {
                #[derive(Deserialize)]
                struct A {
                    pos: Vec3,
                    radius: Option<f32>,
                    damage: Option<u16>,
                }
                let A { pos, radius, damage } = args(a)?;
                let cfg = &w.config.entities.vehicles;
                let radius = radius.unwrap_or(cfg.explosion_radius);
                let damage = damage.unwrap_or(cfg.explosion_damage);
                if !pos.is_finite() || !radius.is_finite() || !(0.0..=50.0).contains(&radius) {
                    return Err("explosion invalide (rayon de 0 à 50 m)".into());
                }
                w.explode(pos, radius, damage, None);
                Ok(Value::Null)
            }
            "SetPlayerRadio" => {
                #[derive(Deserialize)]
                struct A {
                    id: PlayerId,
                    channel: Option<u32>,
                }
                let A { id, channel } = args(a)?;
                w.set_radio(id, channel)?;
                Ok(Value::Null)
            }
            "SetPlayerVoiceMuted" => {
                #[derive(Deserialize)]
                struct A {
                    id: PlayerId,
                    muted: bool,
                }
                let A { id, muted } = args(a)?;
                w.set_voice_muted(id, muted)?;
                Ok(Value::Null)
            }
            "GetPlayerVoice" => {
                let Id { id } = args(a)?;
                require(&w, id)?;
                let v = &w.players[&id].voice;
                Ok(json!({
                    "range": w.config.voice.range(v.level), "level": v.level, "radio": v.radio,
                    "call": v.call, "muted": v.muted,
                }))
            }
            "GetRadioMembers" => {
                #[derive(Deserialize)]
                struct A {
                    channel: u32,
                }
                let A { channel } = args(a)?;
                let ids: Vec<PlayerId> =
                    w.players.values().filter(|p| p.voice.radio == Some(channel)).map(|p| p.id).collect();
                Ok(json!(ids))
            }
            "StartCall" => {
                #[derive(Deserialize)]
                struct A {
                    players: Vec<PlayerId>,
                }
                let A { players } = args(a)?;
                Ok(json!(w.start_call(&players)?))
            }
            "EndCall" => {
                #[derive(Deserialize)]
                struct A {
                    call: u32,
                }
                let A { call } = args(a)?;
                Ok(json!(w.end_call(call)))
            }
            "LeaveCall" => {
                let Id { id } = args(a)?;
                require(&w, id)?;
                w.leave_call(id);
                Ok(Value::Null)
            }
            "SetPedHealth" => {
                #[derive(Deserialize)]
                struct A {
                    id: EntityId,
                    health: u16,
                }
                let A { id, health } = args(a)?;
                let died = w.entities.set_health(id, health)?;
                w.ped_changed(id);
                if died {
                    w.pending_events.push(("pedDied".into(), json!({ "ped": id })));
                }
                Ok(json!(died))
            }
            "SetEntityPosition" => {
                #[derive(Deserialize)]
                struct A {
                    id: EntityId,
                    pos: Vec3,
                    heading: Option<f32>,
                }
                let A { id, pos, heading } = args(a)?;
                w.teleport_entity(id, pos, heading)?;
                Ok(Value::Null)
            }
            "SetState" => {
                #[derive(Deserialize)]
                struct A {
                    bag: Bag,
                    key: String,
                    value: Value,
                }
                let A { bag, key, value } = args(a)?;
                let value = (!value.is_null()).then(|| value.to_string());
                w.set_state(bag, &key, value)?;
                Ok(Value::Null)
            }
            "GetState" => {
                #[derive(Deserialize)]
                struct A {
                    bag: Bag,
                    key: String,
                }
                let A { bag, key } = args(a)?;
                Ok(w.get_state(bag, &key)?.and_then(|v| serde_json::from_str(&v).ok()).unwrap_or(Value::Null))
            }
            "SetPedIntoVehicle" => {
                #[derive(Deserialize)]
                struct A {
                    id: PlayerId,
                    vehicle: EntityId,
                    #[serde(default)]
                    seat: u8,
                }
                let A { id, vehicle, seat } = args(a)?;
                require(&w, id)?;
                w.unseat(id);
                w.seat(id, vehicle, seat, false)?;
                Ok(Value::Null)
            }
            "TaskLeaveVehicle" => {
                let Id { id } = args(a)?;
                Ok(json!(w.unseat(id).is_some()))
            }
            "GetVehiclePedIsIn" => {
                let Id { id } = args(a)?;
                require(&w, id)?;
                Ok(match w.entities.seat_of(id) {
                    Some((vehicle, seat)) => json!({ "vehicle": vehicle, "seat": seat }),
                    None => Value::Null,
                })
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

impl ServerNatives {
    /// Bannit un joueur connecté (identifiant + IP) puis l'expulse.
    fn ban_player(&mut self, resource: &str, a: Value) -> Result<Value, String> {
        #[derive(Deserialize)]
        struct A {
            id: PlayerId,
            reason: String,
            duration_secs: Option<u64>,
            #[serde(default)]
            by: String,
        }
        let A { id, reason, duration_secs, by } = args(a)?;
        let (license, account, name, ip) = {
            let w = self.world.lock();
            require(&w, id)?;
            let p = &w.players[&id];
            (p.license.clone(), p.account.clone(), p.name.clone(), p.addr.ip())
        };
        let by = if by.is_empty() { resource.to_string() } else { format!("{by} via {resource}") };
        // Le PC et, s'il en a un, le compte (tous ses PC).
        for key in std::iter::once(&license).chain(account.as_ref()) {
            crate::access::add(
                &self.db.lock(),
                crate::access::NewBan { license: key, name: &name, ip: Some(ip), reason: &reason, by: &by, duration_secs },
            )?;
        }
        tracing::warn!("{name} ({license}) banni par {by} : {reason}");
        let msg = match duration_secs {
            Some(d) => format!("banni pour {} : {reason}", crate::access::format_duration(d)),
            None => format!("banni : {reason}"),
        };
        self.world.lock().pending_drops.push((id, msg));
        Ok(Value::Null)
    }
}

/// Vue d'une entité pour les scripts.
fn entity_json(e: &Entity) -> Value {
    json!({
        "id": e.id,
        "kind": e.kind,
        "model": e.model,
        "pos": e.pos,
        "heading": e.heading,
        "owner": e.owner,
        "seats": e.seats,
        "resource": e.resource,
        "ped": e.ped.as_ref().map(|p| json!({
            "health": p.health,
            "max_health": p.max_health,
            "dead": p.is_dead(),
            "task": TaskJson::from(&p.task),
        })),
        "vehicle": e.vehicle.as_ref().map(|v| json!({
            "body": v.body,
            "engine": v.engine,
            "destroyed": v.destroyed,
            "invincible": v.invincible,
        })),
    })
}

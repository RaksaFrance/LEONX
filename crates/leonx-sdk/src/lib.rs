//! SDK LEONX : écrire des scripts serveur en Rust.
//!
//! ```ignore
//! use leonx_sdk::prelude::*;
//!
//! fn start() {
//!     on("playerJoining", |e: PlayerJoining| {
//!         e.player().send_chat("Bienvenue !");
//!     });
//!     command("heal", |c| c.reply("Soigné."));
//! }
//!
//! leonx_sdk::resource!(start);
//! ```
//!
//! La resource est un crate `cdylib` compilé pour `wasm32-unknown-unknown`
//! (`cargo xtask build-resources`). Les noms d'événements reprennent ceux de
//! FiveM quand ils existent (`playerJoining`, `playerDropped`, `chatMessage`,
//! `onResourceStart`, `onResourceStop`).

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::HashMap;

pub use serde;
pub use serde_json::{self, json, Value};

pub mod prelude {
    pub use crate::events::*;
    pub use crate::{
        call, cancel_event, client, command, command_restricted, convar, db, debug, emit, entities, error, every, export, exports,
        global_state, info, on, on_net, resource_name, server, ui, voice, warn, CommandCtx, Entity, Player, StateBag, Vec3,
    };
    pub use serde::{Deserialize, Serialize};
    pub use serde_json::{json, Value};
}

// ---------------------------------------------------------------------------
// Imports de l'hôte
// ---------------------------------------------------------------------------

#[cfg(target_arch = "wasm32")]
mod ffi {
    #[link(wasm_import_module = "leonx")]
    extern "C" {
        pub fn log(level: u32, ptr: *const u8, len: usize);
        pub fn subscribe(ptr: *const u8, len: usize);
        pub fn register_command(ptr: *const u8, len: usize);
        pub fn restrict_command(ptr: *const u8, len: usize);
        pub fn register_export(ptr: *const u8, len: usize);
        pub fn call_export(
            res_ptr: *const u8,
            res_len: usize,
            name_ptr: *const u8,
            name_len: usize,
            args_ptr: *const u8,
            args_len: usize,
        ) -> u64;
        pub fn emit(name_ptr: *const u8, name_len: usize, payload_ptr: *const u8, payload_len: usize);
        pub fn call(name_ptr: *const u8, name_len: usize, args_ptr: *const u8, args_len: usize) -> u64;
    }
}

/// Hors WebAssembly (tests, `cargo check` sur la machine hôte), les appels
/// sont sans effet : le SDK compile partout.
#[cfg(not(target_arch = "wasm32"))]
mod ffi {
    pub unsafe fn log(_: u32, ptr: *const u8, len: usize) {
        let s = std::str::from_utf8(std::slice::from_raw_parts(ptr, len)).unwrap_or("");
        eprintln!("[leonx-sdk] {s}");
    }
    pub unsafe fn subscribe(_: *const u8, _: usize) {}
    pub unsafe fn register_command(_: *const u8, _: usize) {}
    pub unsafe fn restrict_command(_: *const u8, _: usize) {}
    pub unsafe fn register_export(_: *const u8, _: usize) {}
    pub unsafe fn call_export(_: *const u8, _: usize, _: *const u8, _: usize, _: *const u8, _: usize) -> u64 {
        0
    }
    pub unsafe fn emit(_: *const u8, _: usize, _: *const u8, _: usize) {}
    pub unsafe fn call(_: *const u8, _: usize, _: *const u8, _: usize) -> u64 {
        0
    }
}

// ---------------------------------------------------------------------------
// Runtime (utilisé par la macro `resource!`)
// ---------------------------------------------------------------------------

type Handler = Box<dyn FnMut(Value)>;
type ExportFn = Box<dyn FnMut(Value) -> Result<Value, String>>;

thread_local! {
    static HANDLERS: RefCell<HashMap<String, Vec<Handler>>> = RefCell::new(HashMap::new());
    static EXPORTS: RefCell<HashMap<String, ExportFn>> = RefCell::new(HashMap::new());
}

#[doc(hidden)]
pub mod __rt {
    use super::*;

    pub fn alloc(len: u32) -> u32 {
        let mut buf = Vec::<u8>::with_capacity(len as usize);
        let ptr = buf.as_mut_ptr();
        std::mem::forget(buf);
        ptr as usize as u32
    }

    /// Reprend possession d'un tampon réservé par `alloc`.
    ///
    /// # Safety
    /// `ptr`/`len` doivent venir d'un appel à `alloc(len)` rempli par l'hôte.
    pub unsafe fn take(ptr: u32, len: u32) -> Vec<u8> {
        Vec::from_raw_parts(ptr as usize as *mut u8, len as usize, len as usize)
    }

    /// # Safety
    /// Les deux tampons doivent venir de `alloc`.
    pub unsafe fn dispatch(name_ptr: u32, name_len: u32, payload_ptr: u32, payload_len: u32) {
        let name = String::from_utf8_lossy(&take(name_ptr, name_len)).into_owned();
        let payload: Value = serde_json::from_slice(&take(payload_ptr, payload_len)).unwrap_or(Value::Null);

        // On sort les handlers de la table pendant l'appel : un handler peut
        // ainsi appeler `on()` sans conflit d'emprunt.
        let Some(mut handlers) = HANDLERS.with(|h| h.borrow_mut().remove(&name)) else { return };
        for handler in handlers.iter_mut() {
            handler(payload.clone());
        }
        HANDLERS.with(|h| {
            let mut map = h.borrow_mut();
            let slot = map.entry(name).or_default();
            let added = std::mem::take(slot);
            *slot = handlers;
            slot.extend(added);
        });
    }

    /// Exécute un export et renvoie `(ptr << 32) | len` de la réponse JSON,
    /// que l'hôte libère avec [`free`].
    ///
    /// # Safety
    /// Les deux tampons doivent venir de `alloc`.
    pub unsafe fn call_export(name_ptr: u32, name_len: u32, args_ptr: u32, args_len: u32) -> u64 {
        let name = String::from_utf8_lossy(&take(name_ptr, name_len)).into_owned();
        let args: Value = serde_json::from_slice(&take(args_ptr, args_len)).unwrap_or(Value::Null);
        let result = match EXPORTS.with(|e| e.borrow_mut().remove(&name)) {
            Some(mut f) => {
                let r = f(args);
                EXPORTS.with(|e| {
                    e.borrow_mut().entry(name).or_insert(f);
                });
                r
            }
            None => Err(format!("export `{name}` inconnu")),
        };
        let reply = match result {
            Ok(v) => json!({ "ok": v }),
            Err(e) => json!({ "err": e }),
        };
        let bytes = serde_json::to_vec(&reply).unwrap_or_else(|_| br#"{"err":"serialisation"}"#.to_vec());
        // Boîte de taille exacte : `free` peut reconstruire le Vec (capacité = longueur).
        let boxed = bytes.into_boxed_slice();
        let len = boxed.len() as u64;
        let ptr = Box::into_raw(boxed) as *mut u8 as usize as u64;
        (ptr << 32) | len
    }

    /// # Safety
    /// `ptr`/`len` doivent venir de [`call_export`].
    pub unsafe fn free(ptr: u32, len: u32) {
        drop(take(ptr, len));
    }
}

/// Déclare la fonction de démarrage de la resource et les points d'entrée
/// attendus par l'hôte.
#[macro_export]
macro_rules! resource {
    ($start:path) => {
        #[no_mangle]
        pub extern "C" fn leonx_start() {
            $start()
        }

        #[no_mangle]
        pub extern "C" fn leonx_alloc(len: u32) -> u32 {
            $crate::__rt::alloc(len)
        }

        #[no_mangle]
        pub unsafe extern "C" fn leonx_dispatch(name_ptr: u32, name_len: u32, payload_ptr: u32, payload_len: u32) {
            $crate::__rt::dispatch(name_ptr, name_len, payload_ptr, payload_len)
        }

        #[no_mangle]
        pub unsafe extern "C" fn leonx_call_export(name_ptr: u32, name_len: u32, args_ptr: u32, args_len: u32) -> u64 {
            $crate::__rt::call_export(name_ptr, name_len, args_ptr, args_len)
        }

        #[no_mangle]
        pub unsafe extern "C" fn leonx_free(ptr: u32, len: u32) {
            $crate::__rt::free(ptr, len)
        }
    };
}

// --- Exports entre resources ---------------------------------------------------

/// Déclare un export, appelable par les autres resources
/// (`exports('Nom', fn)` sur FiveM).
///
/// ```ignore
/// export("GetMoney", |id: u32| -> Result<i64, String> { Ok(cash_of(id)) });
/// ```
pub fn export<A, R>(name: &str, mut f: impl FnMut(A) -> Result<R, String> + 'static)
where
    A: DeserializeOwned + 'static,
    R: Serialize + 'static,
{
    unsafe { ffi::register_export(name.as_ptr(), name.len()) };
    let export_name = name.to_string();
    EXPORTS.with(|e| {
        e.borrow_mut().insert(
            name.to_string(),
            Box::new(move |v| {
                let args = serde_json::from_value::<A>(v)
                    .map_err(|err| format!("export `{export_name}` : arguments invalides ({err})"))?;
                let out = f(args)?;
                serde_json::to_value(out).map_err(|err| err.to_string())
            }),
        )
    });
}

/// Appel des exports des autres resources.
pub mod exports {
    use super::*;

    /// Appelle l'export `name` de la resource `resource`
    /// (`exports['resource']:name(args)` sur FiveM).
    ///
    /// Erreur si la resource n'est pas démarrée, n'a pas cet export, plante,
    /// ou si l'appel revient vers une resource déjà en cours d'exécution.
    pub fn call<R: DeserializeOwned>(resource: &str, name: &str, args: impl Serialize) -> Result<R, String> {
        let args = serde_json::to_vec(&args).map_err(|e| e.to_string())?;
        let packed = unsafe {
            ffi::call_export(
                resource.as_ptr(),
                resource.len(),
                name.as_ptr(),
                name.len(),
                args.as_ptr(),
                args.len(),
            )
        };
        if packed == 0 {
            return Err("exports indisponibles hors de l'hôte LEONX".into());
        }
        let bytes = unsafe { __rt::take((packed >> 32) as u32, packed as u32) };
        match serde_json::from_slice::<NativeResult>(&bytes).map_err(|e| e.to_string())? {
            NativeResult::Ok(v) => serde_json::from_value(v).map_err(|e| format!("{resource}.{name} : {e}")),
            NativeResult::Err(e) => Err(format!("{resource}.{name} : {e}")),
        }
    }
}

// --- Base de données (serveur) -------------------------------------------------

/// Base de données SQLite du serveur, partagée entre les resources.
///
/// Les requêtes ont une durée maximale : une requête trop longue est
/// interrompue au lieu de geler le serveur. Utilisez toujours des paramètres
/// (`?1`, `?2`…) plutôt que de concaténer des valeurs dans le SQL.
pub mod db {
    use super::*;

    #[derive(Deserialize, Debug, Clone, Copy)]
    pub struct ExecResult {
        /// Lignes modifiées.
        pub changes: u64,
        pub last_insert_id: i64,
    }

    /// Exécute une requête sans résultat (`CREATE`, `INSERT`, `UPDATE`…).
    pub fn execute(sql: &str, params: impl Serialize) -> Result<ExecResult, String> {
        call("DbExecute", json!({ "sql": sql, "params": serde_json::to_value(params).unwrap_or(Value::Null) }))
    }

    /// Exécute une requête et décode chaque ligne (objet `{colonne: valeur}`).
    pub fn query<T: DeserializeOwned>(sql: &str, params: impl Serialize) -> Result<Vec<T>, String> {
        call("DbQuery", json!({ "sql": sql, "params": serde_json::to_value(params).unwrap_or(Value::Null) }))
    }

    /// Première ligne du résultat, s'il y en a une.
    pub fn query_one<T: DeserializeOwned>(sql: &str, params: impl Serialize) -> Result<Option<T>, String> {
        Ok(query::<T>(sql, params)?.into_iter().next())
    }
}

// ---------------------------------------------------------------------------
// API publique
// ---------------------------------------------------------------------------

fn add_handler(event: &str, handler: Handler) {
    unsafe { ffi::subscribe(event.as_ptr(), event.len()) };
    HANDLERS.with(|h| h.borrow_mut().entry(event.to_string()).or_default().push(handler));
}

/// S'abonne à un événement local (serveur ou autre resource).
/// Équivalent de `AddEventHandler`.
pub fn on<T: DeserializeOwned + 'static>(event: &str, mut f: impl FnMut(T) + 'static) {
    let name = event.to_string();
    add_handler(
        event,
        Box::new(move |v| match serde_json::from_value::<T>(v) {
            Ok(t) => f(t),
            Err(e) => error(&format!("événement `{name}` : données invalides ({e})")),
        }),
    );
}

/// S'abonne à un événement envoyé par un client (`TriggerServerEvent`).
/// Seuls les événements déclarés ainsi sont acceptés depuis le réseau,
/// comme `RegisterNetEvent` dans FiveM.
pub fn on_net<T: DeserializeOwned + 'static>(event: &str, mut f: impl FnMut(Player, T) + 'static) {
    #[derive(Deserialize)]
    struct Net {
        source: u32,
        data: Value,
    }
    let name = event.to_string();
    add_handler(
        &format!("net:{event}"),
        Box::new(move |v| {
            let parsed = serde_json::from_value::<Net>(v)
                .and_then(|n| serde_json::from_value::<T>(n.data).map(|d| (n.source, d)));
            match parsed {
                Ok((source, data)) => f(Player(source), data),
                Err(e) => warn(&format!("événement réseau `{name}` : données invalides ({e})")),
            }
        }),
    );
}

/// Émet un événement local vers toutes les resources (`TriggerEvent`).
pub fn emit(event: &str, payload: impl Serialize) {
    let bytes = serde_json::to_vec(&payload).unwrap_or_else(|_| b"null".to_vec());
    unsafe { ffi::emit(event.as_ptr(), event.len(), bytes.as_ptr(), bytes.len()) };
}

/// Annule l'événement en cours (par exemple un `chatMessage`).
pub fn cancel_event() {
    let _ = call::<Value>("CancelEvent", Value::Null);
}

pub fn resource_name() -> String {
    call("GetCurrentResourceName", Value::Null).unwrap_or_default()
}

/// Lit une variable de configuration (`[convars]` dans `server.toml`).
pub fn convar(name: &str, default: &str) -> String {
    call("GetConvar", json!({ "name": name, "default": default })).unwrap_or_else(|_| default.to_string())
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum NativeResult {
    Ok(Value),
    Err(String),
}

/// Appelle une native de l'hôte. Les wrappers typés (`Player`, `server`)
/// sont plus pratiques ; `call` sert pour les natives sans wrapper.
pub fn call<R: DeserializeOwned>(native: &str, args: impl Serialize) -> Result<R, String> {
    let args = serde_json::to_vec(&args).map_err(|e| e.to_string())?;
    let packed = unsafe { ffi::call(native.as_ptr(), native.len(), args.as_ptr(), args.len()) };
    if packed == 0 {
        return Err("natives indisponibles hors de l'hôte LEONX".into());
    }
    let bytes = unsafe { __rt::take((packed >> 32) as u32, packed as u32) };
    match serde_json::from_slice::<NativeResult>(&bytes).map_err(|e| e.to_string())? {
        NativeResult::Ok(v) => serde_json::from_value(v).map_err(|e| format!("{native} : {e}")),
        NativeResult::Err(e) => Err(format!("{native} : {e}")),
    }
}

// --- Commandes ---------------------------------------------------------------

/// Contexte d'une commande (`/nom args...` dans le chat, ou la console serveur).
#[derive(Deserialize, Debug, Clone)]
pub struct CommandCtx {
    /// Côté serveur : joueur qui a tapé la commande, 0 = console.
    /// Côté client : le joueur local.
    pub source: u32,
    pub args: Vec<String>,
    pub raw: String,
    /// `true` pour une commande exécutée par un script client.
    #[serde(default)]
    pub local: bool,
}

impl CommandCtx {
    /// Le joueur qui a tapé la commande (côté serveur uniquement).
    pub fn player(&self) -> Option<Player> {
        (!self.local && self.source != 0).then_some(Player(self.source))
    }

    /// La source a la permission `ace` (la console a toutes les permissions).
    pub fn is_allowed(&self, ace: &str) -> bool {
        match self.player() {
            Some(p) => p.is_allowed(ace),
            None => !self.local,
        }
    }

    /// Répond dans le chat du joueur, ou dans la console.
    pub fn reply(&self, text: &str) {
        if self.local {
            return client::add_chat(text);
        }
        match self.player() {
            Some(p) => p.send_chat(text),
            None => info(text),
        }
    }
}

/// Déclare une commande (`RegisterCommand`).
pub fn command(name: &str, mut f: impl FnMut(CommandCtx) + 'static) {
    unsafe { ffi::register_command(name.as_ptr(), name.len()) };
    let cmd = name.to_string();
    HANDLERS.with(|h| {
        h.borrow_mut().entry(format!("command:{name}")).or_default().push(Box::new(move |v| {
            match serde_json::from_value::<CommandCtx>(v) {
                Ok(c) => f(c),
                Err(e) => error(&format!("commande `{cmd}` : {e}")),
            }
        }))
    });
}

/// Déclare une commande réservée (`RegisterCommand(nom, f, true)` sur FiveM) :
/// seuls les joueurs ayant la permission `command.<nom>` peuvent l'utiliser,
/// le serveur vérifie avant d'appeler `f`. La console peut toujours.
pub fn command_restricted(name: &str, f: impl FnMut(CommandCtx) + 'static) {
    command(name, f);
    unsafe { ffi::restrict_command(name.as_ptr(), name.len()) };
}

// --- Minuteries ----------------------------------------------------------------

/// Appelle `f` toutes les `interval_ms` millisecondes (au tick serveur près).
pub fn every(interval_ms: u64, mut f: impl FnMut() + 'static) {
    #[derive(Deserialize)]
    struct Tick {
        now_ms: u64,
    }
    let mut next: Option<u64> = None;
    on("tick", move |t: Tick| {
        let due = *next.get_or_insert(t.now_ms + interval_ms);
        if t.now_ms >= due {
            next = Some(t.now_ms + interval_ms);
            f();
        }
    });
}

// --- Logs ----------------------------------------------------------------------

fn log(level: u32, msg: &str) {
    unsafe { ffi::log(level, msg.as_ptr(), msg.len()) };
}
pub fn debug(msg: &str) {
    log(0, msg)
}
pub fn info(msg: &str) {
    log(1, msg)
}
pub fn warn(msg: &str) {
    log(2, msg)
}
pub fn error(msg: &str) {
    log(3, msg)
}

/// `info!("{} joueurs", n)`
#[macro_export]
macro_rules! info {
    ($($t:tt)*) => { $crate::info(&format!($($t)*)) };
}

// --- Types de jeu ------------------------------------------------------------

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Default)]
pub struct Vec3 {
    pub x: f32,
    pub y: f32,
    pub z: f32,
}

impl Vec3 {
    pub const fn new(x: f32, y: f32, z: f32) -> Self {
        Self { x, y, z }
    }
}

impl std::fmt::Display for Vec3 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "({:.1}, {:.1}, {:.1})", self.x, self.y, self.z)
    }
}

/// Un joueur connecté, identifié par son id serveur.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Player(pub u32);

impl Player {
    pub fn id(self) -> u32 {
        self.0
    }

    pub fn name(self) -> String {
        call("GetPlayerName", json!({ "id": self.0 })).unwrap_or_default()
    }

    pub fn position(self) -> Option<Vec3> {
        call("GetPlayerPosition", json!({ "id": self.0 })).ok()
    }

    pub fn set_position(self, pos: Vec3) {
        report(call::<Value>("SetPlayerPosition", json!({ "id": self.0, "pos": pos })));
    }

    pub fn send_chat(self, text: &str) {
        report(call::<Value>("SendChat", json!({ "target": self.0, "text": text })));
    }

    /// Envoie un événement au client de ce joueur (`TriggerClientEvent`).
    pub fn trigger(self, event: &str, payload: impl Serialize) {
        let payload = serde_json::to_value(payload).unwrap_or(Value::Null);
        report(call::<Value>("TriggerClientEvent", json!({ "target": self.0, "name": event, "payload": payload })));
    }

    pub fn kick(self, reason: &str) {
        report(call::<Value>("DropPlayer", json!({ "id": self.0, "reason": reason })));
    }

    /// Identifiant stable du joueur (`license:…`), lié à sa clé et non à son
    /// pseudo : à utiliser pour sauvegarder ses données.
    pub fn license(self) -> String {
        call("GetPlayerLicense", json!({ "id": self.0 })).unwrap_or_default()
    }

    /// Compte LEONX du joueur (`account:…`), s'il en a un : le même sur tous
    /// ses PC (voir le service `leonx-comptes`).
    pub fn account(self) -> Option<String> {
        call::<Option<String>>("GetPlayerAccount", json!({ "id": self.0 })).ok().flatten()
    }

    /// L'identifiant à utiliser pour sauvegarder : le compte s'il y en a un
    /// (le joueur retrouve ses données sur un autre PC), sinon `license:…`.
    pub fn identity(self) -> String {
        self.account().unwrap_or_else(|| self.license())
    }

    /// Le joueur a la permission `ace` (`IsPlayerAceAllowed`).
    pub fn is_allowed(self, ace: &str) -> bool {
        call("IsPlayerAceAllowed", json!({ "id": self.0, "ace": ace })).unwrap_or(false)
    }

    /// Groupes de permissions du joueur (`everyone` compris).
    pub fn groups(self) -> Vec<String> {
        call("GetPlayerGroups", json!({ "id": self.0 })).unwrap_or_default()
    }

    /// Bannit le joueur (identifiant et IP) puis l'expulse. `duration_secs` :
    /// `None` = définitif. `by` : auteur, pour l'historique.
    pub fn ban(self, reason: &str, duration_secs: Option<u64>, by: &str) -> Result<(), String> {
        call::<Value>("BanPlayer", json!({ "id": self.0, "reason": reason, "duration_secs": duration_secs, "by": by }))
            .map(|_| ())
    }
}

fn report(r: Result<Value, String>) {
    if let Err(e) = r {
        warn(&e);
    }
}

/// Fonctions globales du serveur.
pub mod server {
    use super::*;

    pub fn players() -> Vec<Player> {
        call::<Vec<u32>>("GetPlayers", Value::Null).unwrap_or_default().into_iter().map(Player).collect()
    }

    /// Message de chat à tous les joueurs.
    pub fn broadcast(text: &str) {
        report(call::<Value>("SendChat", json!({ "target": null, "text": text })));
    }

    /// Événement à tous les clients.
    pub fn trigger_all(event: &str, payload: impl Serialize) {
        let payload = serde_json::to_value(payload).unwrap_or(Value::Null);
        report(call::<Value>("TriggerClientEvent", json!({ "target": null, "name": event, "payload": payload })));
    }

    /// Lève le bannissement d'un identifiant `license:…` ou d'un compte `account:…`. `Ok(false)` : il n'était pas banni.
    pub fn unban(license: &str) -> Result<bool, String> {
        call("UnbanPlayer", json!({ "license": license }))
    }

    /// Millisecondes écoulées depuis le démarrage du serveur.
    pub fn game_timer() -> u64 {
        call("GetGameTimer", Value::Null).unwrap_or(0)
    }
}

/// Fonctions des scripts client (exécutés chez le joueur).
///
/// Dans le client de test, elles agissent sur un joueur simulé ; dans le
/// futur client GTA VI, sur le vrai personnage.
pub mod client {
    use super::*;

    /// Joueur visible par le client (synchronisé par le serveur).
    #[derive(Deserialize, Debug, Clone)]
    pub struct NearbyPlayer {
        pub id: u32,
        pub name: String,
        /// Connecté avec un compte LEONX.
        #[serde(default)]
        pub verified: bool,
        pub pos: Vec3,
        pub heading: f32,
    }

    /// Id serveur du joueur local.
    pub fn local_player_id() -> u32 {
        call("GetLocalPlayerId", Value::Null).unwrap_or(0)
    }

    /// Position du joueur local.
    pub fn position() -> Vec3 {
        call("GetLocalPosition", Value::Null).unwrap_or_default()
    }

    /// Déplace le joueur local (le serveur reçoit la nouvelle position).
    pub fn set_position(pos: Vec3) {
        report(call::<Value>("SetLocalPosition", json!({ "pos": pos })));
    }

    /// Joueurs à proximité, d'après la dernière synchronisation.
    pub fn players() -> Vec<NearbyPlayer> {
        call("GetNearbyPlayers", Value::Null).unwrap_or_default()
    }

    /// Entités à portée (véhicules, objets…), synchronisées par le serveur.
    pub fn entities() -> Vec<entities::EntityInfo> {
        entities::all(None)
    }

    /// Demande au serveur de monter dans un véhicule (il vérifie distance,
    /// verrou et place ; le résultat arrive par l'événement `enteredVehicle`).
    pub fn enter_vehicle(vehicle: Entity, seat: u8) {
        report(call::<Value>("EnterVehicle", json!({ "id": vehicle.0, "seat": seat })));
    }

    pub fn leave_vehicle() {
        report(call::<Value>("LeaveVehicle", Value::Null));
    }

    /// Véhicule et place du joueur local.
    pub fn vehicle() -> Option<(Entity, u8)> {
        let v: Value = call("GetLocalVehicle", Value::Null).ok()?;
        Some((Entity(v["vehicle"].as_u64()? as u32), v["seat"].as_u64()? as u8))
    }

    /// Envoie un événement au serveur (`TriggerServerEvent`). Le serveur doit
    /// l'avoir déclaré avec [`on_net`](crate::on_net).
    pub fn trigger_server(event: &str, payload: impl Serialize) {
        let payload = serde_json::to_value(payload).unwrap_or(Value::Null);
        report(call::<Value>("TriggerServerEvent", json!({ "name": event, "payload": payload })));
    }

    /// Reçoit un événement envoyé par le serveur (`TriggerClientEvent`).
    pub fn on_server<T: DeserializeOwned + 'static>(event: &str, f: impl FnMut(T) + 'static) {
        on(&format!("net:{event}"), f);
    }

    /// Ajoute une ligne dans le chat du joueur local (rien n'est envoyé).
    pub fn add_chat(text: &str) {
        report(call::<Value>("AddChatMessage", json!({ "text": text })));
    }

    /// Affiche une notification au joueur local.
    pub fn notify(text: &str) {
        report(call::<Value>("ShowNotification", json!({ "text": text })));
    }

    /// Envoie un message dans le chat du serveur au nom du joueur local.
    pub fn say(text: &str) {
        report(call::<Value>("SendChatMessage", json!({ "text": text })));
    }

    /// Fichier streamé par une resource (dossier `stream/`).
    #[derive(Deserialize, Debug, Clone)]
    pub struct Asset {
        pub resource: String,
        pub name: String,
        pub size: u64,
        /// Téléchargé et vérifié.
        pub ready: bool,
    }

    /// Fichiers streamés annoncés par le serveur (d'une resource, ou tous).
    pub fn assets(resource: Option<&str>) -> Vec<Asset> {
        call("GetAssets", json!({ "resource": resource })).unwrap_or_default()
    }

    /// Lit un fichier texte streamé (1 Mo au plus), après vérification de son
    /// empreinte : l'équivalent de `LoadResourceFile` de FiveM.
    pub fn read_asset(resource: &str, name: &str) -> Result<String, String> {
        call("ReadAsset", json!({ "resource": resource, "name": name }))
    }

    /// Millisecondes écoulées depuis le lancement du client.
    pub fn game_timer() -> u64 {
        call("GetGameTimer", Value::Null).unwrap_or(0)
    }
}

/// Données des événements.
///
/// Serveur : `playerJoining`, `playerDropped`, `chatMessage`.
/// Client : `playerJoined`, `playerLeft`, `chatMessage`, `teleported`.
/// Les deux : `onResourceStart`, `onResourceStop`, `tick`.
pub mod events {
    use super::*;

    #[derive(Deserialize, Debug, Clone)]
    pub struct PlayerJoining {
        pub id: u32,
        pub name: String,
        /// Identifiant stable (`license:…`).
        #[serde(default)]
        pub license: String,
        /// Compte LEONX (`account:…`), s'il en a un.
        #[serde(default)]
        pub account: Option<String>,
    }

    impl PlayerJoining {
        /// Le compte s'il y en a un, sinon `license:…` (voir `Player::identity`).
        pub fn identity(&self) -> String {
            self.account.clone().unwrap_or_else(|| self.license.clone())
        }
    }

    #[derive(Deserialize, Debug, Clone)]
    pub struct PlayerDropped {
        pub id: u32,
        pub name: String,
        #[serde(default)]
        pub license: String,
        #[serde(default)]
        pub account: Option<String>,
        pub reason: String,
        /// Dernière position connue.
        #[serde(default)]
        pub pos: Option<Vec3>,
    }

    #[derive(Deserialize, Debug, Clone)]
    pub struct ChatMessage {
        pub source: u32,
        pub name: String,
        pub text: String,
    }

    /// Client : un joueur est entré dans la partie.
    #[derive(Deserialize, Debug, Clone)]
    pub struct PlayerJoined {
        pub id: u32,
        pub name: String,
        /// Connecté avec un compte LEONX (son pseudo est le nom du compte).
        #[serde(default)]
        pub verified: bool,
    }

    /// Client : un joueur a quitté la partie.
    #[derive(Deserialize, Debug, Clone)]
    pub struct PlayerLeft {
        pub id: u32,
        pub name: String,
    }

    /// `enteredVehicle` / `leftVehicle`. Côté client, `source` vaut 0 (joueur local).
    #[derive(Deserialize, Debug, Clone)]
    pub struct VehicleSeat {
        #[serde(default)]
        pub source: u32,
        pub vehicle: u32,
        pub seat: u8,
    }

    impl VehicleSeat {
        pub fn vehicle(&self) -> Entity {
            Entity(self.vehicle)
        }
    }

    /// Client : `stateBagChanged`. `bag` vaut `"global"`, `{"player": id}` ou `{"entity": id}`.
    #[derive(Deserialize, Debug, Clone)]
    pub struct StateBagChanged {
        pub bag: Value,
        pub key: String,
        pub value: Value,
    }

    /// Serveur : `pedTaskDone` (arrivé à destination) et `pedDied`.
    #[derive(Deserialize, Debug, Clone)]
    pub struct PedEvent {
        pub ped: u32,
        /// `pedDied` : joueur qui l'a tué (s'il a été tué par un tir).
        #[serde(default)]
        pub killer: Option<u32>,
        #[serde(default)]
        pub weapon: Option<String>,
    }

    impl PedEvent {
        pub fn entity(&self) -> Entity {
            Entity(self.ped)
        }
    }

    /// Client : `entityStreamOut`.
    #[derive(Deserialize, Debug, Clone)]
    pub struct EntityGone {
        pub id: u32,
    }

    /// Client : `assetsReady`, tous les fichiers streamés sont téléchargés et vérifiés.
    #[derive(Deserialize, Debug, Clone)]
    pub struct AssetsReady {
        pub count: usize,
        pub bytes: u64,
        /// Fichiers téléchargés cette fois (les autres venaient du cache).
        pub downloaded: usize,
        #[serde(default)]
        pub failed: usize,
    }

    /// Client : `assetReady`, un fichier vient d'être téléchargé.
    #[derive(Deserialize, Debug, Clone)]
    pub struct AssetReady {
        pub resource: String,
        pub name: String,
    }

    /// Client : le serveur a téléporté le joueur local.
    #[derive(Deserialize, Debug, Clone)]
    pub struct Teleported {
        pub pos: Vec3,
    }

    #[derive(Deserialize, Debug, Clone)]
    pub struct ResourceEvent {
        pub resource: String,
    }

    macro_rules! player_accessor {
        ($($t:ty),*) => {$(
            impl $t {
                pub fn player(&self) -> Player { Player(self.id_()) }
            }
        )*};
    }
    impl PlayerJoining {
        fn id_(&self) -> u32 { self.id }
    }
    impl PlayerDropped {
        fn id_(&self) -> u32 { self.id }
    }
    impl ChatMessage {
        fn id_(&self) -> u32 { self.source }
    }
    player_accessor!(PlayerJoining, PlayerDropped, ChatMessage);
}

// --- Entités et state bags ------------------------------------------------------

/// Entité réseau (véhicule, objet, PNJ), désignée par son id.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Entity(pub u32);

impl Entity {
    pub fn id(self) -> u32 {
        self.0
    }

    /// État actuel, `None` si l'entité n'existe plus (ou est hors de portée, côté client).
    pub fn info(self) -> Option<entities::EntityInfo> {
        call::<Option<entities::EntityInfo>>("GetEntity", json!({ "id": self.0 })).ok().flatten()
    }

    pub fn exists(self) -> bool {
        self.info().is_some()
    }

    pub fn position(self) -> Option<Vec3> {
        self.info().map(|i| i.pos)
    }

    /// Serveur : déplace l'entité (ses occupants suivent).
    pub fn set_position(self, pos: Vec3, heading: Option<f32>) {
        report(call::<Value>("SetEntityPosition", json!({ "id": self.0, "pos": pos, "heading": heading })));
    }

    /// Serveur : supprime l'entité (les occupants descendent).
    pub fn delete(self) -> bool {
        call("DeleteEntity", json!({ "id": self.0 })).unwrap_or(false)
    }

    /// Données répliquées de l'entité.
    pub fn state(self) -> StateBag {
        StateBag(json!({ "entity": self.0 }))
    }

    /// Serveur : verrouille le véhicule (personne ne peut monter de lui-même).
    pub fn set_locked(self, locked: bool) {
        self.state().set("locked", locked);
    }

    pub fn is_locked(self) -> bool {
        self.state().get::<bool>("locked").unwrap_or(false)
    }

    /// PNJ : santé, tâche (None si ce n'est pas un PNJ ou s'il n'existe plus).
    pub fn ped(self) -> Option<entities::PedInfo> {
        self.info()?.ped
    }

    /// Serveur : donne une tâche à un PNJ (`TaskWanderStandard`, `TaskGoToCoord`…).
    pub fn set_task(self, task: &entities::PedTask) -> Result<(), String> {
        call::<Value>("SetPedTask", json!({ "id": self.0, "task": task })).map(|_| ())
    }

    /// Serveur : change la santé d'un PNJ ; 0 le tue (événement `pedDied`).
    pub fn set_health(self, health: u16) -> Result<(), String> {
        call::<Value>("SetPedHealth", json!({ "id": self.0, "health": health })).map(|_| ())
    }

    pub fn is_dead(self) -> bool {
        self.ped().is_some_and(|p| p.dead)
    }
}

/// Données répliquées par le serveur vers les clients (`state bags` de FiveM).
/// Le serveur écrit, les clients lisent : un client ne peut pas modifier un
/// state bag (il passe par un événement que le serveur valide).
#[derive(Debug, Clone)]
pub struct StateBag(Value);

impl StateBag {
    pub fn get<T: DeserializeOwned>(&self, key: &str) -> Option<T> {
        let v: Value = call("GetState", json!({ "bag": self.0, "key": key })).ok()?;
        serde_json::from_value(v).ok()
    }

    /// Serveur seulement.
    pub fn set(&self, key: &str, value: impl Serialize) {
        let value = serde_json::to_value(value).unwrap_or(Value::Null);
        report(call::<Value>("SetState", json!({ "bag": self.0, "key": key, "value": value })));
    }

    /// Serveur seulement.
    pub fn remove(&self, key: &str) {
        report(call::<Value>("SetState", json!({ "bag": self.0, "key": key, "value": null })));
    }
}

/// State bag global du serveur (`GlobalState` de FiveM).
pub fn global_state() -> StateBag {
    StateBag(json!("global"))
}

impl Player {
    /// Données répliquées du joueur (visibles par tous les clients).
    pub fn state(self) -> StateBag {
        StateBag(json!({ "player": self.0 }))
    }

    /// Véhicule et place du joueur.
    pub fn vehicle(self) -> Option<(Entity, u8)> {
        let v: Value = call("GetVehiclePedIsIn", json!({ "id": self.0 })).ok()?;
        Some((Entity(v["vehicle"].as_u64()? as u32), v["seat"].as_u64()? as u8))
    }

    /// Serveur : installe le joueur dans un véhicule (sans contrôle de distance
    /// ni de verrou). Place 0 = conducteur.
    pub fn put_in_vehicle(self, vehicle: Entity, seat: u8) -> Result<(), String> {
        call::<Value>("SetPedIntoVehicle", json!({ "id": self.0, "vehicle": vehicle.0, "seat": seat })).map(|_| ())
    }

    pub fn leave_vehicle(self) -> bool {
        call("TaskLeaveVehicle", json!({ "id": self.0 })).unwrap_or(false)
    }
}

/// Création et liste des entités (serveur).
pub mod entities {
    use super::*;

    #[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
    #[serde(rename_all = "lowercase")]
    pub enum Kind {
        Vehicle,
        Object,
        Ped,
    }

    #[derive(Deserialize, Debug, Clone)]
    pub struct EntityInfo {
        pub id: u32,
        pub kind: Kind,
        pub model: String,
        pub pos: Vec3,
        pub heading: f32,
        /// Propriétaire réseau (le client qui la simule).
        pub owner: Option<u32>,
        /// Occupant de chaque place (0 = conducteur).
        #[serde(default)]
        pub seats: Vec<Option<u32>>,
        /// Resource qui l'a créée (serveur).
        #[serde(default)]
        pub resource: String,
        /// PNJ seulement.
        #[serde(default)]
        pub ped: Option<PedInfo>,
        /// Véhicules seulement.
        #[serde(default)]
        pub vehicle: Option<VehicleInfo>,
    }

    /// Santé d'un véhicule (carrosserie à 0 : épave ; moteur à 0 : au pas).
    #[derive(Deserialize, Debug, Clone, Copy, PartialEq)]
    pub struct VehicleInfo {
        pub body: u16,
        pub engine: u16,
        pub destroyed: bool,
        /// Serveur seulement.
        #[serde(default)]
        pub invincible: bool,
    }

    /// État d'un PNJ.
    #[derive(Deserialize, Debug, Clone)]
    pub struct PedInfo {
        pub health: u16,
        pub max_health: u16,
        pub dead: bool,
        pub task: PedTask,
    }

    /// Tâche d'un PNJ. Le joueur le plus proche la simule ; personne à portée :
    /// le serveur. Les vitesses sont en m/s (marche 1,4 ; course 4).
    #[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum PedTask {
        /// Reste sur place (et ne se laisse pas déplacer par un client).
        Idle,
        /// Va à un point ; à l'arrivée : événement `pedTaskDone`, puis `Idle`.
        GoTo { target: Vec3, #[serde(default, skip_serializing_if = "Option::is_none")] speed: Option<f32> },
        /// Se promène au hasard dans un disque (centre par défaut : sa position).
        Wander {
            #[serde(default, skip_serializing_if = "Option::is_none")]
            center: Option<Vec3>,
            radius: f32,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            speed: Option<f32>,
        },
        /// Suit un joueur à `distance` mètres (2 par défaut).
        FollowPlayer {
            player: u32,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            distance: Option<f32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            speed: Option<f32>,
        },
    }

    impl EntityInfo {
        pub fn entity(&self) -> Entity {
            Entity(self.id)
        }

        pub fn driver(&self) -> Option<Player> {
            self.seats.first().copied().flatten().map(Player)
        }
    }

    /// Crée une entité. Elle appartient à la resource : elle disparaît quand
    /// celle-ci s'arrête. `seats` : véhicules seulement (4 par défaut).
    pub fn create(kind: Kind, model: &str, pos: Vec3, heading: f32, seats: Option<u8>) -> Result<Entity, String> {
        call::<u32>("CreateEntity", json!({ "kind": kind, "model": model, "pos": pos, "heading": heading, "seats": seats }))
            .map(Entity)
    }

    /// `CreateVehicle`.
    pub fn create_vehicle(model: &str, pos: Vec3, heading: f32) -> Result<Entity, String> {
        create(Kind::Vehicle, model, pos, heading, None)
    }

    /// `CreatePed` : un PNJ, immobile tant qu'il n'a pas de tâche.
    pub fn create_ped(model: &str, pos: Vec3, heading: f32) -> Result<Entity, String> {
        create(Kind::Ped, model, pos, heading, None)
    }

    /// `CreateObject`.
    pub fn create_object(model: &str, pos: Vec3, heading: f32) -> Result<Entity, String> {
        create(Kind::Object, model, pos, heading, None)
    }

    /// Serveur : toutes les entités ; client : celles à portée. Filtrées par
    /// type si `kind` est donné.
    pub fn all(kind: Option<Kind>) -> Vec<EntityInfo> {
        call("GetEntities", json!({ "kind": kind })).unwrap_or_default()
    }

    /// Le véhicule le plus proche de `pos` à moins de `radius` mètres.
    pub fn closest_vehicle(pos: Vec3, radius: f32) -> Option<EntityInfo> {
        let d = |v: &EntityInfo| {
            let (dx, dy, dz) = (v.pos.x - pos.x, v.pos.y - pos.y, v.pos.z - pos.z);
            (dx * dx + dy * dy + dz * dz).sqrt()
        };
        all(Some(Kind::Vehicle))
            .into_iter()
            .filter(|v| v.kind == Kind::Vehicle && d(v) <= radius)
            .min_by(|a, b| d(a).total_cmp(&d(b)))
    }
}

// --- Combat et armes --------------------------------------------------------------

/// Armes, santé et tirs. Le serveur décide de tout : une arme n'existe pour
/// un joueur que si un script serveur la lui a donnée, et les dégâts sont
/// calculés par le serveur (voir `[combat]` dans `server.toml`).
pub mod combat {
    use super::*;

    /// Arme possédée : munitions dans le chargeur et en réserve.
    #[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
    pub struct WeaponSlot {
        pub name: String,
        pub clip: u16,
        pub ammo: u32,
    }

    /// Armes d'un joueur et arme en main. Événement client `loadoutChanged`.
    #[derive(Deserialize, Debug, Clone, Default)]
    pub struct Loadout {
        pub current: String,
        pub weapons: Vec<WeaponSlot>,
    }

    impl Loadout {
        pub fn has(&self, weapon: &str) -> bool {
            self.weapons.iter().any(|w| w.name == weapon)
        }

        pub fn slot(&self, weapon: &str) -> Option<&WeaponSlot> {
            self.weapons.iter().find(|w| w.name == weapon)
        }
    }

    #[derive(Deserialize, Debug, Clone, Default)]
    pub struct Health {
        pub health: u16,
        pub armor: u16,
        #[serde(default)]
        pub max_health: u16,
        #[serde(default)]
        pub dead: bool,
    }

    /// Caractéristiques d'une arme (`GetWeaponInfo`).
    #[derive(Deserialize, Debug, Clone)]
    pub struct WeaponInfo {
        pub damage: u16,
        pub range: f32,
        pub fire_ms: u32,
        /// 0 : arme de mêlée.
        pub clip: u16,
        pub reload_ms: u32,
        pub headshot: f32,
    }

    /// Serveur : caractéristiques d'une arme (None si inconnue).
    pub fn weapon_info(weapon: &str) -> Option<WeaponInfo> {
        call::<Option<WeaponInfo>>("GetWeaponInfo", json!({ "weapon": weapon })).ok().flatten()
    }

    /// Serveur : noms de toutes les armes connues.
    pub fn weapon_names() -> Vec<String> {
        call("GetWeaponNames", Value::Null).unwrap_or_default()
    }

    /// Cible d'un tir (client).
    #[derive(Serialize, Debug, Clone, Copy, PartialEq)]
    #[serde(rename_all = "lowercase")]
    pub enum Target {
        Player(u32),
        Entity(u32),
    }

    /// Serveur : `weaponDamage`, avant que les dégâts soient appliqués.
    /// [`cancel_event`](crate::cancel_event) les annule (zone protégée…).
    #[derive(Deserialize, Debug, Clone)]
    pub struct WeaponDamage {
        pub attacker: u32,
        /// Joueur touché…
        pub victim: Option<u32>,
        /// …ou PNJ touché.
        pub ped: Option<u32>,
        /// …ou véhicule touché.
        #[serde(default)]
        pub vehicle: Option<u32>,
        pub weapon: String,
        /// Calculés par le serveur (tête comprise, avant l'armure).
        pub damage: u16,
        pub headshot: bool,
    }

    impl WeaponDamage {
        pub fn attacker(&self) -> Player {
            Player(self.attacker)
        }
    }

    /// Serveur : `playerDied`. `killer` absent : tué par un script.
    #[derive(Deserialize, Debug, Clone)]
    pub struct PlayerDied {
        pub player: u32,
        pub killer: Option<u32>,
        pub weapon: Option<String>,
    }

    impl PlayerDied {
        pub fn player(&self) -> Player {
            Player(self.player)
        }
    }

    /// Client : `healthChanged` (le joueur local, ou un joueur qu'il a touché).
    #[derive(Deserialize, Debug, Clone)]
    pub struct HealthChanged {
        pub player: u32,
        pub health: u16,
        pub armor: u16,
    }

    /// Client : `shotFired`, un joueur proche a tiré (effets, sons).
    #[derive(Deserialize, Debug, Clone)]
    pub struct ShotFired {
        pub shooter: u32,
        pub weapon: String,
        pub hit: Vec3,
    }
}

impl Player {
    /// Serveur : donne une arme et `ammo` munitions (ajoutées si le joueur l'a
    /// déjà). `equip` : la mettre en main.
    pub fn give_weapon(self, weapon: &str, ammo: u32, equip: bool) -> Result<(), String> {
        call::<Value>("GiveWeapon", json!({ "id": self.0, "weapon": weapon, "ammo": ammo, "equip": equip })).map(|_| ())
    }

    pub fn remove_weapon(self, weapon: &str) -> bool {
        call("RemoveWeapon", json!({ "id": self.0, "weapon": weapon })).unwrap_or(false)
    }

    pub fn remove_all_weapons(self) {
        report(call::<Value>("RemoveAllWeapons", json!({ "id": self.0 })));
    }

    pub fn weapons(self) -> combat::Loadout {
        call("GetWeapons", json!({ "id": self.0 })).unwrap_or_default()
    }

    pub fn health(self) -> Option<combat::Health> {
        call("GetPlayerHealth", json!({ "id": self.0 })).ok()
    }

    /// Serveur : 0 tue le joueur (`playerDied`), plus de 0 le relève sur place.
    pub fn set_health(self, health: u16) {
        report(call::<Value>("SetPlayerHealth", json!({ "id": self.0, "health": health })));
    }

    pub fn set_armor(self, armor: u16) {
        report(call::<Value>("SetPlayerArmor", json!({ "id": self.0, "armor": armor })));
    }

    /// Serveur : santé au maximum, et téléportation si `pos` est donné.
    pub fn revive(self, pos: Option<Vec3>) {
        report(call::<Value>("RevivePlayer", json!({ "id": self.0, "pos": pos })));
    }

    pub fn is_dead(self) -> bool {
        self.health().is_some_and(|h| h.dead)
    }
}

/// Client : armes et tirs du joueur local.
pub mod weapons {
    use super::*;
    use crate::combat::{Health, Loadout, Target};

    pub fn loadout() -> Loadout {
        call("GetLocalWeapons", Value::Null).unwrap_or_default()
    }

    pub fn health() -> Health {
        call("GetLocalHealth", Value::Null).unwrap_or_default()
    }

    /// Met une arme en main (elle doit avoir été donnée par le serveur).
    pub fn select(weapon: &str) {
        report(call::<Value>("SelectWeapon", json!({ "weapon": weapon })));
    }

    /// Tire avec l'arme en main. `target` : ce qui est touché, `hit` : point
    /// d'impact. Le serveur vérifie et applique les dégâts.
    pub fn shoot(target: Option<Target>, hit: Vec3, headshot: bool) {
        report(call::<Value>("Shoot", json!({ "target": target, "hit": hit, "headshot": headshot })));
    }

    pub fn reload() {
        report(call::<Value>("Reload", Value::Null));
    }
}

// --- Dégâts des véhicules ------------------------------------------------------

impl Entity {
    /// Santé du véhicule (None si ce n'est pas un véhicule).
    pub fn vehicle_health(self) -> Option<entities::VehicleInfo> {
        self.info()?.vehicle
    }

    pub fn is_destroyed(self) -> bool {
        self.vehicle_health().is_some_and(|v| v.destroyed)
    }

    /// Serveur : fixe la santé (None : inchangée). Carrosserie à 0 : il explose.
    pub fn set_vehicle_health(self, body: Option<u16>, engine: Option<u16>) -> Result<(), String> {
        call::<Value>("SetVehicleHealth", json!({ "id": self.0, "body": body, "engine": engine })).map(|_| ())
    }

    /// Serveur : répare complètement (une épave aussi).
    pub fn repair(self) -> Result<(), String> {
        call::<Value>("RepairVehicle", json!({ "id": self.0 })).map(|_| ())
    }

    /// Serveur : plus aucun dégât (garage, exposition…).
    pub fn set_invincible(self, invincible: bool) -> Result<(), String> {
        call::<Value>("SetVehicleInvincible", json!({ "id": self.0, "invincible": invincible })).map(|_| ())
    }

    /// Serveur : détruit le véhicule (il explose).
    pub fn explode(self) -> Result<(), String> {
        self.set_vehicle_health(Some(0), None)
    }
}

/// Événements des véhicules et explosions.
pub mod vehicles {
    use super::*;

    /// Serveur : crée une explosion (rayon et dégâts par défaut : `[entities.vehicles]`).
    /// Seul le serveur peut en créer.
    pub fn explosion(pos: Vec3, radius: Option<f32>, damage: Option<u16>) -> Result<(), String> {
        call::<Value>("AddExplosion", json!({ "pos": pos, "radius": radius, "damage": damage })).map(|_| ())
    }

    /// Serveur : `vehicleDamaged`, après les dégâts.
    #[derive(Deserialize, Debug, Clone)]
    pub struct VehicleDamaged {
        pub vehicle: u32,
        pub damage: u16,
        pub attacker: Option<u32>,
        /// Arme, `collision` ou `explosion`.
        pub cause: String,
        pub body: u16,
        pub engine: u16,
    }

    /// Serveur : `vehicleDestroyed`.
    #[derive(Deserialize, Debug, Clone)]
    pub struct VehicleDestroyed {
        pub vehicle: u32,
        pub attacker: Option<u32>,
    }

    impl VehicleDestroyed {
        pub fn entity(&self) -> Entity {
            Entity(self.vehicle)
        }
    }

    /// Serveur et client : `explosion`.
    #[derive(Deserialize, Debug, Clone)]
    pub struct Explosion {
        pub pos: Vec3,
        pub radius: f32,
        #[serde(default)]
        pub attacker: Option<u32>,
    }

    /// Client : `vehicleUpdated`.
    #[derive(Deserialize, Debug, Clone)]
    pub struct VehicleUpdated {
        pub id: u32,
        pub body: u16,
        pub engine: u16,
        pub destroyed: bool,
    }
}

// --- Interface (NUI) ------------------------------------------------------------

/// Client : l'interface, équivalent de la NUI de FiveM, **sans navigateur**.
///
/// On décrit des panneaux en Rust ; le client les dessine. Pas de HTML : un
/// texte (pseudo, message) reste du texte, aucune injection possible.
///
/// ```ignore
/// ui::show(&Panel::new("boutique").title("Supérette").focus(true)
///     .text("Que voulez-vous ?")
///     .node(Node::input("quantite", "Quantité", "1"))
///     .button("acheter:pain", "Pain — 5 $"));
/// ui::on(|e: UiEvent| if e.kind == "click" { /* e.id, e.values */ });
/// ```
///
/// - `focus(true)` : le panneau prend clavier et souris (menu) ; seul ce
///   panneau reçoit les clics. Sans focus : affichage seul (HUD).
/// - Échap ferme toujours le panneau qui a le focus (événement `closed`).
/// - Montrer le même panneau le met à jour ; ce que le joueur a tapé reste.
/// - 16 panneaux par resource, 400 éléments par panneau, 30 mises à jour par
///   seconde (au-delà, ignorées).
pub mod ui {
    use super::*;
    pub use leonx_ui::{Anchor, Node, Panel, TextStyle, UiEvent};

    /// Affiche ou met à jour un panneau. Erreur si le panneau est invalide
    /// (trop grand, identifiant mal formé, image non streamée…).
    pub fn show(panel: &Panel) -> Result<(), String> {
        call::<Value>("UiShow", json!({ "panel": panel })).map(|_| ())
    }

    pub fn hide(id: &str) -> bool {
        call("UiHide", json!({ "id": id })).unwrap_or(false)
    }

    /// Panneaux de cette resource actuellement affichés.
    pub fn panels() -> Vec<String> {
        call("UiPanels", Value::Null).unwrap_or_default()
    }

    /// Événements des panneaux de cette resource (et d'elle seule).
    pub fn on(f: impl FnMut(UiEvent) + 'static) {
        crate::on("ui", f);
    }
}

// --- Chat vocal -----------------------------------------------------------------

impl Player {
    /// Serveur : canal radio du joueur (None : plus de radio). Seul le
    /// serveur attribue les canaux : un client ne peut pas s'en choisir un.
    pub fn set_radio(self, channel: Option<u32>) -> Result<(), String> {
        call::<Value>("SetPlayerRadio", json!({ "id": self.0, "channel": channel })).map(|_| ())
    }

    pub fn radio(self) -> Option<u32> {
        self.voice().and_then(|v| v.radio)
    }

    /// Serveur : rend le joueur muet (plus aucune de ses trames n'est relayée).
    pub fn set_voice_muted(self, muted: bool) {
        report(call::<Value>("SetPlayerVoiceMuted", json!({ "id": self.0, "muted": muted })));
    }

    pub fn voice(self) -> Option<voice::VoiceInfo> {
        call("GetPlayerVoice", json!({ "id": self.0 })).ok()
    }

    /// Serveur : le joueur raccroche (l'appel se termine s'il ne reste qu'une personne).
    pub fn leave_call(self) {
        report(call::<Value>("LeaveCall", json!({ "id": self.0 })));
    }
}

/// Chat vocal. Le serveur relaie la voix et choisit seul qui l'entend :
/// proximité (portée choisie par le joueur parmi `[voice] ranges`), radio
/// (canal attribué par un script serveur), appel (créé par un script serveur).
pub mod voice {
    use super::*;

    /// Serveur : état vocal d'un joueur.
    #[derive(Deserialize, Debug, Clone, Default)]
    pub struct VoiceInfo {
        /// Portée de proximité actuelle, en mètres.
        pub range: f32,
        pub level: u8,
        pub radio: Option<u32>,
        pub call: Option<u32>,
        pub muted: bool,
    }

    /// Serveur : appel entre ces joueurs (ils quittent leur appel précédent).
    pub fn start_call(players: &[Player]) -> Result<u32, String> {
        let ids: Vec<u32> = players.iter().map(|p| p.0).collect();
        call("StartCall", json!({ "players": ids }))
    }

    /// Serveur : termine un appel (false s'il n'existe pas).
    pub fn end_call(call_id: u32) -> bool {
        call("EndCall", json!({ "call": call_id })).unwrap_or(false)
    }

    /// Serveur : joueurs sur ce canal radio.
    pub fn radio_members(channel: u32) -> Vec<Player> {
        call::<Vec<u32>>("GetRadioMembers", json!({ "channel": channel }))
            .unwrap_or_default()
            .into_iter()
            .map(Player)
            .collect()
    }

    /// Serveur : `callStarted` et `callEnded`.
    #[derive(Deserialize, Debug, Clone)]
    pub struct CallEvent {
        pub call: u32,
        pub players: Vec<u32>,
    }

    /// Client : état vocal du joueur local (aussi l'événement `voiceConfig`).
    #[derive(Deserialize, Debug, Clone, Default)]
    pub struct LocalVoice {
        pub ranges: Vec<f32>,
        pub level: u8,
        pub radio: Option<u32>,
        pub call: Option<u32>,
        pub muted: bool,
    }

    impl LocalVoice {
        pub fn range(&self) -> f32 {
            self.ranges.get(self.level as usize).copied().unwrap_or(0.0)
        }
    }

    /// Client : `voiceTalking`, quand un joueur commence ou arrête de parler.
    #[derive(Deserialize, Debug, Clone)]
    pub struct VoiceTalking {
        pub player: u32,
        pub talking: bool,
        /// `proximity`, `radio` ou `call`.
        pub target: String,
    }

    /// Client.
    pub fn state() -> LocalVoice {
        call("GetLocalVoice", Value::Null).unwrap_or_default()
    }

    /// Client : choisit la portée (indice dans `ranges`) ; le serveur confirme
    /// par `voiceConfig`.
    pub fn set_range(level: u8) {
        report(call::<Value>("SetVoiceRange", json!({ "level": level })));
    }

    /// Client : joueurs qui parlent en ce moment (entendus par le joueur local).
    pub fn talking() -> Vec<u32> {
        call("GetTalkingPlayers", Value::Null).unwrap_or_default()
    }

    /// Client : état du micro et des périphériques.
    #[derive(Deserialize, Debug, Clone, Default)]
    pub struct AudioInfo {
        /// `off`, `ptt` (touche) ou `vad` (détection de voix).
        pub mode: String,
        pub push_to_talk: bool,
        /// Canal de la touche : `proximity`, `radio` ou `call`.
        pub target: String,
        /// Le micro émet en ce moment.
        pub transmitting: bool,
        /// Niveau du micro, de 0 à 1 (vu-mètre).
        pub input_level: f32,
        pub microphone: Option<String>,
        pub speaker: Option<String>,
        /// Voix de proximité placée dans l'espace.
        #[serde(default)]
        pub spatial: bool,
        /// Effets radio (bande étroite, souffle, clics) et téléphone.
        #[serde(default)]
        pub radio_effects: bool,
        /// Volume de la radio et du téléphone, en %.
        #[serde(default)]
        pub radio_volume: u8,
        /// Suppression d'écho (joueur sans casque).
        #[serde(default)]
        pub echo_cancel: bool,
        /// Suppression du bruit : `off`, `faible`, `moyen`, `fort` ou `max`.
        #[serde(default)]
        pub noise_suppression: String,
        /// Gain automatique du micro.
        #[serde(default)]
        pub auto_gain: bool,
        /// Le nettoyage tourne (faux s'il est coupé, ou tombé en panne : le
        /// son passe alors brut).
        #[serde(default)]
        pub processing_active: bool,
        /// Voix étouffée par les murs (réglage du joueur).
        #[serde(default)]
        pub occlusion: bool,
        /// Murs et volumes connus du client (toutes resources).
        #[serde(default)]
        pub walls: usize,
        /// Réverbération des pièces (réglage du joueur).
        #[serde(default)]
        pub reverb: bool,
        /// Pièces connues du client (toutes resources).
        #[serde(default)]
        pub rooms: usize,
        /// Premières réflexions (échos des parois, réglage du joueur).
        #[serde(default)]
        pub reflections: bool,
        /// Ordre des réflexions : 1 (6 échos, une paroi) ou 2 (jusqu'à 24,
        /// coins et allers-retours compris).
        #[serde(default)]
        pub reflection_order: u8,
        /// Portes connues du client (toutes resources).
        #[serde(default)]
        pub doors: usize,
        /// Couloirs connus du client (toutes resources).
        #[serde(default)]
        pub corridors: usize,
        /// Croisements de couloirs trouvés.
        #[serde(default)]
        pub junctions: usize,
        /// Escaliers connus du client.
        #[serde(default)]
        pub stairs: usize,
        /// Cages d'escalier connues du client.
        #[serde(default)]
        pub stairwells: usize,
    }

    /// Client : une pièce qui résonne (zone de réverbération). Elle ne
    /// bloque pas le son : pour une pièce fermée, ajoutez aussi un mur de
    /// même forme ([`add_wall`]).
    #[derive(Serialize, Debug, Clone)]
    pub struct VoiceRoom {
        pub center: Vec3,
        pub size: Vec3,
        pub heading: f32,
        /// `piece`, `salle_de_bain`, `couloir`, `garage`, `entrepot`,
        /// `tunnel`, `eglise`, ou `{ "rt60": 1.2, "wet": -10, "damping":
        /// 5000, "predelay": 10, "size": 1, "reflect": 0.6 }` (`reflect` :
        /// part du son renvoyée par les parois, 0 à 0,95, pour les échos).
        pub acoustics: Value,
    }

    /// Pièce où se trouve le joueur local.
    #[derive(Deserialize, Debug, Clone)]
    pub struct CurrentRoom {
        pub id: u32,
        pub name: String,
        pub rt60: f32,
    }

    /// Client : ajoute une pièce (retirée avec la resource). Renvoie son numéro.
    pub fn add_room(room: &VoiceRoom) -> Result<u32, String> {
        call("AddVoiceRoom", json!(room))
    }

    /// Client : retire une pièce de cette resource.
    pub fn remove_room(id: u32) -> bool {
        call("RemoveVoiceRoom", json!({ "id": id })).unwrap_or(false)
    }

    /// Client : pièce où se trouve le joueur local (None : dehors).
    pub fn current_room() -> Option<CurrentRoom> {
        call::<Option<CurrentRoom>>("GetVoiceRoom", Value::Null).ok().flatten()
    }

    /// Client : premières réflexions, les échos des parois (réglage du
    /// joueur, activées par défaut).
    pub fn set_reflections_enabled(on: bool) {
        report(call::<Value>("SetVoiceEffects", json!({ "reflections": on })));
    }

    /// Client : ordre des réflexions, 1 (une paroi, 6 échos) ou 2 (deux
    /// parois, jusqu'à 24 échos, par défaut). L'ordre 1 coûte moins cher.
    pub fn set_reflection_order(order: u8) {
        report(call::<Value>("SetVoiceEffects", json!({ "reflection_order": order })));
    }

    /// Client : réverbération des pièces (réglage du joueur, activée par défaut).
    pub fn set_reverb_enabled(on: bool) {
        report(call::<Value>("SetVoiceEffects", json!({ "reverb": on })));
    }

    /// Client : une boîte qui étouffe la voix. Mur fin, ou volume fermé
    /// (pièce, bâtiment) : l'un dedans et l'autre dehors, la voix est
    /// étouffée ; tous deux dedans, non.
    #[derive(Serialize, Debug, Clone)]
    pub struct VoiceWall {
        pub center: Vec3,
        /// Taille en mètres (x, y, z) avant rotation.
        pub size: Vec3,
        /// Cap en degrés (comme GTA).
        pub heading: f32,
        /// `verre`, `vehicule`, `bois`, `placo`, `beton` (ou `glass`,
        /// `vehicle`, `wood`, `drywall`, `concrete`), ou
        /// `{ "db": -15, "cutoff": 900 }`.
        pub material: Value,
    }

    /// Client : une porte, une ouverture dans un mur. La boîte couvre le
    /// trou et toute l'épaisseur du mur (un peu plus épaisse, c'est bien) :
    /// `size` = (largeur, épaisseur, hauteur), avec le cap du mur.
    ///
    /// Ouverte, la voix la passe tout droit ; cachée par le mur, elle en
    /// contourne le bord (plus faible et plus sourde, et elle semble venir de
    /// la porte). Fermée, elle étouffe selon sa matière (`bois` par défaut).
    #[derive(Serialize, Debug, Clone)]
    pub struct VoiceDoor {
        pub center: Vec3,
        pub size: Vec3,
        pub heading: f32,
        /// Matière de la porte fermée (None : `bois`).
        #[serde(skip_serializing_if = "Option::is_none")]
        pub material: Option<Value>,
        /// 0 : fermée, 1 : grande ouverte (par défaut).
        pub open: f32,
    }

    /// Client : un couloir, ligne brisée au sol. Il ne bloque rien (ses murs
    /// se décrivent à part, avec [`add_wall`]) ; il guide la voix (elle y
    /// porte mieux, jusqu'à +6 dB) et elle passe ses angles plus facilement
    /// que le bord d'une porte.
    #[derive(Serialize, Debug, Clone)]
    pub struct VoiceCorridor {
        /// Points au sol (x, y), de 2 à 32, tronçons de 0,5 m au moins.
        pub points: Vec<[f32; 2]>,
        /// Altitude du sol.
        pub z: f32,
        /// Largeur (0,5 à 20 m).
        pub width: f32,
        /// Hauteur (1 à 20 m, 3 par défaut).
        #[serde(skip_serializing_if = "Option::is_none")]
        pub height: Option<f32>,
        /// Part du son renvoyée par les parois (0 à 0,95, 0,65 par défaut).
        #[serde(skip_serializing_if = "Option::is_none")]
        pub reflect: Option<f32>,
    }

    /// Un passage sur le détour d'une voix : une porte, l'angle d'un couloir,
    /// ou un croisement de couloirs (`junction`).
    #[derive(Deserialize, Debug, Clone, Copy, Default)]
    pub struct VoiceHop {
        #[serde(default)]
        pub door: Option<u32>,
        #[serde(default)]
        pub corridor: Option<u32>,
        /// Indice du point du couloir.
        #[serde(default)]
        pub corner: Option<u8>,
        /// Croisement de couloirs (en T, en X, bout à bout), trouvé tout seul.
        #[serde(default)]
        pub junction: Option<u32>,
        /// Escalier, et s'il est monté (`up`) en allant de l'auditeur vers
        /// l'orateur.
        #[serde(default)]
        pub stairs: Option<u32>,
        #[serde(default)]
        pub up: Option<bool>,
        /// Cage d'escalier, de l'étage `from` (celui de l'auditeur) à l'étage
        /// `to` (celui de l'orateur), comptés depuis le plus bas (0).
        #[serde(default)]
        pub stairwell: Option<u32>,
        #[serde(default)]
        pub from: Option<u8>,
        #[serde(default)]
        pub to: Option<u8>,
    }

    /// Client : un escalier d'un étage à l'autre. Les paliers se donnent au
    /// sol (la voix y passe 1 m plus haut, comme la position d'un joueur).
    /// Sa cage perce les dalles (murs plats) au-dessus de la volée, et la voix
    /// passe d'un étage à l'autre par lui.
    #[derive(Serialize, Debug, Clone)]
    pub struct VoiceStairs {
        /// Palier du bas.
        pub bottom: Vec3,
        /// Palier du haut (1 à 10 m plus haut, volée de 0,5 à 30 m).
        pub top: Vec3,
        /// Largeur (0,6 à 10 m, 1,5 par défaut).
        #[serde(skip_serializing_if = "Option::is_none")]
        pub width: Option<f32>,
        /// Part du son renvoyée par la cage (0 à 0,95, 0,6 par défaut).
        #[serde(skip_serializing_if = "Option::is_none")]
        pub reflect: Option<f32>,
        /// Acoustique, comme pour une pièce (nom de préréglage ou réglages) :
        /// l'escalier devient alors une pièce à part entière (cage fermée).
        /// Par défaut, sa volée résonne d'après sa forme, mais seulement hors
        /// de toute pièce (un escalier ouvert sonne dans la salle où il est).
        #[serde(skip_serializing_if = "Option::is_none")]
        pub acoustics: Option<Value>,
    }

    /// Client : une cage d'escalier sur plusieurs étages. Le puits se donne
    /// au sol (centre, taille, cap) avec le niveau du sol de chaque étage
    /// desservi ; il perce les dalles qu'il traverse, et la voix passe par
    /// lui d'un étage à l'autre.
    #[derive(Serialize, Debug, Clone)]
    pub struct VoiceStairwell {
        /// Centre du puits (x, y).
        pub center: [f32; 2],
        /// Taille du puits (1,5 à 20 m de côté).
        pub size: [f32; 2],
        /// Cap, en degrés (0 par défaut).
        #[serde(skip_serializing_if = "Option::is_none")]
        pub heading: Option<f32>,
        /// Niveau du sol de chaque étage, du plus bas au plus haut (2 à 100
        /// étages, de 2 à 10 m l'un au-dessus de l'autre).
        pub floors: Vec<f32>,
        /// Part du son renvoyée par le puits (0 à 0,95, 0,6 par défaut).
        #[serde(skip_serializing_if = "Option::is_none")]
        pub reflect: Option<f32>,
        /// Acoustique du puits, comme pour une pièce (nom de préréglage ou
        /// réglages). Par défaut : `cage_escalier`, tirée de sa forme.
        #[serde(skip_serializing_if = "Option::is_none")]
        pub acoustics: Option<Value>,
    }

    /// Client : ajoute une cage d'escalier (retirée avec la resource).
    /// Renvoie son numéro.
    pub fn add_stairwell(well: &VoiceStairwell) -> Result<u32, String> {
        call("AddVoiceStairwell", json!(well))
    }

    /// Client : retire une cage d'escalier de cette resource.
    pub fn remove_stairwell(id: u32) -> bool {
        call("RemoveVoiceStairwell", json!({ "id": id })).unwrap_or(false)
    }

    /// Client : ajoute un escalier (retiré avec la resource). Renvoie son numéro.
    pub fn add_stairs(stairs: &VoiceStairs) -> Result<u32, String> {
        call("AddVoiceStairs", json!(stairs))
    }

    /// Client : retire un escalier de cette resource.
    pub fn remove_stairs(id: u32) -> bool {
        call("RemoveVoiceStairs", json!({ "id": id })).unwrap_or(false)
    }

    /// Client : ajoute un couloir (retiré avec la resource). Renvoie son numéro.
    pub fn add_corridor(corridor: &VoiceCorridor) -> Result<u32, String> {
        call("AddVoiceCorridor", json!(corridor))
    }

    /// Client : retire un couloir de cette resource.
    pub fn remove_corridor(id: u32) -> bool {
        call("RemoveVoiceCorridor", json!({ "id": id })).unwrap_or(false)
    }

    /// Le détour d'une voix par des portes ou les angles d'un couloir.
    #[derive(Deserialize, Debug, Clone)]
    pub struct VoiceVia {
        /// La porte par où la voix arrive (None : par l'angle d'un couloir).
        #[serde(default)]
        pub door: Option<u32>,
        /// Les passages, de l'auditeur vers l'orateur (4 au plus).
        #[serde(default)]
        pub hops: Vec<VoiceHop>,
        /// Les portes passées, de l'auditeur vers l'orateur.
        #[serde(default)]
        pub doors: Vec<u32>,
        /// D'où la voix semble venir (le bord de la porte).
        pub point: Vec3,
        /// Virage, en degrés.
        pub angle: f32,
        /// Mètres de plus que la ligne droite.
        pub extra: f32,
    }

    /// Effet subi par la voix d'un joueur.
    #[derive(Deserialize, Debug, Clone, Default)]
    pub struct Occlusion {
        /// Baisse de volume, en dB (0 : aucune ; positif : un couloir la
        /// fait porter plus loin).
        pub db: f32,
        /// Coupure des aigus, en Hz.
        pub cutoff: f32,
        /// Parois passées (par la ligne droite, ou par le détour).
        pub walls: usize,
        /// Si la voix contourne un mur par une porte : par où.
        #[serde(default)]
        pub via: Option<VoiceVia>,
    }

    /// Client : ajoute une porte (retirée avec la resource). Renvoie son numéro.
    pub fn add_door(door: &VoiceDoor) -> Result<u32, String> {
        call("AddVoiceDoor", json!(door))
    }

    /// Client : ouvre (1), ferme (0) ou entrouvre une porte de cette resource.
    pub fn set_door_open(id: u32, open: f32) -> bool {
        call("SetVoiceDoor", json!({ "id": id, "open": open })).unwrap_or(false)
    }

    /// Client : retire une porte de cette resource.
    pub fn remove_door(id: u32) -> bool {
        call("RemoveVoiceDoor", json!({ "id": id })).unwrap_or(false)
    }

    /// Client : ajoute un mur (retiré avec la resource). Renvoie son numéro.
    pub fn add_wall(wall: &VoiceWall) -> Result<u32, String> {
        call("AddVoiceWall", json!(wall))
    }

    /// Client : retire un mur de cette resource.
    pub fn remove_wall(id: u32) -> bool {
        call("RemoveVoiceWall", json!({ "id": id })).unwrap_or(false)
    }

    /// Client : retire tous les murs, portes, couloirs, escaliers, cages et pièces de cette resource ;
    /// renvoie leur nombre.
    pub fn clear_walls() -> usize {
        call("ClearVoiceWalls", Value::Null).unwrap_or(0)
    }

    /// Client : étouffe un joueur en plus des murs (intérieur que le script
    /// connaît, scaphandre, bâillon…). None : rien de plus.
    pub fn set_player_occlusion(player: u32, material: Option<Value>) -> Result<(), String> {
        call::<Value>("SetPlayerOcclusion", json!({ "player": player, "material": material })).map(|_| ())
    }

    /// Client : ce que subit la voix d'un joueur (None : position inconnue).
    pub fn occlusion(player: u32) -> Option<Occlusion> {
        call::<Option<Occlusion>>("GetVoiceOcclusion", json!({ "player": player })).ok().flatten()
    }

    /// Client : voix étouffée par les murs (réglage du joueur, activé par défaut).
    pub fn set_occlusion_enabled(on: bool) {
        report(call::<Value>("SetVoiceEffects", json!({ "occlusion": on })));
    }

    /// Client.
    pub fn audio() -> AudioInfo {
        call("GetVoiceAudio", Value::Null).unwrap_or_default()
    }

    /// Client : `off`, `ptt` (par défaut : rien ne part sans la touche) ou
    /// `vad` (le micro émet dès que le joueur parle).
    pub fn set_input_mode(mode: &str) -> Result<(), String> {
        call::<Value>("SetVoiceInputMode", json!({ "mode": mode })).map(|_| ())
    }

    /// Client : touche « parler » enfoncée ou relâchée, et sur quel canal
    /// (`proximity`, `radio`, `call`). Le serveur vérifie le canal.
    pub fn push_to_talk(pressed: bool, target: &str) {
        report(call::<Value>("SetVoicePushToTalk", json!({ "pressed": pressed, "target": target })));
    }

    /// Client : voix 3D (`spatial`) et effets radio / téléphone (`radio`) ;
    /// None : inchangé. Réglages du joueur, activés par défaut.
    pub fn set_effects(spatial: Option<bool>, radio: Option<bool>) {
        report(call::<Value>("SetVoiceEffects", json!({ "spatial": spatial, "radio": radio })));
    }

    /// Client : nettoyage du micro (activé par défaut) ; None : inchangé.
    /// `noise` : `off`, `low`, `moderate`, `high` ou `very_high` (ou en
    /// français : `faible`, `moyen`, `fort`, `max`).
    pub fn set_processing(echo: Option<bool>, noise: Option<&str>, gain: Option<bool>) -> Result<(), String> {
        call::<Value>("SetVoiceProcessing", json!({ "echo": echo, "noise": noise, "gain": gain })).map(|_| ())
    }

    /// Client : volume de la radio et du téléphone, en % (0 à 200), à part
    /// de la voix de proximité.
    pub fn set_radio_volume(percent: u8) {
        report(call::<Value>("SetRadioVolume", json!({ "volume": percent })));
    }

    /// Client : volume d'un joueur pour moi seul (0 : je ne l'entends plus ; 100 : normal ; 200 au plus).
    pub fn set_player_volume(player: u32, percent: u8) {
        report(call::<Value>("SetPlayerVoiceVolume", json!({ "player": player, "volume": percent })));
    }
}

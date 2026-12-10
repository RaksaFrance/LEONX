//! Hôte de scripts LEONX.
//!
//! Une *resource* est un crate Rust compilé en `wasm32-unknown-unknown`
//! (voir le crate `leonx-sdk`). Chaque resource tourne dans sa propre instance
//! WebAssembly : elle n'a accès ni aux fichiers, ni au réseau, ni à la mémoire
//! des autres resources. Elle ne parle au monde que par les fonctions
//! importées du module `leonx` décrites ci-dessous.
//!
//! # ABI
//!
//! Exports attendus de la resource :
//! - `memory`
//! - `leonx_alloc(len: u32) -> u32` : réserve `len` octets que l'hôte va remplir
//! - `leonx_dispatch(name_ptr, name_len, payload_ptr, payload_len)` : livre un
//!   événement (payload en JSON). La resource libère les deux tampons.
//! - `leonx_start()` (optionnel) : appelé une fois au chargement
//!
//! Imports fournis par l'hôte (module `leonx`) :
//! - `log(level, ptr, len)` : 0 = debug, 1 = info, 2 = warn, 3 = error
//! - `subscribe(ptr, len)` : s'abonne à un événement
//! - `register_command(ptr, len)` : déclare une commande de chat / console
//! - `emit(name_ptr, name_len, payload_ptr, payload_len)` : `TriggerEvent` local
//! - `call(name_ptr, name_len, args_ptr, args_len) -> u64` : appelle une
//!   *native*. Le résultat JSON `{"ok": ..}` ou `{"err": ".."}` est écrit dans
//!   un tampon réservé avec `leonx_alloc` ; la valeur renvoyée est
//!   `(ptr << 32) | len`.
//!
//! # Watchdog
//!
//! Chaque appel vers une resource reçoit un budget d'instructions (« fuel »).
//! Une boucle infinie épuise ce budget : l'appel est interrompu, la resource
//! est marquée en défaut et ne reçoit plus d'événements jusqu'à `restart`.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use wasmtime::{Caller, Config, Engine, Linker, Memory, Module, Store, TypedFunc};

pub use wasmtime::{Error, Result};

/// Compile du code WebAssembly pour un [`ScriptHost`]. `Send` : utilisable
/// depuis un thread de travail.
#[derive(Clone)]
pub struct Compiler {
    engine: Engine,
}

impl Compiler {
    pub fn compile(&self, code: &[u8]) -> Result<CompiledModule> {
        Module::new(&self.engine, code).map(CompiledModule)
    }
}

/// Module compilé, prêt pour [`ScriptHost::load_module`].
pub struct CompiledModule(Module);

/// Nombre maximal d'événements traités en cascade par un seul déclenchement
/// (protège contre deux resources qui se renvoient un événement à l'infini).
const MAX_EVENT_CASCADE: usize = 1024;

/// Fonctions « natives » fournies par le programme hôte (serveur ou client).
///
/// Le serveur les implémente avec l'état de la partie ; le futur client dans
/// le jeu les implémentera avec les fonctions du moteur de GTA VI.
pub trait Natives: Send + 'static {
    fn call(&mut self, resource: &str, name: &str, args: Value) -> std::result::Result<Value, String>;
}

/// Contenu de `resource.toml`.
#[derive(Deserialize, Serialize, Debug, Clone, Default)]
pub struct Manifest {
    pub name: String,
    /// Script serveur (`.wasm`), relatif au dossier de la resource.
    #[serde(default, alias = "main", skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    /// Script client (`.wasm`), téléchargé et exécuté par les joueurs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<String>,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub version: String,
}

impl Manifest {
    /// Lit `resource.toml` dans `dir`.
    pub fn read(dir: &Path) -> Result<Self> {
        let path = dir.join("resource.toml");
        let text = std::fs::read_to_string(&path).map_err(|e| Error::msg(format!("{}: {e}", path.display())))?;
        toml::from_str(&text).map_err(|e| Error::msg(format!("{}: {e}", path.display())))
    }
}

/// Résultat d'une native tel qu'il est renvoyé à la resource.
#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "lowercase")]
pub enum NativeResult {
    Ok(Value),
    Err(String),
}

pub struct HostCtx<N> {
    resource: String,
    natives: N,
    subscriptions: HashSet<String>,
    commands: HashSet<String>,
    outbox: Vec<(String, Value)>,
    cancelled: bool,
}

#[derive(Debug, Clone)]
pub struct ResourceInfo {
    pub name: String,
    pub description: String,
    pub faulted: bool,
    pub commands: Vec<String>,
}

struct Resource<N> {
    manifest: Manifest,
    dir: PathBuf,
    store: Store<HostCtx<N>>,
    memory: Memory,
    alloc: TypedFunc<u32, u32>,
    dispatch: TypedFunc<(u32, u32, u32, u32), ()>,
    faulted: bool,
}

impl<N: Natives> Resource<N> {
    fn write(&mut self, bytes: &[u8]) -> Result<u32> {
        let ptr = self.alloc.call(&mut self.store, bytes.len() as u32)?;
        self.memory.write(&mut self.store, ptr as usize, bytes)?;
        Ok(ptr)
    }

    fn deliver(&mut self, fuel: u64, event: &str, payload: &[u8]) -> Result<()> {
        self.store.set_fuel(fuel)?;
        let name_ptr = self.write(event.as_bytes())?;
        let payload_ptr = self.write(payload)?;
        self.dispatch.call(
            &mut self.store,
            (name_ptr, event.len() as u32, payload_ptr, payload.len() as u32),
        )
    }
}

pub struct ScriptHost<N: Natives> {
    engine: Engine,
    linker: Linker<HostCtx<N>>,
    resources: Vec<Resource<N>>,
    fuel_per_call: u64,
}

impl<N: Natives> ScriptHost<N> {
    pub fn new(fuel_per_call: u64) -> Result<Self> {
        let mut config = Config::new();
        config.consume_fuel(true);
        let engine = Engine::new(&config)?;
        let mut linker = Linker::new(&engine);
        define_imports(&mut linker)?;
        Ok(Self { engine, linker, resources: Vec::new(), fuel_per_call })
    }

    /// Charge le script serveur de la resource du dossier `dir` (qui contient
    /// `resource.toml`), appelle `leonx_start` puis déclenche `onResourceStart`.
    pub fn load(&mut self, dir: &Path, natives: N) -> Result<()> {
        let manifest = Manifest::read(dir)?;
        let file = manifest
            .server
            .clone()
            .ok_or_else(|| Error::msg(format!("`{}` n'a pas de script serveur", manifest.name)))?;
        let path = dir.join(&file);
        let wasm = std::fs::read(&path).map_err(|e| Error::msg(format!("{}: {e}", path.display())))?;
        self.load_bytes(manifest, dir.to_path_buf(), &wasm, natives)
    }

    /// Charge une resource à partir de son code (binaire `.wasm` ou texte `.wat`).
    pub fn load_bytes(&mut self, manifest: Manifest, dir: PathBuf, code: &[u8], natives: N) -> Result<()> {
        let module = self.compiler().compile(code)?;
        self.load_module(manifest, dir, module, natives)
    }

    /// Compilateur détachable : la compilation (l'étape lente) peut se faire
    /// dans un autre thread, puis [`load_module`](Self::load_module) démarre
    /// la resource sans bloquer la boucle de jeu.
    pub fn compiler(&self) -> Compiler {
        Compiler { engine: self.engine.clone() }
    }

    /// Démarre une resource déjà compilée.
    pub fn load_module(&mut self, manifest: Manifest, dir: PathBuf, module: CompiledModule, natives: N) -> Result<()> {
        if self.resources.iter().any(|r| r.manifest.name == manifest.name) {
            return Err(Error::msg(format!("la resource `{}` est déjà chargée", manifest.name)));
        }
        let module = module.0;
        let ctx = HostCtx {
            resource: manifest.name.clone(),
            natives,
            subscriptions: HashSet::new(),
            commands: HashSet::new(),
            outbox: Vec::new(),
            cancelled: false,
        };
        let mut store = Store::new(&self.engine, ctx);
        store.set_fuel(self.fuel_per_call)?;
        let instance = self.linker.instantiate(&mut store, &module)?;
        let memory = instance
            .get_memory(&mut store, "memory")
            .ok_or_else(|| Error::msg("la resource n'exporte pas `memory`"))?;
        let alloc = instance.get_typed_func::<u32, u32>(&mut store, "leonx_alloc")?;
        let dispatch = instance.get_typed_func::<(u32, u32, u32, u32), ()>(&mut store, "leonx_dispatch")?;
        if let Ok(start) = instance.get_typed_func::<(), ()>(&mut store, "leonx_start") {
            store.set_fuel(self.fuel_per_call)?;
            start.call(&mut store, ())?;
        }
        let name = manifest.name.clone();
        self.resources.push(Resource { manifest, dir, store, memory, alloc, dispatch, faulted: false });
        tracing::info!("resource `{name}` démarrée");
        self.trigger("onResourceStart", &serde_json::json!({ "resource": name }));
        Ok(())
    }

    /// Arrête une resource. Renvoie `false` si elle n'était pas chargée.
    pub fn unload(&mut self, name: &str) -> bool {
        if !self.resources.iter().any(|r| r.manifest.name == name) {
            return false;
        }
        self.trigger("onResourceStop", &serde_json::json!({ "resource": name }));
        self.resources.retain(|r| r.manifest.name != name);
        tracing::info!("resource `{name}` arrêtée");
        true
    }

    /// Recharge une resource depuis le disque (rechargement à chaud).
    pub fn restart(&mut self, name: &str, natives: N) -> Result<()> {
        let dir = self
            .resources
            .iter()
            .find(|r| r.manifest.name == name)
            .map(|r| r.dir.clone())
            .ok_or_else(|| Error::msg(format!("resource `{name}` inconnue")))?;
        self.unload(name);
        self.load(&dir, natives)
    }

    pub fn resources(&self) -> Vec<ResourceInfo> {
        self.resources
            .iter()
            .map(|r| {
                let mut commands: Vec<String> = r.store.data().commands.iter().cloned().collect();
                commands.sort();
                ResourceInfo {
                    name: r.manifest.name.clone(),
                    description: r.manifest.description.clone(),
                    faulted: r.faulted,
                    commands,
                }
            })
            .collect()
    }

    /// Déclenche un événement pour toutes les resources abonnées, puis les
    /// événements qu'elles émettent en retour. Renvoie `true` si une resource
    /// a appelé `CancelEvent` pendant le traitement de cet événement.
    pub fn trigger(&mut self, event: &str, payload: &Value) -> bool {
        for r in &mut self.resources {
            r.store.data_mut().cancelled = false;
        }
        let bytes = serde_json::to_vec(payload).unwrap_or_else(|_| b"null".to_vec());
        let fuel = self.fuel_per_call;
        for r in &mut self.resources {
            if !r.faulted && r.store.data().subscriptions.contains(event) {
                deliver_or_fault(r, fuel, event, &bytes);
            }
        }
        let cancelled = self.resources.iter().any(|r| r.store.data().cancelled);
        self.pump();
        cancelled
    }

    /// `true` si au moins une resource active écoute `event`.
    pub fn has_subscriber(&self, event: &str) -> bool {
        self.resources.iter().any(|r| !r.faulted && r.store.data().subscriptions.contains(event))
    }

    pub fn has_command(&self, name: &str) -> bool {
        self.resources.iter().any(|r| !r.faulted && r.store.data().commands.contains(name))
    }

    /// Exécute une commande enregistrée. Renvoie `false` si aucune resource
    /// ne la gère.
    pub fn run_command(&mut self, name: &str, payload: &Value) -> bool {
        let bytes = serde_json::to_vec(payload).unwrap_or_else(|_| b"null".to_vec());
        let fuel = self.fuel_per_call;
        let event = format!("command:{name}");
        let Some(r) = self
            .resources
            .iter_mut()
            .find(|r| !r.faulted && r.store.data().commands.contains(name))
        else {
            return false;
        };
        deliver_or_fault(r, fuel, &event, &bytes);
        self.pump();
        true
    }

    /// Livre les événements émis par les resources (`emit`) jusqu'à épuisement.
    fn pump(&mut self) {
        let mut queue: VecDeque<(String, Value)> = VecDeque::new();
        let fuel = self.fuel_per_call;
        let mut delivered = 0usize;
        loop {
            for r in &mut self.resources {
                queue.extend(r.store.data_mut().outbox.drain(..));
            }
            let Some((event, payload)) = queue.pop_front() else { break };
            delivered += 1;
            if delivered > MAX_EVENT_CASCADE {
                tracing::error!("cascade d'événements interrompue après {MAX_EVENT_CASCADE} événements (dernier : `{event}`)");
                for r in &mut self.resources {
                    r.store.data_mut().outbox.clear();
                }
                break;
            }
            let bytes = serde_json::to_vec(&payload).unwrap_or_else(|_| b"null".to_vec());
            for r in &mut self.resources {
                if !r.faulted && r.store.data().subscriptions.contains(&event) {
                    deliver_or_fault(r, fuel, &event, &bytes);
                }
            }
        }
    }
}

fn deliver_or_fault<N: Natives>(r: &mut Resource<N>, fuel: u64, event: &str, payload: &[u8]) {
    if let Err(e) = r.deliver(fuel, event, payload) {
        r.faulted = true;
        tracing::error!(
            "resource `{}` en défaut pendant `{event}` : {e:?}\n  → elle ne reçoit plus d'événements ; utilisez `restart {}`",
            r.manifest.name,
            r.manifest.name
        );
    }
}

fn read_guest<T>(caller: &mut Caller<'_, T>, ptr: u32, len: u32) -> Result<Vec<u8>> {
    let memory = caller
        .get_export("memory")
        .and_then(|e| e.into_memory())
        .ok_or_else(|| Error::msg("la resource n'exporte pas `memory`"))?;
    let start = ptr as usize;
    let end = start
        .checked_add(len as usize)
        .ok_or_else(|| Error::msg("pointeur invalide"))?;
    memory
        .data(&caller)
        .get(start..end)
        .map(|b| b.to_vec())
        .ok_or_else(|| Error::msg("accès mémoire hors limites"))
}

fn read_guest_str<T>(caller: &mut Caller<'_, T>, ptr: u32, len: u32) -> Result<String> {
    String::from_utf8(read_guest(caller, ptr, len)?).map_err(|_| Error::msg("chaîne UTF-8 invalide"))
}

fn write_guest<T>(caller: &mut Caller<'_, T>, bytes: &[u8]) -> Result<u32> {
    let alloc = caller
        .get_export("leonx_alloc")
        .and_then(|e| e.into_func())
        .ok_or_else(|| Error::msg("la resource n'exporte pas `leonx_alloc`"))?
        .typed::<u32, u32>(&*caller)?;
    let ptr = alloc.call(&mut *caller, bytes.len() as u32)?;
    let memory = caller
        .get_export("memory")
        .and_then(|e| e.into_memory())
        .ok_or_else(|| Error::msg("la resource n'exporte pas `memory`"))?;
    memory.write(&mut *caller, ptr as usize, bytes)?;
    Ok(ptr)
}

fn define_imports<N: Natives>(linker: &mut Linker<HostCtx<N>>) -> Result<()> {
    linker.func_wrap(
        "leonx",
        "log",
        |mut caller: Caller<'_, HostCtx<N>>, level: u32, ptr: u32, len: u32| -> Result<()> {
            let msg = read_guest_str(&mut caller, ptr, len)?;
            let res = &caller.data().resource;
            match level {
                0 => tracing::debug!(target: "script", "[{res}] {msg}"),
                1 => tracing::info!(target: "script", "[{res}] {msg}"),
                2 => tracing::warn!(target: "script", "[{res}] {msg}"),
                _ => tracing::error!(target: "script", "[{res}] {msg}"),
            }
            Ok(())
        },
    )?;

    linker.func_wrap(
        "leonx",
        "subscribe",
        |mut caller: Caller<'_, HostCtx<N>>, ptr: u32, len: u32| -> Result<()> {
            let event = read_guest_str(&mut caller, ptr, len)?;
            caller.data_mut().subscriptions.insert(event);
            Ok(())
        },
    )?;

    linker.func_wrap(
        "leonx",
        "register_command",
        |mut caller: Caller<'_, HostCtx<N>>, ptr: u32, len: u32| -> Result<()> {
            let name = read_guest_str(&mut caller, ptr, len)?;
            caller.data_mut().commands.insert(name);
            Ok(())
        },
    )?;

    linker.func_wrap(
        "leonx",
        "emit",
        |mut caller: Caller<'_, HostCtx<N>>, np: u32, nl: u32, pp: u32, pl: u32| -> Result<()> {
            let event = read_guest_str(&mut caller, np, nl)?;
            let payload: Value = serde_json::from_slice(&read_guest(&mut caller, pp, pl)?).unwrap_or(Value::Null);
            caller.data_mut().outbox.push((event, payload));
            Ok(())
        },
    )?;

    linker.func_wrap(
        "leonx",
        "call",
        |mut caller: Caller<'_, HostCtx<N>>, np: u32, nl: u32, ap: u32, al: u32| -> Result<u64> {
            let name = read_guest_str(&mut caller, np, nl)?;
            let args: Value = serde_json::from_slice(&read_guest(&mut caller, ap, al)?).unwrap_or(Value::Null);
            let ctx = caller.data_mut();
            let result = match name.as_str() {
                "CancelEvent" => {
                    ctx.cancelled = true;
                    Ok(Value::Null)
                }
                "GetCurrentResourceName" => Ok(Value::String(ctx.resource.clone())),
                _ => {
                    let resource = ctx.resource.clone();
                    ctx.natives.call(&resource, &name, args)
                }
            };
            let result = match result {
                Ok(v) => NativeResult::Ok(v),
                Err(e) => NativeResult::Err(e),
            };
            let bytes = serde_json::to_vec(&result).map_err(|e| Error::msg(e.to_string()))?;
            let ptr = write_guest(&mut caller, &bytes)?;
            Ok(((ptr as u64) << 32) | bytes.len() as u64)
        },
    )?;

    Ok(())
}

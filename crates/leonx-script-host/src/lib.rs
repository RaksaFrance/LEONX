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
//! - `leonx_call_export(name_ptr, name_len, args_ptr, args_len) -> u64`
//!   (optionnel) : exécute un export ; renvoie `(ptr << 32) | len` d'un
//!   résultat JSON `{"ok": ..}` / `{"err": ..}` que l'hôte libère ensuite avec
//! - `leonx_free(ptr, len)` (optionnel)
//!
//! Imports fournis par l'hôte (module `leonx`) :
//! - `log(level, ptr, len)` : 0 = debug, 1 = info, 2 = warn, 3 = error
//! - `subscribe(ptr, len)` : s'abonne à un événement
//! - `register_command(ptr, len)` : déclare une commande de chat / console
//! - `restrict_command(ptr, len)` : réserve une commande déjà déclarée aux joueurs
//!   qui ont la permission `command.<nom>` (le serveur vérifie avant l'appel)
//! - `register_export(ptr, len)` : déclare un export appelable par les autres resources
//! - `emit(name_ptr, name_len, payload_ptr, payload_len)` : `TriggerEvent` local
//! - `call(name_ptr, name_len, args_ptr, args_len) -> u64` : appelle une
//!   *native*. Le résultat JSON `{"ok": ..}` ou `{"err": ".."}` est écrit dans
//!   un tampon réservé avec `leonx_alloc` ; la valeur renvoyée est
//!   `(ptr << 32) | len`.
//! - `call_export(res_ptr, res_len, name_ptr, name_len, args_ptr, args_len) -> u64` :
//!   appelle l'export d'une autre resource (`exports['res']:Name(...)` sur FiveM).
//!   Même convention de retour que `call`.
//!
//! # Protections
//!
//! - **Temps** : chaque appel vers une resource a une durée maximale (watchdog
//!   par epoch : pas de comptage d'instructions, donc pas de surcoût). Une
//!   boucle infinie est interrompue, la resource est mise en défaut et ne
//!   reçoit plus d'événements jusqu'à `restart`.
//! - **Mémoire** : chaque resource a un plafond. Une fuite mémoire met la
//!   resource en défaut au lieu de faire tomber le processus.
//! - **Lenteur** : chaque appel est chronométré ; au-delà d'un seuil, un
//!   avertissement nomme la resource et l'événement (équivalent des « hitch
//!   warnings » de FiveM, mais avec le coupable).
//! - **Cascades** : un événement ne peut pas déclencher plus de
//!   `MAX_EVENT_CASCADE` événements ; les exports circulaires sont refusés.

use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};
use wasmtime::{Caller, Config, Engine, Linker, Memory, Module, Store, StoreLimits, StoreLimitsBuilder, TypedFunc};

pub use wasmtime::{Error, Result};

/// Nombre maximal d'événements traités en cascade par un seul déclenchement
/// (protège contre deux resources qui se renvoient un événement à l'infini).
const MAX_EVENT_CASCADE: usize = 1024;
/// Période du compteur d'epoch utilisé par le watchdog.
const EPOCH_TICK: Duration = Duration::from_millis(5);

/// Limites appliquées à chaque resource.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Durée maximale d'un appel (événement, commande, export, démarrage).
    pub timeout: Duration,
    /// Mémoire maximale d'une resource, en octets.
    pub memory_bytes: usize,
    /// Au-delà de cette durée, un appel est signalé comme lent.
    pub slow_call: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            timeout: Duration::from_millis(500),
            memory_bytes: 64 * 1024 * 1024,
            slow_call: Duration::from_millis(10),
        }
    }
}

impl Limits {
    fn epoch_ticks(&self) -> u64 {
        (self.timeout.as_millis() / EPOCH_TICK.as_millis()).max(1) as u64 + 1
    }
}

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
    /// Resources à démarrer avant celle-ci (par exemple un framework).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependencies: Vec<String>,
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

/// Résultat d'une native ou d'un export, tel qu'il est échangé avec les resources.
#[derive(Serialize, Deserialize, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum NativeResult {
    Ok(Value),
    Err(String),
}

type Registry<N> = RwLock<Vec<Slot<N>>>;

struct Slot<N: Natives> {
    name: String,
    res: Arc<Mutex<Resource<N>>>,
}

pub struct HostCtx<N: Natives> {
    resource: String,
    natives: N,
    subscriptions: HashSet<String>,
    commands: HashSet<String>,
    restricted: HashSet<String>,
    exports: HashSet<String>,
    outbox: Vec<(String, Value)>,
    cancelled: bool,
    store_limits: StoreLimits,
    limits: Limits,
    registry: Weak<Registry<N>>,
}

#[derive(Debug, Clone)]
pub struct ResourceInfo {
    pub name: String,
    pub description: String,
    pub faulted: bool,
    pub commands: Vec<String>,
    pub exports: Vec<String>,
}

/// Mesures de performance d'une resource (commande `perf` du serveur).
#[derive(Debug, Clone, Default)]
pub struct ResourceStats {
    pub name: String,
    pub calls: u64,
    pub total: Duration,
    pub max: Duration,
    pub max_event: String,
    pub memory_bytes: usize,
    pub faulted: bool,
}

#[derive(Default)]
struct Stats {
    calls: u64,
    total: Duration,
    max: Duration,
    max_event: String,
}

struct Resource<N: Natives> {
    manifest: Manifest,
    dir: PathBuf,
    store: Store<HostCtx<N>>,
    memory: Memory,
    alloc: TypedFunc<u32, u32>,
    dispatch: TypedFunc<(u32, u32, u32, u32), ()>,
    call_export: Option<TypedFunc<(u32, u32, u32, u32), u64>>,
    free: Option<TypedFunc<(u32, u32), ()>>,
    faulted: bool,
    stats: Stats,
}

impl<N: Natives> Resource<N> {
    fn write(&mut self, bytes: &[u8]) -> Result<u32> {
        let ptr = self.alloc.call(&mut self.store, bytes.len() as u32)?;
        self.memory.write(&mut self.store, ptr as usize, bytes)?;
        Ok(ptr)
    }

    fn record(&mut self, what: &str, elapsed: Duration) {
        let s = &mut self.stats;
        s.calls += 1;
        s.total += elapsed;
        if elapsed > s.max {
            s.max = elapsed;
            s.max_event = what.to_string();
        }
        let limits = self.store.data().limits;
        if elapsed > limits.slow_call {
            tracing::warn!(
                "appel lent : resource `{}`, `{what}` a pris {:.1} ms (seuil {} ms)",
                self.manifest.name,
                elapsed.as_secs_f64() * 1000.0,
                limits.slow_call.as_millis()
            );
        }
    }

    fn deliver(&mut self, event: &str, payload: &[u8]) -> Result<()> {
        let ticks = self.store.data().limits.epoch_ticks();
        self.store.set_epoch_deadline(ticks);
        let start = Instant::now();
        let result = (|| {
            let name_ptr = self.write(event.as_bytes())?;
            let payload_ptr = self.write(payload)?;
            self.dispatch.call(
                &mut self.store,
                (name_ptr, event.len() as u32, payload_ptr, payload.len() as u32),
            )
        })();
        self.record(event, start.elapsed());
        result
    }

    /// Exécute un export ; renvoie la réponse JSON brute de la resource.
    fn run_export(&mut self, name: &str, args: &[u8]) -> Result<Vec<u8>> {
        let (Some(call), Some(free)) = (self.call_export.clone(), self.free.clone()) else {
            return Err(Error::msg("la resource n'exporte pas `leonx_call_export`"));
        };
        let ticks = self.store.data().limits.epoch_ticks();
        self.store.set_epoch_deadline(ticks);
        let start = Instant::now();
        let result = (|| {
            let name_ptr = self.write(name.as_bytes())?;
            let args_ptr = self.write(args)?;
            let packed = call.call(&mut self.store, (name_ptr, name.len() as u32, args_ptr, args.len() as u32))?;
            let (ptr, len) = ((packed >> 32) as u32, packed as u32);
            let bytes = self
                .memory
                .data(&self.store)
                .get(ptr as usize..ptr as usize + len as usize)
                .ok_or_else(|| Error::msg("réponse d'export hors limites"))?
                .to_vec();
            free.call(&mut self.store, (ptr, len))?;
            Ok(bytes)
        })();
        self.record(&format!("export:{name}"), start.elapsed());
        result
    }

    fn fault(&mut self, during: &str, e: &Error) {
        self.faulted = true;
        let reason = describe_trap(e);
        tracing::error!(
            "resource `{}` en défaut pendant `{during}` : {reason}\n  → elle ne reçoit plus d'événements ; utilisez `restart {}`",
            self.manifest.name,
            self.manifest.name
        );
    }
}

/// Message lisible pour les causes de défaut les plus courantes.
fn describe_trap(e: &Error) -> String {
    if let Some(trap) = e.downcast_ref::<wasmtime::Trap>() {
        return match trap {
            wasmtime::Trap::Interrupt => "délai dépassé (boucle infinie ou calcul trop long)".into(),
            wasmtime::Trap::UnreachableCodeReached => "panique dans le script".into(),
            wasmtime::Trap::StackOverflow => "dépassement de pile (récursion infinie ?)".into(),
            other => format!("{other}"),
        };
    }
    let text = format!("{e:?}");
    if text.contains("memory") && (text.contains("limit") || text.contains("grow")) {
        return "plafond de mémoire atteint (fuite mémoire ?)".into();
    }
    text
}

pub struct ScriptHost<N: Natives> {
    engine: Engine,
    linker: Linker<HostCtx<N>>,
    registry: Arc<Registry<N>>,
    limits: Limits,
    epoch_stop: Arc<AtomicBool>,
}

impl<N: Natives> Drop for ScriptHost<N> {
    fn drop(&mut self) {
        self.epoch_stop.store(true, Ordering::Relaxed);
    }
}

impl<N: Natives> ScriptHost<N> {
    pub fn new(limits: Limits) -> Result<Self> {
        let mut config = Config::new();
        config.epoch_interruption(true);
        let engine = Engine::new(&config)?;

        // Horloge du watchdog : avance l'epoch toutes les 5 ms.
        let epoch_stop = Arc::new(AtomicBool::new(false));
        {
            let engine = engine.clone();
            let stop = epoch_stop.clone();
            std::thread::Builder::new().name("leonx-watchdog".into()).spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(EPOCH_TICK);
                    engine.increment_epoch();
                }
            })?;
        }

        let mut linker = Linker::new(&engine);
        define_imports(&mut linker)?;
        Ok(Self { engine, linker, registry: Arc::new(RwLock::new(Vec::new())), limits, epoch_stop })
    }

    pub fn limits(&self) -> Limits {
        self.limits
    }

    fn slots(&self) -> Vec<Arc<Mutex<Resource<N>>>> {
        self.registry.read().iter().map(|s| s.res.clone()).collect()
    }

    fn find(&self, name: &str) -> Option<Arc<Mutex<Resource<N>>>> {
        self.registry.read().iter().find(|s| s.name == name).map(|s| s.res.clone())
    }

    pub fn is_loaded(&self, name: &str) -> bool {
        self.find(name).is_some()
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
        if self.is_loaded(&manifest.name) {
            return Err(Error::msg(format!("la resource `{}` est déjà chargée", manifest.name)));
        }
        let module = module.0;
        let ctx = HostCtx {
            resource: manifest.name.clone(),
            natives,
            subscriptions: HashSet::new(),
            commands: HashSet::new(),
            restricted: HashSet::new(),
            exports: HashSet::new(),
            outbox: Vec::new(),
            cancelled: false,
            store_limits: StoreLimitsBuilder::new()
                .memory_size(self.limits.memory_bytes)
                .instances(1)
                .memories(1)
                .tables(8)
                .trap_on_grow_failure(true)
                .build(),
            limits: self.limits,
            registry: Arc::downgrade(&self.registry),
        };
        let mut store = Store::new(&self.engine, ctx);
        store.limiter(|ctx| &mut ctx.store_limits);
        store.set_epoch_deadline(self.limits.epoch_ticks());
        let instance = self.linker.instantiate(&mut store, &module)?;
        let memory = instance
            .get_memory(&mut store, "memory")
            .ok_or_else(|| Error::msg("la resource n'exporte pas `memory`"))?;
        let alloc = instance.get_typed_func::<u32, u32>(&mut store, "leonx_alloc")?;
        let dispatch = instance.get_typed_func::<(u32, u32, u32, u32), ()>(&mut store, "leonx_dispatch")?;
        let call_export = instance.get_typed_func::<(u32, u32, u32, u32), u64>(&mut store, "leonx_call_export").ok();
        let free = instance.get_typed_func::<(u32, u32), ()>(&mut store, "leonx_free").ok();
        if let Ok(start) = instance.get_typed_func::<(), ()>(&mut store, "leonx_start") {
            store.set_epoch_deadline(self.limits.epoch_ticks());
            start.call(&mut store, ()).map_err(|e| Error::msg(format!("démarrage : {}", describe_trap(&e))))?;
        }
        let name = manifest.name.clone();
        let res = Resource {
            manifest,
            dir,
            store,
            memory,
            alloc,
            dispatch,
            call_export,
            free,
            faulted: false,
            stats: Stats::default(),
        };
        self.registry.write().push(Slot { name: name.clone(), res: Arc::new(Mutex::new(res)) });
        tracing::info!("resource `{name}` démarrée");
        self.trigger("onResourceStart", &serde_json::json!({ "resource": name }));
        Ok(())
    }

    /// Arrête une resource. Renvoie `false` si elle n'était pas chargée.
    pub fn unload(&mut self, name: &str) -> bool {
        if !self.is_loaded(name) {
            return false;
        }
        self.trigger("onResourceStop", &serde_json::json!({ "resource": name }));
        self.registry.write().retain(|s| s.name != name);
        tracing::info!("resource `{name}` arrêtée");
        true
    }

    /// Recharge une resource depuis le disque (rechargement à chaud).
    pub fn restart(&mut self, name: &str, natives: N) -> Result<()> {
        let dir = self
            .find(name)
            .map(|r| r.lock().dir.clone())
            .ok_or_else(|| Error::msg(format!("resource `{name}` inconnue")))?;
        self.unload(name);
        self.load(&dir, natives)
    }

    pub fn resources(&self) -> Vec<ResourceInfo> {
        self.slots()
            .iter()
            .map(|r| {
                let r = r.lock();
                let mut commands: Vec<String> = r.store.data().commands.iter().cloned().collect();
                commands.sort();
                let mut exports: Vec<String> = r.store.data().exports.iter().cloned().collect();
                exports.sort();
                ResourceInfo {
                    name: r.manifest.name.clone(),
                    description: r.manifest.description.clone(),
                    faulted: r.faulted,
                    commands,
                    exports,
                }
            })
            .collect()
    }

    /// Mesures cumulées depuis le dernier [`reset_stats`](Self::reset_stats).
    pub fn stats(&self) -> Vec<ResourceStats> {
        self.slots()
            .iter()
            .map(|r| {
                let r = r.lock();
                ResourceStats {
                    name: r.manifest.name.clone(),
                    calls: r.stats.calls,
                    total: r.stats.total,
                    max: r.stats.max,
                    max_event: r.stats.max_event.clone(),
                    memory_bytes: r.memory.data_size(&r.store),
                    faulted: r.faulted,
                }
            })
            .collect()
    }

    pub fn reset_stats(&mut self) {
        for r in self.slots() {
            r.lock().stats = Stats::default();
        }
    }

    /// Déclenche un événement pour toutes les resources abonnées, puis les
    /// événements qu'elles émettent en retour. Renvoie `true` si une resource
    /// a appelé `CancelEvent` pendant le traitement de cet événement.
    pub fn trigger(&mut self, event: &str, payload: &Value) -> bool {
        let slots = self.slots();
        let bytes = serde_json::to_vec(payload).unwrap_or_else(|_| b"null".to_vec());
        let mut cancelled = false;
        for slot in &slots {
            let mut r = slot.lock();
            if r.faulted || !r.store.data().subscriptions.contains(event) {
                continue;
            }
            r.store.data_mut().cancelled = false;
            if let Err(e) = r.deliver(event, &bytes) {
                r.fault(event, &e);
            }
            cancelled |= r.store.data().cancelled;
        }
        self.pump(&slots);
        cancelled
    }

    /// Déclenche un événement pour une seule resource (événements de ses
    /// panneaux d'interface : les autres resources ne les voient pas).
    pub fn trigger_resource(&mut self, resource: &str, event: &str, payload: &Value) -> bool {
        let slots: Vec<_> = self.find(resource).into_iter().collect();
        let bytes = serde_json::to_vec(payload).unwrap_or_else(|_| b"null".to_vec());
        let mut cancelled = false;
        for slot in &slots {
            let mut r = slot.lock();
            if r.faulted || !r.store.data().subscriptions.contains(event) {
                continue;
            }
            r.store.data_mut().cancelled = false;
            if let Err(e) = r.deliver(event, &bytes) {
                r.fault(event, &e);
            }
            cancelled |= r.store.data().cancelled;
        }
        let all = self.slots();
        self.pump(&all);
        cancelled
    }

    /// `true` si au moins une resource active écoute `event`.
    pub fn has_subscriber(&self, event: &str) -> bool {
        self.slots().iter().any(|r| {
            let r = r.lock();
            !r.faulted && r.store.data().subscriptions.contains(event)
        })
    }

    pub fn has_command(&self, name: &str) -> bool {
        self.slots().iter().any(|r| {
            let r = r.lock();
            !r.faulted && r.store.data().commands.contains(name)
        })
    }

    /// La commande est réservée aux joueurs ayant la permission `command.<nom>`.
    pub fn command_restricted(&self, name: &str) -> bool {
        // Même resource que celle que choisira `run_command` (la première).
        self.slots()
            .iter()
            .find(|r| {
                let r = r.lock();
                !r.faulted && r.store.data().commands.contains(name)
            })
            .is_some_and(|r| r.lock().store.data().restricted.contains(name))
    }

    /// Exécute une commande enregistrée. Renvoie `false` si aucune resource
    /// ne la gère.
    pub fn run_command(&mut self, name: &str, payload: &Value) -> bool {
        let slots = self.slots();
        let bytes = serde_json::to_vec(payload).unwrap_or_else(|_| b"null".to_vec());
        let event = format!("command:{name}");
        let target = slots.iter().find(|r| {
            let r = r.lock();
            !r.faulted && r.store.data().commands.contains(name)
        });
        let Some(target) = target else { return false };
        {
            let mut r = target.lock();
            if let Err(e) = r.deliver(&event, &bytes) {
                r.fault(&event, &e);
            }
        }
        self.pump(&slots);
        true
    }

    /// Appelle l'export d'une resource depuis l'hôte (console, tests).
    pub fn call_export(&self, resource: &str, name: &str, args: &Value) -> NativeResult {
        let bytes = serde_json::to_vec(args).unwrap_or_else(|_| b"null".to_vec());
        invoke_export(&Arc::downgrade(&self.registry), resource, name, &bytes)
    }

    /// Livre les événements émis par les resources (`emit`) jusqu'à épuisement.
    fn pump(&mut self, slots: &[Arc<Mutex<Resource<N>>>]) {
        let mut queue: VecDeque<(String, Value)> = VecDeque::new();
        let mut delivered = 0usize;
        loop {
            for r in slots {
                queue.extend(r.lock().store.data_mut().outbox.drain(..));
            }
            let Some((event, payload)) = queue.pop_front() else { break };
            delivered += 1;
            if delivered > MAX_EVENT_CASCADE {
                tracing::error!(
                    "cascade d'événements interrompue après {MAX_EVENT_CASCADE} événements (dernier : `{event}`)"
                );
                for r in slots {
                    r.lock().store.data_mut().outbox.clear();
                }
                break;
            }
            let bytes = serde_json::to_vec(&payload).unwrap_or_else(|_| b"null".to_vec());
            for slot in slots {
                let mut r = slot.lock();
                if !r.faulted && r.store.data().subscriptions.contains(&event) {
                    if let Err(e) = r.deliver(&event, &bytes) {
                        r.fault(&event, &e);
                    }
                }
            }
        }
    }
}

/// Exécute l'export `name` de la resource `target`.
fn invoke_export<N: Natives>(registry: &Weak<Registry<N>>, target: &str, name: &str, args: &[u8]) -> NativeResult {
    let Some(registry) = registry.upgrade() else {
        return NativeResult::Err("hôte de scripts arrêté".into());
    };
    let slot = registry.read().iter().find(|s| s.name == target).map(|s| s.res.clone());
    let Some(slot) = slot else {
        return NativeResult::Err(format!("resource `{target}` introuvable ou arrêtée"));
    };
    // Verrou déjà pris = la resource est en train de s'exécuter plus haut
    // dans la pile : appel circulaire (A → B → A), refusé.
    let Some(mut r) = slot.try_lock() else {
        return NativeResult::Err(format!("appel circulaire : `{target}` est déjà en cours d'exécution"));
    };
    if r.faulted {
        return NativeResult::Err(format!("resource `{target}` en défaut"));
    }
    if !r.store.data().exports.contains(name) {
        return NativeResult::Err(format!("`{target}` n'exporte pas `{name}`"));
    }
    match r.run_export(name, args) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| NativeResult::Err(format!("réponse invalide de `{target}`"))),
        Err(e) => {
            r.fault(&format!("export:{name}"), &e);
            NativeResult::Err(format!("`{target}` a planté pendant l'export `{name}`"))
        }
    }
}

fn read_guest<T>(caller: &mut Caller<'_, T>, ptr: u32, len: u32) -> Result<Vec<u8>> {
    let memory = caller
        .get_export("memory")
        .and_then(|e| e.into_memory())
        .ok_or_else(|| Error::msg("la resource n'exporte pas `memory`"))?;
    let start = ptr as usize;
    let end = start.checked_add(len as usize).ok_or_else(|| Error::msg("pointeur invalide"))?;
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

fn return_result<T>(caller: &mut Caller<'_, T>, result: &NativeResult) -> Result<u64> {
    let bytes = serde_json::to_vec(result).map_err(|e| Error::msg(e.to_string()))?;
    let ptr = write_guest(caller, &bytes)?;
    Ok(((ptr as u64) << 32) | bytes.len() as u64)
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
        "restrict_command",
        |mut caller: Caller<'_, HostCtx<N>>, ptr: u32, len: u32| -> Result<()> {
            let name = read_guest_str(&mut caller, ptr, len)?;
            caller.data_mut().restricted.insert(name);
            Ok(())
        },
    )?;

    linker.func_wrap(
        "leonx",
        "register_export",
        |mut caller: Caller<'_, HostCtx<N>>, ptr: u32, len: u32| -> Result<()> {
            let name = read_guest_str(&mut caller, ptr, len)?;
            caller.data_mut().exports.insert(name);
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
            return_result(&mut caller, &result)
        },
    )?;

    linker.func_wrap(
        "leonx",
        "call_export",
        |mut caller: Caller<'_, HostCtx<N>>,
         rp: u32,
         rl: u32,
         np: u32,
         nl: u32,
         ap: u32,
         al: u32|
         -> Result<u64> {
            let target = read_guest_str(&mut caller, rp, rl)?;
            let name = read_guest_str(&mut caller, np, nl)?;
            let args = read_guest(&mut caller, ap, al)?;
            let registry = caller.data().registry.clone();
            let result = invoke_export(&registry, &target, &name, &args);
            return_result(&mut caller, &result)
        },
    )?;

    Ok(())
}

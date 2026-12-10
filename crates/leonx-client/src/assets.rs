//! Assets streamés : téléchargement, vérification et cache.
//!
//! - Cache adressé par empreinte (`%LOCALAPPDATA%\LEONX\cache\assets\<sha256>`) :
//!   un fichier n'y entre qu'après vérification complète, et deux serveurs
//!   qui streament le même fichier ne le téléchargent qu'une fois.
//! - Téléchargements en parallèle, en arrière-plan : le jeu continue.
//! - Reprise : un téléchargement coupé repart d'où il s'était arrêté
//!   (fichier `.part` + en-tête `Range`), au lieu de tout recommencer.
//! - Fichier corrompu ou modifié en route : refusé, jamais chargé.
//! - Taille du cache plafonnée : les fichiers les moins récemment utilisés
//!   et qui ne servent pas au serveur actuel sont supprimés.

use anyhow::{bail, Context};
use leonx_protocol::StreamAsset;
use sha2::{Digest, Sha256};
use std::collections::{HashSet, VecDeque};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tokio::sync::mpsc::UnboundedSender;

/// Téléchargements simultanés.
pub const PARALLEL: usize = 4;
/// Taille maximale du cache d'assets.
pub const CACHE_LIMIT: u64 = 8 * 1024 * 1024 * 1024;
/// Refusé même si le serveur l'annonce (protège le disque du joueur).
const MAX_ASSET_SIZE: u64 = 1024 * 1024 * 1024;
const ATTEMPTS: u32 = 5;

pub fn dir() -> PathBuf {
    crate::resources::cache_dir().join("assets")
}

fn final_path(hash: &str) -> PathBuf {
    dir().join(hash)
}

fn part_path(hash: &str) -> PathBuf {
    dir().join(format!("{hash}.part"))
}

fn valid_hash(h: &str) -> bool {
    h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// Le fichier est déjà dans le cache (vérifié à son arrivée ; la taille
/// est revérifiée ici, l'empreinte à la lecture).
pub fn is_cached(a: &StreamAsset) -> bool {
    valid_hash(&a.hash) && std::fs::metadata(final_path(&a.hash)).map(|m| m.len() == a.size).unwrap_or(false)
}

/// Marque le fichier comme utilisé (pour le nettoyage du cache).
pub fn touch(hash: &str) {
    if let Ok(f) = std::fs::File::options().append(true).open(final_path(hash)) {
        let _ = f.set_modified(SystemTime::now());
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Lit un fichier du cache en vérifiant son empreinte (un fichier abîmé
/// sur le disque est supprimé, il sera retéléchargé).
pub fn read_verified(a: &StreamAsset, max: u64) -> anyhow::Result<Vec<u8>> {
    if a.size > max {
        bail!("fichier trop gros pour être lu par un script ({} octets, {max} au plus)", a.size);
    }
    let path = final_path(&a.hash);
    let bytes = std::fs::read(&path).context("fichier absent du cache")?;
    if hex(&Sha256::digest(&bytes)) != a.hash {
        let _ = std::fs::remove_file(&path);
        bail!("fichier abîmé dans le cache : supprimé, il sera retéléchargé à la prochaine connexion");
    }
    touch(&a.hash);
    Ok(bytes)
}

/// Client HTTP partagé (connexions réutilisées d'un fichier à l'autre).
fn agent() -> &'static ureq::Agent {
    static AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            // Délai entre deux paquets, pas pour tout le fichier (un gros fichier peut être long).
            .timeout_read(Duration::from_secs(30))
            .build()
    })
}

/// Résultat d'un téléchargement.
pub struct Fetched {
    /// Octets déjà présents (reprise d'un téléchargement interrompu).
    pub resumed: u64,
}

/// Erreur passagère : le serveur demande de réessayer plus tard.
#[derive(Debug)]
struct Busy;

impl std::fmt::Display for Busy {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("serveur occupé")
    }
}

impl std::error::Error for Busy {}

/// Télécharge un fichier (avec reprise), vérifie taille et empreinte, puis
/// le range dans le cache. `progress` reçoit les octets reçus au fur et à mesure.
pub fn download(base_url: &str, a: &StreamAsset, progress: &dyn Fn(u64)) -> anyhow::Result<Fetched> {
    if !valid_hash(&a.hash) {
        bail!("empreinte invalide");
    }
    if a.size > MAX_ASSET_SIZE {
        bail!("fichier trop gros ({} Mo)", a.size / (1024 * 1024));
    }
    std::fs::create_dir_all(dir())?;
    let part = part_path(&a.hash);

    // Reprise : on relit ce qui est déjà là pour continuer l'empreinte.
    let mut hasher = Sha256::new();
    let mut have = 0u64;
    if let Ok(mut f) = std::fs::File::open(&part) {
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        if len > 0 && len < a.size {
            let mut buf = vec![0u8; 256 * 1024];
            loop {
                let n = f.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
                have += n as u64;
            }
        }
    }
    if have == 0 || have >= a.size {
        have = 0;
        hasher = Sha256::new();
        let _ = std::fs::remove_file(&part);
    }

    let url = format!("{base_url}/assets/{}", a.hash);
    let mut req = agent().get(&url);
    if have > 0 {
        req = req.set("Range", &format!("bytes={have}-"));
    }
    let resp = match req.call() {
        Ok(r) => r,
        Err(ureq::Error::Status(429 | 503, _)) => return Err(Busy.into()),
        Err(ureq::Error::Status(416, _)) => {
            let _ = std::fs::remove_file(&part);
            bail!("reprise refusée, le téléchargement recommencera");
        }
        Err(e) => return Err(anyhow::Error::new(e).context(url)),
    };
    let resumed = if resp.status() == 206 {
        have
    } else {
        // Le serveur renvoie tout le fichier : on repart de zéro.
        have = 0;
        hasher = Sha256::new();
        0
    };
    let mut out = std::fs::File::options().create(true).write(true).append(resumed > 0).truncate(resumed == 0).open(&part)?;
    let mut reader = resp.into_reader().take(a.size - have + 1);
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n])?;
        hasher.update(&buf[..n]);
        have += n as u64;
        if have > a.size {
            drop(out);
            let _ = std::fs::remove_file(&part);
            bail!("le serveur envoie plus que la taille annoncée : fichier refusé");
        }
        progress(n as u64);
    }
    out.flush()?;
    drop(out);
    if have < a.size {
        // Coupure : le `.part` est gardé pour reprendre.
        bail!("téléchargement interrompu ({have} / {} octets)", a.size);
    }
    if hex(&hasher.finalize()) != a.hash {
        let _ = std::fs::remove_file(&part);
        bail!("empreinte différente de celle annoncée : fichier refusé");
    }
    std::fs::rename(&part, final_path(&a.hash))?;
    Ok(Fetched { resumed })
}

/// Supprime les fichiers les moins récemment utilisés au-delà de `limit`,
/// sauf ceux de `keep`. Renvoie les octets libérés.
pub fn evict(keep: &HashSet<String>, limit: u64) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir()) else { return 0 };
    let mut files: Vec<(SystemTime, u64, PathBuf, bool)> = entries
        .flatten()
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            let name = e.file_name().to_str()?.to_string();
            let hash = name.strip_suffix(".part").unwrap_or(&name);
            if !meta.is_file() || !valid_hash(hash) {
                return None;
            }
            Some((meta.modified().unwrap_or(SystemTime::UNIX_EPOCH), meta.len(), e.path(), keep.contains(hash)))
        })
        .collect();
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    files.sort_by_key(|f| f.0);
    let mut freed = 0;
    for (_, size, path, kept) in files {
        if total <= limit {
            break;
        }
        if !kept && std::fs::remove_file(&path).is_ok() {
            total -= size;
            freed += size;
        }
    }
    freed
}

/// Nouvelles de la file de téléchargement, pour la boucle de jeu.
pub enum AssetEvent {
    Progress(u64),
    Done { asset: StreamAsset, resumed: u64 },
    Failed { asset: StreamAsset, error: String },
}

/// File de téléchargement servie par [`PARALLEL`] fils d'exécution.
#[derive(Clone)]
pub struct Downloader {
    queue: Arc<Mutex<VecDeque<StreamAsset>>>,
    base_url: String,
    events: UnboundedSender<AssetEvent>,
}

impl Downloader {
    pub fn new(base_url: String, events: UnboundedSender<AssetEvent>) -> Self {
        let d = Self { queue: Arc::default(), base_url, events };
        for _ in 0..PARALLEL {
            let worker = d.clone();
            std::thread::spawn(move || worker.run());
        }
        d
    }

    /// Remplace la file d'attente (les téléchargements en cours se terminent).
    pub fn set_queue(&self, assets: Vec<StreamAsset>) {
        *self.queue.lock().unwrap() = assets.into();
    }

    fn run(&self) {
        loop {
            let next = self.queue.lock().unwrap().pop_front();
            let Some(asset) = next else {
                if self.events.is_closed() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
                continue;
            };
            let event = self.fetch_with_retries(asset);
            if self.events.send(event).is_err() {
                return;
            }
        }
    }

    fn fetch_with_retries(&self, asset: StreamAsset) -> AssetEvent {
        let progress = |n| {
            let _ = self.events.send(AssetEvent::Progress(n));
        };
        let mut attempt = 0;
        let mut busy = 0;
        loop {
            match download(&self.base_url, &asset, &progress) {
                Ok(f) => return AssetEvent::Done { asset, resumed: f.resumed },
                // Serveur saturé : on attend notre tour, sans compter d'échec.
                Err(e) if e.is::<Busy>() && busy < 120 => {
                    busy += 1;
                    std::thread::sleep(Duration::from_millis(500));
                }
                Err(e) => {
                    attempt += 1;
                    if attempt >= ATTEMPTS || self.events.is_closed() {
                        return AssetEvent::Failed { asset, error: format!("{e:#}") };
                    }
                    std::thread::sleep(Duration::from_secs(attempt as u64));
                }
            }
        }
    }
}

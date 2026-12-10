//! Streaming d'assets : le dossier `stream/` des resources (équivalent du
//! dossier `stream` de FiveM : modèles, textures, cartes, sons, données).
//!
//! Sur FiveM, beaucoup de crashs viennent des assets streamés : fichiers
//! énormes (textures de 50 Mo), milliers de fichiers, deux resources qui
//! fournissent le même modèle et s'écrasent en silence. Ici, tout est vérifié
//! au démarrage de la resource, **avant** que les joueurs ne téléchargent :
//! - taille maximale par fichier, par resource et pour tout le serveur ;
//! - nombre de fichiers par resource ;
//! - extensions autorisées, noms de fichiers simples (pas d'espace, pas d'accent) ;
//! - liens symboliques refusés (un lien vers `leonx-server.key` publierait la clé) ;
//! - même nom de fichier dans deux resources : la seconde ne démarre pas.
//!
//! Les fichiers sont servis depuis le disque, adressés par leur empreinte
//! SHA-256 : le client sait toujours s'il a la bonne version.

use leonx_protocol::StreamAsset;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const MB: u64 = 1024 * 1024;
/// Profondeur maximale des sous-dossiers de `stream/`.
const MAX_DEPTH: usize = 8;
const MAX_NAME_LEN: usize = 64;

#[derive(Deserialize, Debug, Clone)]
#[serde(default, deny_unknown_fields)]
pub struct StreamingConfig {
    /// Taille maximale d'un fichier, en Mo.
    pub max_file_mb: u64,
    /// Taille maximale du dossier `stream/` d'une resource, en Mo.
    pub max_resource_mb: u64,
    /// Taille maximale de tous les assets du serveur, en Mo.
    pub max_total_mb: u64,
    pub max_files_per_resource: usize,
    /// Extensions autorisées (en minuscules, sans le point).
    pub extensions: Vec<String>,
    /// Téléchargements simultanés, pour tout le serveur.
    pub max_downloads: usize,
    /// Téléchargements simultanés par adresse IP.
    pub max_downloads_per_ip: u32,
}

impl Default for StreamingConfig {
    fn default() -> Self {
        Self {
            max_file_mb: 16,
            max_resource_mb: 512,
            max_total_mb: 4096,
            max_files_per_resource: 2000,
            // Formats de GTA V pour l'instant ; ceux de GTA VI s'ajouteront
            // quand ils seront connus.
            extensions: [
                "ydr", "yft", "ytd", "ydd", "ymap", "ytyp", "ybn", "ycd", "ynv", "ymt", "ypt", "awc", "gfx", "meta",
                "xml", "json", "txt", "png", "jpg", "ogg",
            ]
            .map(String::from)
            .to_vec(),
            max_downloads: 64,
            max_downloads_per_ip: 4,
        }
    }
}

/// Fichier streamé, vérifié.
#[derive(Debug, Clone, PartialEq)]
pub struct AssetFile {
    pub resource: String,
    /// Chemin relatif au dossier `stream/`, avec des `/`.
    pub name: String,
    pub hash: String,
    pub size: u64,
    pub path: PathBuf,
}

impl AssetFile {
    /// Nom du fichier sans dossier, en minuscules : c'est ce nom que le jeu
    /// utilise (un modèle `sultan.yft` reste `sultan` où qu'il soit rangé).
    fn key(&self) -> String {
        self.name.rsplit('/').next().unwrap_or(&self.name).to_ascii_lowercase()
    }

    pub fn to_msg(&self) -> StreamAsset {
        StreamAsset { resource: self.resource.clone(), name: self.name.clone(), hash: self.hash.clone(), size: self.size }
    }
}

/// Empreintes déjà calculées (chemin → taille, date, empreinte) : un
/// `restart` ne relit pas des centaines de Mo inchangés.
#[derive(Default)]
pub struct HashCache(HashMap<PathBuf, (u64, Option<SystemTime>, String)>);

impl HashCache {
    fn hash(&mut self, path: &Path, size: u64, modified: Option<SystemTime>) -> std::io::Result<String> {
        if let Some((s, m, h)) = self.0.get(path) {
            if *s == size && *m == modified && modified.is_some() {
                return Ok(h.clone());
            }
        }
        let mut file = std::fs::File::open(path)?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        let h: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
        self.0.insert(path.to_path_buf(), (size, modified, h.clone()));
        Ok(h)
    }
}

fn valid_component(c: &str) -> bool {
    !c.is_empty()
        && c.len() <= MAX_NAME_LEN
        && !c.starts_with('.')
        && c.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.')
}

/// Lit et vérifie le dossier `stream/` d'une resource. Pas de dossier : aucun asset.
pub fn scan(
    stream_dir: &Path,
    resource: &str,
    cfg: &StreamingConfig,
    cache: &mut HashCache,
) -> Result<Vec<AssetFile>, String> {
    if !stream_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut files = Vec::new();
    let mut total = 0u64;
    // (dossier, chemin relatif, profondeur)
    let mut stack = vec![(stream_dir.to_path_buf(), String::new(), 0usize)];
    while let Some((dir, prefix, depth)) = stack.pop() {
        let entries = std::fs::read_dir(&dir).map_err(|e| format!("{} : {e}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("{} : {e}", dir.display()))?;
            let file_name = entry.file_name();
            let Some(component) = file_name.to_str().filter(|c| valid_component(c)) else {
                return Err(format!(
                    "nom refusé : `{prefix}{}` (lettres sans accent, chiffres, `_`, `-`, `.` ; {MAX_NAME_LEN} caractères au plus)",
                    file_name.to_string_lossy()
                ));
            };
            let name = format!("{prefix}{component}");
            // `symlink_metadata` ne suit pas les liens : un lien n'est jamais publié.
            let meta = std::fs::symlink_metadata(entry.path()).map_err(|e| format!("{name} : {e}"))?;
            if meta.file_type().is_symlink() {
                return Err(format!("lien symbolique refusé : `{name}` (copiez le fichier dans stream/)"));
            }
            if meta.is_dir() {
                if depth + 1 >= MAX_DEPTH {
                    return Err(format!("`{name}` : trop de sous-dossiers ({MAX_DEPTH} au plus)"));
                }
                stack.push((entry.path(), format!("{name}/"), depth + 1));
                continue;
            }
            if !meta.is_file() {
                return Err(format!("`{name}` n'est pas un fichier ordinaire"));
            }
            let ext = component.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
            if !cfg.extensions.iter().any(|e| e.eq_ignore_ascii_case(&ext)) {
                return Err(format!("`{name}` : extension non autorisée (voir [streaming] extensions)"));
            }
            let size = meta.len();
            if size > cfg.max_file_mb * MB {
                return Err(format!(
                    "`{name}` fait {:.1} Mo, plus que max_file_mb = {} : découpez-le ou réduisez les textures",
                    size as f64 / MB as f64,
                    cfg.max_file_mb
                ));
            }
            total += size;
            if total > cfg.max_resource_mb * MB {
                return Err(format!("stream/ dépasse max_resource_mb = {} Mo", cfg.max_resource_mb));
            }
            if files.len() + 1 > cfg.max_files_per_resource {
                return Err(format!("stream/ dépasse max_files_per_resource = {} fichiers", cfg.max_files_per_resource));
            }
            let hash = cache.hash(&entry.path(), size, meta.modified().ok()).map_err(|e| format!("{name} : {e}"))?;
            files.push(AssetFile { resource: resource.to_string(), name, hash, size, path: entry.path() });
        }
    }
    files.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(files)
}

/// Taille lisible : `12 Ko`, `6.0 Mo`.
pub fn human(bytes: u64) -> String {
    if bytes < MB {
        format!("{} Ko", bytes.div_ceil(1024))
    } else {
        format!("{:.1} Mo", bytes as f64 / MB as f64)
    }
}

/// Assets des resources démarrées.
#[derive(Default)]
pub struct Assets {
    by_resource: BTreeMap<String, Vec<AssetFile>>,
}

impl Assets {
    /// Publie les assets d'une resource, sauf conflit ou dépassement du total.
    pub fn add(&mut self, resource: &str, files: Vec<AssetFile>, cfg: &StreamingConfig) -> Result<(), String> {
        let mut seen: HashMap<String, &str> = HashMap::new();
        for f in &files {
            if let Some(first) = seen.insert(f.key(), &f.name) {
                return Err(format!("`{first}` et `{}` ont le même nom : le jeu ne saurait pas lequel charger", f.name));
            }
        }
        for (other, list) in self.by_resource.iter().filter(|(r, _)| r.as_str() != resource) {
            for f in &files {
                if let Some(g) = list.iter().find(|g| g.key() == f.key()) {
                    return Err(format!(
                        "`{}` est déjà streamé par `{other}` (`{}`) : deux resources ne peuvent pas fournir le même \
                         fichier (sur FiveM, l'une écraserait l'autre en silence)",
                        f.name, g.name
                    ));
                }
            }
        }
        let others: u64 = self.by_resource.iter().filter(|(r, _)| r.as_str() != resource).flat_map(|(_, l)| l).map(|f| f.size).sum();
        let mine: u64 = files.iter().map(|f| f.size).sum();
        if others + mine > cfg.max_total_mb * MB {
            return Err(format!("les assets du serveur dépasseraient max_total_mb = {} Mo", cfg.max_total_mb));
        }
        if files.is_empty() {
            self.by_resource.remove(resource);
        } else {
            self.by_resource.insert(resource.to_string(), files);
        }
        Ok(())
    }

    pub fn remove(&mut self, resource: &str) {
        self.by_resource.remove(resource);
    }

    pub fn of(&self, resource: &str) -> &[AssetFile] {
        self.by_resource.get(resource).map(Vec::as_slice).unwrap_or(&[])
    }

    /// Fichier à servir pour une empreinte.
    pub fn find(&self, hash: &str) -> Option<&AssetFile> {
        self.by_resource.values().flatten().find(|f| f.hash == hash)
    }

    /// Nombre de fichiers et taille totale.
    pub fn totals(&self) -> (usize, u64) {
        let all = self.by_resource.values().flatten();
        all.fold((0, 0), |(n, s), f| (n + 1, s + f.size))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("leonx-stream-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn file(&self, name: &str, size: usize) {
            let path = self.0.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, vec![b'x'; size]).unwrap();
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn cfg() -> StreamingConfig {
        StreamingConfig { max_file_mb: 1, max_resource_mb: 2, max_files_per_resource: 5, ..Default::default() }
    }

    #[test]
    fn scans_and_hashes() {
        let d = TempDir::new("ok");
        d.file("sultan.yft", 10);
        d.file("textures/sultan.ytd", 20);
        let mut cache = HashCache::default();
        let files = scan(&d.0, "cars", &cfg(), &mut cache).unwrap();
        let names: Vec<_> = files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["sultan.yft", "textures/sultan.ytd"]);
        let expected: String = Sha256::digest([b'x'; 10]).iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(files[0].hash, expected);
        assert_eq!(files[0].hash.len(), 64);
        assert_eq!(files[1].size, 20);
        // Pas de dossier stream/ : rien, sans erreur.
        assert!(scan(&d.0.join("absent"), "cars", &cfg(), &mut cache).unwrap().is_empty());
    }

    #[test]
    fn refuses_bad_files() {
        let check = |setup: &dyn Fn(&TempDir), expected: &str| {
            let d = TempDir::new(&format!("bad{}", expected.len()));
            setup(&d);
            let err = scan(&d.0, "r", &cfg(), &mut HashCache::default()).unwrap_err();
            assert!(err.contains(expected), "{err}");
        };
        check(&|d| d.file("virus.exe", 1), "extension");
        check(&|d| d.file("sans extension", 1), "nom refusé");
        check(&|d| d.file("modèle.yft", 1), "nom refusé");
        check(&|d| d.file(".cache.yft", 1), "nom refusé");
        check(&|d| d.file("gros.ytd", 1024 * 1024 + 1), "max_file_mb");
        check(&|d| (0..6).for_each(|i| d.file(&format!("f{i}.meta"), 1)), "max_files_per_resource");
        check(
            &|d| (0..3).for_each(|i| d.file(&format!("t{i}.ytd"), 900 * 1024)),
            "max_resource_mb",
        );
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlinks() {
        let d = TempDir::new("link");
        std::os::unix::fs::symlink("/etc/passwd", d.0.join("secret.txt")).unwrap();
        assert!(scan(&d.0, "r", &cfg(), &mut HashCache::default()).unwrap_err().contains("lien"));
    }

    fn asset(resource: &str, name: &str, size: u64) -> AssetFile {
        AssetFile { resource: resource.into(), name: name.into(), hash: format!("{resource}{name}"), size, path: name.into() }
    }

    #[test]
    fn conflicts_and_totals() {
        let cfg = StreamingConfig { max_total_mb: 1, ..Default::default() };
        let mut a = Assets::default();
        a.add("cars", vec![asset("cars", "sultan.yft", 10)], &cfg).unwrap();
        // Même nom (casse et dossier ignorés) dans une autre resource : refusé.
        let err = a.add("cars2", vec![asset("cars2", "modeles/SULTAN.yft", 10)], &cfg).unwrap_err();
        assert!(err.contains("cars"), "{err}");
        // Doublon dans la même resource.
        assert!(a.add("x", vec![asset("x", "a/t.ytd", 1), asset("x", "b/t.ytd", 1)], &cfg).is_err());
        // Total du serveur.
        assert!(a.add("big", vec![asset("big", "big.ytd", 1024 * 1024)], &cfg).is_err());
        // Redémarrer la même resource n'entre pas en conflit avec elle-même.
        a.add("cars", vec![asset("cars", "sultan.yft", 12)], &cfg).unwrap();
        assert_eq!(a.totals(), (1, 12));
        assert!(a.find("carssultan.yft").is_some());
        a.remove("cars");
        assert_eq!(a.totals(), (0, 0));
    }
}

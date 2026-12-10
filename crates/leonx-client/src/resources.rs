//! Téléchargement, vérification et cache des scripts client.

use anyhow::{bail, Context};
use leonx_protocol::ClientResource;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::PathBuf;
use std::time::Duration;

/// Taille maximale acceptée pour un script client.
const MAX_SCRIPT_SIZE: u64 = 16 * 1024 * 1024;

pub fn cache_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir)
        .join("LEONX")
        .join("cache")
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// Renvoie le code du script, depuis le cache ou en le téléchargeant.
/// Le contenu est toujours vérifié avec l'empreinte annoncée par le serveur.
pub fn fetch(http_host: &str, http_port: u16, res: &ClientResource) -> anyhow::Result<Vec<u8>> {
    if res.hash.len() != 64 || !res.hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("empreinte invalide");
    }
    if res.size > MAX_SCRIPT_SIZE {
        bail!("script trop gros ({} octets)", res.size);
    }
    let dir = cache_dir();
    let cached = dir.join(format!("{}.wasm", res.hash));
    if let Ok(bytes) = std::fs::read(&cached) {
        if sha256_hex(&bytes) == res.hash {
            return Ok(bytes);
        }
    }

    let url = format!("http://{http_host}:{http_port}/client/{}.wasm", res.name);
    let resp = ureq::get(&url).timeout(Duration::from_secs(30)).call().with_context(|| url.clone())?;
    let mut bytes = Vec::with_capacity(res.size as usize);
    resp.into_reader().take(MAX_SCRIPT_SIZE + 1).read_to_end(&mut bytes)?;
    if sha256_hex(&bytes) != res.hash {
        bail!("empreinte différente de celle annoncée : fichier refusé");
    }
    if std::fs::create_dir_all(&dir).is_ok() {
        let _ = std::fs::write(&cached, &bytes);
    }
    Ok(bytes)
}

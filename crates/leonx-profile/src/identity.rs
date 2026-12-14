//! Identité du joueur : clé Ed25519 créée au premier lancement.
//!
//! Le fichier (`%APPDATA%\LEONX\identity.key`) est la preuve que vous êtes
//! vous : vos personnages et vos droits sur les serveurs y sont liés. Ne le
//! partagez pas ; sauvegardez-le si vous réinstallez Windows.

use anyhow::{bail, Context};
use leonx_protocol::auth::Identity;
use std::path::PathBuf;

pub fn dir() -> PathBuf {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(std::env::temp_dir)
        .join("LEONX")
}

/// Fichier de clé d'un profil (`default` → `identity.key`).
pub fn path(profile: &str) -> anyhow::Result<PathBuf> {
    if profile.is_empty() || profile.len() > 32 || !profile.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        bail!("nom de profil invalide `{profile}` (lettres, chiffres, - et _)");
    }
    let file = if profile == "default" { "identity.key".to_string() } else { format!("identity-{profile}.key") };
    Ok(dir().join(file))
}

/// Charge la clé du profil, ou la crée. Un fichier abîmé n'est jamais
/// remplacé en silence : ce serait perdre son identité.
pub fn load_or_create(profile: &str) -> anyhow::Result<Identity> {
    let path = path(profile)?;
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let secret = decode_hex(text.trim())
                .with_context(|| format!("{} est abîmé (restaurez votre sauvegarde ou supprimez-le)", path.display()))?;
            Ok(Identity::from_secret(secret))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let id = Identity::generate();
            std::fs::create_dir_all(dir())?;
            let hex: String = id.secret().iter().map(|b| format!("{b:02x}")).collect();
            // Écriture dans un fichier temporaire puis renommage : jamais de clé à moitié écrite.
            let tmp = path.with_extension("tmp");
            std::fs::write(&tmp, hex + "\n")?;
            restrict_permissions(&tmp);
            std::fs::rename(&tmp, &path)?;
            println!("Nouvelle identité créée : {} ({})", id.license(), path.display());
            Ok(id)
        }
        Err(e) => Err(e).with_context(|| format!("lecture de {}", path.display())),
    }
}

fn decode_hex(s: &str) -> anyhow::Result<[u8; 32]> {
    if s.len() != 64 || !s.is_ascii() {
        bail!("64 caractères hexadécimaux attendus");
    }
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16)?;
    }
    Ok(out)
}

#[cfg(unix)]
fn restrict_permissions(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

/// Sous Windows, `%APPDATA%` n'est déjà lisible que par l'utilisateur.
#[cfg(not(unix))]
fn restrict_permissions(_: &std::path::Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_roundtrip_and_profiles() {
        let id = Identity::generate();
        let hex: String = id.secret().iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(decode_hex(&hex).unwrap(), id.secret());
        assert!(decode_hex("zz").is_err());
        assert!(path("../evil").is_err());
        assert!(path("alice").unwrap().ends_with("identity-alice.key"));
    }
}

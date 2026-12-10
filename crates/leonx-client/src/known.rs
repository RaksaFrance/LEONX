//! Empreintes des serveurs déjà rencontrés, comme `known_hosts` de SSH.
//!
//! À la première connexion à un serveur, son empreinte est notée dans
//! `%APPDATA%\LEONX\known_servers.txt`. Aux connexions suivantes, un serveur
//! qui présente une autre empreinte est refusé : quelqu'un pourrait se faire
//! passer pour lui (réseau public, DNS détourné…).

use leonx_net::{from_hex, to_hex, Fingerprint};
use std::path::PathBuf;

pub fn path() -> PathBuf {
    crate::identity::dir().join("known_servers.txt")
}

fn key(server: &str) -> String {
    server.trim().to_ascii_lowercase()
}

/// Lit les lignes `adresse empreinte` (les lignes illisibles sont ignorées).
fn parse(text: &str) -> Vec<(String, Fingerprint)> {
    text.lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .filter_map(|l| {
            let (server, fp) = l.trim().split_once(char::is_whitespace)?;
            Some((key(server), from_hex(fp)?))
        })
        .collect()
}

/// Remplace ou ajoute l'empreinte de `server`, en gardant le reste du fichier.
fn upsert(text: &str, server: &str, fp: &Fingerprint) -> String {
    let k = key(server);
    let mut out: String = text
        .lines()
        .filter(|l| l.trim().split_once(char::is_whitespace).map(|(s, _)| key(s)) != Some(k.clone()))
        .map(|l| format!("{l}\n"))
        .collect();
    if out.is_empty() {
        out.push_str("# Serveurs LEONX connus : adresse, empreinte du certificat\n");
    }
    out.push_str(&format!("{k} {}\n", to_hex(fp)));
    out
}

pub fn lookup(server: &str) -> Option<Fingerprint> {
    let text = std::fs::read_to_string(path()).ok()?;
    let k = key(server);
    parse(&text).into_iter().find(|(s, _)| *s == k).map(|(_, fp)| fp)
}

pub fn remember(server: &str, fp: &Fingerprint) -> anyhow::Result<()> {
    let path = path();
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, upsert(&text, server, fp))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upsert_keeps_other_servers() {
        let a = [1u8; 32];
        let b = [2u8; 32];
        let text = upsert("", "Mon.Serveur:30120", &a);
        let text = upsert(&text, "autre:30120", &b);
        let text = upsert(&text, "mon.serveur:30120", &b);
        let all = parse(&text);
        assert_eq!(all.len(), 2);
        assert!(all.contains(&("autre:30120".into(), b)));
        assert!(all.contains(&("mon.serveur:30120".into(), b)));
        assert!(text.starts_with('#'));
        assert!(parse("n'importe quoi\nx 12\n").is_empty());
    }
}

//! Compte LEONX du joueur (service `leonx-comptes`).
//!
//! Le compte regroupe les clés des PC du joueur, sans mot de passe : chaque
//! demande au service est signée par la clé de ce PC (voir
//! `leonx_protocol::account`). Ce qui est retenu sur le PC :
//! - `compte-<profil>.json` : l'adresse du service et le compte ;
//! - à la création, `secours-<nom>.key` : la clé de secours, à copier hors
//!   du PC (clé USB, papier) puis à effacer d'ici. Elle seule permet de
//!   reprendre le compte si tous ses PC sont perdus ou volés.
//!
//! À chaque connexion à un serveur, le client demande un ticket au service
//! et le joint à sa réponse au défi.

use anyhow::{bail, Context};
use leonx_protocol::account::{self, sign_request, SignedTicket};
use leonx_protocol::auth::Identity;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Ce qui est retenu sur le PC.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Saved {
    pub url: String,
    pub account: String,
    pub name: String,
}

fn file(profile: &str) -> anyhow::Result<PathBuf> {
    // Même règle de nom que le fichier de clé du profil.
    crate::identity::path(profile)?;
    Ok(crate::identity::dir().join(format!("compte-{profile}.json")))
}

pub fn load(profile: &str) -> Option<Saved> {
    serde_json::from_str(&std::fs::read_to_string(file(profile).ok()?).ok()?).ok()
}

pub fn save(profile: &str, s: &Saved) -> anyhow::Result<()> {
    std::fs::create_dir_all(crate::identity::dir())?;
    std::fs::write(file(profile)?, serde_json::to_string_pretty(s)? + "\n")?;
    Ok(())
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Une demande signée au service : `action` et ses champs (dans l'ordre
/// signé), plus d'autres valeurs non signées.
fn post(url: &str, action: &str, id: &Identity, fields: &[(&str, &str)], extra: Value) -> anyhow::Result<Value> {
    let ts = now();
    let values: Vec<&str> = fields.iter().map(|(_, v)| *v).collect();
    let mut body = json!({
        "device": account::hex(&id.public_key()),
        "ts": ts,
        "signature": account::hex(&sign_request(id, action, &values, ts)),
    });
    for (k, v) in fields {
        body[*k] = json!(v);
    }
    if let (Some(b), Value::Object(e)) = (body.as_object_mut(), extra) {
        b.extend(e);
    }
    send(url, action, body)
}

/// Envoie un corps JSON au service ; son message d'erreur devient l'erreur.
fn send(url: &str, action: &str, body: Value) -> anyhow::Result<Value> {
    let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(10)).build();
    let endpoint = format!("{}/v1/{action}", url.trim_end_matches('/'));
    match agent.post(&endpoint).send_json(body) {
        Ok(r) => Ok(r.into_json()?),
        Err(ureq::Error::Status(code, r)) => {
            let msg = r.into_json::<Value>().ok().and_then(|v| v["error"].as_str().map(str::to_string)).unwrap_or_else(|| format!("erreur {code}"));
            bail!("{msg}")
        }
        Err(e) => Err(e).with_context(|| format!("service de comptes injoignable ({url})")),
    }
}

/// Un ticket pour se connecter à un serveur.
pub fn ticket(url: &str, id: &Identity) -> anyhow::Result<(SignedTicket, Saved)> {
    let v = post(url, "ticket", id, &[], Value::Null)?;
    let st = v["ticket"].as_str().and_then(account::ticket_from_hex).context("ticket illisible")?;
    let saved = Saved { url: url.to_string(), account: v["account"].as_str().unwrap_or_default().into(), name: v["name"].as_str().unwrap_or_default().into() };
    Ok((st, saved))
}

/// Crée un compte : renvoie le compte et la clé de secours (nouvelle).
pub fn create(url: &str, id: &Identity, name: &str) -> anyhow::Result<(Saved, Identity)> {
    let rescue = Identity::generate();
    let r = account::hex(&rescue.public_key());
    let v = post(url, "creer", id, &[("name", name), ("recovery", &r)], Value::Null)?;
    let saved = Saved { url: url.to_string(), account: v["account"].as_str().unwrap_or_default().into(), name: v["name"].as_str().unwrap_or_default().into() };
    Ok((saved, rescue))
}

/// Écrit la clé de secours à côté de l'identité. Renvoie le chemin.
pub fn save_rescue(name: &str, rescue: &Identity) -> anyhow::Result<PathBuf> {
    let path = crate::identity::dir().join(format!("secours-{name}.key"));
    std::fs::write(&path, account::hex(&rescue.secret()) + "\n")?;
    Ok(path)
}

/// Ce PC demande à rejoindre un compte : un code à accepter depuis un PC
/// déjà lié.
pub fn request(url: &str, id: &Identity) -> anyhow::Result<String> {
    let v = post(url, "demande", id, &[], Value::Null)?;
    Ok(v["code"].as_str().unwrap_or_default().to_string())
}

/// Accepte le code d'un nouveau PC. Renvoie son empreinte.
pub fn accept(url: &str, id: &Identity, code: &str) -> anyhow::Result<String> {
    let code = code.trim().to_ascii_uppercase().replace('-', "");
    let v = post(url, "accepter", id, &[("code", &code)], Value::Null)?;
    Ok(v["added"].as_str().unwrap_or_default().to_string())
}

pub fn devices(url: &str, id: &Identity) -> anyhow::Result<Value> {
    post(url, "appareils", id, &[], Value::Null)
}

pub fn remove(url: &str, id: &Identity, target: &str) -> anyhow::Result<()> {
    post(url, "retirer", id, &[("target", target)], Value::Null).map(|_| ())
}

/// Secours : la clé de secours (hexadécimal, ou chemin du fichier) lie ce PC
/// au compte `name` et retire tous les autres.
pub fn recover(url: &str, id: &Identity, name: &str, rescue: &str) -> anyhow::Result<String> {
    let text = std::fs::read_to_string(rescue).unwrap_or_else(|_| rescue.to_string());
    let secret = account::key_from_hex(text.trim()).context("clé de secours : 64 caractères hexadécimaux, ou le fichier secours-<nom>.key")?;
    let rescue = Identity::from_secret(secret);
    let ts = now();
    let device = account::hex(&id.public_key());
    let rsig = account::hex(&sign_request(&rescue, "secours", &[name, &device], ts));
    // L'appareil et la clé de secours signent les mêmes champs, à la même heure.
    let body = json!({
        "name": name,
        "device": device,
        "ts": ts,
        "signature": account::hex(&sign_request(id, "secours", &[name, &device], ts)),
        "recovery_signature": rsig,
    });
    Ok(send(url, "secours", body)?["account"].as_str().unwrap_or_default().to_string())
}

/// Date lisible (UTC) pour la liste des appareils.
pub fn date(secs: u64) -> String {
    if secs == 0 {
        return "jamais".into();
    }
    let days = secs / 86400;
    // Jours depuis 1970 → date civile (algorithme de Howard Hinnant).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{d:02}/{m:02}/{y} {:02}:{:02} UTC", secs % 86400 / 3600, secs % 3600 / 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(date(0), "jamais");
        assert_eq!(date(1_800_000_000), "15/01/2027 08:00 UTC");
        assert_eq!(date(951_782_400), "29/02/2000 00:00 UTC");
    }
}

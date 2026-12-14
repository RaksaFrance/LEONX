//! Comptes LEONX centralisés.
//!
//! Un compte regroupe les clés de plusieurs appareils (les clés Ed25519 que
//! chaque PC a déjà, voir [`crate::auth`]). Il n'a **pas de mot de passe** :
//! chaque demande au service de comptes est signée par l'appareil, rien de
//! secret ne passe sur le réseau.
//!
//! - Le service délivre à un appareil lié un **ticket** signé de sa clé :
//!   « l'appareil `device` appartient au compte `account` (`name`) jusqu'à
//!   `expires` ». Le joueur le joint à sa réponse au défi du serveur de jeu.
//! - Le serveur de jeu le vérifie avec la clé publique du service (dans sa
//!   configuration), sans l'appeler : le service peut être lent ou en panne
//!   sans bloquer les connexions des tickets déjà délivrés.
//! - Le ticket ne sert qu'avec la clé de l'appareil : le serveur vérifie que
//!   le joueur a signé son défi avec la clé `device` du ticket. Un ticket
//!   intercepté ne permet pas de se faire passer pour quelqu'un.

use crate::auth::{license_of, Identity};
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};

/// Préfixes signés : une signature de ticket ou de demande ne peut servir à
/// rien d'autre (ni défi de connexion, ni autre sorte de demande).
const TICKET_DOMAIN: &[u8] = b"LEONX-TICKET-v1\0";
const REQUEST_DOMAIN: &[u8] = b"LEONX-ACCOUNT-v1\0";

/// Durée de vie maximale d'un ticket acceptée par un serveur de jeu.
pub const MAX_TICKET_SECS: u64 = 7 * 24 * 3600;
/// Décalage d'horloge toléré entre le service, le joueur et le serveur.
pub const CLOCK_SKEW_SECS: u64 = 300;
/// Taille maximale d'un ticket signé (octets encodés).
pub const MAX_TICKET_LEN: usize = 512;

/// Ce que le service atteste.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Ticket {
    /// Identifiant du compte : `account:` + 32 caractères hexadécimaux.
    pub account: String,
    /// Nom du compte (unique sur le service), affiché en jeu.
    pub name: String,
    /// Clé publique de l'appareil.
    pub device: [u8; 32],
    /// Délivré et valable jusqu'à (secondes depuis 1970, UTC).
    pub issued: u64,
    pub expires: u64,
}

/// Un ticket et la signature du service.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct SignedTicket {
    /// Le [`Ticket`] encodé (postcard) : c'est ce qui est signé.
    pub ticket: Vec<u8>,
    pub signature: Vec<u8>,
}

/// Nouvel identifiant de compte, au hasard.
pub fn new_account_id() -> String {
    let b: [u8; 16] = crate::auth::random_bytes();
    format!("account:{}", hex(&b))
}

/// Un identifiant de compte bien formé ?
pub fn is_account(s: &str) -> bool {
    s.strip_prefix("account:").is_some_and(|h| h.len() == 32 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

/// Un nom de compte valable : 3 à 24 lettres, chiffres, `-` ou `_`.
pub fn is_account_name(s: &str) -> bool {
    (3..=24).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Le service signe un ticket.
pub fn sign_ticket(service: &Identity, t: &Ticket) -> SignedTicket {
    let ticket = postcard::to_stdvec(t).expect("ticket encodable");
    let mut m = TICKET_DOMAIN.to_vec();
    m.extend_from_slice(&ticket);
    SignedTicket { ticket, signature: service.sign(&m) }
}

/// Vérifie un ticket pour l'appareil `device` à l'instant `now` : signé par
/// le service (`service_key`), pour cet appareil, en cours de validité.
pub fn verify_ticket(st: &SignedTicket, service_key: &[u8; 32], device: &[u8; 32], now: u64) -> Result<Ticket, &'static str> {
    if st.ticket.len() > MAX_TICKET_LEN {
        return Err("ticket trop gros");
    }
    let key = VerifyingKey::from_bytes(service_key).map_err(|_| "clé du service de comptes invalide")?;
    let sig = Signature::from_slice(&st.signature).map_err(|_| "signature du ticket invalide")?;
    let mut m = TICKET_DOMAIN.to_vec();
    m.extend_from_slice(&st.ticket);
    key.verify_strict(&m, &sig).map_err(|_| "ticket non signé par le service de comptes")?;
    let t: Ticket = postcard::from_bytes(&st.ticket).map_err(|_| "ticket illisible")?;
    if &t.device != device {
        return Err("ticket d'un autre appareil");
    }
    if !is_account(&t.account) || !is_account_name(&t.name) {
        return Err("ticket mal formé");
    }
    if t.expires <= t.issued || t.expires - t.issued > MAX_TICKET_SECS || t.issued > now + CLOCK_SKEW_SECS {
        return Err("ticket aux dates invalides");
    }
    if now >= t.expires {
        return Err("ticket expiré");
    }
    Ok(t)
}

/// Octets signés par un appareil (ou la clé de secours) pour une demande au
/// service : l'action, ses paramètres et l'heure (le service refuse une
/// demande trop ancienne ou trop en avance).
pub fn request_message(action: &str, fields: &[&str], ts: u64) -> Vec<u8> {
    let mut m = REQUEST_DOMAIN.to_vec();
    m.extend_from_slice(action.as_bytes());
    for f in fields {
        m.push(0);
        m.extend_from_slice(f.as_bytes());
    }
    m.push(0);
    m.extend_from_slice(&ts.to_be_bytes());
    m
}

/// Signe une demande au service.
pub fn sign_request(id: &Identity, action: &str, fields: &[&str], ts: u64) -> Vec<u8> {
    id.sign(&request_message(action, fields, ts))
}

/// Vérifie une demande : signée par `key`, à moins de [`CLOCK_SKEW_SECS`]
/// de `now`.
pub fn verify_request(key: &[u8; 32], action: &str, fields: &[&str], ts: u64, signature: &[u8], now: u64) -> Result<(), &'static str> {
    if ts.abs_diff(now) > CLOCK_SKEW_SECS {
        return Err("demande périmée (vérifiez l'heure de votre PC)");
    }
    let k = VerifyingKey::from_bytes(key).map_err(|_| "clé invalide")?;
    let sig = Signature::from_slice(signature).map_err(|_| "signature invalide")?;
    k.verify_strict(&request_message(action, fields, ts), &sig).map_err(|_| "signature invalide")
}

/// Empreinte d'un appareil, telle qu'affichée (son `license:…`).
pub fn device_id(key: &[u8; 32]) -> String {
    license_of(key)
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn from_hex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 || !s.is_ascii() {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok()).collect()
}

pub fn key_from_hex(s: &str) -> Option<[u8; 32]> {
    from_hex(s)?.try_into().ok()
}

/// Un ticket signé en texte (pour HTTP et les fichiers).
pub fn ticket_to_hex(st: &SignedTicket) -> String {
    hex(&postcard::to_stdvec(st).expect("ticket encodable"))
}

pub fn ticket_from_hex(s: &str) -> Option<SignedTicket> {
    if s.len() > 4 * MAX_TICKET_LEN {
        return None;
    }
    postcard::from_bytes(&from_hex(s)?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ticket(device: &Identity, issued: u64, expires: u64) -> Ticket {
        Ticket { account: new_account_id(), name: "Alice_92".into(), device: device.public_key(), issued, expires }
    }

    #[test]
    fn ticket_roundtrip() {
        let (service, pc) = (Identity::generate(), Identity::generate());
        let t = ticket(&pc, 1000, 1000 + 86400);
        let st = sign_ticket(&service, &t);
        let back = ticket_from_hex(&ticket_to_hex(&st)).unwrap();
        assert_eq!(verify_ticket(&back, &service.public_key(), &pc.public_key(), 2000), Ok(t.clone()));
        // Expiré, pas encore délivré, autre appareil, autre service.
        assert_eq!(verify_ticket(&st, &service.public_key(), &pc.public_key(), 1000 + 86400), Err("ticket expiré"));
        assert!(verify_ticket(&sign_ticket(&service, &ticket(&pc, 5000, 6000)), &service.public_key(), &pc.public_key(), 1000).is_err());
        assert_eq!(verify_ticket(&st, &service.public_key(), &Identity::generate().public_key(), 2000), Err("ticket d'un autre appareil"));
        assert!(verify_ticket(&st, &Identity::generate().public_key(), &pc.public_key(), 2000).is_err());
        // Ticket retouché : signature fausse.
        let mut forged = st.clone();
        let last = forged.ticket.len() - 1;
        forged.ticket[last] ^= 1;
        assert!(verify_ticket(&forged, &service.public_key(), &pc.public_key(), 2000).is_err());
        // Trop long.
        assert!(verify_ticket(&sign_ticket(&service, &ticket(&pc, 0, MAX_TICKET_SECS + 1)), &service.public_key(), &pc.public_key(), 10).is_err());
        // Un ticket signé ne vaut pas réponse à une demande, et inversement.
        assert!(verify_request(&service.public_key(), "ticket", &[], 0, &st.signature, 0).is_err());
    }

    #[test]
    fn requests_are_bound_to_action_fields_and_time() {
        let pc = Identity::generate();
        let sig = sign_request(&pc, "accepter", &["K7QM2P9X"], 1000);
        assert!(verify_request(&pc.public_key(), "accepter", &["K7QM2P9X"], 1000, &sig, 1100).is_ok());
        assert!(verify_request(&pc.public_key(), "accepter", &["AAAAAAAA"], 1000, &sig, 1100).is_err());
        assert!(verify_request(&pc.public_key(), "retirer", &["K7QM2P9X"], 1000, &sig, 1100).is_err());
        assert!(verify_request(&pc.public_key(), "accepter", &["K7QM2P9X"], 1000, &sig, 1000 + CLOCK_SKEW_SECS + 1).is_err());
        assert!(verify_request(&Identity::generate().public_key(), "accepter", &["K7QM2P9X"], 1000, &sig, 1000).is_err());
        // Les champs ne se confondent pas en les découpant autrement.
        let a = sign_request(&pc, "x", &["ab", "c"], 1);
        assert!(verify_request(&pc.public_key(), "x", &["a", "bc"], 1, &a, 1).is_err());
    }

    #[test]
    fn names_and_ids() {
        assert!(is_account(&new_account_id()));
        assert!(!is_account("account:XYZ"));
        assert!(is_account_name("Alice_92") && !is_account_name("al") && !is_account_name("é-toile") && !is_account_name(&"a".repeat(25)));
        assert_eq!(key_from_hex(&hex(&[7; 32])), Some([7; 32]));
        assert!(from_hex("zz").is_none() && from_hex("abc").is_none());
    }
}

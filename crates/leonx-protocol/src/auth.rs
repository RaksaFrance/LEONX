//! Authentification des joueurs.
//!
//! Chaque joueur possède une clé Ed25519 générée sur son PC au premier
//! lancement. Son identifiant (`license:…`, comme sur FiveM) est l'empreinte
//! SHA-256 de la clé publique : il ne dépend pas du pseudo, et personne ne
//! peut le prendre sans voler le fichier de clé.
//!
//! Poignée de main :
//! 1. client → `Hello { protocol, name }`
//! 2. serveur → `Challenge { nonce, password }` : 32 octets aléatoires, neufs
//!    à chaque connexion (une signature capturée ne peut pas être rejouée)
//! 3. client → `Auth { public_key, signature, password }` : signature de
//!    [`challenge_message`]
//! 4. serveur → `Welcome` ou `Rejected`
//!
//! La signature couvre aussi une valeur tirée de la session chiffrée (QUIC /
//! TLS 1.3, voir `leonx-net`) : un intermédiaire qui relaierait le défi vers
//! le vrai serveur a une autre session, donc une autre valeur, et sa
//! signature relayée est refusée.

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use sha2::{Digest, Sha256};

/// Préfixe signé avec le défi : une signature LEONX ne peut servir à rien d'autre.
const DOMAIN: &[u8] = b"LEONX-AUTH-v2\0";

/// Octets à signer pour répondre au défi `nonce`.
/// `binding` : valeur propre à la session chiffrée (vide hors session).
pub fn challenge_message(nonce: &[u8; 32], binding: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(DOMAIN.len() + nonce.len() + binding.len());
    m.extend_from_slice(DOMAIN);
    m.extend_from_slice(nonce);
    m.extend_from_slice(binding);
    m
}

/// Identifiant stable d'un joueur : `license:` + 40 caractères hexadécimaux.
pub fn license_of(public_key: &[u8; 32]) -> String {
    let hash = Sha256::digest(public_key);
    let hex: String = hash.iter().take(20).map(|b| format!("{b:02x}")).collect();
    format!("license:{hex}")
}

/// Vérifie qu'une identité est bien formée (pour les commandes console).
pub fn is_license(s: &str) -> bool {
    s.strip_prefix("license:")
        .is_some_and(|h| h.len() == 40 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

/// Nombres aléatoires du système (défi, nouvelle clé).
pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::getrandom(&mut b).expect("générateur aléatoire du système indisponible");
    b
}

/// Vérifie la réponse au défi. Renvoie l'identifiant du joueur.
pub fn verify(public_key: &[u8; 32], nonce: &[u8; 32], binding: &[u8], signature: &[u8]) -> Result<String, &'static str> {
    let key = VerifyingKey::from_bytes(public_key).map_err(|_| "clé publique invalide")?;
    let sig = Signature::from_slice(signature).map_err(|_| "signature invalide")?;
    // `verify_strict` refuse aussi les clés faibles et les signatures malléables.
    key.verify_strict(&challenge_message(nonce, binding), &sig).map_err(|_| "signature invalide")?;
    Ok(license_of(public_key))
}

/// Clé privée du joueur (côté client).
pub struct Identity {
    key: SigningKey,
}

impl Identity {
    pub fn generate() -> Self {
        Self { key: SigningKey::from_bytes(&random_bytes()) }
    }

    pub fn from_secret(secret: [u8; 32]) -> Self {
        Self { key: SigningKey::from_bytes(&secret) }
    }

    pub fn secret(&self) -> [u8; 32] {
        self.key.to_bytes()
    }

    pub fn public_key(&self) -> [u8; 32] {
        self.key.verifying_key().to_bytes()
    }

    pub fn license(&self) -> String {
        license_of(&self.public_key())
    }

    /// Signe des octets quelconques (tickets et demandes du service de
    /// comptes : chacun a son propre préfixe, voir [`crate::account`]).
    pub fn sign(&self, message: &[u8]) -> Vec<u8> {
        self.key.sign(message).to_bytes().to_vec()
    }

    pub fn sign_challenge(&self, nonce: &[u8; 32], binding: &[u8]) -> Vec<u8> {
        self.key.sign(&challenge_message(nonce, binding)).to_bytes().to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_challenge_is_accepted() {
        let id = Identity::generate();
        let nonce = random_bytes();
        let sig = id.sign_challenge(&nonce, b"session");
        assert_eq!(verify(&id.public_key(), &nonce, b"session", &sig), Ok(id.license()));
        assert!(is_license(&id.license()));
    }

    #[test]
    fn wrong_nonce_or_key_is_refused() {
        let id = Identity::generate();
        let other = Identity::generate();
        let nonce = random_bytes();
        let sig = id.sign_challenge(&nonce, b"session");
        // Relais par un intermédiaire : autre session, autre valeur.
        assert!(verify(&id.public_key(), &nonce, b"autre", &sig).is_err());
        // Rejeu sur une autre connexion (autre défi).
        assert!(verify(&id.public_key(), &random_bytes(), b"session", &sig).is_err());
        // Usurpation : la clé publique d'un autre avec sa propre signature.
        assert!(verify(&other.public_key(), &nonce, b"session", &sig).is_err());
        assert!(verify(&id.public_key(), &nonce, b"session", &sig[..63]).is_err());
    }

    #[test]
    fn license_is_stable() {
        let id = Identity::from_secret([7; 32]);
        assert_eq!(id.license(), Identity::from_secret(id.secret()).license());
        assert!(!is_license("license:XYZ"));
    }
}

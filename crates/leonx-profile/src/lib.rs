//! Profil du joueur sur son PC, partagé par le client et le launcher :
//! - [`identity`] : la clé Ed25519 du PC (`%APPDATA%\LEONX\identity.key`) ;
//! - [`account`] : son compte LEONX et les demandes au service de comptes.

pub mod account;
pub mod identity;

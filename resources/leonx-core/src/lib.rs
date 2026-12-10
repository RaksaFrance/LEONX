//! leonx-core : framework de jeu de rôle pour LEONX, en Rust.
//!
//! Il fournit ce que les autres resources attendent d'un framework, dans
//! l'esprit de QBCore ou ESX sur FiveM (code original) :
//! - personnage chargé à la connexion et sauvegardé en base (SQLite) ;
//! - argent liquide et en banque ;
//! - métiers avec grades et salaires ;
//! - inventaire avec poids maximal.
//!
//! Les autres resources l'utilisent par ses **exports** (voir `server.rs`) et
//! déclarent `dependencies = ["leonx-core"]` dans leur `Cargo.toml`.

#[cfg(any(feature = "server", feature = "client"))]
pub mod shared;

#[cfg(feature = "server")]
mod server;
#[cfg(feature = "server")]
leonx_sdk::resource!(server::start);

#[cfg(feature = "client")]
mod client;
#[cfg(feature = "client")]
leonx_sdk::resource!(client::start);

//! leonx-vehicles : exemple complet d'entités réseau.
//!
//! - Serveur : `/car <modèle>` crée un véhicule (permission `command.car`),
//!   `/dv` le supprime (`command.dv`), `/lock` verrouille le sien. Plaque,
//!   propriétaire et verrou sont des state bags, répliqués aux clients.
//! - Client : `/entrer [place]`, `/sortir`, `/vehicules`. Le serveur valide
//!   chaque entrée (distance, verrou, place libre).

#[cfg(feature = "server")]
mod server;
#[cfg(feature = "server")]
leonx_sdk::resource!(server::start);

#[cfg(feature = "client")]
mod client;
#[cfg(feature = "client")]
leonx_sdk::resource!(client::start);

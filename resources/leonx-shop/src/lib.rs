//! leonx-shop : une supérette construite sur leonx-core.
//!
//! Montre comment une resource utilise un framework : elle ne gère ni
//! l'argent ni l'inventaire elle-même, elle appelle les exports de
//! leonx-core. Toute la validation est faite côté serveur : le client ne
//! fait qu'envoyer « je veux acheter X ».

#[cfg(feature = "server")]
mod server;
#[cfg(feature = "server")]
leonx_sdk::resource!(server::start);

#[cfg(feature = "client")]
mod client;
#[cfg(feature = "client")]
leonx_sdk::resource!(client::start);

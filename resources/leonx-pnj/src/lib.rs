//! leonx-pnj : exemple de PNJ synchronisés.
//!
//! - Au démarrage : un vendeur immobile et quelques passants qui se promènent.
//! - `/pnj` (permission `command.pnj`) : un PNJ de compagnie qui vous suit.
//!   `/pnj stop | suivre | promener | aller <x> <y> | tuer | info`.
//!
//! Les PNJ sont simulés par le joueur le plus proche ; quand personne n'est à
//! côté, par le serveur. Le serveur décide de leur tâche et de leur santé.

#[cfg(feature = "server")]
mod server;
#[cfg(feature = "server")]
leonx_sdk::resource!(server::start);

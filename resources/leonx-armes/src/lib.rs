//! leonx-armes : exemple de combat vérifié par le serveur.
//!
//! - Serveur : un pistolet à l'arrivée ; `/arme <nom> [munitions]`
//!   (permission `command.arme`), `/soigner` (`command.soigner`), `/armes`.
//!   Fil des morts dans le chat, réapparition automatique après 5 s, et une
//!   zone protégée (l'« hôpital », 20 m autour de (100, 100)) où personne ne
//!   peut être blessé ni tirer (le script annule l'événement `weaponDamage`).
//! - Client : `/tirer <joueur> [tete]`, `/viser <pnj>` (tir sur ce que le
//!   client voit) et affichage de la santé.

#[cfg(feature = "server")]
mod server;
#[cfg(feature = "server")]
leonx_sdk::resource!(server::start);

#[cfg(feature = "client")]
mod client;
#[cfg(feature = "client")]
leonx_sdk::resource!(client::start);

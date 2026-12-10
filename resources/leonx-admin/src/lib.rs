//! leonx-admin : modération en jeu.
//!
//! Toutes les commandes sont réservées (`command_restricted`) : un joueur ne
//! peut les utiliser que s'il a la permission `command.<nom>`, donnée par son
//! groupe dans `server.toml` ou avec `group add` dans la console. Un joueur
//! qui a la permission `leonx.immune` ne peut être ni expulsé ni banni par un
//! autre joueur (seulement depuis la console).

#[cfg(feature = "server")]
mod server;
#[cfg(feature = "server")]
leonx_sdk::resource!(server::start);

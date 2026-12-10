//! Resource d'exemple, écrite à 100 % en Rust, avec un côté serveur et un
//! côté client. `cargo xtask build-resources` compile chaque côté à part :
//! le code serveur n'est jamais envoyé aux joueurs.

#[cfg(feature = "server")]
mod server;
#[cfg(feature = "server")]
leonx_sdk::resource!(server::start);

#[cfg(feature = "client")]
mod client;
#[cfg(feature = "client")]
leonx_sdk::resource!(client::start);

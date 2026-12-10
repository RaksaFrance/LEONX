//! leonx-voix : exemple de chat vocal. Le serveur relaie la voix et choisit
//! seul qui l'entend ; cette resource décide des canaux.
//!
//! - Serveur : `/radio <canal>|off` (les canaux 900 à 999 sont réservés aux
//!   services : permission `leonx.radio.services`), `/appel <joueur>`,
//!   `/decrocher`, `/raccrocher`, `/muet <joueur>` (permission `command.muet`).
//! - Client : `/portee` change la portée (chuchoter, parler, crier), `/micro
//!   vad|ptt|off`, `/sourdine <joueur> [%]` (pour soi seul), `/volradio <%>`,
//!   `/effets 3d|radio on|off`, et un panneau indique qui parle.

#[cfg(feature = "server")]
mod server;
#[cfg(feature = "server")]
leonx_sdk::resource!(server::start);

#[cfg(feature = "client")]
mod client;
#[cfg(feature = "client")]
leonx_sdk::resource!(client::start);

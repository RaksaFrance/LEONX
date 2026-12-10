//! Côté client de basic-commands : exécuté chez chaque joueur.

use leonx_sdk::prelude::*;

pub fn start() {
    info!("script client prêt (joueur #{})", client::local_player_id());

    // Commande locale : rien ne part au serveur.
    command("coords", |c| {
        let pos = client::position();
        c.reply(&format!("Tu es en {pos}, {} joueur(s) à proximité", client::players().len()));
    });

    // Aller-retour client → serveur → client.
    command("hello", |c| {
        let msg = if c.args.is_empty() { "salut".to_string() } else { c.args.join(" ") };
        client::trigger_server("hello", json!({ "msg": msg }));
    });
    client::on_server("helloBack", |data: Value| {
        client::add_chat(&format!("Le serveur répond : {}", data["reply"].as_str().unwrap_or("?")));
    });

    on("playerJoined", |e: PlayerJoined| client::notify(&format!("{} vient d'arriver", e.name)));
    on("playerLeft", |e: PlayerLeft| client::notify(&format!("{} est parti", e.name)));
    on("teleported", |e: Teleported| client::notify(&format!("Téléporté en {}", e.pos)));

    // Filtre local : masque les messages en majuscules.
    on("chatMessage", |e: ChatMessage| {
        if e.text.len() > 8 && e.text.chars().all(|c| !c.is_lowercase()) {
            cancel_event();
        }
    });
}

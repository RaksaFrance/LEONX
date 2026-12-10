//! Côté serveur de basic-commands.

use leonx_sdk::prelude::*;

pub fn start() {
    info!("basic-commands démarré ({} joueur(s) en ligne)", server::players().len());

    on("playerJoining", |e: PlayerJoining| {
        let motd = convar("motd", "Bienvenue !");
        e.player().send_chat(&format!("{motd} Tapez /help pour la liste des commandes."));
        server::broadcast(&format!("{} a rejoint la partie", e.name));
    });

    on("playerDropped", |e: PlayerDropped| {
        server::broadcast(&format!("{} est parti ({})", e.name, e.reason));
    });

    // Filtre du chat : `cancel_event` empêche la diffusion du message.
    on("chatMessage", |e: ChatMessage| {
        if e.text.to_lowercase().contains("spam") {
            cancel_event();
            e.player().send_chat("Message bloqué par le filtre.");
        }
    });

    command("help", |c| {
        c.reply("Serveur : /pos, /tp x y z, /players, /me <texte> — client : /coords, /hello [texte]");
    });

    command("pos", |c| match c.player().and_then(Player::position) {
        Some(pos) => c.reply(&format!("Position : {pos}")),
        None => c.reply("Commande réservée aux joueurs."),
    });

    // Réservée : un joueur ordinaire ne doit pas pouvoir se téléporter (permission `command.tp`).
    command_restricted("tp", |c| {
        let coords: Vec<f32> = c.args.iter().filter_map(|a| a.parse().ok()).collect();
        match (c.player(), coords.as_slice()) {
            (Some(p), [x, y, z]) => {
                p.set_position(Vec3::new(*x, *y, *z));
                c.reply("Téléporté.");
            }
            (None, _) => c.reply("Commande réservée aux joueurs."),
            _ => c.reply("Usage : /tp x y z"),
        }
    });

    command("players", |c| {
        let list: Vec<String> = server::players().into_iter().map(|p| format!("#{} {}", p.id(), p.name())).collect();
        c.reply(&format!("{} en ligne : {}", list.len(), list.join(", ")));
    });

    command("me", |c| {
        if let Some(p) = c.player() {
            server::broadcast(&format!("* {} {}", p.name(), c.args.join(" ")));
        }
    });

    // Événement réseau : le client envoie `!event hello {"msg":"salut"}`.
    on_net("hello", |source: Player, data: Value| {
        info!("hello de {} : {data}", source.name());
        source.trigger("helloBack", json!({ "reply": "salut depuis Rust/WASM !", "received": data }));
    });

    // Minuterie : rappel toutes les 5 minutes.
    every(5 * 60 * 1000, || server::broadcast("Rappel : /help pour l'aide."));
}

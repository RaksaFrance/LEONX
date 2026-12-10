use leonx_sdk::combat::{HealthChanged, Target};
use leonx_sdk::prelude::*;
use leonx_sdk::weapons;

pub fn start() {
    // Tir sur un joueur visible, à la position où ce client le voit.
    command("tirer", |c| {
        let Some(id) = c.args.first().and_then(|a| a.parse::<u32>().ok()) else {
            return c.reply("Usage : /tirer <joueur> [tete]");
        };
        let headshot = c.args.iter().any(|a| a == "tete");
        match client::players().into_iter().find(|p| p.id == id) {
            Some(p) => weapons::shoot(Some(Target::Player(id)), p.pos, headshot),
            None => c.reply("Joueur hors de vue."),
        }
    });

    command("viser", |c| {
        let Some(id) = c.args.first().and_then(|a| a.parse::<u32>().ok()) else {
            return c.reply("Usage : /viser <pnj>");
        };
        match Entity(id).position() {
            Some(pos) => weapons::shoot(Some(Target::Entity(id)), pos, false),
            None => c.reply("PNJ hors de vue."),
        }
    });

    command("sante", |c| {
        let h = weapons::health();
        let l = weapons::loadout();
        let ammo = l.slot(&l.current).map(|s| format!(" {}/{}", s.clip, s.ammo)).unwrap_or_default();
        c.reply(&format!("Santé {} (armure {}), en main : {}{ammo}", h.health, h.armor, l.current));
    });

    on("healthChanged", |e: HealthChanged| {
        if e.player == client::local_player_id() && e.health == 0 {
            client::notify("Vous êtes à terre.");
        }
    });
}

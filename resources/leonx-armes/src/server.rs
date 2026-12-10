use leonx_sdk::combat::{self, PlayerDied, WeaponDamage};
use leonx_sdk::prelude::*;
use std::cell::RefCell;

/// Secondes avant la réapparition d'un joueur mort.
const RESPAWN_SECS: u32 = 5;
/// Point de réapparition.
const SPAWN: Vec3 = Vec3::new(0.0, -5.0, 0.0);
/// Zone protégée (hôpital) : personne n'y est blessé, personne n'en tire.
const SAFE_CENTER: Vec3 = Vec3::new(100.0, 100.0, 0.0);
const SAFE_RADIUS: f32 = 20.0;

thread_local! {
    /// Joueurs morts : (joueur, secondes restantes).
    static DEAD: RefCell<Vec<(Player, u32)>> = const { RefCell::new(Vec::new()) };
}

fn in_safe_zone(pos: Option<Vec3>) -> bool {
    pos.is_some_and(|p| {
        let (dx, dy) = (p.x - SAFE_CENTER.x, p.y - SAFE_CENTER.y);
        (dx * dx + dy * dy).sqrt() <= SAFE_RADIUS
    })
}

fn describe(p: Player) -> String {
    let w = p.weapons();
    let h = p.health().unwrap_or_default();
    let list: Vec<String> = w
        .weapons
        .iter()
        .map(|s| match combat::weapon_info(&s.name) {
            Some(i) if i.clip > 0 => format!("{} {}/{}", s.name, s.clip, s.ammo),
            _ => s.name.clone(),
        })
        .collect();
    format!("Santé {}/{} (armure {}) — en main : {} — {}", h.health, h.max_health, h.armor, w.current, list.join(", "))
}

pub fn start() {
    on("playerJoining", |e: PlayerJoining| {
        if let Err(err) = e.player().give_weapon("pistol", 48, false) {
            warn(&format!("pistolet de départ : {err}"));
        }
    });

    command_restricted("arme", |c| {
        let Some(p) = c.player() else { return c.reply("Commande réservée aux joueurs.") };
        let Some(name) = c.args.first() else {
            return c.reply(&format!("Usage : /arme <nom> [munitions]. Armes : {}", combat::weapon_names().join(", ")));
        };
        let ammo: u32 = c.args.get(1).and_then(|a| a.parse().ok()).unwrap_or(120);
        match p.give_weapon(name, ammo, true) {
            Ok(()) => c.reply(&format!("Arme reçue : {name}.")),
            Err(e) => c.reply(&format!("Impossible : {e}")),
        }
    });

    command_restricted("soigner", |c| {
        let Some(p) = c.player() else { return c.reply("Commande réservée aux joueurs.") };
        p.revive(None);
        p.set_armor(100);
        c.reply("Soigné.");
    });

    command("armes", |c| {
        if let Some(p) = c.player() {
            c.reply(&describe(p));
        }
    });

    // Personne n'est blessé dans la zone protégée, ni ne peut tirer depuis.
    on("weaponDamage", |e: WeaponDamage| {
        let target_pos = match (e.victim, e.ped.or(e.vehicle)) {
            (Some(v), _) => Player(v).position(),
            (_, Some(entity)) => Entity(entity).position(),
            _ => None,
        };
        if in_safe_zone(target_pos) || in_safe_zone(e.attacker().position()) {
            cancel_event();
            e.attacker().send_chat("Zone protégée : pas de combat ici.");
        }
    });

    on("playerDied", |e: PlayerDied| {
        let victim = e.player().name();
        let text = match (e.killer, &e.weapon) {
            (Some(k), Some(w)) => format!("{} a tué {victim} ({w})", Player(k).name()),
            _ => format!("{victim} est mort"),
        };
        server::broadcast(&text);
        e.player().send_chat(&format!("Vous êtes mort. Réapparition dans {RESPAWN_SECS} s."));
        DEAD.with(|d| d.borrow_mut().push((e.player(), RESPAWN_SECS)));
    });

    on("pedDied", |e: PedEvent| {
        if let Some(k) = e.killer {
            Player(k).send_chat(&format!("PNJ #{} abattu.", e.ped));
        }
    });

    every(1000, || {
        let ready: Vec<Player> = DEAD.with(|d| {
            let mut d = d.borrow_mut();
            d.iter_mut().for_each(|(_, left)| *left = left.saturating_sub(1));
            let ready = d.iter().filter(|(_, left)| *left == 0).map(|(p, _)| *p).collect();
            d.retain(|(_, left)| *left > 0);
            ready
        });
        for p in ready {
            if p.health().is_some_and(|h| h.dead) {
                p.revive(Some(SPAWN));
                p.send_chat("Vous êtes de retour.");
            }
        }
    });

    on("playerDropped", |e: PlayerDropped| {
        DEAD.with(|d| d.borrow_mut().retain(|(p, _)| p.0 != e.id));
    });
}

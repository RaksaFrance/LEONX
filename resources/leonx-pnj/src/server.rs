use leonx_sdk::entities::PedTask;
use leonx_sdk::prelude::*;
use std::cell::RefCell;
use std::collections::HashMap;

/// Secondes avant de retirer un PNJ mort.
const CORPSE_SECS: u32 = 10;

thread_local! {
    /// PNJ de compagnie : joueur → PNJ (un seul par joueur).
    static PETS: RefCell<HashMap<u32, Entity>> = RefCell::new(HashMap::new());
    /// PNJ morts : (PNJ, secondes restantes avant suppression).
    static CORPSES: RefCell<Vec<(Entity, u32)>> = const { RefCell::new(Vec::new()) };
}

fn pet_of(player: u32) -> Option<Entity> {
    PETS.with(|p| p.borrow().get(&player).copied()).filter(|e| e.exists())
}

fn master_of(ped: Entity) -> Option<Player> {
    PETS.with(|p| p.borrow().iter().find(|(_, e)| **e == ped).map(|(id, _)| Player(*id)))
}

pub fn start() {
    // Le vendeur reste à son comptoir : même son propriétaire réseau ne peut
    // pas l'en éloigner (le serveur refuse les positions hors de sa tâche).
    match entities::create_ped("s_m_m_shopkeeper", Vec3::new(6.0, 6.0, 0.0), 180.0) {
        Ok(v) => v.state().set("nom", "Marcel"),
        Err(e) => warn(&format!("vendeur : {e}")),
    }
    // Des passants qui se promènent autour du point de départ.
    for (i, model) in ["a_m_y_hipster", "a_f_y_tourist", "a_m_m_business", "a_f_m_bevhills"].iter().enumerate() {
        let pos = Vec3::new(i as f32 * 5.0 - 7.5, -10.0, 0.0);
        let spawned = entities::create_ped(model, pos, 0.0).and_then(|p| {
            p.set_task(&PedTask::Wander { center: Some(Vec3::new(0.0, 0.0, 0.0)), radius: 40.0, speed: None })
        });
        if let Err(e) = spawned {
            warn(&format!("passant : {e}"));
        }
    }

    command_restricted("pnj", |c| {
        let Some(p) = c.player() else { return c.reply("Commande réservée aux joueurs.") };
        let action = c.args.first().map(String::as_str).unwrap_or("");
        let follow = PedTask::FollowPlayer { player: p.0, distance: Some(2.0), speed: None };
        if action.is_empty() {
            if pet_of(p.0).is_some() {
                return c.reply("Vous avez déjà un PNJ : /pnj stop | suivre | promener | aller <x> <y> | tuer | info");
            }
            let Some(pos) = p.position() else { return };
            let ped = match entities::create_ped("a_c_retriever", Vec3::new(pos.x + 2.0, pos.y, pos.z), 0.0) {
                Ok(e) => e,
                Err(e) => return c.reply(&format!("Impossible : {e}")),
            };
            let _ = ped.set_task(&follow);
            PETS.with(|m| m.borrow_mut().insert(p.0, ped));
            return c.reply(&format!("PNJ #{} créé : il vous suit.", ped.id()));
        }
        let Some(ped) = pet_of(p.0) else { return c.reply("Vous n'avez pas de PNJ : tapez /pnj") };
        let result = match action {
            "stop" => ped.set_task(&PedTask::Idle).map(|_| "Votre PNJ s'arrête.".to_string()),
            "suivre" => ped.set_task(&follow).map(|_| "Votre PNJ vous suit.".to_string()),
            "promener" => ped
                .set_task(&PedTask::Wander { center: None, radius: 15.0, speed: None })
                .map(|_| "Votre PNJ se promène.".to_string()),
            "aller" => {
                let coords: Vec<f32> = c.args[1..].iter().filter_map(|a| a.parse().ok()).collect();
                match coords[..] {
                    [x, y] => {
                        let z = ped.position().map(|p| p.z).unwrap_or(0.0);
                        ped.set_task(&PedTask::GoTo { target: Vec3::new(x, y, z), speed: Some(4.0) })
                            .map(|_| format!("Votre PNJ court vers ({x}, {y})."))
                    }
                    _ => Err("usage : /pnj aller <x> <y>".to_string()),
                }
            }
            "tuer" => ped.set_health(0).map(|_| "Coup fatal.".to_string()),
            "info" => match ped.info() {
                Some(i) => Ok(format!(
                    "PNJ #{} à ({:.1}, {:.1}) : {:?}",
                    i.id,
                    i.pos.x,
                    i.pos.y,
                    i.ped.map(|p| (p.health, p.task))
                )),
                None => Err("introuvable".to_string()),
            },
            other => Err(format!("action inconnue `{other}`")),
        };
        match result {
            Ok(msg) | Err(msg) => c.reply(&msg),
        }
    });

    on("pedTaskDone", |e: PedEvent| {
        if let Some(master) = master_of(e.entity()) {
            master.send_chat("Votre PNJ est arrivé.");
        }
    });

    on("pedDied", |e: PedEvent| {
        if let Some(master) = master_of(e.entity()) {
            master.send_chat(&format!("Votre PNJ est mort ; il disparaîtra dans {CORPSE_SECS} s."));
            PETS.with(|m| m.borrow_mut().retain(|_, p| *p != e.entity()));
        }
        CORPSES.with(|c| c.borrow_mut().push((e.entity(), CORPSE_SECS)));
    });

    // Retire les corps au bout de quelques secondes.
    every(1000, || {
        CORPSES.with(|c| {
            c.borrow_mut().retain_mut(|(ped, left)| {
                *left -= 1;
                if *left == 0 {
                    ped.delete();
                }
                *left > 0
            })
        });
    });

    on("playerDropped", |e: PlayerDropped| {
        if let Some(ped) = PETS.with(|m| m.borrow_mut().remove(&e.id)) {
            ped.delete();
        }
    });

    info!("leonx-pnj prêt : 1 vendeur, 4 passants");
}

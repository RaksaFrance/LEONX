use leonx_sdk::prelude::*;
use std::cell::RefCell;
use std::collections::HashMap;
use leonx_sdk::vehicles::VehicleDestroyed;

/// Secondes avant de retirer une épave.
const WRECK_SECS: u32 = 30;

thread_local! {
    /// Identifiant du joueur → véhicule qu'il a fait apparaître (un seul à la
    /// fois : pas d'accumulation de véhicules abandonnés).
    static SPAWNED: RefCell<HashMap<String, Entity>> = RefCell::new(HashMap::new());
    /// Épaves : (véhicule, secondes avant de les retirer).
    static WRECKS: RefCell<Vec<(Entity, u32)>> = const { RefCell::new(Vec::new()) };
}

pub fn start() {
    command_restricted("car", |c| {
        let Some(p) = c.player() else { return c.reply("Commande réservée aux joueurs.") };
        let model = c.args.first().map(String::as_str).unwrap_or("sultan");
        let Some(pos) = p.position() else { return };
        let license = p.identity();

        // Remplace le véhicule précédent du joueur.
        if let Some(old) = SPAWNED.with(|s| s.borrow_mut().remove(&license)) {
            old.delete();
        }
        let spawn = Vec3::new(pos.x + 3.0, pos.y, pos.z);
        let vehicle = match entities::create_vehicle(model, spawn, 0.0) {
            Ok(v) => v,
            Err(e) => return c.reply(&format!("Impossible : {e}")),
        };
        let plate = format!("LX{:05}", vehicle.id());
        vehicle.state().set("plate", &plate);
        vehicle.state().set("owner", &license);
        vehicle.set_locked(false);
        SPAWNED.with(|s| s.borrow_mut().insert(license, vehicle));
        global_state().set("vehicles", SPAWNED.with(|s| s.borrow().len()));

        if let Err(e) = p.put_in_vehicle(vehicle, 0) {
            c.reply(&format!("Véhicule créé mais impossible d'y monter : {e}"));
        }
        info!("{} fait apparaître {model} ({plate})", p.name());
    });

    command_restricted("dv", |c| {
        let Some(p) = c.player() else { return c.reply("Commande réservée aux joueurs.") };
        let target = p.vehicle().map(|(v, _)| v).or_else(|| {
            p.position().and_then(|pos| entities::closest_vehicle(pos, 5.0)).map(|v| v.entity())
        });
        match target {
            Some(v) => {
                SPAWNED.with(|s| s.borrow_mut().retain(|_, e| *e != v));
                v.delete();
                global_state().set("vehicles", SPAWNED.with(|s| s.borrow().len()));
                c.reply("Véhicule supprimé.");
            }
            None => c.reply("Aucun véhicule à proximité."),
        }
    });

    // Verrouille / déverrouille son propre véhicule (ou n'importe lequel avec
    // la permission `leonx.vehicles.anylock`).
    command("lock", |c| {
        let Some(p) = c.player() else { return c.reply("Commande réservée aux joueurs.") };
        let target = p.vehicle().map(|(v, _)| v).or_else(|| {
            p.position().and_then(|pos| entities::closest_vehicle(pos, 10.0)).map(|v| v.entity())
        });
        let Some(v) = target else { return c.reply("Aucun véhicule à proximité.") };
        let owner: Option<String> = v.state().get("owner");
        if owner.as_deref() != Some(p.identity().as_str()) && !p.is_allowed("leonx.vehicles.anylock") {
            return c.reply("Ce n'est pas votre véhicule.");
        }
        let locked = !v.is_locked();
        v.set_locked(locked);
        c.reply(if locked { "Véhicule verrouillé." } else { "Véhicule déverrouillé." });
    });

    on("enteredVehicle", |e: VehicleSeat| {
        let plate: Option<String> = e.vehicle().state().get("plate");
        if e.seat == 0 {
            if let Some(plate) = plate {
                Player(e.source).send_chat(&format!("Vous conduisez le véhicule {plate}."));
            }
        }
    });

    // Un joueur qui part emporte son véhicule.
    on("playerDropped", |e: PlayerDropped| {
        if let Some(v) = SPAWNED.with(|s| s.borrow_mut().remove(&e.account.clone().unwrap_or_else(|| e.license.clone()))) {
            v.delete();
            global_state().set("vehicles", SPAWNED.with(|s| s.borrow().len()));
        }
    });

    // Réparation : le véhicule où l'on est, sinon le plus proche.
    command_restricted("reparer", |c| {
        let Some(p) = c.player() else { return c.reply("Commande réservée aux joueurs.") };
        let v = p.vehicle().map(|(v, _)| v).or_else(|| {
            p.position().and_then(|pos| entities::closest_vehicle(pos, 10.0)).map(|v| v.entity())
        });
        match v {
            Some(v) => match v.repair() {
                Ok(()) => {
                    WRECKS.with(|w| w.borrow_mut().retain(|(x, _)| *x != v));
                    c.reply("Véhicule réparé.")
                }
                Err(e) => c.reply(&format!("Impossible : {e}")),
            },
            None => c.reply("Aucun véhicule à moins de 10 m."),
        }
    });

    on("vehicleDestroyed", |e: VehicleDestroyed| {
        let plate: String = e.entity().state().get("plate").unwrap_or_else(|| "?".into());
        let by = e.attacker.map(|a| format!(" par {}", Player(a).name())).unwrap_or_default();
        server::broadcast(&format!("Le véhicule {plate} a été détruit{by}."));
        WRECKS.with(|w| w.borrow_mut().push((e.entity(), WRECK_SECS)));
    });

    // Les épaves disparaissent au bout d'un moment (et libèrent la place).
    every(1000, || {
        let gone: Vec<Entity> = WRECKS.with(|w| {
            let mut w = w.borrow_mut();
            w.iter_mut().for_each(|(_, left)| *left = left.saturating_sub(1));
            let gone = w.iter().filter(|(_, left)| *left == 0).map(|(v, _)| *v).collect();
            w.retain(|(_, left)| *left > 0);
            gone
        });
        for v in gone {
            v.delete();
            SPAWNED.with(|s| s.borrow_mut().retain(|_, x| *x != v));
            global_state().set("vehicles", SPAWNED.with(|s| s.borrow().len()));
        }
    });

    global_state().set("vehicles", 0);
    info!("leonx-vehicles prêt");
}

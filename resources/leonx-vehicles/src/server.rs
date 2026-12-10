use leonx_sdk::prelude::*;
use std::cell::RefCell;
use std::collections::HashMap;

thread_local! {
    /// Identifiant du joueur → véhicule qu'il a fait apparaître (un seul à la
    /// fois : pas d'accumulation de véhicules abandonnés).
    static SPAWNED: RefCell<HashMap<String, Entity>> = RefCell::new(HashMap::new());
}

pub fn start() {
    command_restricted("car", |c| {
        let Some(p) = c.player() else { return c.reply("Commande réservée aux joueurs.") };
        let model = c.args.first().map(String::as_str).unwrap_or("sultan");
        let Some(pos) = p.position() else { return };
        let license = p.license();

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
        if owner.as_deref() != Some(p.license().as_str()) && !p.is_allowed("leonx.vehicles.anylock") {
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
        if let Some(v) = SPAWNED.with(|s| s.borrow_mut().remove(&e.license)) {
            v.delete();
            global_state().set("vehicles", SPAWNED.with(|s| s.borrow().len()));
        }
    });

    global_state().set("vehicles", 0);
    info!("leonx-vehicles prêt");
}

use leonx_sdk::prelude::*;

pub fn start() {
    command("entrer", |c| {
        let seat: u8 = c.args.first().and_then(|s| s.parse().ok()).unwrap_or(0);
        match entities::closest_vehicle(client::position(), 10.0) {
            Some(v) => client::enter_vehicle(v.entity(), seat),
            None => c.reply("Aucun véhicule à moins de 10 m."),
        }
    });

    command("sortir", |c| match client::vehicle() {
        Some(_) => client::leave_vehicle(),
        None => c.reply("Vous n'êtes pas dans un véhicule."),
    });

    command("vehicules", |c| {
        let me = client::position();
        let list = entities::all(Some(entities::Kind::Vehicle));
        if list.is_empty() {
            return c.reply("Aucun véhicule à portée.");
        }
        let total: Option<u64> = global_state().get("vehicles");
        c.reply(&format!("{} véhicule(s) à portée ({} sur le serveur) :", list.len(), total.unwrap_or(0)));
        for v in list {
            let plate: String = v.entity().state().get("plate").unwrap_or_else(|| "?".into());
            let lock = if v.entity().is_locked() { "verrouillé" } else { "ouvert" };
            let (dx, dy) = (v.pos.x - me.x, v.pos.y - me.y);
            let free = v.seats.iter().filter(|s| s.is_none()).count();
            c.reply(&format!(
                "  #{} {} {plate} à {:.0} m, {lock}, {free}/{} place(s) libre(s)",
                v.id,
                v.model,
                (dx * dx + dy * dy).sqrt(),
                v.seats.len()
            ));
        }
    });

    on("enteredVehicle", |e: VehicleSeat| {
        let plate: String = e.vehicle().state().get("plate").unwrap_or_default();
        let place = if e.seat == 0 { "au volant".to_string() } else { format!("passager (place {})", e.seat) };
        client::notify(&format!("Véhicule {plate} : {place}"));
    });

    // Le serveur a changé le verrou d'un véhicule proche : on prévient.
    on("stateBagChanged", |e: StateBagChanged| {
        if e.key == "locked" {
            if let Some(id) = e.bag.get("entity").and_then(Value::as_u64) {
                let plate: String = Entity(id as u32).state().get("plate").unwrap_or_default();
                let what = if e.value == json!(true) { "verrouillé" } else { "déverrouillé" };
                client::notify(&format!("Véhicule {plate} {what}"));
            }
        }
    });
}

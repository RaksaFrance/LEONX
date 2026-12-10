//! Côté client de leonx-core : garde une copie locale du personnage pour
//! l'affichage, sans aller-retour avec le serveur.

use crate::shared::*;
use leonx_sdk::prelude::*;
use std::cell::RefCell;

thread_local! {
    static DATA: RefCell<Option<PlayerData>> = const { RefCell::new(None) };
}

pub fn start() {
    client::on_server("leonx:playerLoaded", |d: PlayerData| {
        client::notify(&format!(
            "Personnage chargé : {} — {} $ liquide, {} $ en banque",
            d.job_label(),
            d.cash,
            d.bank
        ));
        DATA.with(|data| *data.borrow_mut() = Some(d));
    });

    client::on_server("leonx:playerUpdated", |d: PlayerData| {
        if let Some(old) = DATA.with(|data| data.borrow().clone()) {
            for account in [Account::Cash, Account::Bank] {
                let diff = d.balance(account) - old.balance(account);
                if diff != 0 {
                    client::notify(&format!("{diff:+} $ ({})", account.label()));
                }
            }
            if d.job != old.job || d.grade != old.grade {
                client::notify(&format!("Nouveau métier : {}", d.job_label()));
            }
        }
        DATA.with(|data| *data.borrow_mut() = Some(d));
    });

    // Affichage local, sans requête au serveur.
    command("hud", |c| match DATA.with(|data| data.borrow().clone()) {
        Some(d) => c.reply(&format!(
            "{} | {} | {} $ liquide | {} $ banque | {:.1} kg",
            d.name,
            d.job_label(),
            d.cash,
            d.bank,
            d.weight() as f32 / 1000.0
        )),
        None => c.reply("Personnage pas encore chargé."),
    });

    // Les autres scripts client peuvent lire le personnage local.
    export("GetPlayerData", |_: Value| Ok(DATA.with(|data| data.borrow().clone())));
}

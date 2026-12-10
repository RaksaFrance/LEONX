//! Côté client de leonx-core : garde une copie locale du personnage pour
//! l'affichage, sans aller-retour avec le serveur.

use crate::shared::*;
use leonx_sdk::prelude::*;
use std::cell::RefCell;

thread_local! {
    static DATA: RefCell<Option<PlayerData>> = const { RefCell::new(None) };
    /// HUD affiché (`/hud` le masque ou le réaffiche).
    static HUD: RefCell<bool> = const { RefCell::new(true) };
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
        refresh_hud();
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
        refresh_hud();
    });

    // `/hud` masque ou réaffiche le HUD.
    command("hud", |c| {
        let visible = HUD.with(|h| {
            let mut h = h.borrow_mut();
            *h = !*h;
            *h
        });
        if visible {
            refresh_hud();
        } else {
            ui::hide("hud");
        }
        c.reply(if visible { "HUD affiché." } else { "HUD masqué." });
    });

    // Les autres scripts client peuvent lire le personnage local.
    export("GetPlayerData", |_: Value| Ok(DATA.with(|data| data.borrow().clone())));
}

/// HUD en haut à droite : nom, métier, argent, poids porté.
fn refresh_hud() {
    if !HUD.with(|h| *h.borrow()) {
        return;
    }
    let Some(d) = DATA.with(|data| data.borrow().clone()) else { return };
    let load = d.weight() as f32 / MAX_WEIGHT as f32;
    let panel = ui::Panel::new("hud")
        .anchor(ui::Anchor::TopRight)
        .node(ui::Node::styled(d.name.clone(), ui::TextStyle::Title))
        .text(d.job_label())
        .node(ui::Node::Row {
            children: vec![
                ui::Node::styled(format!("{} $", d.cash), ui::TextStyle::Success),
                ui::Node::styled(format!("banque {} $", d.bank), ui::TextStyle::Muted),
            ],
        })
        .node(ui::Node::progress(load, format!("{:.1} kg", d.weight() as f32 / 1000.0)));
    if let Err(e) = ui::show(&panel) {
        warn(&format!("HUD : {e}"));
    }
}

use leonx_sdk::prelude::*;
use leonx_sdk::voice::{self, CallEvent};
use std::cell::RefCell;

/// Canaux réservés aux services (police, secours…).
const SERVICES: std::ops::RangeInclusive<u32> = 900..=999;
/// Secondes pour décrocher.
const RING_SECS: u32 = 30;

thread_local! {
    /// Appels qui sonnent : (appelant, appelé, secondes restantes).
    static RINGING: RefCell<Vec<(Player, Player, u32)>> = const { RefCell::new(Vec::new()) };
}

/// Joueur désigné par son numéro ou son pseudo.
fn target(c: &CommandCtx, usage: &str) -> Option<Player> {
    let found = c.args.first().and_then(|arg| {
        let id = arg.parse::<u32>().ok();
        server::players().into_iter().find(|p| Some(p.0) == id || p.name().eq_ignore_ascii_case(arg))
    });
    if found.is_none() {
        c.reply(usage);
    }
    found
}

pub fn start() {
    command("radio", |c| {
        let Some(p) = c.player() else { return c.reply("Commande réservée aux joueurs.") };
        let usage = "Usage : /radio <canal> ou /radio off";
        let channel = match c.args.first().map(String::as_str) {
            Some("off") => None,
            Some(a) => match a.parse::<u32>() {
                Ok(ch) => Some(ch),
                Err(_) => return c.reply(usage),
            },
            None => return c.reply(usage),
        };
        // Le client ne peut pas se mettre lui-même sur un canal : c'est ici
        // que se décide l'accès, par exemple à la radio de la police.
        if channel.is_some_and(|ch| SERVICES.contains(&ch)) && !p.is_allowed("leonx.radio.services") {
            return c.reply("Canal réservé aux services.");
        }
        match (p.set_radio(channel), channel) {
            (Ok(()), Some(ch)) => {
                let n = voice::radio_members(ch).len();
                c.reply(&format!("Radio sur le canal {ch} ({n} personne(s)). Parlez avec la touche radio."))
            }
            (Ok(()), None) => c.reply("Radio éteinte."),
            (Err(e), _) => c.reply(&format!("Impossible : {e}")),
        }
    });

    command("appel", |c| {
        let Some(me) = c.player() else { return c.reply("Commande réservée aux joueurs.") };
        let Some(to) = target(&c, "Usage : /appel <numéro ou pseudo> (joueur connecté)") else { return };
        if to == me {
            return c.reply("Vous ne pouvez pas vous appeler vous-même.");
        }
        RINGING.with(|r| {
            let mut r = r.borrow_mut();
            r.retain(|(from, _, _)| *from != me);
            r.push((me, to, RING_SECS));
        });
        to.send_chat(&format!("{} vous appelle : /decrocher ou /raccrocher", me.name()));
        c.reply(&format!("Appel de {}…", to.name()));
    });

    command("decrocher", |c| {
        let Some(me) = c.player() else { return };
        let caller = RINGING.with(|r| {
            let mut r = r.borrow_mut();
            let i = r.iter().position(|(_, to, _)| *to == me)?;
            Some(r.remove(i).0)
        });
        let Some(caller) = caller else { return c.reply("Personne ne vous appelle.") };
        match voice::start_call(&[caller, me]) {
            Ok(id) => info!("appel #{id} : {} et {}", caller.name(), me.name()),
            Err(e) => c.reply(&format!("Impossible : {e}")),
        }
    });

    command("raccrocher", |c| {
        let Some(me) = c.player() else { return };
        let refused = RINGING.with(|r| {
            let mut r = r.borrow_mut();
            let before = r.len();
            r.retain(|(from, to, _)| {
                if *to == me {
                    from.send_chat(&format!("{} ne répond pas.", me.name()));
                }
                *from != me && *to != me
            });
            before != r.len()
        });
        if me.voice().is_some_and(|v| v.call.is_some()) {
            me.leave_call();
        } else if !refused {
            c.reply("Aucun appel en cours.");
        }
    });

    command_restricted("muet", |c| {
        let Some(p) = target(&c, "Usage : /muet <numéro ou pseudo> (joueur connecté)") else { return };
        let muted = !p.voice().is_some_and(|v| v.muted);
        p.set_voice_muted(muted);
        p.send_chat(if muted { "Un modérateur vous a rendu muet." } else { "Vous pouvez de nouveau parler." });
        c.reply(&format!("{} : muet {}", p.name(), if muted { "oui" } else { "non" }));
    });

    on("callStarted", |e: CallEvent| {
        for id in e.players {
            Player(id).send_chat("Appel en cours. /raccrocher pour terminer.");
        }
    });

    on("callEnded", |e: CallEvent| {
        for id in e.players {
            Player(id).send_chat("Appel terminé.");
        }
    });

    on("playerDropped", |e: PlayerDropped| {
        RINGING.with(|r| r.borrow_mut().retain(|(from, to, _)| from.0 != e.id && to.0 != e.id));
    });

    // Sonnerie sans réponse.
    every(1000, || {
        RINGING.with(|r| {
            r.borrow_mut().retain_mut(|(from, to, left)| {
                *left = left.saturating_sub(1);
                if *left == 0 {
                    from.send_chat(&format!("{} ne répond pas.", to.name()));
                }
                *left > 0
            })
        });
    });
}

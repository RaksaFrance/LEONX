use leonx_sdk::prelude::*;
use leonx_sdk::voice::{self, LocalVoice, VoiceTalking};
use std::cell::RefCell;

thread_local! {
    /// Joueurs qui parlent : (id, canal).
    static TALKING: RefCell<Vec<(u32, String)>> = const { RefCell::new(Vec::new()) };
}

fn label(target: &str) -> &'static str {
    match target {
        "radio" => "radio",
        "call" => "téléphone",
        _ => "proche",
    }
}

/// Panneau « voix » : portée, radio, appel, et qui parle.
fn refresh() {
    let v = voice::state();
    let mut status = format!("Voix {} m", v.range());
    if let Some(r) = v.radio {
        status.push_str(&format!(" — radio {r}"));
    }
    if v.call.is_some() {
        status.push_str(" — en appel");
    }
    let mut panel = ui::Panel::new("voix").anchor(ui::Anchor::BottomLeft).node(ui::Node::styled(
        if v.muted { "Micro coupé par le serveur".to_string() } else { status },
        if v.muted { ui::TextStyle::Danger } else { ui::TextStyle::Muted },
    ));
    let names: Vec<(u32, String)> = client::players().into_iter().map(|p| (p.id, p.name)).collect();
    let lines: Vec<String> = TALKING.with(|t| {
        t.borrow()
            .iter()
            .map(|(id, target)| {
                let name = names.iter().find(|(i, _)| i == id).map(|(_, n)| n.clone()).unwrap_or(format!("#{id}"));
                format!("{name} parle ({})", label(target))
            })
            .collect()
    });
    for line in lines {
        panel = panel.text(line);
    }
    if let Err(e) = ui::show(&panel) {
        warn(&format!("panneau voix : {e}"));
    }
}

pub fn start() {
    command("portee", |c| {
        let v = voice::state();
        if v.ranges.is_empty() {
            return c.reply("Chat vocal indisponible.");
        }
        let next = (v.level as usize + 1) % v.ranges.len();
        voice::set_range(next as u8);
        c.reply(&format!("Portée : {} m", v.ranges[next]));
    });

    on("voiceConfig", |_: LocalVoice| refresh());

    on("voiceTalking", |e: VoiceTalking| {
        TALKING.with(|t| {
            let mut t = t.borrow_mut();
            t.retain(|(id, _)| *id != e.player);
            if e.talking {
                t.push((e.player, e.target));
            }
        });
        refresh();
    });

    refresh();
}

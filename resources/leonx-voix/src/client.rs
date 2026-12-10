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

    // Micro : `/micro vad` (émet dès qu'on parle), `/micro ptt` (touche), `/micro off`.
    command("micro", |c| {
        let Some(mode) = c.args.first() else {
            let a = voice::audio();
            let device = a.microphone.unwrap_or_else(|| "aucun micro ouvert".into());
            return c.reply(&format!("Micro : mode {} ({device}). Usage : /micro vad|ptt|off", a.mode));
        };
        match voice::set_input_mode(mode) {
            Ok(()) => c.reply(&format!("Micro : mode {mode}.")),
            Err(e) => c.reply(&e),
        }
    });

    // Ne plus entendre un joueur (pour moi seul) : `/sourdine <id> [volume %]`.
    command("sourdine", |c| {
        let Some(id) = c.args.first().and_then(|a| a.parse::<u32>().ok()) else {
            return c.reply("Usage : /sourdine <joueur> [volume en %, 0 par défaut]");
        };
        let volume = c.args.get(1).and_then(|a| a.parse::<u8>().ok()).unwrap_or(0).min(200);
        voice::set_player_volume(id, volume);
        c.reply(&format!("Volume de #{id} : {volume} %."));
    });

    // Volume de la radio et du téléphone, à part de la voix de proximité.
    command("volradio", |c| {
        match c.args.first().and_then(|a| a.parse::<u8>().ok()).filter(|v| *v <= 200) {
            Some(v) => {
                voice::set_radio_volume(v);
                c.reply(&format!("Volume radio : {v} %."));
            }
            None => c.reply(&format!("Volume radio : {} %. Usage : /volradio <0-200>", voice::audio().radio_volume)),
        }
    });

    // `/effets 3d on|off`, `/effets radio on|off`.
    command("effets", |c| {
        let on = match c.args.get(1).map(String::as_str) {
            Some("on") => true,
            Some("off") => false,
            _ => {
                let a = voice::audio();
                return c.reply(&format!(
                    "Voix 3D : {}, effets radio : {}. Usage : /effets 3d|radio on|off",
                    if a.spatial { "oui" } else { "non" },
                    if a.radio_effects { "oui" } else { "non" }
                ));
            }
        };
        match c.args[0].as_str() {
            "3d" => voice::set_effects(Some(on), None),
            "radio" => voice::set_effects(None, Some(on)),
            _ => return c.reply("Usage : /effets 3d|radio on|off"),
        }
        c.reply("Réglage enregistré.");
    });

    // Nettoyage du micro : `/traitement echo on|off`, `/traitement bruit
    // off|faible|moyen|fort|max`, `/traitement gain on|off`.
    command("traitement", |c| {
        let what = c.args.first().map(String::as_str);
        let value = c.args.get(1).map(String::as_str);
        let on = match value {
            Some("on") => Some(true),
            Some("off") => Some(false),
            _ => None,
        };
        let r = match (what, value, on) {
            (Some("echo"), _, Some(on)) => voice::set_processing(Some(on), None, None),
            (Some("gain"), _, Some(on)) => voice::set_processing(None, None, Some(on)),
            (Some("bruit"), Some(level), _) => voice::set_processing(None, Some(level), None),
            _ => {
                let a = voice::audio();
                return c.reply(&format!(
                    "Écho : {}, bruit : {}, gain auto : {}{}. Usage : /traitement echo|gain on|off, /traitement bruit off|faible|moyen|fort|max",
                    if a.echo_cancel { "supprimé" } else { "non" },
                    a.noise_suppression,
                    if a.auto_gain { "oui" } else { "non" },
                    if !a.processing_active && (a.echo_cancel || a.auto_gain || a.noise_suppression != "off") { " (en panne : son brut)" } else { "" }
                ));
            }
        };
        match r {
            Ok(()) => c.reply("Réglage enregistré."),
            Err(e) => c.reply(&e),
        }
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

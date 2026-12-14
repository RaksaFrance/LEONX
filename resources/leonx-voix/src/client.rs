use leonx_sdk::prelude::*;
use leonx_sdk::voice::{self, LocalVoice, VoiceTalking};
use std::cell::RefCell;

thread_local! {
    /// Joueurs qui parlent : (id, canal).
    static TALKING: RefCell<Vec<(u32, String)>> = const { RefCell::new(Vec::new()) };
    /// Portes chargées : (nom, numéro).
    static DOORS: RefCell<Vec<(String, u32)>> = const { RefCell::new(Vec::new()) };
}

fn label(target: &str) -> &'static str {
    match target {
        "radio" => "radio",
        "call" => "téléphone",
        _ => "proche",
    }
}

/// Charge les murs du fichier streamé (stream/data/murs.json). Renvoie leur
/// nombre, ou None si le fichier n'est pas encore là.
fn load_walls() -> Option<usize> {
    let text = client::read_asset("leonx-voix", "data/murs.json").ok()?;
    let data: Value = leonx_sdk::serde_json::from_str(&text).ok()?;
    voice::clear_walls();
    let mut n = 0;
    let v3 = |w: &Value, k: &str| -> Option<Vec3> {
        let a = w.get(k)?.as_array()?;
        let f = |i: usize| a.get(i).and_then(Value::as_f64).map(|v| v as f32);
        Some(Vec3::new(f(0)?, f(1)?, f(2)?))
    };
    // Pièces qui résonnent.
    for r in data.get("rooms").and_then(Value::as_array).into_iter().flatten() {
        let (Some(center), Some(size), Some(acoustics)) = (v3(r, "center"), v3(r, "size"), r.get("acoustics")) else {
            warn("murs.json : pièce incomplète ignorée");
            continue;
        };
        let heading = r.get("heading").and_then(Value::as_f64).unwrap_or(0.0) as f32;
        match voice::add_room(&voice::VoiceRoom { center, size, heading, acoustics: acoustics.clone() }) {
            Ok(_) => n += 1,
            Err(e) => warn(&format!("murs.json : {e}")),
        }
    }
    // Portes, avec leur nom (pour /porte).
    DOORS.with(|d| d.borrow_mut().clear());
    for d in data.get("doors").and_then(Value::as_array).into_iter().flatten() {
        let (Some(center), Some(size)) = (v3(d, "center"), v3(d, "size")) else {
            warn("murs.json : porte incomplète ignorée");
            continue;
        };
        let door = voice::VoiceDoor {
            center,
            size,
            heading: d.get("heading").and_then(Value::as_f64).unwrap_or(0.0) as f32,
            material: d.get("material").cloned(),
            open: d.get("open").and_then(Value::as_f64).unwrap_or(1.0) as f32,
        };
        match voice::add_door(&door) {
            Ok(id) => {
                n += 1;
                let name = d.get("name").and_then(Value::as_str).unwrap_or("porte").to_string();
                DOORS.with(|d| d.borrow_mut().push((name, id)));
            }
            Err(e) => warn(&format!("murs.json : {e}")),
        }
    }
    // Cages d'escalier : un puits sur plusieurs étages.
    for s in data.get("stairwells").and_then(Value::as_array).into_iter().flatten() {
        let pair = |k: &str| {
            let a = s.get(k)?.as_array()?;
            Some([a.first()?.as_f64()? as f32, a.get(1)?.as_f64()? as f32])
        };
        let floors: Option<Vec<f32>> = s.get("floors").and_then(Value::as_array).map(|a| a.iter().filter_map(|v| v.as_f64().map(|v| v as f32)).collect());
        let (Some(center), Some(size), Some(floors)) = (pair("center"), pair("size"), floors) else {
            warn("murs.json : cage d'escalier incomplète ignorée");
            continue;
        };
        let f = |k: &str| s.get(k).and_then(Value::as_f64).map(|v| v as f32);
        match voice::add_stairwell(&voice::VoiceStairwell {
            center,
            size,
            heading: f("heading"),
            floors,
            reflect: f("reflect"),
            acoustics: s.get("acoustics").cloned(),
        }) {
            Ok(_) => n += 1,
            Err(e) => warn(&format!("murs.json : {e}")),
        }
    }
    // Escaliers : la voix passe d'un étage à l'autre par eux.
    for s in data.get("stairs").and_then(Value::as_array).into_iter().flatten() {
        let (Some(bottom), Some(top)) = (v3(s, "bottom"), v3(s, "top")) else {
            warn("murs.json : escalier incomplet ignoré");
            continue;
        };
        let f = |k: &str| s.get(k).and_then(Value::as_f64).map(|v| v as f32);
        match voice::add_stairs(&voice::VoiceStairs {
            bottom,
            top,
            width: f("width"),
            reflect: f("reflect"),
            acoustics: s.get("acoustics").cloned(),
        }) {
            Ok(_) => n += 1,
            Err(e) => warn(&format!("murs.json : {e}")),
        }
    }
    // Couloirs : ils guident la voix, elle en passe les angles.
    for c in data.get("corridors").and_then(Value::as_array).into_iter().flatten() {
        let points: Option<Vec<[f32; 2]>> = c.get("points").and_then(Value::as_array).map(|pts| {
            pts.iter()
                .filter_map(|p| {
                    let p = p.as_array()?;
                    Some([p.first()?.as_f64()? as f32, p.get(1)?.as_f64()? as f32])
                })
                .collect()
        });
        let f = |k: &str| c.get(k).and_then(Value::as_f64).map(|v| v as f32);
        let (Some(points), Some(z), Some(width)) = (points, f("z"), f("width")) else {
            warn("murs.json : couloir incomplet ignoré");
            continue;
        };
        match voice::add_corridor(&voice::VoiceCorridor { points, z, width, height: f("height"), reflect: f("reflect") }) {
            Ok(_) => n += 1,
            Err(e) => warn(&format!("murs.json : {e}")),
        }
    }
    for w in data.get("walls")?.as_array()? {
        let v3 = |k: &str| v3(w, k);
        let (Some(center), Some(size), Some(material)) = (v3("center"), v3("size"), w.get("material")) else {
            warn("murs.json : mur incomplet ignoré");
            continue;
        };
        let heading = w.get("heading").and_then(Value::as_f64).unwrap_or(0.0) as f32;
        match voice::add_wall(&voice::VoiceWall { center, size, heading, material: material.clone() }) {
            Ok(_) => n += 1,
            Err(e) => warn(&format!("murs.json : {e}")),
        }
    }
    Some(n)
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

    // La géométrie qui étouffe la voix arrive avec les fichiers streamés.
    on("assetsReady", |_: AssetsReady| {
        if let Some(n) = load_walls() {
            info!("{n} murs et pièces chargés pour la voix");
        }
    });
    load_walls();

    // `/murs` : murs et pièces connus, effet sur ceux qui parlent ;
    // `/murs on|off` (occlusion), `/murs reverb on|off` (réverbération),
    // `/murs echos on|off` (premières réflexions).
    command("murs", |c| {
        match (c.args.first().map(String::as_str), c.args.get(1).map(String::as_str)) {
            (Some("on"), _) => voice::set_occlusion_enabled(true),
            (Some("off"), _) => voice::set_occlusion_enabled(false),
            (Some("reverb"), Some("on")) => voice::set_reverb_enabled(true),
            (Some("reverb"), Some("off")) => voice::set_reverb_enabled(false),
            (Some("echos"), Some("on")) => voice::set_reflections_enabled(true),
            (Some("echos"), Some("off")) => voice::set_reflections_enabled(false),
            _ => {}
        }
        let a = voice::audio();
        let mut msg = format!(
            "Murs : {}, portes : {}, couloirs : {}, escaliers : {}, cages d'escalier : {}, pièces : {} ; voix étouffée par les murs : {}, réverbération : {}, échos : {}. Vous êtes {}.",
            a.walls,
            a.doors,
            a.corridors,
            a.stairs,
            a.stairwells,
            a.rooms,
            if a.occlusion { "oui" } else { "non" },
            if a.reverb { "oui" } else { "non" },
            if a.reflections { "oui" } else { "non" },
            voice::current_room().map_or("dehors".to_string(), |r| format!("dans : {} (RT60 {:.1} s)", r.name, r.rt60))
        );
        for (id, _) in TALKING.with(|t| t.borrow().clone()) {
            if let Some(o) = voice::occlusion(id).filter(|o| o.db.abs() >= 0.5 || o.via.is_some()) {
                msg.push_str(&format!(" #{id} : {:+.0} dB ({} paroi(s)", o.db, o.walls));
                if let Some(v) = o.via {
                    let corners = v.hops.iter().filter(|h| h.corner.is_some()).count();
                    let crossings = v.hops.iter().filter(|h| h.junction.is_some()).count();
                    let stairs = v.hops.iter().filter(|h| h.stairs.is_some() || h.stairwell.is_some()).count();
                    msg.push_str(&format!(
                        ", par {} porte(s), {corners} angle(s), {crossings} croisement(s) de couloirs et {stairs} escalier(s), virages de {:.0}°",
                        v.hops.len() - corners - crossings - stairs,
                        v.angle
                    ));
                }
                msg.push_str(").");
            }
        }
        c.reply(&msg);
    });

    // `/porte <nom> ouvrir|fermer|<%>` : ouvre ou ferme une porte de
    // murs.json ; `/porte` les liste.
    command("porte", |c| {
        let doors = DOORS.with(|d| d.borrow().clone());
        let names: Vec<&str> = doors.iter().map(|(n, _)| n.as_str()).collect();
        let (Some(name), Some(how)) = (c.args.first(), c.args.get(1)) else {
            return c.reply(&format!("Portes : {}. /porte <nom> ouvrir|fermer|<%>", names.join(", ")));
        };
        let Some((_, id)) = doors.iter().find(|(n, _)| n == name) else {
            return c.reply(&format!("Pas de porte « {name} » ({}).", names.join(", ")));
        };
        let open = match how.as_str() {
            "ouvrir" => 1.0,
            "fermer" => 0.0,
            v => match v.trim_end_matches('%').parse::<f32>() {
                Ok(p) => (p / 100.0).clamp(0.0, 1.0),
                Err(_) => return c.reply("/porte <nom> ouvrir|fermer|<%>"),
            },
        };
        if voice::set_door_open(*id, open) {
            c.reply(&format!("Porte {name} ouverte à {:.0} %.", open * 100.0));
        } else {
            c.reply("Porte introuvable (murs rechargés ?).");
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

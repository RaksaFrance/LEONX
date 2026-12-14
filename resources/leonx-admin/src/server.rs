use leonx_sdk::prelude::*;

pub fn start() {
    command_restricted("kick", |c| {
        let Some(target) = target(&c, 0) else { return c.reply("Usage : /kick <id> [raison]") };
        if !can_punish(&c, target) {
            return;
        }
        let reason = rest(&c, 1).unwrap_or_else(|| "expulsé par un administrateur".into());
        info!("{} expulse {} : {reason}", author(&c), target.name());
        target.kick(&reason);
        c.reply(&format!("{} expulsé.", target.name()));
    });

    // /ban <id> [durée : 30m, 2h, 7d… ou perm] [raison]
    command_restricted("ban", |c| {
        let Some(target) = target(&c, 0) else {
            return c.reply("Usage : /ban <id> [30m|2h|7d|perm] [raison]");
        };
        if !can_punish(&c, target) {
            return;
        }
        let (duration, reason_from) = match c.args.get(1).map(String::as_str) {
            Some("perm") => (None, 2),
            Some(d) => match parse_duration(d) {
                Some(secs) => (Some(secs), 2),
                None => (None, 1),
            },
            None => (None, 1),
        };
        let reason = rest(&c, reason_from).unwrap_or_else(|| "banni par un administrateur".into());
        let name = target.name();
        match target.ban(&reason, duration, &author(&c)) {
            Ok(()) => c.reply(&format!("{name} banni.")),
            Err(e) => c.reply(&format!("Bannissement impossible : {e}")),
        }
    });

    command_restricted("unban", |c| match c.args.first() {
        Some(license) => match server::unban(license) {
            Ok(true) => c.reply(&format!("{license} n'est plus banni.")),
            Ok(false) => c.reply("Cet identifiant n'est pas banni."),
            Err(e) => c.reply(&format!("Erreur : {e}")),
        },
        None => c.reply("Usage : /unban <license:…|account:…>"),
    });

    command_restricted("goto", |c| {
        let (Some(me), Some(target)) = (c.player(), target(&c, 0)) else {
            return c.reply("Usage : /goto <id>");
        };
        if let Some(pos) = target.position() {
            me.set_position(Vec3::new(pos.x + 1.0, pos.y, pos.z));
        }
    });

    command_restricted("bring", |c| {
        let (Some(me), Some(target)) = (c.player(), target(&c, 0)) else {
            return c.reply("Usage : /bring <id>");
        };
        if let Some(pos) = me.position() {
            target.set_position(Vec3::new(pos.x + 1.0, pos.y, pos.z));
            target.send_chat("Vous avez été téléporté par un administrateur.");
        }
    });

    command_restricted("annonce", |c| match rest(&c, 0) {
        Some(text) => server::broadcast(&format!("[ANNONCE] {text}")),
        None => c.reply("Usage : /annonce <texte>"),
    });

    command_restricted("groupes", |c| {
        let Some(target) = target(&c, 0).or(c.player()) else { return c.reply("Usage : /groupes <id>") };
        c.reply(&format!("{} : {} ({})", target.name(), target.groups().join(", "), target.identity()));
    });

    info!("leonx-admin prêt");
}

/// Joueur connecté désigné par l'argument `i`.
fn target(c: &CommandCtx, i: usize) -> Option<Player> {
    let id: u32 = c.args.get(i)?.parse().ok()?;
    server::players().into_iter().find(|p| p.id() == id)
}

fn rest(c: &CommandCtx, from: usize) -> Option<String> {
    let text = c.args.get(from..)?.join(" ");
    (!text.trim().is_empty()).then_some(text)
}

fn author(c: &CommandCtx) -> String {
    c.player().map(|p| p.name()).unwrap_or_else(|| "console".into())
}

/// Un joueur protégé (`leonx.immune`) ne peut être sanctionné que depuis la console.
fn can_punish(c: &CommandCtx, target: Player) -> bool {
    if c.player().is_some() && target.is_allowed("leonx.immune") {
        c.reply(&format!("{} est protégé : seule la console peut le sanctionner.", target.name()));
        return false;
    }
    true
}

/// `30m`, `2h`, `7d` → secondes.
fn parse_duration(s: &str) -> Option<u64> {
    let split = s.find(|ch: char| !ch.is_ascii_digit())?;
    let (n, unit) = s.split_at(split);
    let n: u64 = n.parse().ok().filter(|&n| n > 0)?;
    let mult = match unit {
        "s" => 1,
        "m" | "min" => 60,
        "h" => 3600,
        "d" | "j" => 86_400,
        "w" => 604_800,
        _ => return None,
    };
    n.checked_mul(mult)
}

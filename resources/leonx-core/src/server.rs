//! Côté serveur de leonx-core.
//!
//! # Exports
//!
//! | Export | Arguments | Résultat |
//! |---|---|---|
//! | `GetPlayerData` | `id` | `PlayerData` ou `null` |
//! | `GetPlayers` | — | `[PlayerData]` |
//! | `AddMoney` | `{id, account, amount, reason}` | nouveau solde |
//! | `RemoveMoney` | `{id, account, amount, reason}` | nouveau solde (erreur si fonds insuffisants) |
//! | `SetJob` | `{id, job, grade}` | — |
//! | `AddItem` | `{id, item, count}` | nouvelle quantité (erreur si trop lourd) |
//! | `RemoveItem` | `{id, item, count}` | nouvelle quantité (erreur s'il n'y en a pas assez) |
//! | `HasItem` | `{id, item, count}` | `bool` |
//! | `GetJobs`, `GetItems` | — | définitions |
//!
//! `account` vaut `"cash"` ou `"bank"`. Chaque modification est enregistrée
//! immédiatement en base (rien n'est perdu si le serveur s'arrête), puis
//! signalée par l'événement `leonx:playerUpdated`, côté serveur et au client
//! du joueur.
//!
//! Le personnage est identifié par le pseudo tant que LEONX n'a pas de
//! comptes joueurs.

use crate::shared::*;
use leonx_sdk::prelude::*;
use std::cell::RefCell;
use std::collections::HashMap;

const START_CASH: i64 = 500;
const START_BANK: i64 = 5_000;
/// Plafond d'une opération et d'un solde (protège des dépassements).
const MAX_AMOUNT: i64 = 1_000_000_000;
const MAX_BALANCE: i64 = 1_000_000_000_000;
const MAX_ITEM_COUNT: u32 = 1_000;
const SAVE_INTERVAL_MS: u64 = 60_000;
const PAY_INTERVAL_MS: u64 = 10 * 60_000;

/// Les personnages sont liés à l'identifiant du joueur (`license:…`), pas à
/// son pseudo : changer de pseudo garde le personnage, et prendre le pseudo
/// de quelqu'un ne donne pas accès au sien.
const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS leonx_players (
    license TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    cash INTEGER NOT NULL,
    bank INTEGER NOT NULL,
    job TEXT NOT NULL,
    grade INTEGER NOT NULL,
    inventory TEXT NOT NULL,
    x REAL, y REAL, z REAL
)";

thread_local! {
    static PLAYERS: RefCell<HashMap<u32, PlayerData>> = RefCell::new(HashMap::new());
}

pub fn start() {
    if let Err(e) = db::execute(SCHEMA, ()) {
        error(&format!("impossible de créer la table des personnages : {e}"));
        return;
    }
    // Resource (re)démarrée avec des joueurs déjà connectés.
    for p in server::players() {
        load(p.id(), &p.identity(), &p.license(), &p.name(), false);
    }

    on("playerJoining", |e: PlayerJoining| load(e.id, &e.identity(), &e.license, &e.name, true));
    on("playerDropped", |e: PlayerDropped| {
        if let Some(data) = PLAYERS.with(|p| p.borrow_mut().remove(&e.id)) {
            persist(&data, e.pos);
        }
    });
    on("onResourceStop", |e: ResourceEvent| {
        if e.resource == resource_name() {
            save_all();
        }
    });
    every(SAVE_INTERVAL_MS, save_all);
    every(PAY_INTERVAL_MS, paycheck);

    register_exports();
    register_commands();
    info!("leonx-core prêt : {} métiers, {} objets", JOBS.len(), ITEMS.len());
}

// --- Persistance -----------------------------------------------------------------

#[derive(Deserialize)]
struct Row {
    cash: i64,
    bank: i64,
    job: String,
    grade: i64,
    inventory: String,
    x: Option<f64>,
    y: Option<f64>,
    z: Option<f64>,
}

/// `restore_pos` : seulement à la connexion, pas au redémarrage de la resource
/// (sinon les joueurs en ligne seraient téléportés à leur dernière sauvegarde).
/// `identity` : le compte LEONX du joueur s'il en a un, sinon son
/// `license:…` (celui du PC, `pc`). Le premier passage avec un compte reprend
/// le personnage du PC.
fn load(id: u32, identity: &str, pc: &str, name: &str, restore_pos: bool) {
    let license = identity;
    if license.is_empty() {
        error(&format!("{name} (#{id}) sans identifiant : personnage non chargé"));
        Player(id).kick("Identifiant manquant.");
        return;
    }
    if identity != pc && !pc.is_empty() {
        let moved = db::execute(
            "UPDATE leonx_players SET license = ?1 WHERE license = ?2
             AND NOT EXISTS (SELECT 1 FROM leonx_players WHERE license = ?1)",
            [identity, pc],
        );
        if moved.is_ok_and(|r| r.changes > 0) {
            info!("personnage de {name} rattaché à son compte : {pc} → {identity}");
        }
    }
    let row = db::query_one::<Row>(
        "SELECT cash, bank, job, grade, inventory, x, y, z FROM leonx_players WHERE license = ?1",
        [license],
    );
    let data = match row {
        Ok(Some(r)) => {
            let (job, grade) = match job_def(&r.job) {
                Some(j) => (r.job, (r.grade.max(0) as usize).min(j.grades.len() - 1) as u8),
                None => ("unemployed".to_string(), 0),
            };
            if let (true, Some(x), Some(y), Some(z)) = (restore_pos, r.x, r.y, r.z) {
                Player(id).set_position(Vec3::new(x as f32, y as f32, z as f32));
            }
            PlayerData {
                id,
                name: name.to_string(),
                license: license.to_string(),
                cash: r.cash,
                bank: r.bank,
                job,
                grade,
                inventory: serde_json::from_str(&r.inventory).unwrap_or_default(),
            }
        }
        Ok(None) => {
            let data = PlayerData {
                id,
                name: name.to_string(),
                license: license.to_string(),
                cash: START_CASH,
                bank: START_BANK,
                job: "unemployed".into(),
                grade: 0,
                inventory: Default::default(),
            };
            persist(&data, None);
            info!("nouveau personnage : {name} ({license})");
            data
        }
        Err(e) => {
            // Ne jamais laisser jouer avec un personnage vide : il écraserait
            // la vraie sauvegarde.
            error(&format!("chargement de {name} impossible : {e}"));
            Player(id).kick("Erreur de chargement du personnage, réessayez dans un instant.");
            return;
        }
    };
    PLAYERS.with(|p| p.borrow_mut().insert(id, data.clone()));
    emit("leonx:playerLoaded", &data);
    Player(id).trigger("leonx:playerLoaded", &data);
}

/// Enregistre un personnage. `pos = None` garde la position déjà en base.
fn persist(d: &PlayerData, pos: Option<Vec3>) {
    let inventory = serde_json::to_string(&d.inventory).unwrap_or_else(|_| "{}".into());
    let (x, y, z) = match pos {
        Some(p) => (Some(p.x), Some(p.y), Some(p.z)),
        None => (None, None, None),
    };
    let result = db::execute(
        "INSERT INTO leonx_players (license, name, cash, bank, job, grade, inventory, x, y, z)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT(license) DO UPDATE SET
            name = excluded.name, cash = excluded.cash, bank = excluded.bank, job = excluded.job,
            grade = excluded.grade, inventory = excluded.inventory,
            x = COALESCE(excluded.x, x), y = COALESCE(excluded.y, y), z = COALESCE(excluded.z, z)",
        json!([d.license, d.name, d.cash, d.bank, d.job, d.grade, inventory, x, y, z]),
    );
    if let Err(e) = result {
        error(&format!("sauvegarde de {} impossible : {e}", d.name));
    }
}

fn save_all() {
    let all: Vec<PlayerData> = PLAYERS.with(|p| p.borrow().values().cloned().collect());
    for d in &all {
        persist(d, Player(d.id).position());
    }
}

fn get(id: u32) -> Option<PlayerData> {
    PLAYERS.with(|p| p.borrow().get(&id).cloned())
}

/// Modifie un personnage, l'enregistre et prévient le joueur et les autres
/// resources. Si `f` échoue, rien n'est modifié.
fn with_player<R>(id: u32, f: impl FnOnce(&mut PlayerData) -> Result<R, String>) -> Result<R, String> {
    let (result, snapshot) = PLAYERS.with(|p| {
        let mut map = p.borrow_mut();
        let current = map.get_mut(&id).ok_or_else(|| format!("joueur {id} non chargé"))?;
        let mut copy = current.clone();
        let result = f(&mut copy)?;
        *current = copy.clone();
        Ok::<_, String>((result, copy))
    })?;
    persist(&snapshot, None);
    emit("leonx:playerUpdated", &snapshot);
    Player(id).trigger("leonx:playerUpdated", &snapshot);
    Ok(result)
}

fn paycheck() {
    let ids: Vec<u32> = PLAYERS.with(|p| p.borrow().keys().copied().collect());
    for id in ids {
        let paid = with_player(id, |d| {
            let salary = job_def(&d.job).and_then(|j| j.grades.get(d.grade as usize)).map_or(0, |g| g.salary);
            d.bank = (d.bank + salary).min(MAX_BALANCE);
            Ok(salary)
        });
        if let Ok(salary) = paid {
            Player(id).send_chat(&format!("Paie : {salary} $ versés sur votre compte en banque."));
        }
    }
}

// --- Opérations ----------------------------------------------------------------

#[derive(Deserialize)]
struct MoneyArgs {
    id: u32,
    account: Account,
    amount: i64,
    #[serde(default)]
    reason: String,
}

#[derive(Deserialize)]
struct ItemArgs {
    id: u32,
    item: String,
    #[serde(default = "one")]
    count: u32,
}

#[derive(Deserialize)]
struct JobArgs {
    id: u32,
    job: String,
    #[serde(default)]
    grade: u8,
}

fn one() -> u32 {
    1
}

fn check_amount(amount: i64) -> Result<(), String> {
    if amount <= 0 || amount > MAX_AMOUNT {
        return Err(format!("montant invalide : {amount} (de 1 à {MAX_AMOUNT})"));
    }
    Ok(())
}

fn add_money(a: MoneyArgs) -> Result<i64, String> {
    check_amount(a.amount)?;
    let balance = with_player(a.id, |d| {
        let bal = d.balance_mut(a.account);
        *bal = bal.checked_add(a.amount).filter(|v| *v <= MAX_BALANCE).ok_or("solde maximal atteint")?;
        Ok(*bal)
    })?;
    info!("#{} +{} $ ({}) {}", a.id, a.amount, a.account.label(), a.reason);
    Ok(balance)
}

fn remove_money(a: MoneyArgs) -> Result<i64, String> {
    check_amount(a.amount)?;
    let balance = with_player(a.id, |d| {
        let bal = d.balance_mut(a.account);
        if *bal < a.amount {
            return Err(format!("fonds insuffisants ({} $ en {})", *bal, a.account.label()));
        }
        *bal -= a.amount;
        Ok(*bal)
    })?;
    info!("#{} -{} $ ({}) {}", a.id, a.amount, a.account.label(), a.reason);
    Ok(balance)
}

fn add_item(a: ItemArgs) -> Result<u32, String> {
    let def = item_def(&a.item).ok_or_else(|| format!("objet inconnu `{}`", a.item))?;
    if a.count == 0 || a.count > MAX_ITEM_COUNT {
        return Err(format!("quantité invalide : {}", a.count));
    }
    with_player(a.id, |d| {
        let extra = def.weight.saturating_mul(a.count);
        if d.weight().saturating_add(extra) > MAX_WEIGHT {
            return Err(format!("trop lourd (maximum {} kg)", MAX_WEIGHT / 1000));
        }
        let n = d.inventory.entry(a.item.clone()).or_insert(0);
        *n = n.saturating_add(a.count);
        Ok(*n)
    })
}

fn remove_item(a: ItemArgs) -> Result<u32, String> {
    if a.count == 0 {
        return Err("quantité invalide : 0".into());
    }
    with_player(a.id, |d| {
        let have = d.inventory.get(&a.item).copied().unwrap_or(0);
        if have < a.count {
            return Err(format!("pas assez de `{}` ({have})", a.item));
        }
        let left = have - a.count;
        if left == 0 {
            d.inventory.remove(&a.item);
        } else {
            d.inventory.insert(a.item.clone(), left);
        }
        Ok(left)
    })
}

fn set_job(a: JobArgs) -> Result<(), String> {
    let def = job_def(&a.job).ok_or_else(|| format!("métier inconnu `{}`", a.job))?;
    if a.grade as usize >= def.grades.len() {
        return Err(format!("grade invalide : {} (0 à {})", a.grade, def.grades.len() - 1));
    }
    with_player(a.id, |d| {
        d.job = a.job.clone();
        d.grade = a.grade;
        Ok(())
    })
}

fn register_exports() {
    export("GetPlayerData", |id: u32| Ok(get(id)));
    export("GetPlayers", |_: Value| Ok(PLAYERS.with(|p| p.borrow().values().cloned().collect::<Vec<_>>())));
    export("AddMoney", add_money);
    export("RemoveMoney", remove_money);
    export("SetJob", set_job);
    export("AddItem", add_item);
    export("RemoveItem", remove_item);
    export("HasItem", |a: ItemArgs| {
        Ok(get(a.id).is_some_and(|d| d.inventory.get(&a.item).copied().unwrap_or(0) >= a.count))
    });
    export("GetJobs", |_: Value| Ok(JOBS));
    export("GetItems", |_: Value| Ok(ITEMS));
}

// --- Commandes -----------------------------------------------------------------

fn register_commands() {
    command("argent", |c| match c.player().and_then(|p| get(p.id())) {
        Some(d) => c.reply(&format!("Liquide : {} $ | Banque : {} $", d.cash, d.bank)),
        None => c.reply("Commande réservée aux joueurs."),
    });

    command("inventaire", |c| match c.player().and_then(|p| get(p.id())) {
        Some(d) => c.reply(&format!(
            "Inventaire : {} ({:.1} / {} kg)",
            d.inventory_label(),
            d.weight() as f32 / 1000.0,
            MAX_WEIGHT / 1000
        )),
        None => c.reply("Commande réservée aux joueurs."),
    });

    command("job", |c| match c.player().and_then(|p| get(p.id())) {
        Some(d) => c.reply(&format!("Métier : {}", d.job_label())),
        None => c.reply("Commande réservée aux joueurs."),
    });

    // Donne de l'argent liquide à un autre joueur : /payer <id> <montant>
    command("payer", |c| {
        let Some(from) = c.player() else { return c.reply("Commande réservée aux joueurs.") };
        let (Some(to), Some(amount)) = (
            c.args.first().and_then(|a| a.parse::<u32>().ok()),
            c.args.get(1).and_then(|a| a.parse::<i64>().ok()),
        ) else {
            return c.reply("Usage : /payer <id> <montant>");
        };
        if to == from.id() || get(to).is_none() {
            return c.reply("Joueur invalide.");
        }
        let args = |id| MoneyArgs { id, account: Account::Cash, amount, reason: format!("virement {} → {to}", from.id()) };
        if let Err(e) = remove_money(args(from.id())) {
            return c.reply(&format!("Paiement refusé : {e}"));
        }
        if let Err(e) = add_money(args(to)) {
            // Rembourse si le destinataire ne peut pas recevoir.
            let _ = add_money(args(from.id()));
            return c.reply(&format!("Paiement refusé : {e}"));
        }
        c.reply(&format!("Vous avez donné {amount} $ à {}.", Player(to).name()));
        Player(to).send_chat(&format!("{} vous a donné {amount} $.", from.name()));
    });

    // Administration : console du serveur, ou joueurs ayant la permission
    // `command.<nom>` (voir [permissions] dans server.toml).
    command_restricted("donnerargent", |c| {
        let parsed = (|| {
            let id = c.args.first()?.parse().ok()?;
            let account = match c.args.get(1)?.as_str() {
                "cash" | "liquide" => Account::Cash,
                "bank" | "banque" => Account::Bank,
                _ => return None,
            };
            let amount = c.args.get(2)?.parse().ok()?;
            Some(MoneyArgs { id, account, amount, reason: admin_name(&c) })
        })();
        match parsed {
            Some(a) => match add_money(a) {
                Ok(balance) => c.reply(&format!("Nouveau solde : {balance} $")),
                Err(e) => c.reply(&e),
            },
            None => c.reply("Usage : donnerargent <id> <cash|bank> <montant>"),
        }
    });

    command_restricted("setjob", |c| {
        let (Some(id), Some(job)) = (c.args.first().and_then(|a| a.parse().ok()), c.args.get(1)) else {
            return c.reply("Usage : setjob <id> <métier> [grade]");
        };
        let grade = c.args.get(2).and_then(|g| g.parse().ok()).unwrap_or(0);
        match set_job(JobArgs { id, job: job.clone(), grade }) {
            Ok(()) => c.reply("Métier modifié."),
            Err(e) => c.reply(&e),
        }
    });

    command_restricted("donneritem", |c| {
        let (Some(id), Some(item)) = (c.args.first().and_then(|a| a.parse().ok()), c.args.get(1)) else {
            return c.reply("Usage : donneritem <id> <objet> [quantité]");
        };
        let count = c.args.get(2).and_then(|n| n.parse().ok()).unwrap_or(1);
        match add_item(ItemArgs { id, item: item.clone(), count }) {
            Ok(n) => c.reply(&format!("Le joueur a maintenant {n} `{item}`.")),
            Err(e) => c.reply(&e),
        }
    });
}

/// Auteur d'une commande d'administration, pour les journaux.
fn admin_name(c: &CommandCtx) -> String {
    match c.player() {
        Some(p) => format!("admin {}", p.name()),
        None => "console".into(),
    }
}

//! Bannissements et groupes de permissions enregistrés en base.
//!
//! Un bannissement vise l'identifiant (`license:…`) et l'adresse IP du joueur :
//! changer de clé ne suffit pas pour revenir depuis la même connexion. Les IP
//! locales (127.0.0.1) ne sont jamais bannies.

use crate::db::Database;
use serde::Deserialize;
use serde_json::{json, Value};
use std::net::IpAddr;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

pub fn init(db: &Database) -> Result<(), String> {
    db.execute(
        "CREATE TABLE IF NOT EXISTS leonx_bans (
            license TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            ip TEXT NOT NULL,
            reason TEXT NOT NULL,
            banned_by TEXT NOT NULL,
            created INTEGER NOT NULL,
            expires INTEGER
        )",
        &Value::Null,
    )?;
    db.execute(
        "CREATE TABLE IF NOT EXISTS leonx_groups (
            license TEXT NOT NULL,
            grp TEXT NOT NULL,
            PRIMARY KEY (license, grp)
        )",
        &Value::Null,
    )?;
    // Pseudos des comptes LEONX déjà venus : réservés à leur compte.
    db.execute(
        "CREATE TABLE IF NOT EXISTS leonx_account_names (
            name TEXT PRIMARY KEY COLLATE NOCASE,
            account TEXT NOT NULL
        )",
        &Value::Null,
    )?;
    Ok(())
}

/// Retient que `name` est le pseudo du compte `account`. Les noms de
/// compte sont uniques sur le service : un nom repris par un autre compte
/// (l'ancien a été supprimé) change de propriétaire.
pub fn remember_account_name(db: &Database, name: &str, account: &str) -> Result<(), String> {
    db.execute(
        "INSERT INTO leonx_account_names (name, account) VALUES (?1, ?2)
         ON CONFLICT(name) DO UPDATE SET name = excluded.name, account = excluded.account",
        &json!([name, account]),
    )?;
    Ok(())
}

/// Le compte à qui appartient ce pseudo (casse ignorée), s'il est déjà venu.
pub fn account_name_owner(db: &Database, name: &str) -> Result<Option<String>, String> {
    let v = db.query("SELECT account FROM leonx_account_names WHERE name = ?1", &json!([name]))?;
    Ok(v.get(0).and_then(|r| r["account"].as_str()).map(str::to_string))
}

#[derive(Deserialize, Debug, Clone, PartialEq)]
pub struct Ban {
    pub license: String,
    pub name: String,
    pub ip: String,
    pub reason: String,
    pub banned_by: String,
    pub created: i64,
    /// Fin du bannissement (secondes Unix), `None` = définitif.
    pub expires: Option<i64>,
}

impl Ban {
    /// Message montré au joueur refusé.
    pub fn message(&self) -> String {
        match self.expires {
            None => format!("vous êtes banni définitivement : {}", self.reason),
            Some(t) => format!("vous êtes banni encore {} : {}", format_duration((t - now()).max(0) as u64), self.reason),
        }
    }
}

fn ip_key(ip: Option<IpAddr>) -> String {
    match ip {
        Some(ip) if !ip.is_loopback() && !ip.is_unspecified() => ip.to_string(),
        _ => String::new(),
    }
}

fn rows<T: for<'de> Deserialize<'de>>(v: Value) -> Result<Vec<T>, String> {
    serde_json::from_value(v).map_err(|e| e.to_string())
}

/// Bannissement en cours pour cet identifiant, ce compte (`account:…`) ou
/// cette IP.
pub fn find(db: &Database, license: &str, account: Option<&str>, ip: IpAddr) -> Result<Option<Ban>, String> {
    let v = db.query(
        "SELECT license, name, ip, reason, banned_by, created, expires FROM leonx_bans
         WHERE (license = ?1 OR license = ?4 OR (ip != '' AND ip = ?2)) AND (expires IS NULL OR expires > ?3)
         LIMIT 1",
        &json!([license, ip_key(Some(ip)), now(), account.unwrap_or(license)]),
    )?;
    Ok(rows::<Ban>(v)?.into_iter().next())
}

pub struct NewBan<'a> {
    pub license: &'a str,
    pub name: &'a str,
    pub ip: Option<IpAddr>,
    pub reason: &'a str,
    pub by: &'a str,
    pub duration_secs: Option<u64>,
}

pub fn add(db: &Database, b: NewBan) -> Result<(), String> {
    let created = now();
    let expires = b.duration_secs.map(|d| created.saturating_add(d.min(i64::MAX as u64 / 2) as i64));
    db.execute(
        "INSERT OR REPLACE INTO leonx_bans (license, name, ip, reason, banned_by, created, expires)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        &json!([b.license, b.name, ip_key(b.ip), b.reason, b.by, created, expires]),
    )?;
    Ok(())
}

/// `Ok(false)` : cet identifiant n'était pas banni.
pub fn remove(db: &Database, license: &str) -> Result<bool, String> {
    let v = db.execute("DELETE FROM leonx_bans WHERE license = ?1", &json!([license]))?;
    Ok(v["changes"].as_u64().unwrap_or(0) > 0)
}

/// Bannissements en cours.
pub fn list(db: &Database) -> Result<Vec<Ban>, String> {
    let v = db.query(
        "SELECT license, name, ip, reason, banned_by, created, expires FROM leonx_bans
         WHERE expires IS NULL OR expires > ?1 ORDER BY created DESC",
        &json!([now()]),
    )?;
    rows(v)
}

pub fn load_groups(db: &Database) -> Result<Vec<(String, String)>, String> {
    #[derive(Deserialize)]
    struct Row {
        license: String,
        grp: String,
    }
    let v = db.query("SELECT license, grp FROM leonx_groups", &Value::Null)?;
    Ok(rows::<Row>(v)?.into_iter().map(|r| (r.license, r.grp)).collect())
}

pub fn add_group(db: &Database, license: &str, group: &str) -> Result<(), String> {
    db.execute("INSERT OR IGNORE INTO leonx_groups (license, grp) VALUES (?1, ?2)", &json!([license, group]))?;
    Ok(())
}

pub fn remove_group(db: &Database, license: &str, group: &str) -> Result<(), String> {
    db.execute("DELETE FROM leonx_groups WHERE license = ?1 AND grp = ?2", &json!([license, group]))?;
    Ok(())
}

/// `30s`, `15m`, `2h`, `7d`, `4w` → secondes.
pub fn parse_duration(s: &str) -> Option<u64> {
    let s = s.trim().to_ascii_lowercase();
    let split = s.find(|c: char| !c.is_ascii_digit())?;
    let (n, unit) = s.split_at(split);
    let n: u64 = n.parse().ok().filter(|&n| n > 0)?;
    let mult = match unit {
        "s" => 1,
        "m" | "min" => 60,
        "h" => 3600,
        "d" | "j" => 86_400,
        "w" | "sem" => 604_800,
        _ => return None,
    };
    n.checked_mul(mult)
}

pub fn format_duration(secs: u64) -> String {
    if secs < 60 {
        return format!("{secs} s");
    }
    let mins = secs.div_ceil(60);
    let (d, h, m) = (mins / 1440, (mins % 1440) / 60, mins % 60);
    match (d, h, m) {
        (0, 0, m) => format!("{m} min"),
        (0, h, 0) => format!("{h} h"),
        (0, h, m) => format!("{h} h {m} min"),
        (d, 0, _) => format!("{d} j"),
        (d, h, _) => format!("{d} j {h} h"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const L1: &str = "license:1111111111111111111111111111111111111111";
    const L2: &str = "license:2222222222222222222222222222222222222222";

    fn db() -> Database {
        let db = Database::open_in_memory(Duration::from_secs(1)).unwrap();
        init(&db).unwrap();
        db
    }

    #[test]
    fn ban_by_license_and_ip() {
        let db = db();
        let ip: IpAddr = "203.0.113.9".parse().unwrap();
        let other_ip: IpAddr = "198.51.100.1".parse().unwrap();
        let ban = NewBan { license: L1, name: "Tricheur", ip: Some(ip), reason: "cheat", by: "console", duration_secs: None };
        add(&db, ban).unwrap();

        assert!(find(&db, L1, None, other_ip).unwrap().is_some(), "même clé, autre IP");
        assert!(find(&db, L2, None, ip).unwrap().is_some(), "nouvelle clé, même IP");
        assert!(find(&db, L2, None, other_ip).unwrap().is_none());
        assert_eq!(list(&db).unwrap().len(), 1);

        assert!(remove(&db, L1).unwrap());
        assert!(!remove(&db, L1).unwrap());
        assert!(find(&db, L1, None, ip).unwrap().is_none());
    }

    /// Un compte banni l'est sur tous ses PC, même avec une nouvelle clé.
    #[test]
    fn ban_by_account() {
        let db = db();
        let acc = "account:cccccccccccccccccccccccccccccccc";
        let lo: IpAddr = "127.0.0.1".parse().unwrap();
        add(&db, NewBan { license: acc, name: "A", ip: None, reason: "x", by: "c", duration_secs: None }).unwrap();
        assert!(find(&db, L2, Some(acc), lo).unwrap().is_some(), "autre PC, même compte");
        assert!(find(&db, L2, None, lo).unwrap().is_none());
        assert!(remove(&db, acc).unwrap());
        assert!(find(&db, L2, Some(acc), lo).unwrap().is_none());
    }

    #[test]
    fn account_names_are_reserved() {
        let db = db();
        let (a, b) = ("account:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "account:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        assert_eq!(account_name_owner(&db, "Lea").unwrap(), None);
        remember_account_name(&db, "Lea", a).unwrap();
        assert_eq!(account_name_owner(&db, "lEA").unwrap().as_deref(), Some(a), "casse ignorée");
        remember_account_name(&db, "LEA", b).unwrap();
        assert_eq!(account_name_owner(&db, "lea").unwrap().as_deref(), Some(b));
        assert_eq!(account_name_owner(&db, "Leo").unwrap(), None);
    }

    #[test]
    fn loopback_is_never_banned_and_bans_expire() {
        let db = db();
        let lo: IpAddr = "127.0.0.1".parse().unwrap();
        add(&db, NewBan { license: L1, name: "A", ip: Some(lo), reason: "x", by: "c", duration_secs: None }).unwrap();
        assert!(find(&db, L2, None, lo).unwrap().is_none());

        db.execute("UPDATE leonx_bans SET expires = ?1", &json!([now() - 1])).unwrap();
        assert!(find(&db, L1, None, lo).unwrap().is_none(), "bannissement expiré");
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("30m"), Some(1800));
        assert_eq!(parse_duration("2h"), Some(7200));
        assert_eq!(parse_duration("7d"), Some(604_800));
        assert_eq!(parse_duration("0h"), None);
        assert_eq!(parse_duration("abc"), None);
        assert_eq!(parse_duration("12"), None);
        assert_eq!(format_duration(90), "2 min");
        assert_eq!(format_duration(3600), "1 h");
        assert_eq!(format_duration(3599), "1 h");
        assert_eq!(format_duration(5400), "1 h 30 min");
        assert_eq!(format_duration(604_800), "7 j");
    }

    #[test]
    fn stored_groups() {
        let db = db();
        add_group(&db, L1, "admin").unwrap();
        add_group(&db, L1, "admin").unwrap();
        assert_eq!(load_groups(&db).unwrap(), vec![(L1.to_string(), "admin".to_string())]);
        remove_group(&db, L1, "admin").unwrap();
        assert!(load_groups(&db).unwrap().is_empty());
    }
}

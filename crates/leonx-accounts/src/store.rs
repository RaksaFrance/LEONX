//! Les comptes et leurs appareils (SQLite), et les règles du service.
//!
//! Chaque opération prend l'heure `now` en paramètre : les tests la
//! choisissent.

use leonx_protocol::account::{self, device_id, is_account_name, sign_ticket, verify_request, SignedTicket, Ticket};
use leonx_protocol::auth::Identity;
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashMap;
use std::sync::Mutex;

/// Durée de validité d'un code de liaison, en secondes.
pub const CODE_SECS: u64 = 600;
/// Codes de liaison en attente, au plus (protection mémoire).
pub const MAX_PENDING: usize = 10_000;
/// Lettres d'un code (sans 0/O, 1/I/L : faciles à recopier).
const CODE_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";

/// Une erreur à renvoyer au client : code HTTP et message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    pub status: u16,
    pub message: String,
}

fn refused(status: u16, message: impl Into<String>) -> Refused {
    Refused { status, message: message.into() }
}

fn db_err(e: rusqlite::Error) -> Refused {
    tracing::error!("base des comptes : {e}");
    refused(500, "erreur interne du service de comptes")
}

/// Un appareil d'un compte.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Device {
    /// Son empreinte (`license:…`).
    pub id: String,
    pub added: u64,
    /// Dernier ticket délivré (0 : jamais).
    pub last_used: u64,
}

pub struct Store {
    db: Mutex<Connection>,
    key: Identity,
    /// Codes de liaison : code → (clé de l'appareil qui demande, heure).
    pending: Mutex<HashMap<String, ([u8; 32], u64)>>,
    pub ticket_secs: u64,
    pub max_devices: usize,
}

impl Store {
    pub fn open(db: Connection, key: Identity, ticket_secs: u64, max_devices: usize) -> rusqlite::Result<Self> {
        db.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS accounts (
                 id TEXT PRIMARY KEY,
                 name TEXT NOT NULL UNIQUE COLLATE NOCASE,
                 recovery BLOB NOT NULL,
                 created INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS devices (
                 key BLOB PRIMARY KEY,
                 account TEXT NOT NULL REFERENCES accounts(id),
                 added INTEGER NOT NULL,
                 last_used INTEGER NOT NULL DEFAULT 0
             );
             CREATE INDEX IF NOT EXISTS devices_by_account ON devices(account);",
        )?;
        Ok(Store {
            db: Mutex::new(db),
            key,
            pending: Mutex::default(),
            ticket_secs: ticket_secs.clamp(600, account::MAX_TICKET_SECS),
            max_devices: max_devices.clamp(1, 100),
        })
    }

    pub fn public_key(&self) -> [u8; 32] {
        self.key.public_key()
    }

    /// Compte (id, nom) d'un appareil lié.
    fn owner(&self, db: &Connection, device: &[u8; 32]) -> Result<Option<(String, String)>, Refused> {
        db.query_row(
            "SELECT a.id, a.name FROM devices d JOIN accounts a ON a.id = d.account WHERE d.key = ?1",
            params![device.as_slice()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(db_err)
    }

    fn linked(&self, db: &Connection, device: &[u8; 32]) -> Result<(String, String), Refused> {
        self.owner(db, device)?.ok_or_else(|| refused(404, "cet appareil n'est lié à aucun compte"))
    }

    fn check(key: &[u8; 32], action: &str, fields: &[&str], ts: u64, sig: &[u8], now: u64) -> Result<(), Refused> {
        verify_request(key, action, fields, ts, sig, now).map_err(|e| refused(401, e))
    }

    /// Crée un compte `name` avec son premier appareil et la clé publique de
    /// secours (gardée par le joueur, hors du PC si possible).
    pub fn create(&self, name: &str, device: &[u8; 32], recovery: &[u8; 32], ts: u64, sig: &[u8], now: u64) -> Result<(String, String), Refused> {
        Self::check(device, "creer", &[name, &account::hex(recovery)], ts, sig, now)?;
        if !is_account_name(name) {
            return Err(refused(400, "nom invalide : 3 à 24 lettres, chiffres, - ou _"));
        }
        if recovery == device {
            return Err(refused(400, "la clé de secours doit être différente de celle de l'appareil"));
        }
        let mut db = self.db.lock().unwrap();
        if self.owner(&db, device)?.is_some() {
            return Err(refused(409, "cet appareil est déjà lié à un compte"));
        }
        let tx = db.transaction().map_err(db_err)?;
        let taken: bool = tx.query_row("SELECT COUNT(*) FROM accounts WHERE name = ?1", params![name], |r| r.get::<_, i64>(0)).map_err(db_err)? > 0;
        if taken {
            return Err(refused(409, format!("le nom « {name} » est déjà pris")));
        }
        let id = account::new_account_id();
        tx.execute("INSERT INTO accounts (id, name, recovery, created) VALUES (?1, ?2, ?3, ?4)", params![id, name, recovery.as_slice(), now as i64])
            .map_err(db_err)?;
        tx.execute("INSERT INTO devices (key, account, added) VALUES (?1, ?2, ?3)", params![device.as_slice(), id, now as i64]).map_err(db_err)?;
        tx.commit().map_err(db_err)?;
        tracing::info!("compte créé : {name} ({id})");
        Ok((id, name.to_string()))
    }

    /// Un ticket pour un appareil lié.
    pub fn ticket(&self, device: &[u8; 32], ts: u64, sig: &[u8], now: u64) -> Result<(SignedTicket, Ticket), Refused> {
        Self::check(device, "ticket", &[], ts, sig, now)?;
        let db = self.db.lock().unwrap();
        let (id, name) = self.linked(&db, device)?;
        db.execute("UPDATE devices SET last_used = ?1 WHERE key = ?2", params![now as i64, device.as_slice()]).map_err(db_err)?;
        let t = Ticket { account: id, name, device: *device, issued: now, expires: now + self.ticket_secs };
        Ok((sign_ticket(&self.key, &t), t))
    }

    /// Un appareil pas encore lié demande à rejoindre un compte : il reçoit
    /// un code, qu'un appareil déjà lié acceptera.
    pub fn request(&self, device: &[u8; 32], ts: u64, sig: &[u8], now: u64) -> Result<String, Refused> {
        Self::check(device, "demande", &[], ts, sig, now)?;
        if self.owner(&self.db.lock().unwrap(), device)?.is_some() {
            return Err(refused(409, "cet appareil est déjà lié à un compte"));
        }
        let mut pending = self.pending.lock().unwrap();
        pending.retain(|_, (k, t)| now < *t + CODE_SECS && k != device);
        if pending.len() >= MAX_PENDING {
            return Err(refused(503, "trop de demandes en cours, réessayez plus tard"));
        }
        let code = loop {
            let r: [u8; 8] = leonx_protocol::auth::random_bytes();
            let c: String = r.iter().map(|b| CODE_ALPHABET[*b as usize % CODE_ALPHABET.len()] as char).collect();
            if !pending.contains_key(&c) {
                break c;
            }
        };
        pending.insert(code.clone(), (*device, now));
        Ok(code)
    }

    /// Un appareil lié accepte un code : l'appareil qui l'a demandé rejoint
    /// son compte. Renvoie l'empreinte de l'appareil ajouté.
    pub fn accept(&self, device: &[u8; 32], code: &str, ts: u64, sig: &[u8], now: u64) -> Result<String, Refused> {
        let code = code.trim().to_ascii_uppercase().replace('-', "");
        Self::check(device, "accepter", &[&code], ts, sig, now)?;
        let db = self.db.lock().unwrap();
        let (id, name) = self.linked(&db, device)?;
        let new = {
            let mut pending = self.pending.lock().unwrap();
            match pending.remove(&code) {
                Some((k, t)) if now < t + CODE_SECS => k,
                _ => return Err(refused(404, "code inconnu ou expiré (10 minutes)")),
            }
        };
        if self.owner(&db, &new)?.is_some() {
            return Err(refused(409, "cet appareil est déjà lié à un compte"));
        }
        let n: i64 = db.query_row("SELECT COUNT(*) FROM devices WHERE account = ?1", params![id], |r| r.get(0)).map_err(db_err)?;
        if n as usize >= self.max_devices {
            return Err(refused(409, format!("trop d'appareils sur ce compte ({} au plus) : retirez-en un", self.max_devices)));
        }
        db.execute("INSERT INTO devices (key, account, added) VALUES (?1, ?2, ?3)", params![new.as_slice(), id, now as i64]).map_err(db_err)?;
        tracing::info!("compte {name} : appareil {} ajouté", device_id(&new));
        Ok(device_id(&new))
    }

    /// Le compte d'un appareil lié et ses appareils.
    pub fn devices(&self, device: &[u8; 32], ts: u64, sig: &[u8], now: u64) -> Result<(String, String, Vec<Device>), Refused> {
        Self::check(device, "appareils", &[], ts, sig, now)?;
        let db = self.db.lock().unwrap();
        let (id, name) = self.linked(&db, device)?;
        let mut st = db.prepare("SELECT key, added, last_used FROM devices WHERE account = ?1 ORDER BY added").map_err(db_err)?;
        let list = st
            .query_map(params![id], |r| {
                let k: Vec<u8> = r.get(0)?;
                Ok((k, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?))
            })
            .map_err(db_err)?
            .filter_map(|r| r.ok())
            .filter_map(|(k, a, l)| Some(Device { id: device_id(&k.try_into().ok()?), added: a as u64, last_used: l as u64 }))
            .collect();
        Ok((id, name, list))
    }

    /// Retire un appareil du compte (`target` : son empreinte), lui-même
    /// compris. Le dernier appareil ne se retire pas (il ne resterait que la
    /// clé de secours).
    pub fn remove(&self, device: &[u8; 32], target: &str, ts: u64, sig: &[u8], now: u64) -> Result<(), Refused> {
        Self::check(device, "retirer", &[target], ts, sig, now)?;
        let db = self.db.lock().unwrap();
        let (id, _) = self.linked(&db, device)?;
        let keys = self.keys_of(&db, &id)?;
        let Some(k) = keys.iter().find(|k| device_id(k) == target) else {
            return Err(refused(404, "appareil inconnu sur ce compte"));
        };
        if keys.len() == 1 {
            return Err(refused(409, "c'est le dernier appareil du compte"));
        }
        db.execute("DELETE FROM devices WHERE key = ?1", params![k.as_slice()]).map_err(db_err)?;
        tracing::info!("compte {id} : appareil {target} retiré");
        Ok(())
    }

    fn keys_of(&self, db: &Connection, account: &str) -> Result<Vec<[u8; 32]>, Refused> {
        let mut st = db.prepare("SELECT key FROM devices WHERE account = ?1").map_err(db_err)?;
        let keys = st
            .query_map(params![account], |r| r.get::<_, Vec<u8>>(0))
            .map_err(db_err)?
            .filter_map(|r| r.ok())
            .filter_map(|k| k.try_into().ok())
            .collect();
        Ok(keys)
    }

    /// Secours (PC perdu ou volé) : la clé de secours du compte `name` lie le
    /// nouvel appareil `device` et retire tous les autres. Les deux signent
    /// la demande : la clé de secours, et l'appareil (qui prouve avoir sa clé).
    #[allow(clippy::too_many_arguments)]
    pub fn recover(&self, name: &str, device: &[u8; 32], ts: u64, sig: &[u8], recovery_sig: &[u8], now: u64) -> Result<String, Refused> {
        let fields = [name, &account::hex(device)];
        Self::check(device, "secours", &fields, ts, sig, now)?;
        let mut db = self.db.lock().unwrap();
        let row: Option<(String, Vec<u8>)> = db
            .query_row("SELECT id, recovery FROM accounts WHERE name = ?1", params![name], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()
            .map_err(db_err)?;
        let Some((id, recovery)) = row else {
            return Err(refused(401, "secours refusé"));
        };
        let recovery: [u8; 32] = recovery.try_into().map_err(|_| refused(500, "clé de secours abîmée"))?;
        // Même réponse pour un nom inconnu et une mauvaise clé.
        Self::check(&recovery, "secours", &fields, ts, recovery_sig, now).map_err(|_| refused(401, "secours refusé"))?;
        if let Some((other, _)) = self.owner(&db, device)? {
            if other != id {
                return Err(refused(409, "cet appareil est lié à un autre compte"));
            }
        }
        let tx = db.transaction().map_err(db_err)?;
        tx.execute("DELETE FROM devices WHERE account = ?1", params![id]).map_err(db_err)?;
        tx.execute("INSERT INTO devices (key, account, added) VALUES (?1, ?2, ?3)", params![device.as_slice(), id, now as i64]).map_err(db_err)?;
        tx.commit().map_err(db_err)?;
        tracing::info!("compte {name} : secours, seul l'appareil {} reste", device_id(device));
        Ok(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use leonx_protocol::account::{sign_request, verify_ticket};

    const NOW: u64 = 1_800_000_000;

    fn store() -> Store {
        Store::open(Connection::open_in_memory().unwrap(), Identity::generate(), 86400, 3).unwrap()
    }

    fn create(s: &Store, name: &str, pc: &Identity, rescue: &Identity) -> Result<(String, String), Refused> {
        let r = account::hex(&rescue.public_key());
        s.create(name, &pc.public_key(), &rescue.public_key(), NOW, &sign_request(pc, "creer", &[name, &r], NOW), NOW)
    }

    fn ticket(s: &Store, pc: &Identity) -> Result<(SignedTicket, Ticket), Refused> {
        s.ticket(&pc.public_key(), NOW, &sign_request(pc, "ticket", &[], NOW), NOW)
    }

    fn link(s: &Store, old: &Identity, new: &Identity) -> Result<String, Refused> {
        let code = s.request(&new.public_key(), NOW, &sign_request(new, "demande", &[], NOW), NOW)?;
        s.accept(&old.public_key(), &code, NOW, &sign_request(old, "accepter", &[&code], NOW), NOW)
    }

    #[test]
    fn create_and_get_tickets() {
        let s = store();
        let (pc, rescue) = (Identity::generate(), Identity::generate());
        let (id, name) = create(&s, "Alice", &pc, &rescue).unwrap();
        assert!(account::is_account(&id));
        assert_eq!(name, "Alice");
        // Nom pris (sans tenir compte des majuscules), appareil déjà lié.
        assert_eq!(create(&s, "alice", &Identity::generate(), &Identity::generate()).unwrap_err().status, 409);
        assert_eq!(create(&s, "Autre", &pc, &Identity::generate()).unwrap_err().status, 409);
        assert_eq!(create(&s, "x", &Identity::generate(), &Identity::generate()).unwrap_err().status, 400);
        // Signature d'un autre appareil : refusée.
        let other = Identity::generate();
        let r = account::hex(&rescue.public_key());
        assert_eq!(s.create("Bob", &other.public_key(), &rescue.public_key(), NOW, &sign_request(&pc, "creer", &["Bob", &r], NOW), NOW).unwrap_err().status, 401);
        // Ticket : vérifiable par un serveur de jeu avec la clé du service.
        let (st, t) = ticket(&s, &pc).unwrap();
        assert_eq!((t.account.as_str(), t.name.as_str()), (id.as_str(), "Alice"));
        assert_eq!(verify_ticket(&st, &s.public_key(), &pc.public_key(), NOW + 10), Ok(t));
        assert!(verify_ticket(&st, &s.public_key(), &pc.public_key(), NOW + 86400).is_err(), "24 h");
        assert_eq!(ticket(&s, &other).unwrap_err().status, 404, "appareil non lié");
        // Demande trop vieille.
        assert_eq!(s.ticket(&pc.public_key(), NOW - 1000, &sign_request(&pc, "ticket", &[], NOW - 1000), NOW).unwrap_err().status, 401);
    }

    #[test]
    fn link_list_and_remove_devices() {
        let s = store();
        let (pc, laptop, third, fourth) = (Identity::generate(), Identity::generate(), Identity::generate(), Identity::generate());
        let (id, _) = create(&s, "Alice", &pc, &Identity::generate()).unwrap();
        assert_eq!(link(&s, &pc, &laptop).unwrap(), device_id(&laptop.public_key()));
        assert_eq!(ticket(&s, &laptop).unwrap().1.account, id, "même compte sur le portable");
        // Le code ne sert qu'une fois ; un inconnu ne peut pas l'accepter.
        let code = s.request(&third.public_key(), NOW, &sign_request(&third, "demande", &[], NOW), NOW).unwrap();
        let stranger = Identity::generate();
        assert_eq!(s.accept(&stranger.public_key(), &code, NOW, &sign_request(&stranger, "accepter", &[&code], NOW), NOW).unwrap_err().status, 404);
        // Code expiré.
        assert_eq!(s.accept(&pc.public_key(), &code, NOW + CODE_SECS, &sign_request(&pc, "accepter", &[&code], NOW + CODE_SECS), NOW + CODE_SECS).unwrap_err().status, 404);
        link(&s, &pc, &third).unwrap();
        // 3 appareils au plus.
        assert_eq!(link(&s, &pc, &fourth).unwrap_err().status, 409);
        let (_, _, list) = s.devices(&pc.public_key(), NOW, &sign_request(&pc, "appareils", &[], NOW), NOW).unwrap();
        assert_eq!(list.len(), 3);
        // Retrait : le portable n'a plus de ticket.
        let target = device_id(&laptop.public_key());
        s.remove(&pc.public_key(), &target, NOW, &sign_request(&pc, "retirer", &[&target], NOW), NOW).unwrap();
        assert_eq!(ticket(&s, &laptop).unwrap_err().status, 404);
        let t3 = device_id(&third.public_key());
        s.remove(&third.public_key(), &t3, NOW, &sign_request(&third, "retirer", &[&t3], NOW), NOW).unwrap();
        let t1 = device_id(&pc.public_key());
        assert_eq!(s.remove(&pc.public_key(), &t1, NOW, &sign_request(&pc, "retirer", &[&t1], NOW), NOW).unwrap_err().status, 409, "dernier appareil");
    }

    #[test]
    fn recovery_replaces_all_devices() {
        let s = store();
        let (pc, laptop, rescue, fresh) = (Identity::generate(), Identity::generate(), Identity::generate(), Identity::generate());
        let (id, _) = create(&s, "Alice", &pc, &rescue).unwrap();
        link(&s, &pc, &laptop).unwrap();
        let fields = ["Alice".to_string(), account::hex(&fresh.public_key())];
        let f: Vec<&str> = fields.iter().map(String::as_str).collect();
        let sig = sign_request(&fresh, "secours", &f, NOW);
        // Mauvaise clé de secours, ou nom inconnu : même refus.
        let wrong = sign_request(&Identity::generate(), "secours", &f, NOW);
        assert_eq!(s.recover("Alice", &fresh.public_key(), NOW, &sig, &wrong, NOW).unwrap_err().message, "secours refusé");
        let k = account::hex(&fresh.public_key());
        let unknown = sign_request(&fresh, "secours", &["Inconnu", &k], NOW);
        assert_eq!(s.recover("Inconnu", &fresh.public_key(), NOW, &unknown, &wrong, NOW).unwrap_err().message, "secours refusé");
        let good = sign_request(&rescue, "secours", &f, NOW);
        assert_eq!(s.recover("Alice", &fresh.public_key(), NOW, &sig, &good, NOW), Ok(id.clone()));
        assert_eq!(ticket(&s, &fresh).unwrap().1.account, id);
        assert_eq!(ticket(&s, &pc).unwrap_err().status, 404, "le PC volé est retiré");
        assert_eq!(ticket(&s, &laptop).unwrap_err().status, 404);
    }
}

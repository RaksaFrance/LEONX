//! Base de données SQLite partagée par les resources.
//!
//! Protections :
//! - durée maximale par requête : une requête trop longue est interrompue
//!   (sur FiveM, les requêtes synchrones lentes gèlent tout le serveur) ;
//! - nombre maximal de lignes renvoyées ;
//! - une seule instruction par appel, paramètres liés (pas d'injection si
//!   les scripts utilisent `?1`, `?2`…) ;
//! - instructions qui touchent au système de fichiers refusées (`ATTACH`,
//!   `VACUUM INTO`, `PRAGMA`…) : un script ne peut pas sortir de la base.

use rusqlite::types::{Value as SqlValue, ValueRef};
use rusqlite::{params_from_iter, Connection, ErrorCode};
use serde_json::{json, Map, Value};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_ROWS: usize = 10_000;
const SLOW_QUERY: Duration = Duration::from_millis(20);
const FORBIDDEN: [&str; 5] = ["ATTACH", "DETACH", "VACUUM", "PRAGMA", "LOAD_EXTENSION"];

pub struct Database {
    conn: Connection,
    timeout: Duration,
    /// Échéance de la requête en cours, lue par le gestionnaire de progression
    /// de SQLite (installé une fois pour toutes à l'ouverture).
    deadline: Arc<Mutex<Option<Instant>>>,
}

impl Database {
    pub fn open(path: &Path, timeout: Duration) -> anyhow::Result<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON;")?;
        conn.busy_timeout(Duration::from_millis(500))?;
        Ok(Self::with(conn, timeout)?)
    }

    #[cfg(test)]
    pub fn open_in_memory(timeout: Duration) -> anyhow::Result<Self> {
        Ok(Self::with(Connection::open_in_memory()?, timeout)?)
    }

    fn with(mut conn: Connection, timeout: Duration) -> rusqlite::Result<Self> {
        let deadline: Arc<Mutex<Option<Instant>>> = Arc::default();
        let due = deadline.clone();
        // Toutes les 1000 instructions de SQLite : l'échéance est-elle passée ?
        conn.progress_handler(1000, Some(move || due.lock().is_ok_and(|d| d.is_some_and(|d| Instant::now() > d))))?;
        Ok(Self { conn, timeout, deadline })
    }

    fn set_deadline(&self, deadline: Option<Instant>) {
        if let Ok(mut d) = self.deadline.lock() {
            *d = deadline;
        }
    }

    /// `INSERT`, `UPDATE`, `CREATE`… Renvoie `{changes, last_insert_id}`.
    pub fn execute(&self, sql: &str, params: &Value) -> Result<Value, String> {
        check_sql(sql)?;
        let params = to_params(params)?;
        let changes = self.guarded(sql, |conn| conn.execute(sql, params_from_iter(params.iter())))?;
        Ok(json!({ "changes": changes, "last_insert_id": self.conn.last_insert_rowid() }))
    }

    /// `SELECT`… Renvoie un tableau d'objets `{colonne: valeur}`.
    pub fn query(&self, sql: &str, params: &Value) -> Result<Value, String> {
        check_sql(sql)?;
        let params = to_params(params)?;
        let rows = self.guarded(sql, |conn| {
            let mut stmt = conn.prepare(sql)?;
            let names: Vec<String> = stmt.column_names().into_iter().map(String::from).collect();
            let mut rows = stmt.query(params_from_iter(params.iter()))?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                if out.len() >= MAX_ROWS {
                    break;
                }
                let mut obj = Map::with_capacity(names.len());
                for (i, name) in names.iter().enumerate() {
                    obj.insert(name.clone(), from_sql(row.get_ref(i)?));
                }
                out.push(Value::Object(obj));
            }
            Ok(out)
        })?;
        Ok(Value::Array(rows))
    }

    /// Exécute `f` avec une limite de durée, et signale les requêtes lentes.
    fn guarded<T>(&self, sql: &str, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Result<T, String> {
        let start = Instant::now();
        let deadline = start + self.timeout;
        self.set_deadline(Some(deadline));
        let result = f(&self.conn);
        self.set_deadline(None);
        let elapsed = start.elapsed();
        if elapsed > SLOW_QUERY {
            tracing::warn!("requête SQL lente ({:.1} ms) : {}", elapsed.as_secs_f64() * 1000.0, truncate(sql));
        }
        result.map_err(|e| match e.sqlite_error_code() {
            Some(ErrorCode::OperationInterrupted) => {
                format!("requête interrompue : plus de {} ms", self.timeout.as_millis())
            }
            _ => e.to_string(),
        })
    }
}

fn truncate(sql: &str) -> String {
    let s: String = sql.chars().take(120).collect();
    if s.len() < sql.len() { format!("{s}…") } else { s }
}

/// `true` si `sql` contient plus d'une instruction (un `;` suivi d'autre
/// chose que des blancs ou des commentaires, hors chaînes et commentaires).
fn has_multiple_statements(sql: &str) -> bool {
    let b = sql.as_bytes();
    let mut i = 0;
    let mut seen_end = false;
    while i < b.len() {
        match b[i] {
            b'\'' | b'"' | b'`' => {
                if seen_end {
                    return true;
                }
                let q = b[i];
                i += 1;
                while i < b.len() && b[i] != q {
                    i += 1;
                }
            }
            b'-' if b.get(i + 1) == Some(&b'-') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i += 1;
            }
            b';' => seen_end = true,
            c if !c.is_ascii_whitespace() && seen_end => return true,
            _ => {}
        }
        i += 1;
    }
    false
}

fn check_sql(sql: &str) -> Result<(), String> {
    if has_multiple_statements(sql) {
        return Err("une seule instruction SQL par appel".into());
    }
    let upper = sql.to_ascii_uppercase();
    let forbidden = upper
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .find(|word| FORBIDDEN.contains(word));
    match forbidden {
        Some(word) => Err(format!("instruction `{word}` interdite aux scripts")),
        None => Ok(()),
    }
}

fn to_params(params: &Value) -> Result<Vec<SqlValue>, String> {
    let list = match params {
        Value::Null => return Ok(Vec::new()),
        Value::Array(a) => a.iter().collect::<Vec<_>>(),
        other => vec![other],
    };
    Ok(list
        .into_iter()
        .map(|v| match v {
            Value::Null => SqlValue::Null,
            Value::Bool(b) => SqlValue::Integer(*b as i64),
            Value::Number(n) => match n.as_i64() {
                Some(i) => SqlValue::Integer(i),
                None => SqlValue::Real(n.as_f64().unwrap_or(0.0)),
            },
            Value::String(s) => SqlValue::Text(s.clone()),
            other => SqlValue::Text(other.to_string()),
        })
        .collect())
}

fn from_sql(v: ValueRef<'_>) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => json!(i),
        ValueRef::Real(f) => json!(f),
        ValueRef::Text(t) => Value::String(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => json!(b),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Database {
        Database::open_in_memory(Duration::from_millis(100)).unwrap()
    }

    #[test]
    fn crud() {
        let db = db();
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT, cash INTEGER)", &Value::Null).unwrap();
        let r = db.execute("INSERT INTO t (name, cash) VALUES (?1, ?2)", &json!(["Alice", 500])).unwrap();
        assert_eq!(r["changes"], 1);
        let rows = db.query("SELECT name, cash FROM t WHERE name = ?1", &json!(["Alice"])).unwrap();
        assert_eq!(rows, json!([{ "name": "Alice", "cash": 500 }]));
    }

    #[test]
    fn forbidden_statements() {
        let db = db();
        for sql in ["ATTACH DATABASE 'x.db' AS x", "VACUUM INTO 'copy.db'", "pragma writable_schema = 1"] {
            assert!(db.execute(sql, &Value::Null).unwrap_err().contains("interdite"), "{sql}");
        }
        // Un mot interdit dans une chaîne ou un nom ne pose pas de problème
        // tant qu'il n'est pas un mot entier.
        db.execute("CREATE TABLE attachments (id INTEGER)", &Value::Null).unwrap();
    }

    #[test]
    fn long_query_is_interrupted() {
        let db = db();
        let start = Instant::now();
        let err = db
            .query(
                "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) SELECT count(*) FROM c",
                &Value::Null,
            )
            .unwrap_err();
        assert!(err.contains("interrompue"), "{err}");
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn only_one_statement() {
        let db = db();
        db.execute("CREATE TABLE t (id INTEGER)", &Value::Null).unwrap();
        assert!(db.execute("INSERT INTO t VALUES (1); DROP TABLE t", &Value::Null).is_err());
        assert!(db.query("SELECT * FROM t", &Value::Null).is_ok());
        // Un `;` final, ou dans une chaîne ou un commentaire, est accepté.
        db.execute("INSERT INTO t VALUES (2);  -- fin", &Value::Null).unwrap();
        db.execute("CREATE TABLE s (v TEXT)", &Value::Null).unwrap();
        db.execute("INSERT INTO s VALUES ('a; DROP TABLE t')", &Value::Null).unwrap();
        assert_eq!(db.query("SELECT count(*) AS n FROM t", &Value::Null).unwrap(), json!([{ "n": 1 }]));
    }
}

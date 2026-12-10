use leonx_script_host::{Limits, Manifest, Natives, ScriptHost};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Resource minimale écrite à la main en WAT :
/// - s'abonne à `ping`, `loop` et `grow`
/// - `ping` appelle la native `Count`
/// - `loop` part en boucle infinie (doit être coupée par le watchdog)
/// - `grow` demande 128 Mo de mémoire (doit être refusé par le plafond)
const GUEST: &str = r#"
(module
  (import "leonx" "subscribe" (func $subscribe (param i32 i32)))
  (import "leonx" "call" (func $call (param i32 i32 i32 i32) (result i64)))
  (memory (export "memory") 1)
  (global $heap (mut i32) (i32.const 1024))
  (data (i32.const 0) "ping")
  (data (i32.const 16) "loop")
  (data (i32.const 32) "Count")
  (data (i32.const 48) "null")
  (data (i32.const 64) "grow")
  (func (export "leonx_alloc") (param $len i32) (result i32)
    (local $p i32)
    (local.set $p (global.get $heap))
    (global.set $heap (i32.add (global.get $heap) (local.get $len)))
    (local.get $p))
  (func (export "leonx_start")
    (call $subscribe (i32.const 0) (i32.const 4))
    (call $subscribe (i32.const 16) (i32.const 4))
    (call $subscribe (i32.const 64) (i32.const 4)))
  (func (export "leonx_dispatch") (param $np i32) (param $nl i32) (param $pp i32) (param $pl i32)
    (if (i32.eq (i32.load8_u (local.get $np)) (i32.const 112))
      (then (drop (call $call (i32.const 32) (i32.const 5) (i32.const 48) (i32.const 4)))))
    (if (i32.eq (i32.load8_u (local.get $np)) (i32.const 103))
      (then (drop (memory.grow (i32.const 2048)))))
    (if (i32.eq (i32.load8_u (local.get $np)) (i32.const 108))
      (then (loop $l (br $l))))))
"#;

/// Resource `b` : exporte `Ping`, qui répond toujours `{"ok":42}`.
const EXPORTER: &str = r#"
(module
  (import "leonx" "register_export" (func $reg (param i32 i32)))
  (memory (export "memory") 1)
  (global $heap (mut i32) (i32.const 1024))
  (data (i32.const 0) "Ping")
  (data (i32.const 16) "{\"ok\":42}")
  (func (export "leonx_alloc") (param $len i32) (result i32)
    (local $p i32)
    (local.set $p (global.get $heap))
    (global.set $heap (i32.add (global.get $heap) (local.get $len)))
    (local.get $p))
  (func (export "leonx_start") (call $reg (i32.const 0) (i32.const 4)))
  (func (export "leonx_dispatch") (param i32 i32 i32 i32))
  (func (export "leonx_call_export") (param i32 i32 i32 i32) (result i64)
    (i64.or (i64.shl (i64.const 16) (i64.const 32)) (i64.const 9)))
  (func (export "leonx_free") (param i32 i32)))
"#;

/// Resource `a` : sur `go`, appelle `b.Ping` ; sur `self`, s'appelle
/// elle-même (appel circulaire). Le résultat est passé à la native `Report`.
const CALLER: &str = r#"
(module
  (import "leonx" "subscribe" (func $sub (param i32 i32)))
  (import "leonx" "call" (func $call (param i32 i32 i32 i32) (result i64)))
  (import "leonx" "call_export" (func $cx (param i32 i32 i32 i32 i32 i32) (result i64)))
  (import "leonx" "register_export" (func $reg (param i32 i32)))
  (memory (export "memory") 1)
  (global $heap (mut i32) (i32.const 1024))
  (data (i32.const 0) "go")
  (data (i32.const 8) "self")
  (data (i32.const 16) "b")
  (data (i32.const 24) "a")
  (data (i32.const 32) "Ping")
  (data (i32.const 40) "null")
  (data (i32.const 48) "Report")
  (func (export "leonx_alloc") (param $len i32) (result i32)
    (local $p i32)
    (local.set $p (global.get $heap))
    (global.set $heap (i32.add (global.get $heap) (local.get $len)))
    (local.get $p))
  (func (export "leonx_start")
    (call $sub (i32.const 0) (i32.const 2))
    (call $sub (i32.const 8) (i32.const 4))
    (call $reg (i32.const 32) (i32.const 4)))
  (func (export "leonx_dispatch") (param $np i32) (param $nl i32) (param $pp i32) (param $pl i32)
    (local $r i64) (local $t i32)
    (local.set $t (i32.const 16))
    (if (i32.eq (i32.load8_u (local.get $np)) (i32.const 115)) (then (local.set $t (i32.const 24))))
    (local.set $r (call $cx (local.get $t) (i32.const 1) (i32.const 32) (i32.const 4) (i32.const 40) (i32.const 4)))
    (drop (call $call (i32.const 48) (i32.const 6)
      (i32.wrap_i64 (i64.shr_u (local.get $r) (i64.const 32)))
      (i32.wrap_i64 (local.get $r)))))
  (func (export "leonx_call_export") (param i32 i32 i32 i32) (result i64) (i64.const 0))
  (func (export "leonx_free") (param i32 i32)))
"#;

#[derive(Clone, Default)]
struct Recorder {
    count: Arc<Mutex<u32>>,
    reports: Arc<Mutex<Vec<Value>>>,
}

impl Natives for Recorder {
    fn call(&mut self, _resource: &str, name: &str, args: Value) -> Result<Value, String> {
        match name {
            "Count" => {
                *self.count.lock().unwrap() += 1;
                Ok(Value::Null)
            }
            "Report" => {
                self.reports.lock().unwrap().push(args);
                Ok(Value::Null)
            }
            other => Err(format!("unknown native {other}")),
        }
    }
}

fn manifest(name: &str) -> Manifest {
    Manifest { name: name.into(), server: Some("test.wat".into()), ..Default::default() }
}

fn limits() -> Limits {
    Limits { timeout: Duration::from_millis(100), memory_bytes: 16 * 1024 * 1024, ..Default::default() }
}

#[test]
fn events_reach_natives() {
    let rec = Recorder::default();
    let mut host = ScriptHost::new(limits()).unwrap();
    host.load_bytes(manifest("test"), ".".into(), GUEST.as_bytes(), rec.clone()).unwrap();
    for _ in 0..3 {
        host.trigger("ping", &json!({}));
    }
    host.trigger("not-subscribed", &json!({}));
    assert_eq!(*rec.count.lock().unwrap(), 3);
    assert_eq!(host.stats()[0].calls, 3);
}

#[test]
fn watchdog_stops_infinite_loop() {
    let rec = Recorder::default();
    let mut host = ScriptHost::new(limits()).unwrap();
    host.load_bytes(manifest("test"), ".".into(), GUEST.as_bytes(), rec.clone()).unwrap();
    let start = Instant::now();
    host.trigger("loop", &json!({}));
    assert!(start.elapsed() < Duration::from_secs(2), "le watchdog a mis trop longtemps");
    assert!(host.resources()[0].faulted);
    // Une resource en défaut ne reçoit plus rien.
    host.trigger("ping", &json!({}));
    assert_eq!(*rec.count.lock().unwrap(), 0);
}

#[test]
fn memory_limit_faults_resource() {
    let rec = Recorder::default();
    let mut host = ScriptHost::new(limits()).unwrap();
    host.load_bytes(manifest("test"), ".".into(), GUEST.as_bytes(), rec.clone()).unwrap();
    host.trigger("grow", &json!({}));
    assert!(host.resources()[0].faulted);
    assert!(host.stats()[0].memory_bytes <= 16 * 1024 * 1024);
}

#[test]
fn exports_between_resources() {
    let rec = Recorder::default();
    let mut host = ScriptHost::new(limits()).unwrap();
    host.load_bytes(manifest("b"), ".".into(), EXPORTER.as_bytes(), rec.clone()).unwrap();
    host.load_bytes(manifest("a"), ".".into(), CALLER.as_bytes(), rec.clone()).unwrap();

    host.trigger("go", &json!({}));
    host.trigger("self", &json!({}));

    let reports = rec.reports.lock().unwrap().clone();
    assert_eq!(reports[0], json!({ "ok": 42 }));
    let err = reports[1]["err"].as_str().unwrap();
    assert!(err.contains("circulaire"), "{err}");
    // Les deux resources restent saines.
    assert!(host.resources().iter().all(|r| !r.faulted));
    // L'hôte peut aussi appeler un export directement.
    assert_eq!(
        host.call_export("b", "Ping", &Value::Null),
        leonx_script_host::NativeResult::Ok(json!(42))
    );
}

#[test]
fn restart_reloads_from_disk() {
    let dir = std::env::temp_dir().join(format!("leonx-host-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("resource.toml"), "name = \"test\"\nmain = \"test.wat\"\n").unwrap();
    std::fs::write(dir.join("test.wat"), GUEST).unwrap();

    let rec = Recorder::default();
    let mut host = ScriptHost::new(limits()).unwrap();
    host.load(&dir, rec.clone()).unwrap();
    host.trigger("loop", &json!({}));
    assert!(host.resources()[0].faulted);

    host.restart("test", rec.clone()).unwrap();
    assert!(!host.resources()[0].faulted);
    host.trigger("ping", &json!({}));
    assert_eq!(*rec.count.lock().unwrap(), 1);

    std::fs::remove_dir_all(&dir).ok();
}

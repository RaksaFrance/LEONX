use serde_json::{json, Value};
use leonx_script_host::{Manifest, Natives, ScriptHost};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

/// Resource minimale écrite à la main en WAT :
/// - s'abonne à `ping` et `loop`
/// - `ping` appelle la native `Count`
/// - `loop` part en boucle infinie (doit être coupée par le watchdog)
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
  (func (export "leonx_alloc") (param $len i32) (result i32)
    (local $p i32)
    (local.set $p (global.get $heap))
    (global.set $heap (i32.add (global.get $heap) (local.get $len)))
    (local.get $p))
  (func (export "leonx_start")
    (call $subscribe (i32.const 0) (i32.const 4))
    (call $subscribe (i32.const 16) (i32.const 4)))
  (func (export "leonx_dispatch") (param $np i32) (param $nl i32) (param $pp i32) (param $pl i32)
    (if (i32.eq (i32.load8_u (local.get $np)) (i32.const 112))
      (then (drop (call $call (i32.const 32) (i32.const 5) (i32.const 48) (i32.const 4)))))
    (if (i32.eq (i32.load8_u (local.get $np)) (i32.const 108))
      (then (loop $l (br $l))))))
"#;

struct Counter(Arc<AtomicU32>);

impl Natives for Counter {
    fn call(&mut self, _resource: &str, name: &str, _args: Value) -> Result<Value, String> {
        match name {
            "Count" => {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(Value::Null)
            }
            other => Err(format!("unknown native {other}")),
        }
    }
}

fn manifest() -> Manifest {
    Manifest { name: "test".into(), main: "test.wat".into(), description: String::new(), version: String::new() }
}

#[test]
fn events_reach_natives() {
    let count = Arc::new(AtomicU32::new(0));
    let mut host = ScriptHost::new(1_000_000).unwrap();
    host.load_bytes(manifest(), ".".into(), GUEST.as_bytes(), Counter(count.clone())).unwrap();
    for _ in 0..3 {
        host.trigger("ping", &json!({}));
    }
    host.trigger("not-subscribed", &json!({}));
    assert_eq!(count.load(Ordering::SeqCst), 3);
}

#[test]
fn watchdog_stops_infinite_loop() {
    let count = Arc::new(AtomicU32::new(0));
    let mut host = ScriptHost::new(1_000_000).unwrap();
    host.load_bytes(manifest(), ".".into(), GUEST.as_bytes(), Counter(count.clone())).unwrap();
    host.trigger("loop", &json!({}));
    assert!(host.resources()[0].faulted);
    // Une resource en défaut ne reçoit plus rien.
    host.trigger("ping", &json!({}));
    assert_eq!(count.load(Ordering::SeqCst), 0);
}

#[test]
fn restart_reloads_from_disk() {
    let dir = std::env::temp_dir().join(format!("leonx-host-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("resource.toml"), "name = \"test\"\nmain = \"test.wat\"\n").unwrap();
    std::fs::write(dir.join("test.wat"), GUEST).unwrap();

    let count = Arc::new(AtomicU32::new(0));
    let mut host = ScriptHost::new(1_000_000).unwrap();
    host.load(&dir, Counter(count.clone())).unwrap();
    host.trigger("loop", &json!({}));
    assert!(host.resources()[0].faulted);

    host.restart("test", Counter(count.clone())).unwrap();
    assert!(!host.resources()[0].faulted);
    host.trigger("ping", &json!({}));
    assert_eq!(count.load(Ordering::SeqCst), 1);

    std::fs::remove_dir_all(&dir).ok();
}

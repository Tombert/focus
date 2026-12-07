//! Web Worker entry point. The UI thread posts `{id, op, args}`; we answer with a
//! JSON string (`{"ok":…}` or `{"err":"…"}`) that the UI parses once.

mod dav;

use of_core::{sync, Store};
use serde_json::{json, Value};
use sqlite_wasm_vfs::sahpool::{install, OpfsSAHPoolCfgBuilder};
use std::cell::RefCell;
use std::rc::Rc;
use wasm_bindgen::prelude::*;

thread_local! {
    static STORE: RefCell<Option<Rc<Store>>> = const { RefCell::new(None) };
}

fn reply(r: Result<Value, String>) -> String {
    match r {
        Ok(v) => json!({ "ok": v }).to_string(),
        Err(e) => json!({ "err": e }).to_string(),
    }
}

#[wasm_bindgen(inline_js = r#"
const fmts = new Map();
// UTC offset (seconds) of an IANA zone at a UTC instant, or NaN for an unknown zone.
export function tz_offset(tz, ms) {
  let f = fmts.get(tz);
  if (f === undefined) {
    try {
      f = new Intl.DateTimeFormat("en-US", { timeZone: tz, hourCycle: "h23", year: "numeric", month: "numeric",
        day: "numeric", hour: "numeric", minute: "numeric", second: "numeric" });
    } catch { f = null; }
    fmts.set(tz, f);
  }
  if (!f) return NaN;
  const p = {};
  for (const x of f.formatToParts(new Date(ms))) p[x.type] = x.value;
  const wall = Date.UTC(+p.year, +p.month - 1, +p.day, +p.hour % 24, +p.minute, +p.second);
  return Math.round((wall - Math.floor(ms / 1000) * 1000) / 1000);
}
"#)]
extern "C" {
    fn tz_offset(tz: &str, ms: f64) -> f64;
}

/// Install the OPFS VFS and open the database. `seed` comes from crypto.getRandomValues.
#[wasm_bindgen]
pub async fn open(seed_hi: u32, seed_lo: u32) -> String {
    of_core::util::seed(((seed_hi as u64) << 32) | seed_lo as u64);
    // Calendar files often name zones (TZID=Europe/Paris) without defining them.
    of_core::ics::set_tz_resolver(|tz, ms| {
        let v = tz_offset(tz, ms as f64);
        (!v.is_nan()).then_some(v as i32)
    });
    let r = async {
        let persistent = install::<sqlite_wasm_rs::WasmOsCallback>(
            &OpfsSAHPoolCfgBuilder::new().directory(".focus-db").initial_capacity(6).build(),
            true,
        )
        .await;
        let (conn, storage) = match persistent {
            Ok(_) => (of_core::rusqlite::Connection::open("focus.sqlite3").map_err(|e| e.to_string())?, "opfs"),
            // No OPFS (e.g. private browsing): run in memory, sync still works.
            Err(_) => (of_core::rusqlite::Connection::open_in_memory().map_err(|e| e.to_string())?, "memory"),
        };
        let store = Store::open(conn)?;
        STORE.with(|s| *s.borrow_mut() = Some(Rc::new(store)));
        Ok(json!({ "storage": storage }))
    }
    .await;
    reply(r)
}

/// Synchronous request/response for everything except network sync.
#[wasm_bindgen]
pub fn call(op: &str, args: &str) -> String {
    let args: Value = if args.is_empty() { Value::Null } else {
        match serde_json::from_str(args) {
            Ok(v) => v,
            Err(e) => return reply(Err(e.to_string())),
        }
    };
    STORE.with(|s| match s.borrow().as_ref() {
        Some(st) => reply(st.call(op, &args)),
        None => reply(Err("database not open".into())),
    })
}

/// Full WebDAV sync cycle. Config comes from settings (dav.url, dav.user, dav.pass, dav.dir).
#[wasm_bindgen]
pub async fn sync_now(compact: bool) -> String {
    let r = async {
        let cfg = STORE.with(|s| s.borrow().as_ref().map(|st| st.call("settings", &Value::Null)))
            .ok_or("database not open")??;
        let url = cfg.get("dav.url").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).ok_or("Set a WebDAV URL in Settings first")?;
        let client = dav::Client::new(
            url,
            cfg.get("dav.user").and_then(|v| v.as_str()).unwrap_or(""),
            cfg.get("dav.pass").and_then(|v| v.as_str()).unwrap_or(""),
        );
        let dir = cfg.get("dav.dir").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).unwrap_or("OmniFocus.ofocus").to_string();
        // Shared handle: UI calls keep working while network I/O is in flight.
        // Sync only touches the DB between awaits, in short atomic transactions.
        let store = STORE.with(|s| s.borrow().clone()).ok_or("database not open")?;
        let pass = cfg.get("dav.pass").and_then(|v| v.as_str()).unwrap_or("");
        let phrase = cfg.get("dav.passphrase").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).unwrap_or(pass);
        // OmniFileStore normalizes the passphrase to NFC before PBKDF2.
        let phrase: String = js_sys::JsString::from(phrase).normalize("NFC").into();
        let encrypt_new = cfg.get("dav.encrypt").and_then(|v| v.as_bool().or_else(|| v.as_str().map(|s| s != "false"))).unwrap_or(true);
        let res = sync::sync(&store, &client, sync::SyncOpts { dir: &dir, client_name: "Focus PWA", passphrase: &phrase, encrypt_new, compact }).await;
        res
    }
    .await;
    reply(r)
}

/// Add a file to a task. `args`: {task, name, mime}. Bytes arrive as a Uint8Array.
#[wasm_bindgen]
pub fn attach_put(args: &str, bytes: &[u8]) -> String {
    let a: Value = match serde_json::from_str(args) {
        Ok(v) => v,
        Err(e) => return reply(Err(e.to_string())),
    };
    STORE.with(|s| match s.borrow().as_ref() {
        Some(st) => reply(st.attach_put(&a, bytes)),
        None => reply(Err("database not open".into())),
    })
}

/// An attachment's bytes, or an empty array when this device doesn't have them yet.
#[wasm_bindgen]
pub fn attach_get(id: &str) -> Vec<u8> {
    STORE.with(|s| s.borrow().as_ref().and_then(|st| st.attach_get(id).ok().flatten()).unwrap_or_default())
}

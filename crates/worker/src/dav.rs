//! WebDAV over `fetch`. The server must allow CORS for this origin (see README),
//! or serve the PWA from the same origin.

use of_core::ofocus;
use of_core::sync::{Dav, DavEntry};
use js_sys::{Uint8Array, Promise};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{Request, RequestInit, Response};

type R<T> = Result<T, String>;

#[wasm_bindgen::prelude::wasm_bindgen(inline_js = r#"
export async function pbkdf2(pass, salt, rounds, hash, len) {
  const key = await crypto.subtle.importKey("raw", pass, "PBKDF2", false, ["deriveBits"]);
  const bits = await crypto.subtle.deriveBits({ name: "PBKDF2", salt, iterations: rounds, hash }, key, len * 8);
  return new Uint8Array(bits);
}
export function fill_random(buf) { crypto.getRandomValues(buf); }
"#)]
extern "C" {
    #[wasm_bindgen::prelude::wasm_bindgen(catch)]
    async fn pbkdf2(pass: &[u8], salt: &[u8], rounds: u32, hash: &str, len: usize) -> Result<JsValue, JsValue>;
    fn fill_random(buf: &mut [u8]);
}

pub struct Client {
    base: String,
    auth: Option<String>,
}

fn b64(input: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for c in input.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                out.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn pct_encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'=' | b'+' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn js_err(e: JsValue) -> String {
    e.as_string()
        .or_else(|| js_sys::Reflect::get(&e, &"message".into()).ok().and_then(|m| m.as_string()))
        .map(|m| format!("Network error: {m} (check the URL and the server's CORS settings)"))
        .unwrap_or_else(|| "network error".into())
}

impl Client {
    pub fn new(base: &str, user: &str, pass: &str) -> Self {
        let mut base = base.trim().to_string();
        if !base.ends_with('/') {
            base.push('/');
        }
        let auth = (!user.is_empty()).then(|| format!("Basic {}", b64(format!("{user}:{pass}").as_bytes())));
        Client { base, auth }
    }

    fn url(&self, path: &str) -> String {
        let enc: Vec<String> = path.split('/').filter(|s| !s.is_empty()).map(pct_encode_segment).collect();
        // Keep a trailing slash: collections must be addressed as "dir/", or servers answer
        // with a redirect (which Apache behind a TLS proxy points at http://, and browsers block).
        let slash = if path.ends_with('/') && !enc.is_empty() { "/" } else { "" };
        format!("{}{}{}", self.base, enc.join("/"), slash)
    }

    async fn req(&self, method: &str, path: &str, body: Option<Vec<u8>>, headers: &[(&str, &str)]) -> R<Response> {
        let init = RequestInit::new();
        init.set_method(method);
        let h = web_sys::Headers::new().map_err(js_err)?;
        if let Some(a) = &self.auth {
            h.set("Authorization", a).map_err(js_err)?;
        }
        for (k, v) in headers {
            h.set(k, v).map_err(js_err)?;
        }
        init.set_headers(&h);
        init.set_cache(web_sys::RequestCache::NoStore);
        if let Some(b) = body {
            let arr = Uint8Array::from(b.as_slice());
            init.set_body(&arr);
        }
        let req = Request::new_with_str_and_init(&self.url(path), &init).map_err(js_err)?;
        let global: web_sys::WorkerGlobalScope = js_sys::global().unchecked_into();
        let resp: Response = JsFuture::from(global.fetch_with_request(&req)).await.map_err(js_err)?.unchecked_into();
        Ok(resp)
    }

    async fn bytes(resp: &Response) -> R<Vec<u8>> {
        let p: Promise = resp.array_buffer().map_err(js_err)?;
        let buf = JsFuture::from(p).await.map_err(js_err)?;
        Ok(Uint8Array::new(&buf).to_vec())
    }
}

fn status_err(method: &str, path: &str, s: u16) -> String {
    match s {
        401 | 403 => format!("{method} {path}: authentication failed ({s})"),
        _ => format!("{method} {path}: HTTP {s}"),
    }
}

impl Dav for Client {
    async fn list(&self, dir: &str) -> R<Option<Vec<DavEntry>>> {
        let body = br#"<?xml version="1.0" encoding="utf-8"?><d:propfind xmlns:d="DAV:"><d:prop><d:resourcetype/></d:prop></d:propfind>"#;
        let r = self
            .req("PROPFIND", &format!("{dir}/"), Some(body.to_vec()), &[("Depth", "1"), ("Content-Type", "application/xml; charset=utf-8")])
            .await?;
        if r.status() == 404 {
            return Ok(None);
        }
        if r.status() != 207 && !r.ok() {
            return Err(status_err("PROPFIND", dir, r.status()));
        }
        let xml = String::from_utf8(Self::bytes(&r).await?).map_err(|e| e.to_string())?;
        let root = ofocus::parse_xml(&xml)?;
        let mut out = Vec::new();
        for resp in root.children.iter().filter(|c| c.name == "response") {
            let Some(href) = resp.child("href") else { continue };
            let href = pct_decode(href.text.trim());
            let name = href.trim_end_matches('/').rsplit('/').next().unwrap_or("").to_string();
            let is_dir = resp
                .children
                .iter()
                .filter(|c| c.name == "propstat")
                .any(|ps| ps.child("prop").and_then(|p| p.child("resourcetype")).and_then(|r| r.child("collection")).is_some());
            // The first entry is the directory itself.
            let dir_name = dir.trim_end_matches('/').rsplit('/').next().unwrap_or("");
            if is_dir && name == dir_name {
                continue;
            }
            out.push(DavEntry { name, is_dir });
        }
        Ok(Some(out))
    }

    async fn get(&self, path: &str) -> R<Vec<u8>> {
        let r = self.req("GET", path, None, &[]).await?;
        if !r.ok() {
            return Err(status_err("GET", path, r.status()));
        }
        Self::bytes(&r).await
    }

    async fn put(&self, path: &str, body: Vec<u8>, ct: &str) -> R<()> {
        let r = self.req("PUT", path, Some(body), &[("Content-Type", ct)]).await?;
        if !r.ok() {
            return Err(status_err("PUT", path, r.status()));
        }
        Ok(())
    }

    async fn delete(&self, path: &str) -> R<()> {
        let r = self.req("DELETE", path, None, &[]).await?;
        if !r.ok() && r.status() != 404 {
            return Err(status_err("DELETE", path, r.status()));
        }
        Ok(())
    }

    async fn kdf(&self, pass: &[u8], salt: &[u8], rounds: u32, prf: &str, len: usize) -> R<Vec<u8>> {
        let hash = match prf {
            "sha1" => "SHA-1",
            "sha256" => "SHA-256",
            "sha512" => "SHA-512",
            p => return Err(format!("unsupported PRF {p}")),
        };
        let v = pbkdf2(pass, salt, rounds, hash, len).await.map_err(js_err)?;
        Ok(Uint8Array::new(&v).to_vec())
    }

    fn random(&self, buf: &mut [u8]) {
        // getRandomValues caps each call at 65536 bytes.
        for chunk in buf.chunks_mut(65536) {
            fill_random(chunk);
        }
    }

    async fn mkcol(&self, path: &str) -> R<()> {
        let r = self.req("MKCOL", &format!("{path}/"), None, &[]).await?;
        if !r.ok() && r.status() != 405 {
            return Err(status_err("MKCOL", path, r.status()));
        }
        Ok(())
    }
}

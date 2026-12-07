//! OmniFileStore encryption, as used by encrypted OmniFocus sync databases.
//! Follows Omni's published format (OmniGroup/Frameworks/OmniFileStore):
//!
//! `encrypted` (plist, cleartext): a 1-element array of a dict with
//!   method="password", algorithm="PBKDF2; aes128-wrap", rounds, salt, prf, key.
//!   KEK = PBKDF2(NFC(passphrase), salt, rounds, prf) — 16 bytes for sha1, 32 for sha256/512.
//!   key = RFC 3394 AES-wrap(KEK, secrets).
//! secrets: records of [type u8][len u8 in 4-byte quads][slot id u16 BE][data], 0-terminated.
//!
//! Each encrypted file:
//!   magic "OmniFileEncryption\0\0" | info len u16 BE | info (slot id u16 BE [+ wrapped file key])
//!   | zero pad to 16 | segments | file MAC (32)
//!   segment = IV(12) | MAC(20) | AES-128-CTR(ciphertext, counter = IV ‖ BE32 from 0), ≤ 64 KiB plain
//!   segment MAC = HMAC-SHA256(hmacKey, IV ‖ BE32(segment index) ‖ ciphertext)[..20]
//!   file MAC    = HMAC-SHA256(hmacKey, 0x01 ‖ all segment MACs)

use crate::ofocus::{esc, parse_xml};
use crate::ops::R;
use aes::cipher::{KeyIvInit, StreamCipher};
use hmac::{Hmac, Mac};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;
type Aes128Ctr = ctr::Ctr32BE<aes::Aes128>;

pub const METADATA_FILE: &str = "encrypted";
pub const MAGIC_V1: &[u8] = b"OmniFileEncryption\x00\x00";
pub const MAGIC_V06: &[u8] = b"OmniFileStore Encryption\x00STRAWMAN-6";
const IV_LEN: usize = 12;
const MAC_LEN: usize = 20;
const PAGE: usize = 65536;
const ENC_PAGE: usize = IV_LEN + MAC_LEN + PAGE;
const FILE_MAC_LEN: usize = 32;
const FILE_MAC_VERSION: u8 = 1;
pub const DEFAULT_ROUNDS: u32 = 1_000_000;

pub mod slot {
    pub const NONE: u8 = 0;
    pub const ACTIVE_AESWRAP: u8 = 1;
    pub const RETIRED_AESWRAP: u8 = 2;
    pub const ACTIVE_AES_CTR_HMAC: u8 = 3;
    pub const RETIRED_AES_CTR_HMAC: u8 = 4;
    pub const PLAINTEXT_MASK: u8 = 5;
    pub const RETIRED_PLAINTEXT_MASK: u8 = 6;
}

#[derive(Debug, Clone, PartialEq)]
pub struct Slot {
    pub tp: u8,
    pub id: u16,
    pub data: Vec<u8>,
}

/// Parsed `encrypted` metadata.
#[derive(Debug, Clone)]
pub struct Metadata {
    pub rounds: u32,
    pub salt: Vec<u8>,
    pub prf: String,
    pub wrapped: Vec<u8>,
}

impl Metadata {
    pub fn kek_len(&self) -> usize {
        if self.prf == "sha1" { 16 } else { 32 }
    }
}

// ------------------------------------------------------------------ base64

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn b64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for c in input.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            out.push(if i <= c.len() { B64[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

pub fn b64_decode(s: &str) -> R<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0);
    for ch in s.bytes() {
        let v = match ch {
            b'A'..=b'Z' => ch - b'A',
            b'a'..=b'z' => ch - b'a' + 26,
            b'0'..=b'9' => ch - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            c if c.is_ascii_whitespace() => continue,
            _ => return Err("invalid base64".into()),
        } as u32;
        acc = acc << 6 | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Ok(out)
}

// ------------------------------------------------------------------ metadata plist

pub fn parse_metadata(bytes: &[u8]) -> R<Metadata> {
    let xml = std::str::from_utf8(bytes).map_err(|_| "encryption metadata is not an XML plist")?;
    let plist = parse_xml(xml)?;
    // Current format: <plist><array><dict>…</dict></array></plist>; also accept a bare dict.
    let mut node = plist.children.first().ok_or("empty encryption metadata")?;
    if node.name == "array" {
        node = node.children.first().ok_or("empty encryption metadata array")?;
    }
    if node.name != "dict" {
        return Err("unexpected encryption metadata layout".into());
    }
    let mut get = std::collections::HashMap::new();
    let mut it = node.children.iter();
    while let (Some(k), Some(v)) = (it.next(), it.next()) {
        if k.name == "key" {
            get.insert(k.text.as_str(), v);
        }
    }
    let text = |k: &str| get.get(k).map(|e| e.text.trim().to_string());
    match text("method").as_deref() {
        Some("password") => {}
        Some(m) => return Err(format!("unsupported encryption method '{m}'")),
        None => return Err("encryption metadata has no method".into()),
    }
    if text("algorithm").as_deref() != Some("PBKDF2; aes128-wrap") {
        return Err(format!("unsupported encryption algorithm {:?}", text("algorithm")));
    }
    let prf = text("prf").unwrap_or_else(|| "sha1".into());
    if !matches!(prf.as_str(), "sha1" | "sha256" | "sha512") {
        return Err(format!("unsupported PBKDF2 PRF '{prf}'"));
    }
    Ok(Metadata {
        rounds: text("rounds").and_then(|r| r.parse().ok()).ok_or("bad PBKDF2 rounds")?,
        salt: b64_decode(&text("salt").ok_or("missing salt")?)?,
        prf,
        wrapped: b64_decode(&text("key").ok_or("missing wrapped key")?)?,
    })
}

pub fn metadata_plist(m: &Metadata) -> String {
    let mut s = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<array>\n\t<dict>\n",
    );
    let mut kv = |k: &str, tag: &str, v: &str| {
        s.push_str("\t\t<key>");
        s.push_str(k);
        s.push_str("</key>\n\t\t<");
        s.push_str(tag);
        s.push('>');
        esc(v, &mut s);
        s.push_str("</");
        s.push_str(tag);
        s.push_str(">\n");
    };
    kv("algorithm", "string", "PBKDF2; aes128-wrap");
    kv("key", "data", &b64_encode(&m.wrapped));
    kv("method", "string", "password");
    kv("prf", "string", &m.prf);
    kv("rounds", "integer", &m.rounds.to_string());
    kv("salt", "data", &b64_encode(&m.salt));
    s.push_str("\t</dict>\n</array>\n</plist>\n");
    s
}

/// PBKDF2 in Rust (used natively; the worker uses WebCrypto for speed).
pub fn pbkdf2(password: &[u8], salt: &[u8], rounds: u32, prf: &str, len: usize) -> R<Vec<u8>> {
    let mut out = vec![0u8; len];
    match prf {
        "sha1" => pbkdf2::pbkdf2_hmac::<sha1::Sha1>(password, salt, rounds, &mut out),
        "sha256" => pbkdf2::pbkdf2_hmac::<sha2::Sha256>(password, salt, rounds, &mut out),
        "sha512" => pbkdf2::pbkdf2_hmac::<sha2::Sha512>(password, salt, rounds, &mut out),
        p => return Err(format!("unsupported PRF {p}")),
    }
    Ok(out)
}

fn unwrap_key(kek: &[u8], wrapped: &[u8]) -> R<Vec<u8>> {
    if wrapped.len() < 16 || wrapped.len() % 8 != 0 {
        return Err("malformed wrapped key".into());
    }
    let r = match kek.len() {
        16 => aes_kw::KekAes128::new(kek.into()).unwrap_vec(wrapped),
        32 => aes_kw::KekAes256::new(kek.into()).unwrap_vec(wrapped),
        _ => return Err("bad key-encryption key length".into()),
    };
    r.map_err(|_| "wrong encryption passphrase".to_string())
}

fn wrap_key(kek: &[u8], plain: &[u8]) -> R<Vec<u8>> {
    let r = match kek.len() {
        16 => aes_kw::KekAes128::new(kek.into()).wrap_vec(plain),
        32 => aes_kw::KekAes256::new(kek.into()).wrap_vec(plain),
        _ => return Err("bad key-encryption key length".into()),
    };
    r.map_err(|e| format!("key wrap failed: {e:?}"))
}

// ------------------------------------------------------------------ document key

#[derive(Debug, Clone, PartialEq)]
pub struct DocKey {
    pub slots: Vec<Slot>,
}

impl DocKey {
    /// Parse the unwrapped secrets blob.
    pub fn from_secrets(b: &[u8]) -> R<Self> {
        let mut slots = Vec::new();
        let mut i = 0;
        while i < b.len() {
            let tp = b[i];
            if tp == slot::NONE {
                break;
            }
            if i + 4 > b.len() {
                return Err("truncated key slot".into());
            }
            let len = b[i + 1] as usize * 4;
            let id = u16::from_be_bytes([b[i + 2], b[i + 3]]);
            let data = b.get(i + 4..i + 4 + len).ok_or("truncated key slot data")?.to_vec();
            slots.push(Slot { tp, id, data });
            i += 4 + len;
        }
        Ok(DocKey { slots })
    }

    pub fn secrets(&self) -> Vec<u8> {
        let mut b = Vec::new();
        for s in &self.slots {
            let mut data = s.data.clone();
            while data.len() % 4 != 0 {
                data.push(0);
            }
            b.push(s.tp);
            b.push((data.len() / 4) as u8);
            b.extend_from_slice(&s.id.to_be_bytes());
            b.extend_from_slice(&data);
        }
        while b.len() % 8 != 0 || b.len() < 16 {
            b.push(0);
        }
        b
    }

    pub fn unwrap(kek: &[u8], meta: &Metadata) -> R<Self> {
        Self::from_secrets(&unwrap_key(kek, &meta.wrapped)?)
    }

    pub fn wrap(&self, kek: &[u8]) -> R<Vec<u8>> {
        wrap_key(kek, &self.secrets())
    }

    /// A fresh key with one active AES-CTR-HMAC slot.
    pub fn generate(random: &mut dyn FnMut(&mut [u8])) -> Self {
        let mut data = vec![0u8; 32];
        random(&mut data);
        let mut id = [0u8; 2];
        random(&mut id);
        DocKey { slots: vec![Slot { tp: slot::ACTIVE_AES_CTR_HMAC, id: u16::from_be_bytes(id) % 1000 + 1, data }] }
    }

    fn policy(&self, name: &str) -> Option<u8> {
        self.slots
            .iter()
            .filter(|s| matches!(s.tp, slot::PLAINTEXT_MASK | slot::RETIRED_PLAINTEXT_MASK))
            .find(|s| {
                let suffix: Vec<u8> = s.data.iter().copied().take_while(|&c| c != 0).collect();
                name.as_bytes().ends_with(&suffix)
            })
            .map(|s| s.tp)
    }

    /// Keys (aes, hmac) for a file, given its info bytes.
    fn file_keys(&self, info: &[u8]) -> R<([u8; 16], [u8; 16])> {
        if info.len() < 2 {
            return Err("encrypted file has no key slot".into());
        }
        let id = u16::from_be_bytes([info[0], info[1]]);
        let s = self.slots.iter().find(|s| s.id == id).ok_or_else(|| format!("unknown key slot {id}"))?;
        let material = match s.tp {
            slot::ACTIVE_AES_CTR_HMAC | slot::RETIRED_AES_CTR_HMAC => {
                if info.len() != 2 {
                    return Err("unexpected file key info".into());
                }
                s.data.clone()
            }
            slot::ACTIVE_AESWRAP | slot::RETIRED_AESWRAP => unwrap_key(&s.data[..16], &info[2..])?,
            t => return Err(format!("key slot type {t} can't decrypt files")),
        };
        if material.len() < 32 {
            return Err("short file key".into());
        }
        let (mut a, mut h) = ([0u8; 16], [0u8; 16]);
        a.copy_from_slice(&material[..16]);
        h.copy_from_slice(&material[16..32]);
        Ok((a, h))
    }

    /// Decrypt one file. Plaintext files pass through only if a policy slot allows it
    /// (or, leniently, if they clearly aren't encrypted and match a known plaintext name).
    pub fn decrypt(&self, name: &str, data: &[u8]) -> R<Vec<u8>> {
        let magic_len = if data.starts_with(MAGIC_V1) {
            MAGIC_V1.len()
        } else if data.starts_with(MAGIC_V06) {
            MAGIC_V06.len()
        } else if self.policy(name).is_some() {
            return Ok(data.to_vec());
        } else {
            return Err(format!("{name}: not encrypted, but the database requires encryption"));
        };
        let bad = || format!("{name}: corrupt encrypted file");
        let info_len = u16::from_be_bytes([*data.get(magic_len).ok_or_else(bad)?, *data.get(magic_len + 1).ok_or_else(bad)?]) as usize;
        if info_len == 0 {
            return Err(bad());
        }
        let info = data.get(magic_len + 2..magic_len + 2 + info_len).ok_or_else(bad)?;
        let header_len = (magic_len + 2 + info_len).div_ceil(16) * 16;
        if data.len() < header_len + FILE_MAC_LEN || data[magic_len + 2 + info_len..header_len].iter().any(|&b| b != 0) {
            return Err(bad());
        }
        let (aes_key, hmac_key) = self.file_keys(info)?;
        let body = &data[header_len..data.len() - FILE_MAC_LEN];
        let file_mac = &data[data.len() - FILE_MAC_LEN..];
        let mut out = Vec::with_capacity(body.len());
        let mut fmac = HmacSha256::new_from_slice(&hmac_key).unwrap();
        fmac.update(&[FILE_MAC_VERSION]);
        for (idx, seg) in body.chunks(ENC_PAGE).enumerate() {
            if seg.len() < IV_LEN + MAC_LEN {
                return Err(bad());
            }
            let (iv, rest) = seg.split_at(IV_LEN);
            let (mac, ct) = rest.split_at(MAC_LEN);
            let mut h = HmacSha256::new_from_slice(&hmac_key).unwrap();
            h.update(iv);
            h.update(&(idx as u32).to_be_bytes());
            h.update(ct);
            h.verify_truncated_left(mac).map_err(|_| format!("{name}: segment {idx} failed authentication (wrong key or tampered)"))?;
            fmac.update(mac);
            let mut block = [0u8; 16];
            block[..IV_LEN].copy_from_slice(iv);
            let start = out.len();
            out.extend_from_slice(ct);
            Aes128Ctr::new((&aes_key).into(), (&block).into()).apply_keystream(&mut out[start..]);
        }
        fmac.verify_slice(file_mac).map_err(|_| format!("{name}: file failed authentication"))?;
        Ok(out)
    }

    /// Encrypt one file with the active AES-CTR-HMAC slot (unless a plaintext policy applies).
    pub fn encrypt(&self, name: &str, plain: &[u8], random: &mut dyn FnMut(&mut [u8])) -> R<Vec<u8>> {
        if self.policy(name) == Some(slot::PLAINTEXT_MASK) {
            return Ok(plain.to_vec());
        }
        let s = self
            .slots
            .iter()
            .find(|s| s.tp == slot::ACTIVE_AES_CTR_HMAC)
            .ok_or("database key has no active encryption slot")?;
        let mut header = MAGIC_V1.to_vec();
        header.extend_from_slice(&2u16.to_be_bytes());
        header.extend_from_slice(&s.id.to_be_bytes());
        while header.len() % 16 != 0 {
            header.push(0);
        }
        let (aes_key, hmac_key) = self.file_keys(&s.id.to_be_bytes())?;
        let mut out = header;
        out.reserve(plain.len() + (plain.len() / PAGE + 1) * (IV_LEN + MAC_LEN) + FILE_MAC_LEN);
        let mut fmac = HmacSha256::new_from_slice(&hmac_key).unwrap();
        fmac.update(&[FILE_MAC_VERSION]);
        // An empty file still gets one (empty) segment: every reader accepts that.
        let chunks: Vec<&[u8]> = if plain.is_empty() { vec![&[]] } else { plain.chunks(PAGE).collect() };
        for (idx, chunk) in chunks.into_iter().enumerate() {
            let mut iv = [0u8; IV_LEN];
            random(&mut iv);
            let mut ct = chunk.to_vec();
            let mut block = [0u8; 16];
            block[..IV_LEN].copy_from_slice(&iv);
            Aes128Ctr::new((&aes_key).into(), (&block).into()).apply_keystream(&mut ct);
            let mut h = HmacSha256::new_from_slice(&hmac_key).unwrap();
            h.update(&iv);
            h.update(&(idx as u32).to_be_bytes());
            h.update(&ct);
            let mac = h.finalize().into_bytes();
            fmac.update(&mac[..MAC_LEN]);
            out.extend_from_slice(&iv);
            out.extend_from_slice(&mac[..MAC_LEN]);
            out.extend_from_slice(&ct);
        }
        out.extend_from_slice(&fmac.finalize().into_bytes());
        Ok(out)
    }
}

/// Create metadata + key for a new encrypted database.
pub fn new_database(kek_from: impl FnOnce(&Metadata) -> R<Vec<u8>>, random: &mut dyn FnMut(&mut [u8]), rounds: u32) -> R<(Metadata, DocKey, Vec<u8>)> {
    let mut salt = vec![0u8; 20];
    random(&mut salt);
    let mut meta = Metadata { rounds, salt, prf: "sha1".into(), wrapped: vec![] };
    let kek = kek_from(&meta)?;
    let key = DocKey::generate(random);
    meta.wrapped = key.wrap(&kek)?;
    Ok((meta, key, kek))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rng() -> impl FnMut(&mut [u8]) {
        let mut x = 0x1234_5678_9abc_def0u64;
        move |b: &mut [u8]| {
            for v in b {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                *v = x as u8;
            }
        }
    }

    #[test]
    fn roundtrip_sizes_and_tamper() {
        let mut r = rng();
        let (meta, key, _) = new_database(|m| pbkdf2(b"pw", &m.salt, 1000, &m.prf, m.kek_len()), &mut r, 1000).unwrap();
        let reparsed = parse_metadata(metadata_plist(&meta).as_bytes()).unwrap();
        let kek = pbkdf2(b"pw", &reparsed.salt, reparsed.rounds, &reparsed.prf, reparsed.kek_len()).unwrap();
        let key2 = DocKey::unwrap(&kek, &reparsed).unwrap();
        assert_eq!(key2.slots, key.slots);
        let bad = pbkdf2(b"nope", &reparsed.salt, reparsed.rounds, &reparsed.prf, 16).unwrap();
        assert!(DocKey::unwrap(&bad, &reparsed).unwrap_err().contains("passphrase"));
        for n in [0usize, 1, 100, PAGE - 1, PAGE, PAGE + 1, 3 * PAGE + 17] {
            let plain: Vec<u8> = (0..n).map(|i| (i * 31 % 251) as u8).collect();
            let enc = key.encrypt("x.zip", &plain, &mut r).unwrap();
            assert_eq!(key2.decrypt("x.zip", &enc).unwrap(), plain, "size {n}");
            if n > 0 {
                let mut t = enc.clone();
                t[40] ^= 1;
                assert!(key2.decrypt("x.zip", &t).is_err());
            }
        }
        assert!(key.decrypt("y.zip", b"PK\x03\x04plain").is_err());
    }
}

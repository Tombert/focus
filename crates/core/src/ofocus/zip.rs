//! Minimal zip codec: OmniFocus transaction files are zips holding `contents.xml`.
//! Hand-rolled (stored + deflate) to keep the wasm small.

fn crc_table() -> &'static [u32; 256] {
    static T: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    T.get_or_init(|| {
        let mut t = [0u32; 256];
        for (i, v) in t.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            }
            *v = c;
        }
        t
    })
}

pub fn crc32(data: &[u8]) -> u32 {
    let t = crc_table();
    let mut c = !0u32;
    for &b in data {
        c = t[((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8);
    }
    !c
}

fn u16le(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?))
}
fn u32le(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?))
}

/// Read all entries as (name, bytes).
pub fn read(zip: &[u8]) -> Result<Vec<(String, Vec<u8>)>, String> {
    let bad = || "malformed zip".to_string();
    let min = zip.len().saturating_sub(22 + 65535);
    let eocd = (min..zip.len().saturating_sub(21))
        .rev()
        .find(|&i| u32le(zip, i) == Some(0x0605_4b50))
        .ok_or_else(bad)?;
    let count = u16le(zip, eocd + 10).ok_or_else(bad)? as usize;
    let mut off = u32le(zip, eocd + 16).ok_or_else(bad)? as usize;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        if u32le(zip, off) != Some(0x0201_4b50) {
            return Err(bad());
        }
        let method = u16le(zip, off + 10).ok_or_else(bad)?;
        let csize = u32le(zip, off + 20).ok_or_else(bad)? as usize;
        let usize_ = u32le(zip, off + 24).ok_or_else(bad)? as usize;
        let nlen = u16le(zip, off + 28).ok_or_else(bad)? as usize;
        let xlen = u16le(zip, off + 30).ok_or_else(bad)? as usize;
        let clen = u16le(zip, off + 32).ok_or_else(bad)? as usize;
        let lho = u32le(zip, off + 42).ok_or_else(bad)? as usize;
        let name = String::from_utf8_lossy(zip.get(off + 46..off + 46 + nlen).ok_or_else(bad)?).into_owned();
        off += 46 + nlen + xlen + clen;
        if u32le(zip, lho) != Some(0x0403_4b50) {
            return Err(bad());
        }
        let ln = u16le(zip, lho + 26).ok_or_else(bad)? as usize;
        let lx = u16le(zip, lho + 28).ok_or_else(bad)? as usize;
        let start = lho + 30 + ln + lx;
        let data = zip.get(start..start + csize).ok_or_else(bad)?;
        let bytes = match method {
            0 => data.to_vec(),
            8 => miniz_oxide::inflate::decompress_to_vec_with_limit(data, usize_.max(1) * 2 + 1024)
                .map_err(|e| format!("inflate: {e:?}"))?,
            m => return Err(format!("unsupported zip method {m}")),
        };
        out.push((name, bytes));
    }
    Ok(out)
}

fn dos_time(ms: i64) -> (u16, u16) {
    use chrono::{Datelike, Timelike};
    let d = chrono::DateTime::from_timestamp_millis(ms).unwrap_or_default().naive_utc();
    let time = ((d.hour() << 11) | (d.minute() << 5) | (d.second() / 2)) as u16;
    let date = ((((d.year() - 1980).max(0) as u32) << 9) | (d.month() << 5) | d.day()) as u16;
    (time, date)
}

/// Write a single-entry deflated zip.
pub fn write_single(name: &str, data: &[u8], now_ms: i64) -> Vec<u8> {
    let comp = miniz_oxide::deflate::compress_to_vec(data, 6);
    let crc = crc32(data);
    let (t, d) = dos_time(now_ms);
    let mut z = Vec::with_capacity(comp.len() + 128);
    let header = |z: &mut Vec<u8>, central: bool| {
        if central {
            z.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            z.extend_from_slice(&20u16.to_le_bytes()); // made by
        } else {
            z.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        }
        z.extend_from_slice(&20u16.to_le_bytes()); // version needed
        z.extend_from_slice(&0u16.to_le_bytes()); // flags
        z.extend_from_slice(&8u16.to_le_bytes()); // deflate
        z.extend_from_slice(&t.to_le_bytes());
        z.extend_from_slice(&d.to_le_bytes());
        z.extend_from_slice(&crc.to_le_bytes());
        z.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        z.extend_from_slice(&(data.len() as u32).to_le_bytes());
        z.extend_from_slice(&(name.len() as u16).to_le_bytes());
        z.extend_from_slice(&0u16.to_le_bytes()); // extra
        if central {
            z.extend_from_slice(&[0; 6]); // comment len, disk, int attrs
            z.extend_from_slice(&0u32.to_le_bytes()); // ext attrs
            z.extend_from_slice(&0u32.to_le_bytes()); // local header offset
        }
        z.extend_from_slice(name.as_bytes());
    };
    header(&mut z, false);
    z.extend_from_slice(&comp);
    let cd = z.len();
    header(&mut z, true);
    let cd_len = z.len() - cd;
    z.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    z.extend_from_slice(&[0; 4]);
    z.extend_from_slice(&1u16.to_le_bytes());
    z.extend_from_slice(&1u16.to_le_bytes());
    z.extend_from_slice(&(cd_len as u32).to_le_bytes());
    z.extend_from_slice(&(cd as u32).to_le_bytes());
    z.extend_from_slice(&0u16.to_le_bytes());
    z
}

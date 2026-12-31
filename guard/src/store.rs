//! Format fail blocklist.bin dan fungsi hash/padanan domain.
//! Hash 64-bit FNV-1a dipilih: deterministik, tiada kebergantungan luar,
//! dan senarai disusun supaya boleh binary-search tanpa memuatkan teks.

use std::fs;
use std::io;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAGIC: &[u8; 4] = b"HGB1";
pub const HEADER_LEN: usize = 32;
pub const VERSION: u16 = 1;

/// Buang trailing dot, huruf kecil, dan sahkan bentuk domain.
/// Mengembalikan None untuk IP, localhost, atau aksara tidak sah.
pub fn normalize_domain(s: &str) -> Option<String> {
    let mut d = s.trim().to_ascii_lowercase();
    d = d.trim_end_matches('.').to_string();
    if let Some(rest) = d.strip_prefix("*.") {
        d = rest.to_string();
    }
    if d.is_empty() || d.len() > 253 || !d.contains('.') {
        return None;
    }
    if d == "localhost" || d.starts_with("localhost.") {
        return None;
    }
    for label in d.split('.') {
        if label.is_empty() || label.len() > 63 {
            return None;
        }
        if !label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
            return None;
        }
    }
    // Tolak IPv4 (semua label numerik)
    if d.split('.').all(|l| l.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    Some(d)
}

/// FNV-1a 64-bit. Input mesti domain sudah dinormalkan.
pub fn hash_domain(d: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in d.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Senarai domain biasa (whitelist/blacklist) — satu domain setiap baris.
pub fn read_domain_set(path: &Path) -> std::collections::HashSet<String> {
    let mut set = std::collections::HashSet::new();
    if let Ok(txt) = fs::read_to_string(path) {
        for line in txt.lines() {
            if let Some(d) = parse_list_line(line) {
                set.insert(d);
            }
        }
    }
    set
}

/// Tafsir satu baris senarai: hosts, AdBlock, dnsmasq, wildcard, atau domain sahaja.
pub fn parse_list_line(line: &str) -> Option<String> {
    let mut l = line.trim();
    if l.is_empty() || l.starts_with('#') || l.starts_with('!') || l.starts_with(';') {
        return None;
    }
    if let Some(i) = l.find(" #") {
        l = &l[..i];
    }
    if l.is_empty() {
        return None;
    }

    // Format hosts: "0.0.0.0 domain" (kadang-kadang beberapa domain selepas IP)
    let parts: Vec<&str> = l.split_whitespace().collect();
    if !parts.is_empty() {
        let first = parts[0];
        if first == "0.0.0.0" || first == "127.0.0.1" || first == "::" || first == "::1" || first == "::0" {
            for p in parts.iter().skip(1) {
                if let Some(d) = normalize_domain(p) {
                    return Some(d);
                }
            }
            return None;
        }
    }

    // Format AdBlock: ||domain^ atau ||domain^$third-party.
    // Hanya peraturan domain penuh; peraturan berpath (||domain/ads) TIDAK boleh
    // dijadikan blok domain (menyebabkan google.com terblok oleh EasyList).
    if let Some(rest) = l.strip_prefix("||") {
        let end = rest.find(|c| c == '^' || c == '$').unwrap_or(rest.len());
        let candidate = &rest[..end];
        if candidate.contains('/') || candidate.contains('*') || candidate.contains('|') {
            return None;
        }
        return normalize_domain(candidate);
    }

    // Format dnsmasq: address=/domain/0.0.0.0, local=/domain/, server=/domain/...
    if let Some(rest) = l
        .strip_prefix("address=/")
        .or_else(|| l.strip_prefix("local=/"))
        .or_else(|| l.strip_prefix("server=/"))
    {
        let end = rest.find('/').unwrap_or(rest.len());
        return normalize_domain(&rest[..end]);
    }

    // Format wildcard *.domain atau domain sahaja
    if parts.len() == 1 {
        return normalize_domain(parts[0]);
    }
    None
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Tulis fail hash atomik: tulis .tmp di direktori sama, kemudian rename.
pub fn write_blockfile(path: &Path, hashes: &[u64], built_at: u64) -> io::Result<usize> {
    let mut buf = Vec::with_capacity(HEADER_LEN + hashes.len() * 8);
    buf.extend_from_slice(MAGIC);
    buf.extend_from_slice(&VERSION.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&(hashes.len() as u64).to_le_bytes());
    buf.extend_from_slice(&built_at.to_le_bytes());
    buf.extend_from_slice(&0u64.to_le_bytes()); // simpanan
    for h in hashes {
        buf.extend_from_slice(&h.to_le_bytes());
    }
    let tmp = {
        let mut s = path.as_os_str().to_os_string();
        s.push(".tmp");
        std::path::PathBuf::from(s)
    };
    fs::write(&tmp, &buf)?;
    fs::rename(&tmp, path)?;
    Ok(buf.len())
}

/// Ganti fail sasaran dengan fail staging tanpa puncak 2x di flash:
/// 1. salin fail lama ke backup (tmpfs /tmp) — guard kekal guna hash lama dalam memori
/// 2. buang fail lama, salin fail baru ke .tmp di direktori sama, rename
/// 3. jika salin gagal, pulihkan fail lama dari backup
pub fn replace_blockfile(out: &Path, staged: &Path, backup: &Path) -> Result<usize, String> {
    let had_old = out.exists();
    if had_old {
        fs::copy(out, backup).map_err(|e| format!("backup {}: {e}", out.display()))?;
        fs::remove_file(out).map_err(|e| format!("buang lama {}: {e}", out.display()))?;
    }
    let tmp_dest = {
        let mut s = out.as_os_str().to_os_string();
        s.push(".tmp");
        std::path::PathBuf::from(s)
    };
    let res = fs::copy(staged, &tmp_dest).and_then(|_| fs::rename(&tmp_dest, out));
    match res {
        Ok(_) => {
            let _ = fs::remove_file(staged);
            let _ = fs::remove_file(backup);
            let len = fs::metadata(out).map(|m| m.len() as usize).map_err(|e| e.to_string())?;
            Ok(len)
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp_dest);
            if had_old {
                let _ = fs::copy(backup, out);
                let _ = fs::remove_file(backup);
            }
            Err(format!("tulis {}: {e}", out.display()))
        }
    }
}

pub struct BlockFile {
    pub count: u64,
    pub built_at: u64,
    pub hashes: Vec<u64>,
    pub bytes: usize,
}

pub fn read_blockfile(path: &Path) -> Result<BlockFile, String> {
    let data = fs::read(path).map_err(|e| format!("baca {}: {e}", path.display()))?;
    if data.len() < HEADER_LEN || &data[0..4] != MAGIC {
        return Err("fail blocklist bukan format HGB1".to_string());
    }
    let version = u16::from_le_bytes([data[4], data[5]]);
    if version != VERSION {
        return Err(format!("versi blocklist tidak disokong: {version}"));
    }
    let count = u64::from_le_bytes(data[8..16].try_into().unwrap());
    let built_at = u64::from_le_bytes(data[16..24].try_into().unwrap());
    let expected = HEADER_LEN + (count as usize) * 8;
    if data.len() != expected {
        return Err(format!(
            "saiz fail tidak sepadan: {} vs jangkaan {}",
            data.len(),
            expected
        ));
    }
    let mut hashes = Vec::with_capacity(count as usize);
    for chunk in data[HEADER_LEN..].chunks_exact(8) {
        hashes.push(u64::from_le_bytes(chunk.try_into().unwrap()));
    }
    Ok(BlockFile {
        count,
        built_at,
        hashes,
        bytes: data.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_basic() {
        assert_eq!(normalize_domain("Example.COM.").as_deref(), Some("example.com"));
        assert_eq!(normalize_domain("*.ads.example.com").as_deref(), Some("ads.example.com"));
        assert_eq!(normalize_domain("1.2.3.4"), None);
        assert_eq!(normalize_domain("localhost"), None);
        assert_eq!(normalize_domain("a..b"), None);
    }

    #[test]
    fn parse_formats() {
        assert_eq!(parse_list_line("0.0.0.0 ads.example.com").as_deref(), Some("ads.example.com"));
        assert_eq!(parse_list_line("||tracker.example.com^").as_deref(), Some("tracker.example.com"));
        assert_eq!(parse_list_line("||ads.example.com^$third-party").as_deref(), Some("ads.example.com"));
        // Peraturan berpath mesti diabaikan, bukan blok seluruh domain
        assert_eq!(parse_list_line("||google.com/adsense/start?x=1"), None);
        assert_eq!(parse_list_line("||site.example.com/path^"), None);
        assert_eq!(parse_list_line("@@||good.example.com^"), None);
        assert_eq!(parse_list_line("address=/bad.example.com/0.0.0.0").as_deref(), Some("bad.example.com"));
        assert_eq!(parse_list_line("local=/local.example.net/").as_deref(), Some("local.example.net"));
        assert_eq!(parse_list_line("# komen"), None);
        assert_eq!(parse_list_line("contoh.example.org").as_deref(), Some("contoh.example.org"));
    }

    #[test]
    fn hash_deterministic_and_distinct() {
        assert_eq!(hash_domain("example.com"), hash_domain("example.com"));
        assert_ne!(hash_domain("example.com"), hash_domain("example.net"));
    }
}

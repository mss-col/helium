//! `helium-guard build` — baca tetapan Helium (providers.txt, blacklist.hosts),
//! muat turun senarai ke /tmp (tmpfs), hash 64-bit, dan tulis blocklist.bin kecil
//! ke /etc/dnsmasq. Tidak menulis senarai mentah ke flash.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::store;

pub const DEFAULT_PROVIDERS: &str = "/etc/dnsmasq/providers.txt";
pub const DEFAULT_BLACKLIST: &str = "/etc/dnsmasq/blacklist.hosts";
pub const DEFAULT_WHITELIST: &str = "/etc/dnsmasq/whitelist.hosts";
pub const DEFAULT_OUT: &str = "/etc/dnsmasq/blocklist.bin";
pub const DEFAULT_META: &str = "/etc/dnsmasq/helium-guard.meta";

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1).cloned())
}

/// Baris provider aktif: `Name="URL"` atau `Name|...|...="URL"`.
/// Baris berawalan '#' tidak aktif.
fn parse_provider(line: &str) -> Option<(String, String)> {
    let l = line.trim();
    if l.is_empty() || l.starts_with('#') {
        return None;
    }
    let eq = l.find("=\"")?;
    let rest = &l[eq + 2..];
    let end = rest.rfind('"')?;
    let url = rest[..end].trim();
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return None;
    }
    let name = l[..eq].split('|').next().unwrap_or("provider").trim().to_string();
    Some((name, url.to_string()))
}

fn download(url: &str, dest: &Path) -> Result<(), String> {
    // curl diutamakan (router ada curl 8.x); wget sebagai sandaran.
    if let Ok(status) = Command::new("curl")
        .args(["-fsSL", "--connect-timeout", "15", "--max-time", "240", "-o"])
        .arg(dest)
        .arg(url)
        .status()
    {
        if status.success() && fs::metadata(dest).map(|m| m.len() > 0).unwrap_or(false) {
            return Ok(());
        }
    }
    if let Ok(status) = Command::new("wget")
        .args(["-q", "-O"])
        .arg(dest)
        .args(["--timeout=30", url])
        .status()
    {
        if status.success() && fs::metadata(dest).map(|m| m.len() > 0).unwrap_or(false) {
            return Ok(());
        }
    }
    Err(format!("gagal muat turun {url}"))
}

pub fn run(args: &[String]) -> Result<(), String> {
    let providers_path = flag(args, "--providers").unwrap_or_else(|| DEFAULT_PROVIDERS.to_string());
    let blacklist_path = flag(args, "--blacklist").unwrap_or_else(|| DEFAULT_BLACKLIST.to_string());
    let whitelist_path = flag(args, "--whitelist").unwrap_or_else(|| DEFAULT_WHITELIST.to_string());
    let out_path = flag(args, "--out").unwrap_or_else(|| DEFAULT_OUT.to_string());
    let meta_path = flag(args, "--meta").unwrap_or_else(|| DEFAULT_META.to_string());
    let tmp_dir = flag(args, "--tmp-dir").unwrap_or_else(|| "/tmp/helium-guard-dl".to_string());

    let tmp = PathBuf::from(&tmp_dir);
    fs::create_dir_all(&tmp).map_err(|e| format!("mkdir {}: {e}", tmp.display()))?;

    let providers_text = fs::read_to_string(&providers_path)
        .map_err(|e| format!("baca {providers_path}: {e}"))?;

    let mut providers: Vec<(String, String)> = Vec::new();
    for line in providers_text.lines() {
        if let Some(p) = parse_provider(line) {
            providers.push(p);
        }
    }
    if providers.is_empty() {
        return Err(format!("tiada provider aktif dalam {providers_path}"));
    }

    let mut all: Vec<u64> = Vec::new();
    let mut ok_names: Vec<String> = Vec::new();
    let mut failed: Vec<String> = Vec::new();
    let mut total_lines: u64 = 0;

    for (i, (name, url)) in providers.iter().enumerate() {
        let dest = tmp.join(format!("p{i}.txt"));
        match download(url, &dest) {
            Ok(()) => {
                let text = match fs::read_to_string(&dest) {
                    Ok(t) => t,
                    Err(_) => {
                        // Cuba baca sebagai bytes (senarai mungkin bukan UTF-8 sempurna)
                        let bytes = fs::read(&dest).unwrap_or_default();
                        String::from_utf8_lossy(&bytes).into_owned()
                    }
                };
                let mut n: u64 = 0;
                for line in text.lines() {
                    if let Some(d) = store::parse_list_line(line) {
                        all.push(store::hash_domain(&d));
                        n += 1;
                    }
                }
                total_lines += n;
                ok_names.push(format!("{name}:{n}"));
                eprintln!("  [OK] {name} — {n} domain");
            }
            Err(e) => {
                eprintln!("  [GAGAL] {name} — {e}");
                failed.push(name.clone());
            }
        }
        let _ = fs::remove_file(&dest);
    }

    // Tambah blacklist pengguna (sentiasa disekat)
    let mut bl_count = 0u64;
    let mut bl_seen: HashSet<String> = HashSet::new();
    if let Ok(txt) = fs::read_to_string(&blacklist_path) {
        for line in txt.lines() {
            if let Some(d) = store::parse_list_line(line) {
                if bl_seen.insert(d.clone()) {
                    all.push(store::hash_domain(&d));
                    bl_count += 1;
                }
            }
        }
    }

    all.sort_unstable();
    all.dedup();

    let built_at = store::now_unix();

    // Tulis ke staging di /tmp (tmpfs), kemudian ganti fail sasaran secara 1x ruang.
    // Puncak flash = saiz fail baru (bukan 2x) — membolehkan ~900k domain.
    let staged = tmp.join("blocklist.new");
    let _ = fs::create_dir_all(&tmp);
    store::write_blockfile(&staged, &all, built_at)
        .map_err(|e| format!("tulis staging {}: {e}", staged.display()))?;
    let backup = tmp.join("blocklist.old");
    let bytes = store::replace_blockfile(Path::new(&out_path), &staged, &backup)?;
    let _ = fs::remove_dir_all(&tmp);

    // Beritahu dnsmasq bersihkan cache (min_cache_ttl 3600s) supaya senarai baru
    // berkuat kuasa serta-merta. Best-effort: tiada pidof/dnsmasq = abaikan.
    let _ = Command::new("sh")
        .arg("-c")
        .arg("kill -HUP $(pidof dnsmasq) 2>/dev/null")
        .status();

    // Kira whitelist untuk metadata sahaja
    let wl_count = store::read_domain_set(Path::new(&whitelist_path)).len();

    let meta = format!(
        "{{\"built_at\":{},\"count\":{},\"bytes\":{},\"raw_entries\":{},\"blacklist\":{},\"whitelist\":{},\"providers\":[{}],\"failed\":[{}]}}\n",
        built_at,
        all.len(),
        bytes,
        total_lines,
        bl_count,
        wl_count,
        ok_names.iter().map(|s| format!("\"{}\"", s.replace('"', ""))).collect::<Vec<_>>().join(","),
        failed.iter().map(|s| format!("\"{}\"", s.replace('"', ""))).collect::<Vec<_>>().join(","),
    );
    let meta_tmp = format!("{meta_path}.tmp");
    fs::write(&meta_tmp, meta).map_err(|e| format!("tulis {meta_tmp}: {e}"))?;
    fs::rename(&meta_tmp, &meta_path).map_err(|e| format!("rename {meta_path}: {e}"))?;

    println!(
        "helium-guard: {} domain unik ({} entri mentah), {} bait, {} provider OK, {} gagal, blacklist {}",
        all.len(),
        total_lines,
        bytes,
        ok_names.len(),
        failed.len(),
        bl_count
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_legacy_and_pipe() {
        let a = parse_provider("NoCoin=\"https://example.com/a.txt\"").unwrap();
        assert_eq!(a.0, "NoCoin");
        assert_eq!(a.1, "https://example.com/a.txt");
        let b = parse_provider("HageZi_ProPlus|Global|x|ads|desc=\"https://example.com/p.txt\"").unwrap();
        assert_eq!(b.0, "HageZi_ProPlus");
        assert_eq!(b.1, "https://example.com/p.txt");
        assert!(parse_provider("#NoCoin=\"https://example.com\"").is_none());
    }
}

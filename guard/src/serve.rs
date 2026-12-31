//! `helium-guard serve` — DNS proxy ringan (UDP + TCP) di 127.0.0.1:5353.
//! Menyemak whitelist -> blacklist -> hash blocklist (exact + suffix),
//! kemudian teruskan ke https-dns-proxy hulu (5053/5054) dengan failover.

use std::collections::HashSet;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::Path;
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};

use crate::store;

pub const DEFAULT_LISTEN: &str = "127.0.0.1:5353";
pub const DEFAULT_BLOCKLIST: &str = "/etc/dnsmasq/blocklist.bin";
pub const DEFAULT_WHITELIST: &str = "/etc/dnsmasq/whitelist.hosts";
pub const DEFAULT_BLACKLIST: &str = "/etc/dnsmasq/blacklist.hosts";
const DEFAULT_UPSTREAMS: [&str; 2] = ["127.0.0.1:5053", "127.0.0.1:5054"];
const DEFAULT_TIMEOUT_MS: u64 = 2500;

struct State {
    hashes: Vec<u64>,
    whitelist: HashSet<String>,
    blacklist: HashSet<String>,
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1).cloned())
}

fn flags(args: &[String], name: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == name {
            if let Some(v) = args.get(i + 1) {
                out.push(v.clone());
                i += 1;
            }
        }
        i += 1;
    }
    out
}

fn suffix_in_set(set: &HashSet<String>, name: &str) -> bool {
    let mut n = name;
    loop {
        if set.contains(n) {
            return true;
        }
        match n.find('.') {
            Some(i) => {
                n = &n[i + 1..];
                if !n.contains('.') {
                    return false;
                }
            }
            None => return false,
        }
    }
}

fn suffix_in_hashes(hashes: &[u64], name: &str) -> bool {
    let mut n = name;
    loop {
        if hashes.binary_search(&store::hash_domain(n)).is_ok() {
            return true;
        }
        match n.find('.') {
            Some(i) => {
                n = &n[i + 1..];
                if !n.contains('.') {
                    return false;
                }
            }
            None => return false,
        }
    }
}

/// true = sekat. Whitelist mengalahkan blacklist dan blocklist.
fn is_blocked(st: &State, name: &str) -> bool {
    if suffix_in_set(&st.whitelist, name) {
        return false;
    }
    if suffix_in_set(&st.blacklist, name) {
        return true;
    }
    suffix_in_hashes(&st.hashes, name)
}

fn parse_question(pkt: &[u8]) -> Option<(String, u16, usize)> {
    if pkt.len() < 12 {
        return None;
    }
    let mut i = 12usize;
    let mut labels: Vec<String> = Vec::new();
    loop {
        if i >= pkt.len() {
            return None;
        }
        let len = pkt[i] as usize;
        i += 1;
        if len == 0 {
            break;
        }
        if len & 0xC0 != 0 || i + len > pkt.len() {
            return None;
        }
        let label = std::str::from_utf8(&pkt[i..i + len]).ok()?.to_ascii_lowercase();
        labels.push(label);
        i += len;
    }
    if labels.is_empty() || i + 4 > pkt.len() {
        return None;
    }
    let qtype = u16::from_be_bytes([pkt[i], pkt[i + 1]]);
    let qend = i + 4;
    Some((labels.join("."), qtype, qend))
}

fn build_block_response(query: &[u8], qend: usize, qtype: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(qend + 32);
    out.extend_from_slice(&query[0..2]); // ID
    let rd = query[2] & 0x01;
    out.push(0x84 | rd); // QR=1, AA=1, RD disalin
    out.push(0x80); // RA=1, RCODE=NOERROR
    out.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT
    let has_ans = qtype == 1 || qtype == 28;
    out.extend_from_slice(&(if has_ans { 1u16 } else { 0u16 }).to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&query[12..qend]);
    if has_ans {
        out.extend_from_slice(&[0xC0, 0x0C]);
        out.extend_from_slice(&qtype.to_be_bytes());
        out.extend_from_slice(&1u16.to_be_bytes()); // IN
        out.extend_from_slice(&60u32.to_be_bytes()); // TTL
        if qtype == 1 {
            out.extend_from_slice(&4u16.to_be_bytes());
            out.extend_from_slice(&[0, 0, 0, 0]);
        } else {
            out.extend_from_slice(&16u16.to_be_bytes());
            out.extend_from_slice(&[0u8; 16]);
        }
    }
    out
}

fn build_servfail(query: &[u8]) -> Vec<u8> {
    if query.len() < 12 {
        return Vec::new();
    }
    let mut out = query[..12].to_vec();
    out[2] = 0x80 | (query[2] & 0x01);
    out[3] = 0x82; // RA=1, SERVFAIL
    out[6..12].fill(0);
    out
}

fn forward_udp(query: &[u8], upstreams: &[String], timeout: Duration) -> Option<Vec<u8>> {
    for up in upstreams {
        let sock = match UdpSocket::bind("0.0.0.0:0") {
            Ok(s) => s,
            Err(_) => continue,
        };
        let _ = sock.set_read_timeout(Some(timeout));
        let _ = sock.set_write_timeout(Some(timeout));
        if sock.send_to(query, up).is_err() {
            continue;
        }
        let mut buf = vec![0u8; 4096];
        match sock.recv_from(&mut buf) {
            Ok((n, _)) if n >= 12 => {
                buf.truncate(n);
                return Some(buf);
            }
            _ => continue,
        }
    }
    None
}

fn forward_tcp(query: &[u8], upstreams: &[String], timeout: Duration) -> Option<Vec<u8>> {
    for up in upstreams {
        let addr: SocketAddr = match up.parse() {
            Ok(a) => a,
            Err(_) => continue,
        };
        let mut stream = match TcpStream::connect_timeout(&addr, timeout) {
            Ok(s) => s,
            Err(_) => continue,
        };
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
        let mut out = Vec::with_capacity(query.len() + 2);
        out.extend_from_slice(&(query.len() as u16).to_be_bytes());
        out.extend_from_slice(query);
        if stream.write_all(&out).is_err() {
            continue;
        }
        let mut lenbuf = [0u8; 2];
        if stream.read_exact(&mut lenbuf).is_err() {
            continue;
        }
        let len = u16::from_be_bytes(lenbuf) as usize;
        let mut resp = vec![0u8; len];
        if stream.read_exact(&mut resp).is_err() {
            continue;
        }
        return Some(resp);
    }
    None
}

fn handle_tcp(
    mut stream: TcpStream,
    shared: &Arc<RwLock<State>>,
    upstreams: &[String],
    timeout: Duration,
) -> std::io::Result<()> {
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let mut lenbuf = [0u8; 2];
    stream.read_exact(&mut lenbuf)?;
    let len = u16::from_be_bytes(lenbuf) as usize;
    let mut query = vec![0u8; len];
    stream.read_exact(&mut query)?;
    let resp = match parse_question(&query) {
        Some((name, qtype, qend)) => {
            let blocked = {
                let st = shared.read().unwrap();
                is_blocked(&st, &name)
            };
            if blocked {
                build_block_response(&query, qend, qtype)
            } else {
                forward_tcp(&query, upstreams, timeout).unwrap_or_else(|| build_servfail(&query))
            }
        }
        None => build_servfail(&query),
    };
    if !resp.is_empty() {
        let mut out = Vec::with_capacity(resp.len() + 2);
        out.extend_from_slice(&(resp.len() as u16).to_be_bytes());
        out.extend_from_slice(&resp);
        stream.write_all(&out)?;
    }
    Ok(())
}

fn mtime(path: &str) -> Option<SystemTime> {
    fs::metadata(path).and_then(|m| m.modified()).ok()
}

fn load_state(blocklist: &str, whitelist: &str, blacklist: &str) -> State {
    let hashes = store::read_blockfile(Path::new(blocklist))
        .map(|b| b.hashes)
        .unwrap_or_default();
    State {
        hashes,
        whitelist: store::read_domain_set(Path::new(whitelist)),
        blacklist: store::read_domain_set(Path::new(blacklist)),
    }
}

pub fn run(args: &[String]) -> Result<(), String> {
    let listen = flag(args, "--listen").unwrap_or_else(|| DEFAULT_LISTEN.to_string());
    let mut upstreams = flags(args, "--upstream");
    if upstreams.is_empty() {
        upstreams = DEFAULT_UPSTREAMS.iter().map(|s| s.to_string()).collect();
    }
    let blocklist = flag(args, "--blocklist").unwrap_or_else(|| DEFAULT_BLOCKLIST.to_string());
    let whitelist = flag(args, "--whitelist").unwrap_or_else(|| DEFAULT_WHITELIST.to_string());
    let blacklist = flag(args, "--blacklist").unwrap_or_else(|| DEFAULT_BLACKLIST.to_string());
    let timeout_ms: u64 = flag(args, "--timeout-ms")
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_TIMEOUT_MS);
    let timeout = Duration::from_millis(timeout_ms);

    let state = load_state(&blocklist, &whitelist, &blacklist);
    eprintln!(
        "helium-guard: {} hash dimuat, {} whitelist, {} blacklist, upstream {:?}",
        state.hashes.len(),
        state.whitelist.len(),
        state.blacklist.len(),
        upstreams
    );
    let shared = Arc::new(RwLock::new(state));

    // Thread reload: pantau mtime fail, muat semula bila berubah (<1s).
    {
        let shared = shared.clone();
        let blocklist = blocklist.clone();
        let whitelist = whitelist.clone();
        let blacklist = blacklist.clone();
        std::thread::spawn(move || {
            let mut last = (mtime(&blocklist), mtime(&whitelist), mtime(&blacklist));
            loop {
                std::thread::sleep(Duration::from_secs(1));
                let cur = (mtime(&blocklist), mtime(&whitelist), mtime(&blacklist));
                if cur != last {
                    // Fail blocklist mungkin tiada sekejap semasa build menggantikannya.
                    // Jangan kosongkan hash jika fail tiada/rosak — kekalkan hash lama di memori.
                    let new_hashes = store::read_blockfile(Path::new(&blocklist)).ok().map(|b| b.hashes);
                    let wl = store::read_domain_set(Path::new(&whitelist));
                    let bl = store::read_domain_set(Path::new(&blacklist));
                    let mut guard = shared.write().unwrap();
                    if let Some(h) = new_hashes {
                        guard.hashes = h;
                    }
                    guard.whitelist = wl;
                    guard.blacklist = bl;
                    last = cur;
                }
            }
        });
    }

    // Thread TCP
    {
        let shared = shared.clone();
        let listen_tcp = listen.clone();
        let upstreams_tcp = upstreams.clone();
        std::thread::spawn(move || {
            let listener = match TcpListener::bind(&listen_tcp) {
                Ok(l) => l,
                Err(e) => {
                    eprintln!("helium-guard: TCP bind {listen_tcp} gagal: {e}");
                    return;
                }
            };
            for conn in listener.incoming() {
                let stream = match conn {
                    Ok(s) => s,
                    Err(_) => continue,
                };
                let shared = shared.clone();
                let ups = upstreams_tcp.clone();
                std::thread::spawn(move || {
                    if let Err(e) = handle_tcp(stream, &shared, &ups, timeout) {
                        eprintln!("helium-guard: TCP ralat: {e}");
                    }
                });
            }
        });
    }

    // Gelung UDP utama
    let sock = UdpSocket::bind(&listen).map_err(|e| format!("bind {listen}: {e}"))?;
    eprintln!("helium-guard: mendengar UDP {listen}");
    loop {
        let mut buf = [0u8; 4096];
        let (n, src) = match sock.recv_from(&mut buf) {
            Ok(v) => v,
            Err(e) => {
                if e.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                eprintln!("helium-guard: recv ralat: {e}");
                continue;
            }
        };
        let query = buf[..n].to_vec();
        let sock2 = match sock.try_clone() {
            Ok(s) => s,
            Err(_) => continue,
        };
        let shared = shared.clone();
        let ups = upstreams.clone();
        std::thread::spawn(move || {
            if let Some((name, qtype, qend)) = parse_question(&query) {
                let blocked = {
                    let st = shared.read().unwrap();
                    is_blocked(&st, &name)
                };
                let resp = if blocked {
                    build_block_response(&query, qend, qtype)
                } else {
                    forward_udp(&query, &ups, timeout).unwrap_or_else(|| build_servfail(&query))
                };
                if !resp.is_empty() {
                    let _ = sock2.send_to(&resp, src);
                }
            }
        });
    }
}

pub fn stats_cmd(args: &[String]) -> Result<(), String> {
    let blocklist = flag(args, "--blocklist").unwrap_or_else(|| DEFAULT_BLOCKLIST.to_string());
    let bf = store::read_blockfile(Path::new(&blocklist))?;
    println!(
        "count={} built_at={} bytes={}",
        bf.count, bf.built_at, bf.bytes
    );
    Ok(())
}

pub fn check_cmd(args: &[String]) -> Result<(), String> {
    let domain = args
        .iter()
        .find(|a| !a.starts_with("--"))
        .cloned()
        .ok_or_else(|| "guna: helium-guard check <domain>".to_string())?;
    let blocklist = flag(args, "--blocklist").unwrap_or_else(|| DEFAULT_BLOCKLIST.to_string());
    let whitelist = flag(args, "--whitelist").unwrap_or_else(|| DEFAULT_WHITELIST.to_string());
    let blacklist = flag(args, "--blacklist").unwrap_or_else(|| DEFAULT_BLACKLIST.to_string());
    let name = store::normalize_domain(&domain).ok_or_else(|| "domain tidak sah".to_string())?;
    let st = load_state(&blocklist, &whitelist, &blacklist);
    let verdict = if suffix_in_set(&st.whitelist, &name) {
        "ALLOW (whitelist)"
    } else if suffix_in_set(&st.blacklist, &name) {
        "BLOCK (blacklist)"
    } else if suffix_in_hashes(&st.hashes, &name) {
        "BLOCK (hash)"
    } else {
        "ALLOW"
    };
    println!("{name}: {verdict}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(hashes: Vec<u64>, wl: &[&str], bl: &[&str]) -> State {
        State {
            hashes,
            whitelist: wl.iter().map(|s| s.to_string()).collect(),
            blacklist: bl.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn suffix_matching_and_precedence() {
        let hashes = vec![store::hash_domain("ads.example.com")];
        let s = st(hashes, &["paypal.com"], &["bad.example.org"]);
        assert!(is_blocked(&s, "ads.example.com"));
        assert!(is_blocked(&s, "x.ads.example.com"));
        assert!(is_blocked(&s, "deep.x.ads.example.com"));
        assert!(!is_blocked(&s, "example.com"));
        assert!(!is_blocked(&s, "good.example.com"));
        assert!(is_blocked(&s, "bad.example.org"));
        assert!(is_blocked(&s, "sub.bad.example.org"));
        assert!(!is_blocked(&s, "paypal.com"));
        assert!(!is_blocked(&s, "www.paypal.com"));
    }

    #[test]
    fn parse_question_and_block_response() {
        // Query: id=0x1234, RD=1, qd=1, "ads.example.com" A IN
        let mut q = vec![0x12, 0x34, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
        for label in ["ads", "example", "com"] {
            q.push(label.len() as u8);
            q.extend_from_slice(label.as_bytes());
        }
        q.push(0); // penamat label
        q.extend_from_slice(&[0, 1, 0, 1]); // qtype A, qclass IN
        let (name, qtype, qend) = parse_question(&q).unwrap();
        assert_eq!(name, "ads.example.com");
        assert_eq!(qtype, 1);
        assert_eq!(qend, q.len());
        let resp = build_block_response(&q, qend, qtype);
        assert_eq!(&resp[0..2], &[0x12, 0x34]);
        assert_eq!(resp[2] & 0x84, 0x84); // QR + AA
        assert_eq!(u16::from_be_bytes([resp[6], resp[7]]), 1); // ANCOUNT
        let rdlen = u16::from_be_bytes([resp[resp.len() - 6], resp[resp.len() - 5]]);
        assert_eq!(rdlen, 4);
        assert_eq!(&resp[resp.len() - 4..], &[0, 0, 0, 0]);
    }
}

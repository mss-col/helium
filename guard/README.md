# helium-guard

Penapis DNS ringan untuk Helium (OpenWrt / ImmortalWrt / aarch64). Menggantikan
`addn-hosts=/etc/dnsmasq/adblock.hosts` yang besar dengan indeks hash 64-bit
yang dimuat ke memori.

## Kenapa

- `adblock.hosts` ~23 bait/domain; untuk 300k domain perlu ~7 MB di flash dan
  puncak ~2x semasa update (`list.tmp` + hosts baharu).
- `helium-guard` simpan hash 64-bit disusun (8 bait/domain): 300k domain =
  ~2.4 MB; binary statik ~490 KB.
- Tiada teks domain disimpan di flash; senarai mentah dimuat turun ke `/tmp`
  (tmpfs) semasa `build`.

## Arahan

```sh
helium-guard build          # baca /etc/dnsmasq/providers.txt + blacklist, tulis blocklist.bin
helium-guard serve          # DNS proxy 127.0.0.1:5353 -> upstream https-dns-proxy 5053/5054
helium-guard stats          # count/build time/saiz
helium-guard check <domain> # semak keputusan (whitelist/blacklist/hash)
```

Tetapan dibaca daripada fail Helium sedia ada (UI tidak berubah):
- `/etc/dnsmasq/providers.txt` — baris aktif tanpa `#`, format `NAME="URL"` atau `NAME|...="URL"`
- `/etc/dnsmasq/whitelist.hosts` — padanan suffix (whitelist mengalahkan block)
- `/etc/dnsmasq/blacklist.hosts` — padanan suffix
- `/etc/dnsmasq/blocklist.bin` — fail hash (format HGB1)
- `/etc/dnsmasq/helium-guard.meta` — metadata JSON untuk UI

`serve` memantau mtime fail dan muat semula secara automatik (<1 saat).
Format senarai disokong: hosts (`0.0.0.0 domain`), AdBlock (`||domain^`),
dnsmasq (`address=/domain/`), wildcard (`*.domain`), domain sahaja.

## Binari

Binari telah dibina dengan Rust 1.101.0 (musl statik, aarch64, ~486 KB):

```sh
rustup target add aarch64-unknown-linux-musl
RUSTFLAGS="-C linker=$HOME/.rustup/toolchains/stable-aarch64-apple-darwin/lib/rustlib/aarch64-apple-darwin/bin/rust-lld" \
  cargo build --release --target aarch64-unknown-linux-musl
```

Ujian: `cargo test --release` (6 ujian: parser, hash, suffix, DNS response).

## Pemasangan router (contoh ShimWRT)

1. Salin binari ke `/usr/sbin/helium-guard` (755).
2. Pasang `/etc/init.d/helium-guard` (procd, respawn) dan `enable`.
3. UCI dnsmasq: buang `addnhosts`, tukar `server` kepada `127.0.0.1#5353`.
4. `helium-guard build` (jana `blocklist.bin`), kemudian `/etc/init.d/dnsmasq restart`.
5. Cron harian: `30 4 * * * /usr/sbin/helium-guard build` (selepas reboot 4:00).

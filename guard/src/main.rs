//! titik masuk helium-guard

mod build;
mod serve;
mod store;

use std::env;
use std::process::exit;

const VERSION: &str = "1.0.0";

fn usage() {
    eprintln!("helium-guard {VERSION}");
    eprintln!("  helium-guard build [--providers FILE] [--blacklist FILE] [--whitelist FILE] [--out FILE] [--meta FILE] [--tmp-dir DIR]");
    eprintln!("  helium-guard serve [--listen ADDR:PORT] [--upstream ADDR:PORT]... [--blocklist FILE] [--whitelist FILE] [--blacklist FILE] [--timeout-ms N]");
    eprintln!("  helium-guard stats [--blocklist FILE]");
    eprintln!("  helium-guard check <domain> [--blocklist FILE] [--whitelist FILE] [--blacklist FILE]");
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        usage();
        exit(2);
    }
    let result = match args[1].as_str() {
        "build" => build::run(&args[2..]),
        "serve" => serve::run(&args[2..]),
        "stats" => serve::stats_cmd(&args[2..]),
        "check" => serve::check_cmd(&args[2..]),
        "-h" | "--help" | "help" => {
            usage();
            Ok(())
        }
        "-v" | "--version" | "version" => {
            println!("helium-guard {VERSION}");
            Ok(())
        }
        other => Err(format!("arahan tidak dikenali: {other}")),
    };
    if let Err(e) = result {
        eprintln!("helium-guard: {e}");
        exit(1);
    }
}

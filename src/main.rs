//! ogit daemon/CLI entry point.
//!
//! - `ogit`                 serve (config from env)
//! - `ogit otp show`        print the server-side TOTP secret + otpauth URI
//! - `ogit otp init`        generate/rotate the TOTP secret (0600) and
//!                          revoke all sessions; prints the new secret
//!
//! The TOTP secret is only ever handled on the server (CLI/file); it is
//! never served over HTTP.

use ogit::auth_otp;
use ogit::config::Config;
use tracing_subscriber::EnvFilter;

fn cli_totp_path() -> std::path::PathBuf {
    let cache = std::env::var("OGIT_CACHE")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("cache"));
    ogit::config::default_totp_path(&cache)
}

fn otp_cli(args: &[String]) -> ! {
    let path = cli_totp_path();
    match args.get(1).map(|s| s.as_str()) {
        Some("show") => {
            match auth_otp::load_secret_file(&path) {
                Ok((_bytes, b32)) => {
                    let uri = format!(
                        "otpauth://totp/ogit:admin?secret={b32}&issuer=ogit&algorithm=SHA1&digits=6&period=30"
                    );
                    println!("secret:     {b32}");
                    println!("otpauth:    {uri}");
                    println!("secret file: {} (0600, server-side only)", path.display());
                    std::process::exit(0);
                }
                Err(e) => {
                    eprintln!("ogit otp show: {e}");
                    eprintln!("run `ogit otp init` on the server first");
                    std::process::exit(2);
                }
            }
        }
        Some("init") => {
            match auth_otp::generate_and_store_secret(&path) {
                Ok(b32) => {
                    // Rotating the secret revokes every session.
                    if let Some(parent) = path.parent() {
                        let sessions = parent.join("sessions.json");
                        let _ = std::fs::remove_file(&sessions);
                        let state = parent.join("totp-state.json");
                        let _ = std::fs::remove_file(&state);
                    }
                    let uri = format!(
                        "otpauth://totp/ogit:admin?secret={b32}&issuer=ogit&algorithm=SHA1&digits=6&period=30"
                    );
                    println!("new TOTP secret generated at {}", path.display());
                    println!("secret:     {b32}");
                    println!("otpauth:    {uri}");
                    println!("all sessions revoked. Restart ogit to pick up the new secret.");
                    std::process::exit(0);
                }
                Err(e) => {
                    eprintln!("ogit otp init: {e}");
                    std::process::exit(2);
                }
            }
        }
        _ => {
            eprintln!("usage: ogit otp <show|init>");
            std::process::exit(2);
        }
    }
}

#[tokio::main]
async fn main() {
    let argv: Vec<String> = std::env::args().collect();
    if argv.get(1).map(|s| s.as_str()) == Some("otp") {
        otp_cli(&argv[1..]);
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cfg = match Config::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("ogit: config error: {e}");
            std::process::exit(2);
        }
    };
    if let Err(e) = tokio::fs::create_dir_all(&cfg.cache_root).await {
        eprintln!("ogit: cannot create cache root {}: {e}", cfg.cache_root.display());
        std::process::exit(2);
    }
    ogit::gitx::sweep_cgi_tmp(&cfg.cache_root).await;

    let addr = format!("{}:{}", cfg.host, cfg.port);
    let state = match ogit::make_state(cfg) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("ogit: state init error: {e}");
            std::process::exit(2);
        }
    };
    let app = ogit::build_router(state);
    let listener = match tokio::net::TcpListener::bind(&addr).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("ogit: cannot bind {addr}: {e}");
            std::process::exit(2);
        }
    };
    tracing::info!(addr = %addr, "ogit listening");
    if let Err(e) = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
    {
        eprintln!("ogit: server error: {e}");
        std::process::exit(1);
    }
}

async fn shutdown_signal() {
    let ctrl_c = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = ctrl_c => {},
                    _ = term.recv() => {},
                }
            }
            Err(_) => {
                let _ = ctrl_c.await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = ctrl_c.await;
    }
    tracing::info!("shutdown signal received");
}

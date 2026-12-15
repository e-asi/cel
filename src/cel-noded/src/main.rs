//! Foreground per-host node-port registry. This is not an Erlang EPMD endpoint.
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::process::ExitCode;
use cel_distributed::cookie::Cookie;
use cel_distributed::discovery::{DiscoveryConfig, DiscoveryServer, DEFAULT_DISCOVERY_PORT};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => { eprintln!("cel-noded: {error}"); ExitCode::FAILURE }
    }
}
fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut listen = SocketAddr::from((Ipv4Addr::LOCALHOST, DEFAULT_DISCOVERY_PORT));
    let mut seen_listen = false;
    let mut remote_queries = false;
    let mut check_only = false;
    let mut cookie_env: Option<String> = None;
    let mut cookie_file: Option<PathBuf> = None;
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--version" if !seen_listen && !remote_queries && !check_only && cookie_env.is_none() && cookie_file.is_none() && arguments.len() == 0 => {
                println!("cel-noded {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--help" | "-h" => {
                println!("cel-noded [--listen <IP:PORT>] [--allow-remote-queries] [--cookie-env <VAR> | --cookie-file <PATH>] [--check]\n\
                    cel-noded --version\n\
                    Per-host cel node-port discovery (not Erlang EPMD).\n\
                    Default: 127.0.0.1:{DEFAULT_DISCOVERY_PORT}; loopback only.\n\
                    --allow-remote-queries enables trusted-network LOOKUP/LIST; REGISTER stays loopback.\n\
                    --cookie-env / --cookie-file requires HMAC-SHA256 authentication on REGISTER/LOOKUP/LIST.\n\
                    --check validates configuration without binding a socket.\n\
                    Port 0 selects an available port. Ctrl-C terminates this foreground process.\n\
                    Registration TCP connections hold their leases; messages use a separate transport.");
                return Ok(());
            }
            "--listen" if !seen_listen => {
                listen = arguments.next().ok_or("--listen requires IP:PORT")?.parse()?;
                seen_listen = true;
            }
            "--listen" => return Err("--listen was specified more than once".into()),
            "--allow-remote-queries" if !remote_queries => remote_queries = true,
            "--allow-remote-queries" => return Err("duplicate --allow-remote-queries".into()),
            "--cookie-env" if cookie_env.is_none() && cookie_file.is_none() => {
                cookie_env = Some(arguments.next().ok_or("--cookie-env requires an environment variable name")?);
            }
            "--cookie-env" => return Err("specify at most one of --cookie-env or --cookie-file".into()),
            "--cookie-file" if cookie_file.is_none() && cookie_env.is_none() => {
                cookie_file = Some(PathBuf::from(arguments.next().ok_or("--cookie-file requires a path")?));
            }
            "--cookie-file" => return Err("specify at most one of --cookie-env or --cookie-file".into()),
            "--check" if !check_only => check_only = true,
            "--check" => return Err("duplicate --check".into()),
            _ => return Err(format!("unknown argument {argument:?}; use --help").into()),
        }
    }
    let cookie = if let Some(var) = &cookie_env {
        let mut secret = std::env::var(var)
            .map_err(|_| format!("cookie environment variable {var} is missing or not UTF-8"))?
            .into_bytes();
        let parsed = Cookie::new(&secret);
        for byte in &mut secret {
            unsafe { std::ptr::write_volatile(byte, 0); }
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
        Some(parsed?)
    } else if let Some(path) = &cookie_file {
        Some(Cookie::from_file(path)?)
    } else {
        None
    };
    let auth_enabled = cookie.is_some();
    let config = DiscoveryConfig { listen, allow_remote_queries: remote_queries, cookie, ..DiscoveryConfig::default() };
    config.validate()?;
    if check_only {
        println!("checked node-port discovery: listen={listen} remoteQueries={remote_queries} cookieAuth={auth_enabled}");
        return Ok(());
    }
    let server = DiscoveryServer::bind(config)?;
    println!("cel node-port discovery listening on {} (cookieAuth={}, Ctrl-C to stop)", server.local_addr()?, auth_enabled);
    server.run()?;
    Ok(())
}

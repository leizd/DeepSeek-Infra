//! Standalone native process entry point (`deepseek-federation-node`)
//! replacing Python's `deepseek_infra/federation_app.py`.

use std::io::Read as _;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::process::ExitCode;

use deepseek_worker::federation_node::http::{
    create_federation_router, load_tls_acceptor, serve_federation_listener,
};
use deepseek_worker::federation_node::{
    FederationNodeError, is_upper_domain_code, load_federation_node,
};
use tokio::net::TcpListener;
use zeroize::Zeroizing;

const OPERATOR_TOKEN_ENV: &str = "DEEPSEEK_FEDERATION_OPERATOR_TOKEN";
const SIGNER_PASSPHRASE_ENV: &str = "DEEPSEEK_FEDERATION_SIGNER_PASSPHRASE";
const MAX_RECOVERY_IDENTITY_BYTES: usize = 64 * 1024;

#[derive(Debug)]
struct CliArgs {
    config: PathBuf,
    host: String,
    port: u16,
    allow_non_loopback: bool,
    recovery_identity_stdin: bool,
    ssl_certfile: Option<PathBuf>,
    ssl_keyfile: Option<PathBuf>,
}

fn parse_args() -> Result<CliArgs, FederationNodeError> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut config: Option<PathBuf> = None;
    let mut host = "127.0.0.1".to_string();
    let mut port: Option<u16> = None;
    let mut allow_non_loopback = false;
    let mut recovery_identity_stdin = false;
    let mut ssl_certfile: Option<PathBuf> = None;
    let mut ssl_keyfile: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        let next_val = |idx: usize| -> Result<String, FederationNodeError> {
            args.get(idx + 1)
                .cloned()
                .ok_or_else(|| FederationNodeError::new("FEDERATION_NODE_CLI_INVALID"))
        };
        match flag {
            "--config" => {
                config = Some(PathBuf::from(next_val(i)?));
                i += 2;
            }
            "--host" => {
                host = next_val(i)?;
                i += 2;
            }
            "--port" => {
                let raw = next_val(i)?;
                let parsed: i64 = raw
                    .parse()
                    .map_err(|_| FederationNodeError::new("FEDERATION_NODE_PORT_INVALID"))?;
                if !(1..=65535).contains(&parsed) {
                    return Err(FederationNodeError::new("FEDERATION_NODE_PORT_INVALID"));
                }
                port = Some(parsed as u16);
                i += 2;
            }
            "--allow-non-loopback" => {
                allow_non_loopback = true;
                i += 1;
            }
            "--recovery-identity-stdin" => {
                recovery_identity_stdin = true;
                i += 1;
            }
            "--ssl-certfile" => {
                ssl_certfile = Some(PathBuf::from(next_val(i)?));
                i += 2;
            }
            "--ssl-keyfile" => {
                ssl_keyfile = Some(PathBuf::from(next_val(i)?));
                i += 2;
            }
            _ => return Err(FederationNodeError::new("FEDERATION_NODE_CLI_INVALID")),
        }
    }

    let Some(config) = config else {
        return Err(FederationNodeError::new("FEDERATION_NODE_CLI_INVALID"));
    };
    let Some(port) = port else {
        return Err(FederationNodeError::new("FEDERATION_NODE_PORT_INVALID"));
    };
    Ok(CliArgs {
        config,
        host,
        port,
        allow_non_loopback,
        recovery_identity_stdin,
        ssl_certfile,
        ssl_keyfile,
    })
}

fn validate_bind(host: &str, allow_non_loopback: bool) -> Result<IpAddr, FederationNodeError> {
    let ip: IpAddr = host
        .parse()
        .map_err(|_| FederationNodeError::new("FEDERATION_NODE_BIND_HOST_INVALID"))?;
    let loopback = match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    };
    if !loopback && !allow_non_loopback {
        return Err(FederationNodeError::new(
            "FEDERATION_NODE_NON_LOOPBACK_REQUIRES_OPT_IN",
        ));
    }
    Ok(ip)
}

fn read_recovery_identity(
    enabled: bool,
) -> Result<Option<Zeroizing<Vec<u8>>>, FederationNodeError> {
    if !enabled {
        return Ok(None);
    }
    let stdin = std::io::stdin();
    let mut raw = Vec::new();
    let mut handle = stdin.lock().take((MAX_RECOVERY_IDENTITY_BYTES + 1) as u64);
    handle
        .read_to_end(&mut raw)
        .map_err(|_| FederationNodeError::new("FEDERATION_RECOVERY_IDENTITY_BINDING_REQUIRED"))?;
    while raw.last().is_some_and(|b| *b == b'\r' || *b == b'\n') {
        raw.pop();
    }
    if raw.is_empty() || raw.len() > MAX_RECOVERY_IDENTITY_BYTES {
        return Err(FederationNodeError::new(
            "FEDERATION_RECOVERY_IDENTITY_BINDING_REQUIRED",
        ));
    }
    Ok(Some(Zeroizing::new(raw)))
}

async fn serve_node(
    args: CliArgs,
    ip: IpAddr,
    operator_token: Zeroizing<String>,
    signer_bytes: Zeroizing<Vec<u8>>,
    recovery_identity: Option<Zeroizing<Vec<u8>>>,
) -> Result<(), FederationNodeError> {
    let tls_acceptor = match (&args.ssl_certfile, &args.ssl_keyfile) {
        (Some(cert), Some(key)) => Some(load_tls_acceptor(cert, key)?),
        (None, None) => None,
        _ => {
            return Err(FederationNodeError::new(
                "FEDERATION_NODE_TLS_CONFIG_INVALID",
            ));
        }
    };

    let node = load_federation_node(&args.config, &signer_bytes, recovery_identity.as_ref())?;
    drop(signer_bytes);
    drop(recovery_identity);

    let router = create_federation_router(node, &operator_token)?;
    let addr = SocketAddr::new(ip, args.port);
    let listener = TcpListener::bind(addr).await.map_err(|e| {
        FederationNodeError::with_message("FEDERATION_NODE_BIND_FAILED", e.to_string())
    })?;
    serve_federation_listener(listener, router, tls_acceptor)
        .await
        .map_err(|e| {
            FederationNodeError::with_message("FEDERATION_NODE_SERVE_FAILED", e.to_string())
        })?;
    Ok(())
}

fn run_sync() -> Result<(), FederationNodeError> {
    let args = parse_args()?;
    let ip = validate_bind(&args.host, args.allow_non_loopback)?;
    if args.ssl_certfile.is_some() != args.ssl_keyfile.is_some() {
        return Err(FederationNodeError::new(
            "FEDERATION_NODE_TLS_CONFIG_INVALID",
        ));
    }

    let operator_token = Zeroizing::new(std::env::var(OPERATOR_TOKEN_ENV).unwrap_or_default());
    let signer_text = Zeroizing::new(std::env::var(SIGNER_PASSPHRASE_ENV).unwrap_or_default());
    // SAFETY: Executed synchronously on the single main thread before creating the Tokio runtime.
    unsafe {
        std::env::remove_var(SIGNER_PASSPHRASE_ENV);
    }
    if operator_token.len() < 16 {
        return Err(FederationNodeError::new(
            "FEDERATION_OPERATOR_TOKEN_INVALID",
        ));
    }
    if signer_text.is_empty() {
        return Err(FederationNodeError::new(
            "FEDERATION_SIGNER_PASSPHRASE_REQUIRED",
        ));
    }
    let signer_bytes = Zeroizing::new(signer_text.as_bytes().to_vec());
    let recovery_identity = read_recovery_identity(args.recovery_identity_stdin)?;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| {
            FederationNodeError::with_message("FEDERATION_NODE_RUNTIME_FAILED", e.to_string())
        })?;
    rt.block_on(serve_node(
        args,
        ip,
        operator_token,
        signer_bytes,
        recovery_identity,
    ))
}

fn main() -> ExitCode {
    match run_sync() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            if is_upper_domain_code(&err.code) {
                eprintln!("{}", err.code);
            } else {
                eprintln!("{err}");
            }
            ExitCode::FAILURE
        }
    }
}

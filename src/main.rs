mod config;
mod proxy;
mod state;
mod warmer;

#[cfg(test)]
mod tests;

use std::convert::Infallible;
use std::process;
use std::sync::Arc;

use hyper::server::conn::AddrStream;
use hyper::service::{make_service_fn, service_fn};
use hyper::Server;

use crate::config::{parse_cli_args, print_usage, CliCommand, GatewayConfig, VERSION};
use crate::proxy::{build_http_client, handle_http_request_with_addr};
use crate::state::{log_msg, GatewayState};
use crate::warmer::{fetch_local_status, warm_images_with_timeouts};

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let command = match parse_cli_args(&args) {
        Ok(cmd) => cmd,
        Err(err) => {
            eprintln!("{err}");
            process::exit(1);
        }
    };

    let cfg = GatewayConfig::from_env();

    match command {
        CliCommand::Version => {
            println!("registry-mirror-proxy {VERSION}");
        }
        CliCommand::Help => {
            print_usage();
        }
        CliCommand::Status => {
            let base_url = format!("http://127.0.0.1:{}", cfg.listen_addr.port());
            match fetch_local_status(&base_url).await {
                Ok(line) => println!("{line}"),
                Err(err) => {
                    eprintln!("Error: {err}");
                    process::exit(1);
                }
            }
        }
        CliCommand::Warm { all_arch, images } => {
            let base_url = format!("http://127.0.0.1:{}", cfg.listen_addr.port());
            if let Err(err) = warm_images_with_timeouts(
                &base_url,
                &images,
                all_arch,
                cfg.manifest_timeout_secs,
                cfg.blob_header_timeout_secs,
                cfg.blob_idle_timeout_secs,
            )
            .await
            {
                eprintln!("Warm completed with errors: {err}");
                process::exit(1);
            }
        }
        CliCommand::Serve => {
            if let Err(err) = run_server(cfg).await {
                eprintln!("Fatal server error: {err}");
                process::exit(1);
            }
        }
    }
}

async fn run_server(cfg: GatewayConfig) -> Result<(), String> {
    let listen_addr = cfg.listen_addr;
    let state = Arc::new(GatewayState::new(cfg));
    let client = build_http_client();

    let server_builder =
        Server::try_bind(&listen_addr).map_err(|e| format!("failed binding {listen_addr}: {e}"))?;

    log_msg(&format!(
        "Listening on http://{} | cache={} | hosted={} | tag_ttl={}s | access_log={} | timeouts(manifest={}s, blob_header={}s, blob_idle={}s)",
        listen_addr,
        state.config.cache_backend_url,
        state.config.hosted_backend_url,
        state.tag_ttl(),
        state.config.access_log,
        state.config.manifest_timeout_secs,
        state.config.blob_header_timeout_secs,
        state.config.blob_idle_timeout_secs
    ));

    let make_svc = make_service_fn(move |conn: &AddrStream| {
        let remote_ip = conn.remote_addr().ip();
        let client_clone = client.clone();
        let state_clone = Arc::clone(&state);
        async move {
            Ok::<_, Infallible>(service_fn(move |req| {
                handle_http_request_with_addr(
                    req,
                    client_clone.clone(),
                    Arc::clone(&state_clone),
                    Some(remote_ip),
                )
            }))
        }
    });

    let graceful = server_builder
        .http1_preserve_header_case(true)
        .serve(make_svc)
        .with_graceful_shutdown(shutdown_signal());

    graceful
        .await
        .map_err(|e| format!("hyper runtime error: {e}"))
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {},
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
    log_msg("Received shutdown signal, stopping gracefully...");
}

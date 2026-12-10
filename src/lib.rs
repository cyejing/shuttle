//! shuttle: encrypted proxy (Trojan / Hysteria 2) plus NAT traversal.
//!
//! The proxy client and server come from [`borer_core::app`]; this crate adds
//! the [`rathole`] tunnel, which shares the server TLS port.

pub mod config;
pub mod rathole;

use std::path::PathBuf;

use anyhow::Context as _;
use borer_core::app;
use clap::{Parser, Subcommand};
use tracing::info;

use crate::{
    config::{ClientConfig, ServerConfig},
    rathole::{TunnelClient, TunnelServer},
};

#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
pub struct Args {
    #[command(subcommand)]
    pub mode: Mode,

    /// Config file (default: `client.yaml`/`server.yaml`, then `examples/…`).
    #[arg(short = 'c', long, global = true)]
    pub config: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, Subcommand)]
pub enum Mode {
    /// Run the proxy server (and the NAT traversal server if configured).
    Server,
    /// Run the local proxy and/or NAT traversal client.
    Client,
    /// Validate the config file and exit.
    Check {
        #[command(subcommand)]
        target: CheckTarget,
    },
}

#[derive(Debug, Clone, Copy, Subcommand)]
pub enum CheckTarget {
    Server,
    Client,
}

/// Running server; stops when dropped.
pub struct Server {
    pub proxy: app::ServerHandle,
    pub tunnel: Option<std::sync::Arc<TunnelServer>>,
}

/// Start the proxy server and, if configured, the tunnel services.
pub async fn start_server(config: &ServerConfig) -> anyhow::Result<Server> {
    let tunnel = match &config.rathole {
        Some(rathole) => Some(TunnelServer::start(rathole).await?),
        None => None,
    };
    let inbounds = tunnel.iter().map(TunnelServer::inbound).collect();
    let proxy = app::start_server(&config.core, inbounds).await?;
    Ok(Server { proxy, tunnel })
}

/// Running client; stops when dropped.
pub struct Client {
    pub proxy: Option<app::ProxyHandle>,
    pub tunnel: Option<TunnelClient>,
}

/// Start the local proxy and/or the tunnel client.
pub async fn start_client(config: &ClientConfig) -> anyhow::Result<Client> {
    borer_core::tls::install_default_crypto_provider();
    let proxy = app::start_proxy(&config.core).await?;
    let tunnel = config
        .rathole
        .as_ref()
        .map(|rathole| {
            TunnelClient::start(
                &config.core.server,
                config.core.tls_options(),
                config.core.connect_timeout(),
                rathole,
            )
        })
        .transpose()?;
    Ok(Client { proxy, tunnel })
}

/// Run until Ctrl-C (or SIGTERM on unix).
pub async fn run(args: Args) -> anyhow::Result<()> {
    borer_core::tls::install_default_crypto_provider();
    let path = args.config.as_deref();
    match args.mode {
        Mode::Server => {
            let config = ServerConfig::load(path)?;
            app::setup_log(&config.core.logs).context("initialize logging failed")?;
            let _server = start_server(&config).await?;
            shutdown_signal().await
        }
        Mode::Client => {
            let config = ClientConfig::load(path)?;
            app::setup_log(&config.core.logs).context("initialize logging failed")?;
            let _client = start_client(&config).await?;
            shutdown_signal().await
        }
        Mode::Check { target } => {
            match target {
                CheckTarget::Server => drop(ServerConfig::load(path)?),
                CheckTarget::Client => drop(ClientConfig::load(path)?),
            }
            println!("config ok");
            Ok(())
        }
    }
}

async fn shutdown_signal() -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .context("install SIGTERM handler failed")?;
        tokio::select! {
            r = tokio::signal::ctrl_c() => r.context("wait for ctrl-c failed")?,
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c()
        .await
        .context("wait for ctrl-c failed")?;
    info!("shutting down");
    Ok(())
}

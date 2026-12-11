//! shuttle: encrypted proxy (Trojan / Hysteria 2) plus NAT traversal.
//!
//! The proxy client and server come from [`borer_cli`]; this crate adds the
//! [`rathole`] tunnel, which shares the server TLS port as an extra
//! [`Inbound`](borer_core::server::Inbound).

pub mod config;
pub mod rathole;

use std::sync::Arc;

use anyhow::Context as _;
use borer_cli::{ProxyHandle, RunArgs, ServerHandle};
use clap::{Parser, Subcommand};

use crate::{
    config::{ClientConfig, ServerConfig},
    rathole::{TunnelClient, TunnelServer},
};

#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
pub struct Args {
    #[command(subcommand)]
    pub mode: Mode,
}

#[derive(Debug, Clone, Subcommand)]
pub enum Mode {
    /// Run the proxy server (and the NAT traversal server if configured).
    Server(RunArgs),
    /// Run the local proxy and/or NAT traversal client.
    Client(RunArgs),
}

/// Running server; stops when dropped.
pub struct Server {
    pub proxy: ServerHandle,
    pub tunnel: Option<Arc<TunnelServer>>,
}

/// Start the proxy server and, if configured, the tunnel services.
pub async fn start_server(config: &ServerConfig) -> anyhow::Result<Server> {
    let tunnel = match &config.rathole {
        Some(rathole) => Some(TunnelServer::start(rathole).await?),
        None => None,
    };
    let inbounds = tunnel.iter().map(TunnelServer::inbound).collect();
    let proxy = borer_cli::start_server(&config.borer, inbounds).await?;
    Ok(Server { proxy, tunnel })
}

/// Running client; stops when dropped.
pub struct Client {
    pub proxy: Option<ProxyHandle>,
    pub tunnel: Option<TunnelClient>,
}

/// Start the local proxy and/or the tunnel client.
pub async fn start_client(config: &ClientConfig) -> anyhow::Result<Client> {
    borer_core::transport::tls::install_default_crypto_provider();
    let proxy = match &config.borer.proxy {
        Some(_) => Some(borer_cli::start_proxy(&config.borer).await?),
        None => None,
    };
    let tunnel = config
        .rathole
        .as_ref()
        .map(|rathole| {
            TunnelClient::start(&config.borer.server, &config.borer.tls_options(), rathole)
        })
        .transpose()?;
    Ok(Client { proxy, tunnel })
}

/// Run until Ctrl-C (or SIGTERM on unix).
pub async fn run(args: Args) -> anyhow::Result<()> {
    borer_core::transport::tls::install_default_crypto_provider();
    match args.mode {
        Mode::Server(run) => {
            let config = ServerConfig::load(run.config())?;
            if run.check {
                return borer_cli::config_ok();
            }
            borer_cli::log::setup_log(&config.borer.logs).context("initialize logging failed")?;
            let _server = start_server(&config).await?;
            borer_cli::shutdown_signal().await
        }
        Mode::Client(run) => {
            let config = ClientConfig::load(run.config())?;
            if run.check {
                return borer_cli::config_ok();
            }
            borer_cli::log::setup_log(&config.borer.logs).context("initialize logging failed")?;
            let _client = start_client(&config).await?;
            borer_cli::shutdown_signal().await
        }
    }
}

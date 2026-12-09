use anyhow::Context;
use clap::Parser;
use shuttle::{
    client::{start_proxy, start_rathole},
    config::{self, ArgsConfig, Mode},
    server::{start_hysteria2, start_server, start_stats_server},
    setup::setup_log,
    websocket::start_websocket,
};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = ArgsConfig::parse();
    borer_core::tls::install_default_crypto_provider();

    match args.mode {
        Mode::Server => {
            let config = config::load_server_config(args.config);
            setup_log(&config.logs).context("initialize logging failed")?;
            start_server(&config).await?;
            start_hysteria2(&config)?;
            start_stats_server(&config)?;
            if let Some(ws) = &config.websocket {
                start_websocket(&ws.listen, &config).await?;
            }
        }
        Mode::Client => {
            let config = config::load_client_config(args.config);
            setup_log(&config.logs).context("initialize logging failed")?;
            start_rathole(config.clone())?;
            start_proxy(config).await?;
        }
    }

    tokio::signal::ctrl_c()
        .await
        .context("wait for shutdown signal")?;
    Ok(())
}

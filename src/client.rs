use std::{sync::Arc, time::Duration};

use anyhow::Context;
use borer_core::{
    DirectList, ProxyList,
    dial::{Dial, DirectDial, SmartDial, TrojanDial, WebSocketDial},
    hysteria2::{Hysteria2ClientConfig, Hysteria2Dial},
    mux::MuxDial,
    proxy::ProxyConnection,
};
use tokio::net::TcpListener;
use tracing::{Instrument, error, info, info_span};

use crate::{
    config::{ClientConfig, ProxyMode},
    rathole,
    setup::gen_conn_id,
};

pub fn start_rathole(cc: ClientConfig) -> anyhow::Result<()> {
    if cc.hole.is_some() {
        info!("run with rathole");
        let mut backoff = 400;
        tokio::spawn(async move {
            loop {
                match rathole::start_rathole(
                    &cc.server,
                    cc.get_hole_auth_hash(),
                    cc.insecure(),
                    cc.get_holes(),
                )
                .await
                {
                    Ok(()) => info!("rathole status ok"),
                    Err(e) => error!(error = ?e, remote_addr = %cc.server, "rathole failed"),
                }
                if backoff > 3200 {
                    backoff = 400;
                }
                info!(backoff_millis = backoff, "retry scheduled");
                tokio::time::sleep(Duration::from_millis(backoff)).await;

                backoff *= 2;
            }
        });
    }
    Ok(())
}

pub async fn start_proxy(cc: ClientConfig) -> anyhow::Result<()> {
    if let Some((addr_str, proxy_mode)) = cc.get_proxy() {
        let mux = cc.proxy.as_ref().map(|p| p.mux.clone()).unwrap_or_default();
        info!(
            "Run with proxy @{} use mode {:?} mux {}",
            addr_str,
            proxy_mode,
            mux.enabled && matches!(proxy_mode, ProxyMode::Trojan | ProxyMode::Websocket)
        );
        let dial = build_dial(&cc, &proxy_mode).context("build proxy dialer failed")?;
        let listener = TcpListener::bind(&addr_str)
            .await
            .with_context(|| format!("listen proxy addr {addr_str} failed"))?;

        tokio::spawn(async move {
            while let Ok((ts, _)) = listener.accept().await {
                let dial = dial.clone();
                let span = info_span!("conn", id = %gen_conn_id());
                tokio::spawn(
                    async move { ProxyConnection::new(ts, Box::new(dial)).handle().await }
                        .instrument(span),
                );
            }
        });
    }
    Ok(())
}

/// Build the shared dialer for the configured proxy mode.
///
/// The dialer is created once so that mux sessions and Hysteria 2 connections
/// are reused across proxied connections.
pub fn build_dial(cc: &ClientConfig, proxy_mode: &ProxyMode) -> anyhow::Result<Arc<dyn Dial>> {
    let connect_timeout = cc.connect_timeout_duration();
    let direct = || DirectDial::new(connect_timeout);
    let mux = cc.proxy.as_ref().map(|p| p.mux.clone()).unwrap_or_default();
    let with_mux = |inner: Box<dyn Dial>| -> Box<dyn Dial> {
        if mux.enabled {
            Box::new(MuxDial::new(inner, (&mux).into()))
        } else {
            inner
        }
    };

    let proxy: Box<dyn Dial> = match proxy_mode {
        ProxyMode::Direct => return Ok(Arc::new(direct())),
        ProxyMode::Trojan => with_mux(Box::new(TrojanDial::new(
            cc.server.clone(),
            cc.get_proxy_auth_hash(),
            cc.tls_options(),
            true,
            connect_timeout,
        )?)),
        ProxyMode::Websocket => with_mux(Box::new(WebSocketDial::new(
            cc.server.clone(),
            cc.get_proxy_auth_hash(),
            cc.tls_options(),
            true,
            connect_timeout,
        )?)),
        ProxyMode::Hysteria2 => Box::new(Hysteria2Dial::new(Hysteria2ClientConfig {
            server: cc.server.clone(),
            auth: cc
                .proxy
                .as_ref()
                .map(|p| p.auth.clone())
                .context("proxy.auth is required")?,
            tls: cc.tls_options(),
            obfs_password: cc
                .obfs
                .as_ref()
                .map(|o| o.salamander_password())
                .transpose()?
                .flatten(),
            rx_bps: 0,
            connect_timeout,
        })?),
    };

    let proxy_list = Arc::new(ProxyList::new(&cc.proxy_list));
    let direct_list = Arc::new(DirectList::new(&cc.direct_list));
    Ok(Arc::new(SmartDial::new(
        Box::new(direct()),
        proxy,
        proxy_list,
        direct_list,
        connect_timeout,
    )))
}

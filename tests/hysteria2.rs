mod common;

use std::path::PathBuf;

use shuttle::{client::start_proxy, config};

#[tokio::test]
async fn test_hysteria2_socks() {
    borer_core::tls::install_default_crypto_provider();
    common::start_web_server().await;

    let server = config::load_server_config(Some(PathBuf::from("tests/examples/server-hy2.yaml")));
    shuttle::server::start_hysteria2(&server).expect("start hysteria2 server failed");

    let client = config::load_client_config(Some(PathBuf::from("tests/examples/client-hy2.yaml")));
    start_proxy(client)
        .await
        .expect("start hysteria2 client failed");

    let http = reqwest::Client::builder()
        .proxy(reqwest::Proxy::http("socks5://127.0.0.1:4083").unwrap())
        .build()
        .unwrap();
    let resp = http
        .get("http://127.0.0.1:6080")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(resp, "Hello world!");
}

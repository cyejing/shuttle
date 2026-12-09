use shuttle::{
    auth::sha224,
    config::{load_client_config, load_server_config},
};
use std::path::PathBuf;

#[test]
fn example_client_proxy_config_is_loadable_and_hashed() {
    let config = load_client_config(Some(PathBuf::from("tests/examples/client-proxy.yaml")));

    assert_eq!(config.logs, PathBuf::from("logs"));

    assert_eq!(config.get_proxy_auth_hash(), sha224("sQtfRnfhcNoZYZh1wY9u"));
    assert!(config.hole.is_none());
}

#[test]
fn example_client_rathole_config_is_loadable_and_hashed() {
    let config = load_client_config(Some(PathBuf::from("tests/examples/client-rathole.yaml")));

    assert_eq!(config.logs, PathBuf::from("logs"));
    assert!(config.proxy.is_none());
    assert_eq!(config.get_hole_auth_hash(), sha224("58JCEmvcBkRAk1XkK1iH"));
    assert_eq!(config.get_holes().len(), 1);
    assert_eq!(config.get_holes()[0].name, "test");
}

#[test]
fn example_server_config_is_loadable_and_hashes_rathole_passwords() {
    let config = load_server_config(Some(PathBuf::from("tests/examples/server.yaml")));
    let rathole = config.rathole.expect("rathole config should exist");

    assert_eq!(config.logs, PathBuf::from("logs"));
    assert_eq!(config.listen, "127.0.0.1:4982");
    assert_eq!(
        config.auth.password.as_deref(),
        Some("sQtfRnfhcNoZYZh1wY9u")
    );
    assert_eq!(rathole.password_hash, vec![sha224("58JCEmvcBkRAk1XkK1iH")]);
}

#[test]
fn shipped_examples_parse_and_build() {
    use shuttle::config::{ProxyMode, build_masquerade};

    let server = load_server_config(Some(PathBuf::from("examples/server.yaml")));
    build_masquerade(&server.masquerade).expect("example masquerade should build");
    assert_eq!(
        server.hysteria2.expect("hysteria2 example").listen,
        "0.0.0.0:4845"
    );

    let client = load_client_config(Some(PathBuf::from("examples/client.yaml")));
    let proxy = client.proxy.expect("proxy example");
    assert_eq!(proxy.mode, ProxyMode::Trojan);
    assert!(proxy.mux.enabled && proxy.mux.padding);

    let hy2 = load_client_config(Some(PathBuf::from("examples/client-hy2.yaml")));
    assert_eq!(hy2.proxy.expect("proxy").mode, ProxyMode::Hysteria2);
}

#[test]
fn mux_defaults_to_enabled_and_can_be_disabled() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("c.yaml");
    std::fs::write(
        &path,
        "server: 127.0.0.1:1\nproxy:\n  listen: 127.0.0.1:2\n  auth: a\n",
    )
    .unwrap();
    let mux = load_client_config(Some(path.clone())).proxy.unwrap().mux;
    assert!(mux.enabled && mux.padding);
    assert_eq!(
        (mux.max_connections, mux.min_streams, mux.max_streams),
        (4, 4, 0)
    );

    std::fs::write(
        &path,
        "server: 127.0.0.1:1\nproxy:\n  listen: 127.0.0.1:2\n  auth: a\n  mux:\n    enabled: false\n",
    )
    .unwrap();
    assert!(!load_client_config(Some(path)).proxy.unwrap().mux.enabled);
}

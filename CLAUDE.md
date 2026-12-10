# Shuttle

## 项目概述

Shuttle 是用 Rust 编写的加密代理和内网穿透工具：

- **加密上网**：Trojan（可选 sing-box 兼容的 h2mux 多路复用）、Trojan over WebSocket、Hysteria 2。本地提供 socks5/http 代理，支持 TCP 和 UDP。
- **内网穿透**：参考 [rathole](https://github.com/rathole-org/rathole)，按服务名配置，支持 TCP 和 UDP，预建数据通道池，有心跳和断线重连。
- 代理、WebSocket 和内网穿透共用服务端的同一个 TLS 端口；未认证的流量看到 nginx 的 404 页面。

## 技术栈

- Rust 1.86.0（Edition 2024），Tokio
- `borer-core`（同级目录 `../borer-core`，0.6.0）：可组合的协议部件
- `borer-cli`（同级目录 `../borer-cli`，path 依赖）：程序层，作为库使用

## 三个仓库的分工

| 仓库 | 内容 |
|---|---|
| `borer-core` | 只放可组合的共用部件，不规定配置格式：协议（`protocol::{trojan, mux, hysteria2}`）、`transport`（tls、websocket）、`dial`（Dial trait、SmartDial、出站策略）、`local`（socks5/http 入口）、`server`（TLS 端口分流 `TrojanServer`、`Inbound` trait、masquerade）、`auth`（`Authenticator` trait）、`stats` |
| `borer-cli` | 程序层：YAML 配置、认证后端（password/userpass/http/command）、日志、监听（`start_server`/`start_proxy`）、流量统计接口、命令行。同时是 `borer` 二进制 |
| `shuttle` | 依赖 borer-cli，另加内网穿透（`src/rathole/`），通过 `Inbound` 接入服务端 TLS 端口 |

协议和连接处理的改动放 borer-core；配置格式、认证后端、日志等程序决定的东西放 borer-cli；shuttle 只负责内网穿透和命令行。

## 项目结构

```
shuttle/
├── src/
│   ├── main.rs           # 只解析命令行，调用 shuttle::run
│   ├── lib.rs            # Args/Mode、run、start_server、start_client
│   ├── config.rs         # ClientConfig / ServerConfig = borer-cli 配置（flatten）+ rathole 块
│   └── rathole/          # 内网穿透
│       ├── mod.rs        # 架构说明
│       ├── config.rs     # services 配置（服务名、token、类型、地址）
│       ├── protocol.rs   # 线上协议：head、控制消息、数据通道命令
│       ├── server.rs     # TunnelServer：服务监听、控制通道、数据通道池；实现 Inbound
│       └── client.rs     # TunnelClient：控制通道、心跳超时与指数退避重连、维持数据通道池
├── examples/             # 带注释的配置示例（tests 会校验它们都能加载）
└── tests/
    ├── e2e.rs            # 进程内端到端：TCP/UDP 穿透、错误 token、服务端重启后重连、代理与穿透共用端口
    └── process.rs        # 启动真实 shuttle 二进制验证代理和穿透
```

## 核心流程

### 服务端 TLS 端口上的分流（borer-core `server::TrojanServer`）

TLS 握手后读取开头的字节来判断：

1. `hex(56) CRLF`：先交给 `Inbound`（shuttle 的 `TunnelServer`）识别，否则按 Trojan 认证。
2. 完整的 HTTP 请求头：路径等于 `websocket.path` 的 Upgrade 请求走 Trojan over WebSocket（支持 `Sec-WebSocket-Protocol` 里的 early data），其余交给 masquerade。
3. 都不是，或者 Trojan 认证失败：返回 nginx 风格的 `400 Bad Request` 并发送 TLS close_notify。

握手和首个请求限时 10 秒；代理出站拒绝内网地址，连接超时 5 秒、空闲 300 秒断开。这些都是内置默认值，不进配置文件。测试用环境变量 `BORER_ALLOW_PRIVATE=1` 放开内网。

### 内网穿透协议（`src/rathole/protocol.rs`）

- 控制通道 head 为 `sha224("{服务名}:{token}")`，数据通道 head 为 `sha224("{服务名}:{token}:data")`。
- 控制消息格式为 `tag(u8) | len(u16) | payload`，共四种：Hello（含版本号和池大小）、Heartbeat、CreateDataChannel、Error。
- 客户端预先建好数据通道，停放在服务端（TCP 8 条，UDP 1 条）。访客到来时，服务端取一条，写入 1 字节 `DataChannelCmd`（StartTcp/StartUdp）后开始转发；客户端用掉一条就补一条，池子空了服务端再发 CreateDataChannel。停放超过 5 分钟的通道由客户端替换。
- TCP 服务每个访客一条数据通道。UDP 服务共用一条数据通道，帧格式复用 Trojan UDP（`地址 | 长度 | CRLF | 数据`），地址为访客地址；客户端为每个访客建一个本地 UDP socket。
- 心跳 30 秒一次，客户端 40 秒收不到就重连，退避 1 秒到 60 秒。

## 开发指南

```bash
make check          # cargo check + fmt --check + clippy -D warnings
cargo test          # 单元测试 + e2e
./target/debug/shuttle check server -c examples/server.yaml   # 校验配置
```

- 错误处理用 `anyhow`，返回 `Result`，不要 `unwrap`/`panic`；配置在加载时用 `validate()` 校验并给出具体字段名。配置结构体用 `deny_unknown_fields`，拼错的字段会报错。
- 配置保持简约：超时、心跳、池大小等用内置默认值，不要新增配置项。
- 日志用 `tracing`，连接级日志放在 `conn{id, peer}` 或 `rathole{service}` span 里；正常断开记 debug，需要用户处理的记 warn。
- 改了配置格式要同步 `examples/`，`config::tests::shipped_examples_are_valid` 会校验示例。
- borer-core 的集成测试在 `../borer-core/tests/server.rs`，borer-cli 的在 `../borer-cli/tests/app.rs`。

## 发布

`release.sh` 会把 `borer-core` 依赖改成 `../borer-core` 当前的版本号，并删掉 `[patch.crates-io]`。
所以发版前要先在 borer-core 里 `make release`，把对应版本发布到 crates.io。
`borer-cli` 目前是 path 依赖，CI 和发版构建需要把三个仓库放在同一目录下（或者改成 git 依赖）。

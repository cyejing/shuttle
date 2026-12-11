[![ci-test-build](https://github.com/cyejing/shuttle/actions/workflows/ci-test-build.yml/badge.svg)](https://github.com/cyejing/shuttle/actions/workflows/ci-test-build.yml)
[![License](https://img.shields.io/crates/l/shuttle-station)](https://github.com/cyejing/shuttle/blob/master/LICENSE)

Shuttle 是一个加密代理和内网穿透工具，一个程序、一个端口同时提供两种功能：

- **加密上网**：本机开 socks5/http 代理，经服务端转发。支持 Trojan、Trojan over WebSocket、Hysteria 2，TCP 和 UDP 都能代理。
- **内网穿透**：把内网机器上的服务（SSH、网站等）暴露到服务端的公网端口，支持 TCP 和 UDP，断线自动重连。

服务端只需要开一个 TLS 端口。不是代理的流量（比如用浏览器直接访问）只会看到 nginx 的 404 页面。

## 下载

从 [Release 页面](https://github.com/cyejing/shuttle/releases) 下载对应平台的压缩包，解压后有 `shuttle` 程序和 `examples/` 示例配置。

## 加密上网

**1. 服务端**（有公网 IP 的机器）写 `server.yaml`：

```yaml
listen: 0.0.0.0:443
tls:
  cert: /etc/shuttle/cert.pem   # 域名证书
  key: /etc/shuttle/key.pem
auth:
  password: your_password
```

```bash
./shuttle server              # 读取当前目录的 server.yaml
```

**2. 客户端**（自己的电脑）写 `client.yaml`：

```yaml
server: example.com:443
proxy:
  listen: 127.0.0.1:1080
  auth: your_password
```

```bash
./shuttle client              # 读取当前目录的 client.yaml
```

**3.** 把浏览器或系统代理设为 `127.0.0.1:1080`（socks5 或 http 都可以）。

客户端默认先直连，直连不通的网站自动改走代理并记到 `proxy.txt`。想全部走代理，在 `proxy.txt` 里写一行 `***`。

### 其他代理方式

| 方式 | 服务端加上 | 客户端 `proxy` 里改成 |
|---|---|---|
| Trojan（默认） | 不用加 | `mode: trojan` |
| Trojan over WebSocket，可以套 CDN | `websocket: {path: /fly}` | `mode: websocket` 和 `path: /fly` |
| Hysteria 2，基于 UDP，弱网下更快 | `hysteria2: {listen: 0.0.0.0:443}` | `mode: hysteria2` |

三种方式可以同时开着。Hysteria 2 需要混淆时，服务端写 `hysteria2: {listen: 0.0.0.0:443, obfs: 混淆密码}`，客户端写 `obfs: 混淆密码`。

服务端也兼容 sing-box、Shadowrocket 等第三方客户端（包括它们的多路复用）。

## 内网穿透

例子：把家里机器的 SSH（`127.0.0.1:22`）暴露到服务端的 `2222` 端口。

**1. 服务端** `server.yaml` 加上：

```yaml
rathole:
  services:
    ssh:                          # 服务名，两边一致
      token: your_ssh_token       # 两边一致
      bind_addr: 0.0.0.0:2222     # 服务端对外端口
```

**2. 家里的机器**写 `client.yaml` 并运行 `./shuttle client`：

```yaml
server: example.com:443
rathole:
  services:
    ssh:
      token: your_ssh_token
      local_addr: 127.0.0.1:22    # 要暴露的服务
```

**3.** 在任意地方执行 `ssh -p 2222 user@example.com`，连的就是家里那台机器。

家里的机器不需要公网 IP，也不用开端口。要暴露多个服务就在 `services` 下多写几个；UDP 服务（如 WireGuard）在服务端加 `type: udp`。同一个客户端配置里可以同时写 `proxy` 和 `rathole`。

## 命令

```bash
./shuttle server [配置文件]           # 默认 server.yaml
./shuttle client [配置文件]           # 默认 client.yaml
./shuttle server --check              # 只检查配置是否正确
RUST_LOG=debug ./shuttle client       # 输出更详细的日志
```

日志输出到终端，同时写到 `logs/` 目录。

## 配置示例

`examples/` 里的配置都有注释，可以复制后修改：

| 文件 | 说明 |
|---|---|
| [server.yaml](examples/server.yaml) | 服务端，包含全部可选功能 |
| [client.yaml](examples/client.yaml) | 代理客户端（Trojan） |
| [client-ws.yaml](examples/client-ws.yaml) | 代理客户端（WebSocket） |
| [client-hy2.yaml](examples/client-hy2.yaml) | 代理客户端（Hysteria 2） |
| [client-rathole.yaml](examples/client-rathole.yaml) | 内网穿透客户端 |
| [systemd/](examples/systemd) | 开机自启的 systemd 服务 |

## License

GNU General Public License v3.0

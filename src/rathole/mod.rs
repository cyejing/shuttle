//! NAT traversal, modelled on [rathole](https://github.com/rathole-org/rathole).
//!
//! ```text
//! visitor ──> server bind_addr ──(data channel)──> client ──> local_addr
//!                    ▲                              │
//!                    └──────── control channel ─────┘
//! ```
//!
//! * One control channel per service, authenticated by `sha224(name:token)`,
//!   carrying heartbeats and "create data channel" requests.
//! * One data channel per visitor (TCP) or per service (UDP), opened by the
//!   client on demand with a one-time id.
//! * Both share the server TLS port with the Trojan proxy.

pub mod client;
pub mod config;
pub mod protocol;
pub mod server;

pub use client::TunnelClient;
pub use server::TunnelServer;

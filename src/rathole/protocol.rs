//! Wire protocol of the NAT traversal tunnel.
//!
//! Every connection is a TLS connection to the shared server port and starts
//! with a 56 hex char head plus CRLF, like Trojan:
//!
//! * control channel: head = `hex(sha224("{service}:{token}"))`
//! * data channel:    head = `hex(sha224("{service}:{token}:data"))`
//!
//! Control messages are `tag(u8) | len(u16) | payload`.
//!
//! Data channels are opened ahead of time and parked on the server. When a
//! visitor arrives the server writes one [`DataChannelCmd`] byte on a parked
//! channel; after it a TCP service carries raw bytes and a UDP service carries
//! Trojan UDP frames (`addr | len | CRLF | payload`) where `addr` is the
//! visitor address.

use anyhow::{Context as _, anyhow, bail};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const HEAD_LEN: usize = 56;
pub const PROTOCOL_VERSION: u8 = 2;
const CRLF: &[u8; 2] = b"\r\n";
const MAX_PAYLOAD: usize = 4096;

/// Control channel head for a service.
pub fn control_head(name: &str, token: &str) -> String {
    borer_core::auth::sha224(&format!("{name}:{token}"))
}

/// Data channel head for a service; only a client with the token can open one.
pub fn data_head(name: &str, token: &str) -> String {
    borer_core::auth::sha224(&format!("{name}:{token}:data"))
}

pub async fn write_head<W: AsyncWrite + Unpin>(w: &mut W, head: &str) -> anyhow::Result<()> {
    debug_assert_eq!(head.len(), HEAD_LEN);
    let mut buf = Vec::with_capacity(HEAD_LEN + 2);
    buf.extend_from_slice(head.as_bytes());
    buf.extend_from_slice(CRLF);
    w.write_all(&buf).await.context("write head failed")?;
    w.flush().await.context("flush head failed")
}

pub async fn read_head<R: AsyncRead + Unpin>(r: &mut R) -> anyhow::Result<String> {
    let mut buf = [0u8; HEAD_LEN + 2];
    r.read_exact(&mut buf).await.context("read head failed")?;
    if &buf[HEAD_LEN..] != CRLF {
        bail!("malformed head");
    }
    String::from_utf8(buf[..HEAD_LEN].to_vec()).context("head is not utf-8")
}

/// First byte the server sends on a data channel when it is put to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum DataChannelCmd {
    StartTcp = 1,
    StartUdp = 2,
}

impl DataChannelCmd {
    pub async fn write_to<W: AsyncWrite + Unpin>(self, w: &mut W) -> anyhow::Result<()> {
        w.write_all(&[self as u8])
            .await
            .context("write data channel command failed")?;
        w.flush().await.context("flush data channel command failed")
    }

    pub async fn read_from<R: AsyncRead + Unpin>(r: &mut R) -> anyhow::Result<Self> {
        match r
            .read_u8()
            .await
            .context("read data channel command failed")?
        {
            1 => Ok(Self::StartTcp),
            2 => Ok(Self::StartUdp),
            other => bail!("unknown data channel command {other:#04x}"),
        }
    }
}

/// Messages sent by the server over a control channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlMsg {
    /// First message after authentication; `pool` is how many data channels
    /// the client keeps parked.
    Hello {
        version: u8,
        service: String,
        pool: u8,
    },
    /// Keep-alive; the client reconnects if none arrives in time.
    Heartbeat,
    /// The pool ran dry: open one more data channel.
    CreateDataChannel,
    /// Fatal error; the server closes the channel afterwards.
    Error { message: String },
}

impl ControlMsg {
    const HELLO: u8 = 1;
    const HEARTBEAT: u8 = 2;
    const CREATE_DATA_CHANNEL: u8 = 3;
    const ERROR: u8 = 4;

    pub fn encode(&self) -> Vec<u8> {
        let (tag, payload): (u8, Vec<u8>) = match self {
            ControlMsg::Hello {
                version,
                service,
                pool,
            } => {
                let mut p = vec![*version, *pool];
                p.extend_from_slice(service.as_bytes());
                (Self::HELLO, p)
            }
            ControlMsg::Heartbeat => (Self::HEARTBEAT, Vec::new()),
            ControlMsg::CreateDataChannel => (Self::CREATE_DATA_CHANNEL, Vec::new()),
            ControlMsg::Error { message } => (Self::ERROR, message.as_bytes().to_vec()),
        };
        let len = payload.len().min(MAX_PAYLOAD);
        let mut buf = Vec::with_capacity(3 + len);
        buf.push(tag);
        buf.extend_from_slice(&(len as u16).to_be_bytes());
        buf.extend_from_slice(&payload[..len]);
        buf
    }

    pub async fn write_to<W: AsyncWrite + Unpin>(&self, w: &mut W) -> anyhow::Result<()> {
        w.write_all(&self.encode())
            .await
            .context("write control message failed")?;
        w.flush().await.context("flush control message failed")
    }

    pub async fn read_from<R: AsyncRead + Unpin>(r: &mut R) -> anyhow::Result<Self> {
        let tag = r.read_u8().await.context("read control message failed")?;
        // Reject unknown tags before trusting the length, e.g. the nginx page
        // returned for a wrong token starts with "HTTP".
        if !(Self::HELLO..=Self::ERROR).contains(&tag) {
            bail!("unexpected control message tag {tag:#04x}");
        }
        let len = r.read_u16().await.context("read control message failed")? as usize;
        if len > MAX_PAYLOAD {
            bail!("control message too large: {len}");
        }
        let mut payload = vec![0u8; len];
        r.read_exact(&mut payload)
            .await
            .context("read control message failed")?;
        let text = |p: &[u8]| String::from_utf8(p.to_vec()).context("control message is not utf-8");
        Ok(match tag {
            Self::HELLO => {
                let [version, pool, service @ ..] = payload.as_slice() else {
                    return Err(anyhow!("short hello"));
                };
                ControlMsg::Hello {
                    version: *version,
                    pool: *pool,
                    service: text(service)?,
                }
            }
            Self::HEARTBEAT => ControlMsg::Heartbeat,
            Self::CREATE_DATA_CHANNEL => ControlMsg::CreateDataChannel,
            _ => ControlMsg::Error {
                message: text(&payload)?,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn control_messages_round_trip() {
        for msg in [
            ControlMsg::Hello {
                version: PROTOCOL_VERSION,
                service: "ssh".into(),
                pool: 8,
            },
            ControlMsg::Heartbeat,
            ControlMsg::CreateDataChannel,
            ControlMsg::Error {
                message: "boom".into(),
            },
        ] {
            let buf = msg.encode();
            assert_eq!(ControlMsg::read_from(&mut &buf[..]).await.unwrap(), msg);
        }
    }

    #[tokio::test]
    async fn data_channel_commands_round_trip() {
        for cmd in [DataChannelCmd::StartTcp, DataChannelCmd::StartUdp] {
            let mut buf = Vec::new();
            cmd.write_to(&mut buf).await.unwrap();
            assert_eq!(DataChannelCmd::read_from(&mut &buf[..]).await.unwrap(), cmd);
        }
        assert!(DataChannelCmd::read_from(&mut &[9u8][..]).await.is_err());
    }

    #[tokio::test]
    async fn http_response_is_not_a_control_message() {
        let err = ControlMsg::read_from(&mut &b"HTTP/1.1 404 Not Found\r\n"[..])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unexpected control message"));
    }

    #[tokio::test]
    async fn heads_have_fixed_shape_and_differ() {
        let control = control_head("ssh", "token");
        let data = data_head("ssh", "token");
        for head in [&control, &data] {
            assert_eq!(head.len(), HEAD_LEN);
            assert!(head.bytes().all(|b| b.is_ascii_hexdigit()));
        }
        assert_ne!(control, data);
        assert_ne!(control, control_head("ssh", "other"));

        let mut buf = Vec::new();
        write_head(&mut buf, &control).await.unwrap();
        assert_eq!(read_head(&mut &buf[..]).await.unwrap(), control);
    }
}

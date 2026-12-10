//! Wire protocol of the NAT traversal tunnel.
//!
//! Every connection is a TLS connection to the shared server port and starts
//! with a 56 hex char head plus CRLF, like Trojan:
//!
//! * control channel: head = `hex(sha224("{service}:{token}"))`
//! * data channel:    head = a one-time id issued over the control channel
//!
//! Control messages are `tag(u8) | len(u16) | payload`. After a data channel
//! head, a TCP service carries raw bytes and a UDP service carries Trojan UDP
//! frames (`addr | len | CRLF | payload`) where `addr` is the visitor address.

use anyhow::{Context as _, anyhow, bail};
use rand::RngCore as _;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const HEAD_LEN: usize = 56;
pub const PROTOCOL_VERSION: u8 = 1;
const CRLF: &[u8; 2] = b"\r\n";
const MAX_PAYLOAD: usize = 4096;

/// Control channel head for a service.
pub fn service_head(name: &str, token: &str) -> String {
    borer_core::app::sha224(&format!("{name}:{token}"))
}

/// A fresh, unguessable data channel id with the same shape as a head.
pub fn new_channel_id() -> String {
    let mut raw = [0u8; HEAD_LEN / 2];
    rand::rng().fill_bytes(&mut raw);
    raw.iter().map(|b| format!("{b:02x}")).collect()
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

/// Messages sent by the server over a control channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlMsg {
    /// First message after authentication.
    Hello { version: u8, service: String },
    /// Keep-alive; the client reconnects if none arrives in time.
    Heartbeat,
    /// Ask the client to open a data channel with this head.
    CreateDataChannel { id: String },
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
            ControlMsg::Hello { version, service } => {
                let mut p = vec![*version];
                p.extend_from_slice(service.as_bytes());
                (Self::HELLO, p)
            }
            ControlMsg::Heartbeat => (Self::HEARTBEAT, Vec::new()),
            ControlMsg::CreateDataChannel { id } => {
                (Self::CREATE_DATA_CHANNEL, id.as_bytes().to_vec())
            }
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
        // Reject unknown tags before trusting the length, e.g. the masquerade
        // web page returned for a wrong token starts with "HTTP".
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
        let text = |p: Vec<u8>| String::from_utf8(p).context("control message is not utf-8");
        Ok(match tag {
            Self::HELLO => {
                let (&version, rest) = payload
                    .split_first()
                    .ok_or_else(|| anyhow!("empty hello"))?;
                ControlMsg::Hello {
                    version,
                    service: text(rest.to_vec())?,
                }
            }
            Self::HEARTBEAT => ControlMsg::Heartbeat,
            Self::CREATE_DATA_CHANNEL => ControlMsg::CreateDataChannel { id: text(payload)? },
            Self::ERROR => ControlMsg::Error {
                message: text(payload)?,
            },
            // Anything else is not our protocol, e.g. the masquerade web page
            // returned for a wrong token.
            other => bail!("unexpected control message tag {other:#04x}"),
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
            },
            ControlMsg::Heartbeat,
            ControlMsg::CreateDataChannel {
                id: new_channel_id(),
            },
            ControlMsg::Error {
                message: "boom".into(),
            },
        ] {
            let buf = msg.encode();
            assert_eq!(ControlMsg::read_from(&mut &buf[..]).await.unwrap(), msg);
        }
    }

    #[tokio::test]
    async fn http_response_is_not_a_control_message() {
        let err = ControlMsg::read_from(&mut &b"HTTP/1.1 404 Not Found\r\n"[..])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unexpected control message"));
    }

    #[tokio::test]
    async fn heads_round_trip_and_have_fixed_shape() {
        let head = service_head("ssh", "token");
        assert_eq!(head.len(), HEAD_LEN);
        assert_ne!(head, service_head("ssh", "other"));
        let id = new_channel_id();
        assert_eq!(id.len(), HEAD_LEN);
        assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));

        let mut buf = Vec::new();
        write_head(&mut buf, &head).await.unwrap();
        assert_eq!(read_head(&mut &buf[..]).await.unwrap(), head);
    }
}

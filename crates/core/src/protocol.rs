use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const MAX_CONTROL: u32 = 64 * 1024 * 1024;
pub const MAX_BLOCK: u32 = 16 * 1024 * 1024;
pub const TAG_CONTROL: u8 = 0x01;
pub const TAG_DATA: u8 = 0x02;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Entry {
    pub rel_path: String,
    pub is_dir: bool,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum Message {
    Hello { version: u16, name: String },
    Offer { entries: Vec<Entry> },
    Accept { accept: bool },
    Complete,
    Done { ok: bool, message: Option<String> },
}

pub async fn write_message<W: AsyncWrite + Unpin>(w: &mut W, msg: &Message) -> Result<()> {
    let payload = postcard::to_allocvec(msg)?;
    if payload.len() > MAX_CONTROL as usize {
        bail!("control message too large");
    }
    let mut hdr = [0u8; 5];
    hdr[0] = TAG_CONTROL;
    hdr[1..5].copy_from_slice(&(payload.len() as u32).to_be_bytes());
    w.write_all(&hdr).await?;
    w.write_all(&payload).await?;
    w.flush().await?;
    Ok(())
}

pub async fn read_message<R: AsyncRead + Unpin>(r: &mut R) -> Result<Message> {
    let mut tag = [0u8; 1];
    r.read_exact(&mut tag).await?;
    if tag[0] != TAG_CONTROL {
        bail!("expected control tag, got {:#x}", tag[0]);
    }
    let mut lenb = [0u8; 4];
    r.read_exact(&mut lenb).await?;
    let len = u32::from_be_bytes(lenb);
    if len > MAX_CONTROL {
        bail!("control frame too large: {len}");
    }
    let mut buf = vec![0u8; len as usize];
    r.read_exact(&mut buf).await?;
    Ok(postcard::from_bytes(&buf)?)
}

/// Returns (tag, file_index, offset, payload_len). Payload bytes follow.
pub async fn read_data_header<R: AsyncRead + Unpin>(r: &mut R) -> Result<(u16, u64, u32)> {
    let mut tag = [0u8; 1];
    r.read_exact(&mut tag).await?;
    if tag[0] != TAG_DATA {
        bail!("expected data tag, got {:#x}", tag[0]);
    }
    let mut hdr = [0u8; 14];
    r.read_exact(&mut hdr).await?;
    let file_index = u16::from_be_bytes(hdr[0..2].try_into().unwrap());
    let offset = u64::from_be_bytes(hdr[2..10].try_into().unwrap());
    let len = u32::from_be_bytes(hdr[10..14].try_into().unwrap());
    if len > MAX_BLOCK {
        bail!("data block too large: {len}");
    }
    Ok((file_index, offset, len))
}

pub async fn write_data<W: AsyncWrite + Unpin>(
    w: &mut W,
    file_index: u16,
    offset: u64,
    payload: &[u8],
) -> Result<()> {
    if payload.len() > MAX_BLOCK as usize {
        bail!("data block too large");
    }
    let mut hdr = [0u8; 15];
    hdr[0] = TAG_DATA;
    hdr[1..3].copy_from_slice(&file_index.to_be_bytes());
    hdr[3..11].copy_from_slice(&offset.to_be_bytes());
    hdr[11..15].copy_from_slice(&(payload.len() as u32).to_be_bytes());
    w.write_all(&hdr).await?;
    w.write_all(payload).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::duplex;

    #[tokio::test]
    async fn control_roundtrip() {
        let (mut a, mut b) = duplex(65536);
        let msg = Message::Offer {
            entries: vec![Entry {
                rel_path: "x/y.txt".into(),
                is_dir: false,
                size: 42,
            }],
        };
        let m2 = msg.clone();
        let h = tokio::spawn(async move {
            write_message(&mut a, &m2).await.unwrap();
        });
        let got: Message = read_message(&mut b).await.unwrap();
        h.await.unwrap();
        assert_eq!(got, msg);
    }

    #[tokio::test]
    async fn oversized_len_rejected() {
        let (mut a, mut b) = duplex(1024);
        use tokio::io::AsyncWriteExt as _;
        let mut hdr = [0u8; 5];
        hdr[0] = TAG_CONTROL;
        hdr[1..5].copy_from_slice(&(MAX_CONTROL + 1).to_be_bytes());
        a.write_all(&hdr).await.unwrap();
        a.flush().await.unwrap();
        assert!(read_message(&mut b).await.is_err());
    }

    #[tokio::test]
    async fn truncated_is_error_not_panic() {
        let (mut a, mut b) = duplex(1024);
        use tokio::io::AsyncWriteExt as _;
        a.write_all(&[TAG_CONTROL, 0, 0]).await.unwrap();
        drop(a);
        assert!(read_message(&mut b).await.is_err());
    }
}

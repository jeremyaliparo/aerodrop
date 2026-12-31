use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const MAX_CONTROL: u32 = 64 * 1024 * 1024;
pub const MAX_BLOCK: u32 = 16 * 1024 * 1024;
pub const TAG_CONTROL: u8 = 0x01;
pub const TAG_DATA: u8 = 0x02;
pub const PROTOCOL_VERSION: u16 = 3;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Entry {
    pub rel_path: String,
    pub is_dir: bool,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum Message {
    Hello {
        version: u16,
        name: String,
        device_id: String,
        auth: Option<[u8; 32]>,
        server_fp: Option<[u8; 32]>,
        listen_port: u16,
    },
    Paired {
        device_id: String,
        name: String,
        auth: [u8; 32],
    },
    Offer {
        entries: Vec<Entry>,
        block_size: u32,
    },
    Accept {
        accept: bool,
        token: [u8; 16],
    },
    Attach {
        token: [u8; 16],
    },
    Complete {
        block_hashes: Vec<[u8; 32]>,
    },
    Done {
        ok: bool,
        message: Option<String>,
    },
}

/// Maps a global block index to (file_index, offset, len) given the offer.
#[derive(Debug, Clone)]
pub struct BlockLayout {
    entries: Vec<Entry>,
    block_size: u32,
    first_block_idx: Vec<u32>, // per entry; dirs/empty have the running total
    total_blocks: u32,
}

impl BlockLayout {
    pub fn new(entries: Vec<Entry>, block_size: u32) -> Result<Self> {
        if block_size == 0 || block_size > MAX_BLOCK {
            bail!("invalid block_size {block_size}");
        }
        let mut first = Vec::with_capacity(entries.len());
        let mut total: u64 = 0;
        for e in &entries {
            first.push(total as u32);
            if !e.is_dir {
                total += e.size.div_ceil(block_size as u64);
            }
        }
        if total > u32::MAX as u64 {
            bail!("too many blocks");
        }
        Ok(Self {
            entries,
            block_size,
            first_block_idx: first,
            total_blocks: total as u32,
        })
    }

    pub fn total_blocks(&self) -> u32 {
        self.total_blocks
    }

    pub fn block_size(&self) -> u32 {
        self.block_size
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn first_block_idx(&self, file_index: usize) -> Option<u32> {
        self.first_block_idx.get(file_index).copied()
    }

    pub fn block_location(&self, block_idx: u32) -> Option<(usize, u64, u32)> {
        if block_idx >= self.total_blocks {
            return None;
        }
        // linear scan: entry lists are small; first_block_idx is non-decreasing
        let mut file_index = 0;
        for (i, &first) in self.first_block_idx.iter().enumerate() {
            if first <= block_idx {
                file_index = i;
            } else {
                break;
            }
        }
        let e = &self.entries[file_index];
        let local = (block_idx - self.first_block_idx[file_index]) as u64;
        let offset = local * self.block_size as u64;
        let len = (self.block_size as u64).min(e.size.saturating_sub(offset)) as u32;
        Some((file_index, offset, len))
    }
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

/// Data frame: tag 0x02 + 8-byte header {block_idx:u32, len:u32} BE + payload.
pub async fn write_data_block<W: AsyncWrite + Unpin>(
    w: &mut W,
    block_idx: u32,
    payload: &[u8],
) -> Result<()> {
    if payload.len() > MAX_BLOCK as usize {
        bail!("data block too large");
    }
    let mut hdr = [0u8; 9];
    hdr[0] = TAG_DATA;
    hdr[1..5].copy_from_slice(&block_idx.to_be_bytes());
    hdr[5..9].copy_from_slice(&(payload.len() as u32).to_be_bytes());
    w.write_all(&hdr).await?;
    w.write_all(payload).await?;
    Ok(())
}

pub async fn read_data_header<R: AsyncRead + Unpin>(r: &mut R) -> Result<(u32, u32)> {
    let mut tag = [0u8; 1];
    r.read_exact(&mut tag).await?;
    if tag[0] != TAG_DATA {
        bail!("expected data tag, got {:#x}", tag[0]);
    }
    let mut hdr = [0u8; 8];
    r.read_exact(&mut hdr).await?;
    let block_idx = u32::from_be_bytes(hdr[0..4].try_into().unwrap());
    let len = u32::from_be_bytes(hdr[4..8].try_into().unwrap());
    if len > MAX_BLOCK {
        bail!("data block too large: {len}");
    }
    Ok((block_idx, len))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::duplex;

    fn entry(size: u64) -> Entry {
        Entry {
            rel_path: "f".into(),
            is_dir: false,
            size,
        }
    }
    fn dir() -> Entry {
        Entry {
            rel_path: "d".into(),
            is_dir: true,
            size: 0,
        }
    }

    #[test]
    fn layout_math() {
        let mib = 1024 * 1024u64;
        for (size, want_blocks) in [(0, 0), (1, 1), (mib, 1), (mib + 1, 2), (10 * mib, 10)] {
            let l = BlockLayout::new(vec![entry(size)], mib as u32).unwrap();
            assert_eq!(l.total_blocks(), want_blocks, "size {size}");
            assert_eq!(l.first_block_idx(0), Some(0));
        }
        let l = BlockLayout::new(vec![entry(1)], mib as u32).unwrap();
        assert_eq!(l.block_location(0), Some((0, 0, 1)));
        assert_eq!(l.block_location(1), None);
        let l = BlockLayout::new(vec![entry(mib + 1)], mib as u32).unwrap();
        assert_eq!(l.block_location(1), Some((0, mib, 1)));
        let l = BlockLayout::new(vec![entry(mib - 1)], mib as u32).unwrap();
        assert_eq!(l.block_location(0), Some((0, 0, (mib - 1) as u32)));
    }

    #[test]
    fn layout_multiple_files_and_dirs() {
        let mib = 1024 * 1024u64;
        let l = BlockLayout::new(
            vec![dir(), entry(0), entry(1), entry(3 * mib), entry(2)],
            mib as u32,
        )
        .unwrap();
        assert_eq!(l.total_blocks(), 1 + 3 + 1);
        assert_eq!(l.first_block_idx(0), Some(0)); // dir
        assert_eq!(l.first_block_idx(1), Some(0)); // empty file
        assert_eq!(l.first_block_idx(2), Some(0)); // 1 byte
        assert_eq!(l.first_block_idx(3), Some(1)); // 3 MiB
        assert_eq!(l.first_block_idx(4), Some(4)); // 2 bytes
        assert_eq!(l.block_location(0), Some((2, 0, 1)));
        assert_eq!(l.block_location(1), Some((3, 0, mib as u32)));
        assert_eq!(l.block_location(3), Some((3, 2 * mib, mib as u32)));
        assert_eq!(l.block_location(4), Some((4, 0, 2)));
        assert_eq!(l.block_location(5), None);
        assert!(BlockLayout::new(vec![entry(1)], 0).is_err());
    }

    #[tokio::test]
    async fn control_roundtrip() {
        let (mut a, mut b) = duplex(65536);
        let msg = Message::Offer {
            entries: vec![Entry {
                rel_path: "x/y.txt".into(),
                is_dir: false,
                size: 42,
            }],
            block_size: 1024 * 1024,
        };
        let m2 = msg.clone();
        let h = tokio::spawn(async move { write_message(&mut a, &m2).await.unwrap() });
        let got: Message = read_message(&mut b).await.unwrap();
        h.await.unwrap();
        assert_eq!(got, msg);
    }

    #[tokio::test]
    async fn data_block_roundtrip() {
        let (mut a, mut b) = duplex(65536);
        let h = tokio::spawn(async move {
            write_data_block(&mut a, 7, b"hello").await.unwrap();
        });
        let (idx, len) = read_data_header(&mut b).await.unwrap();
        assert_eq!((idx, len), (7, 5));
        let mut buf = vec![0u8; 5];
        b.read_exact(&mut buf).await.unwrap();
        assert_eq!(buf, b"hello");
        h.await.unwrap();
    }

    #[tokio::test]
    async fn oversized_len_rejected() {
        let (mut a, mut b) = duplex(1024);
        a.write_all(&[TAG_CONTROL]).await.unwrap();
        a.write_all(&(MAX_CONTROL + 1).to_be_bytes()).await.unwrap();
        a.flush().await.unwrap();
        assert!(read_message(&mut b).await.is_err());
    }

    #[tokio::test]
    async fn truncated_is_error_not_panic() {
        let (mut a, mut b) = duplex(1024);
        a.write_all(&[TAG_CONTROL, 0, 0]).await.unwrap();
        drop(a);
        assert!(read_message(&mut b).await.is_err());
    }
}

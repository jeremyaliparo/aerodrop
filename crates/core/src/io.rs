use std::fs::File;
use std::io;
use std::sync::Arc;

pub trait BlockSource: Send + Sync {
    fn len(&self) -> u64;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize>;
}

pub trait BlockSink: Send + Sync {
    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()>;
}

pub struct FileSource {
    file: File,
    len: u64,
}

impl FileSource {
    pub fn open(path: &std::path::Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        Ok(Self { file, len })
    }
}

impl BlockSource for FileSource {
    fn len(&self) -> u64 {
        self.len
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        #[cfg(windows)]
        {
            use std::os::windows::fs::FileExt;
            self.file.seek_read(buf, offset)
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            self.file.read_at(buf, offset)
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = (offset, buf);
            Err(io::Error::new(io::ErrorKind::Unsupported, "no read_at"))
        }
    }
}

pub struct FileSink {
    file: File,
}

impl FileSink {
    pub fn create(path: &std::path::Path, size: u64) -> io::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)?;
        file.set_len(size)?;
        Ok(Self { file })
    }
}

impl BlockSink for FileSink {
    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        #[cfg(windows)]
        {
            use std::os::windows::fs::FileExt;
            self.file.seek_write(buf, offset).map(|_| ())
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            self.file.write_at(buf, offset)
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = (offset, buf);
            Err(io::Error::new(io::ErrorKind::Unsupported, "no write_at"))
        }
    }
}

/// Serves `len` bytes cycling through a shared 4 MiB zero buffer (no big alloc).
pub struct MemorySource {
    len: u64,
    buf: Arc<Vec<u8>>,
}

impl MemorySource {
    pub fn new(len: u64) -> Self {
        Self {
            len,
            buf: Arc::new(vec![0u8; 4 * 1024 * 1024]),
        }
    }
    pub fn with_pattern(len: u64) -> Self {
        let mut b = vec![0u8; 4 * 1024 * 1024];
        for (i, x) in b.iter_mut().enumerate() {
            *x = (i % 251) as u8;
        }
        Self {
            len,
            buf: Arc::new(b),
        }
    }
}

impl BlockSource for MemorySource {
    fn len(&self) -> u64 {
        self.len
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if offset >= self.len {
            return Ok(0);
        }
        let want = buf.len().min((self.len - offset) as usize);
        let blen = self.buf.len() as u64;
        let mut done = 0usize;
        while done < want {
            let pos = ((offset + done as u64) % blen) as usize;
            let n = want.min(self.buf.len() - pos);
            buf[done..done + n].copy_from_slice(&self.buf[pos..pos + n]);
            done += n;
        }
        Ok(want)
    }
}

pub struct NullSink;

impl BlockSink for NullSink {
    fn write_at(&self, _offset: u64, _buf: &[u8]) -> io::Result<()> {
        Ok(())
    }
}

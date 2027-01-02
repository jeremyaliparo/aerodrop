use std::fs::File;
use std::io;
use std::path::PathBuf;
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
    fn set_len(&self, size: u64) -> io::Result<()>;
}

pub struct FileSource {
    file: File,
    len: u64,
}

impl FileSource {
    pub fn open(path: &std::path::Path) -> io::Result<Self> {
        #[cfg(windows)]
        let file = {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_FLAG_SEQUENTIAL_SCAN: u32 = 0x0800_0000;
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(FILE_FLAG_SEQUENTIAL_SCAN)
                .open(path)?
        };
        #[cfg(not(windows))]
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

    pub fn create_new(path: &std::path::Path, size: u64) -> io::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?;
        if let Err(e) = file.set_len(size) {
            drop(file);
            let _ = std::fs::remove_file(path);
            return Err(e);
        }
        Ok(Self { file })
    }

    pub fn open_or_create(path: &std::path::Path, size: u64) -> io::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        if file.metadata()?.len() != size {
            file.set_len(size)?;
        }
        Ok(Self { file })
    }
}

impl BlockSink for FileSink {
    fn set_len(&self, size: u64) -> io::Result<()> {
        self.file.set_len(size)
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        #[cfg(windows)]
        {
            use std::os::windows::fs::FileExt;
            let mut written = 0usize;
            while written < buf.len() {
                let n = self
                    .file
                    .seek_write(&buf[written..], offset + written as u64)?;
                if n == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "short write_at",
                    ));
                }
                written += n;
            }
            Ok(())
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            self.file.write_all_at(buf, offset)
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = (offset, buf);
            Err(io::Error::new(io::ErrorKind::Unsupported, "no write_at"))
        }
    }
}

/// Lazy `BlockSource` that holds NO persistent OS file descriptor. Used for
/// large multi-file batches (>64 files) to stay far below `RLIMIT_NOFILE`.
pub struct LazyFileSource {
    path: PathBuf,
    len: u64,
}

impl LazyFileSource {
    pub fn open(path: &std::path::Path) -> io::Result<Self> {
        let len = std::fs::metadata(path)?.len();
        Ok(Self {
            path: path.to_path_buf(),
            len,
        })
    }
}

impl BlockSource for LazyFileSource {
    fn len(&self) -> u64 {
        self.len
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        FileSource::open(&self.path)?.read_at(offset, buf)
    }
}

/// In-memory `BlockSource` backed by a shared byte buffer (used for clipboard
/// images and zero-temp-file Web Drop streams).
#[derive(Clone)]
pub struct BytesSource {
    data: Arc<Vec<u8>>,
}

impl BytesSource {
    pub fn new(bytes: Vec<u8>) -> Self {
        Self {
            data: Arc::new(bytes),
        }
    }

    pub fn from_arc(data: Arc<Vec<u8>>) -> Self {
        Self { data }
    }

    pub fn bytes(&self) -> &[u8] {
        &self.data
    }
}

impl BlockSource for BytesSource {
    fn len(&self) -> u64 {
        self.data.len() as u64
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let len = self.data.len() as u64;
        if offset >= len {
            return Ok(0);
        }
        let start = offset as usize;
        let want = buf.len().min((len - offset) as usize);
        buf[..want].copy_from_slice(&self.data[start..start + want]);
        Ok(want)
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
    /// Pseudo-random high-entropy payload representing media/encrypted files
    /// so benchmarks measure raw transport speed without LZ4 distortion.
    pub fn with_incompressible(len: u64) -> Self {
        let mut b = vec![0u8; 4 * 1024 * 1024];
        let mut s = 0x9E37_79B9_7F4A_7C15u64;
        for chunk in b.chunks_exact_mut(8) {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            chunk.copy_from_slice(&s.to_le_bytes());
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
            let n = (want - done).min(self.buf.len() - pos);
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
    fn set_len(&self, _size: u64) -> io::Result<()> {
        Ok(())
    }
}

/// A `BlockSource` backed by an owned file (e.g. an fd handed over by the host app).
pub struct FdSource {
    inner: FileSource,
}

impl FdSource {
    pub fn from_file(file: File) -> io::Result<Self> {
        let len = file.metadata()?.len();
        Ok(Self {
            inner: FileSource { file, len },
        })
    }

    /// # Safety
    /// `fd` must be a valid, owned file descriptor for reading; ownership is
    /// taken (the fd is closed when the source is dropped).
    #[cfg(unix)]
    pub unsafe fn from_raw_fd(fd: std::os::unix::io::RawFd, len: u64) -> Self {
        use std::os::unix::io::FromRawFd;
        Self {
            inner: FileSource {
                // SAFETY: caller guarantees `fd` is a valid, owned, readable fd
                // (documented on `from_raw_fd`); ownership transfers to the File.
                file: unsafe { File::from_raw_fd(fd) },
                len,
            },
        }
    }
}

impl BlockSource for FdSource {
    fn len(&self) -> u64 {
        self.inner.len()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read_at(offset, buf)
    }
}

/// A `BlockSink` backed by an owned file (e.g. an fd handed over by the host app).
pub struct FdSink {
    inner: FileSink,
}

impl FdSink {
    pub fn from_file(file: File) -> Self {
        Self {
            inner: FileSink { file },
        }
    }

    /// # Safety
    /// `fd` must be a valid, owned file descriptor for writing; ownership is
    /// taken (the fd is closed when the sink is dropped).
    #[cfg(unix)]
    pub unsafe fn from_raw_fd(fd: std::os::unix::io::RawFd) -> Self {
        use std::os::unix::io::FromRawFd;
        Self {
            inner: FileSink {
                // SAFETY: caller guarantees `fd` is a valid, owned, writable fd
                // (documented on `from_raw_fd`); ownership transfers to the File.
                file: unsafe { File::from_raw_fd(fd) },
            },
        }
    }
}

impl BlockSink for FdSink {
    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        self.inner.write_at(offset, buf)
    }
    fn set_len(&self, size: u64) -> io::Result<()> {
        self.inner.set_len(size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    #[test]
    fn fd_source_sink_roundtrip() {
        let td = tempfile::tempdir().unwrap();
        let path = td.path().join("f.bin");
        {
            let mut f = std::fs::File::create(&path).unwrap();
            f.write_all(&[1, 2, 3, 4, 5]).unwrap();
        }
        let src = FdSource::from_file(std::fs::File::open(&path).unwrap()).unwrap();
        assert_eq!(src.len(), 5);
        let mut buf = [0u8; 5];
        assert_eq!(src.read_at(0, &mut buf).unwrap(), 5);
        assert_eq!(buf, [1, 2, 3, 4, 5]);

        let out = td.path().join("out.bin");
        let sink = FdSink::from_file(
            std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&out)
                .unwrap(),
        );
        sink.set_len(5).unwrap();
        sink.write_at(1, &[9, 9, 9]).unwrap();
        drop(sink);
        drop(src);
        let data = std::fs::read(&out).unwrap();
        assert_eq!(data, vec![0, 9, 9, 9, 0]);
    }

    #[test]
    fn null_sink_set_len_is_noop() {
        let s = NullSink;
        s.set_len(123).unwrap();
        s.write_at(0, b"x").unwrap();
    }

    #[test]
    fn file_sink_create_new_rejects_existing_and_writes_full_buffer() {
        let td = tempfile::tempdir().unwrap();
        let existing = td.path().join("exists.bin");
        std::fs::write(&existing, b"keep-me").unwrap();
        let err = FileSink::create_new(&existing, 16).err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&existing).unwrap(), b"keep-me");

        let out = td.path().join("big.bin");
        let len = 2 * 1024 * 1024usize;
        let payload: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        let sink = FileSink::create_new(&out, len as u64).unwrap();
        sink.write_at(0, &payload).unwrap();
        drop(sink);
        assert_eq!(std::fs::read(&out).unwrap(), payload);
    }

    #[test]
    fn bytes_source_read_at_and_eof() {
        let src = BytesSource::new(b"aerodrop-memory".to_vec());
        assert_eq!(src.len(), 15);
        assert_eq!(src.bytes(), b"aerodrop-memory");
        let mut buf = [0u8; 4];
        assert_eq!(src.read_at(0, &mut buf).unwrap(), 4);
        assert_eq!(&buf, b"aero");
        let mut tail = [0u8; 10];
        assert_eq!(src.read_at(9, &mut tail).unwrap(), 6);
        assert_eq!(&tail[..6], b"memory");
        assert_eq!(src.read_at(15, &mut buf).unwrap(), 0);
        assert_eq!(src.read_at(99, &mut buf).unwrap(), 0);
    }

    #[test]
    fn memory_source_read_at_wraps_across_buffer_boundary() {
        let src = MemorySource::with_pattern(10 * 1024 * 1024);
        let start = (4 * 1024 * 1024 - 123) as u64;
        let len = 1024 * 1024usize;
        let mut buf = vec![0u8; len];
        assert_eq!(src.read_at(start, &mut buf).unwrap(), len);
        for (i, &b) in buf.iter().enumerate() {
            let pos = ((start + i as u64) % (4 * 1024 * 1024)) as usize;
            assert_eq!(b, (pos % 251) as u8, "mismatch at offset {i}");
        }
    }
}

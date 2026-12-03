//! `file` and `block`: a volume backed by an image file or a block device on
//! the DPU.
//!
//! `block` is also how remote storage gets in: let the DPU kernel attach it
//! (`nbd-client`, iSCSI, NVMe-oF), then serve the resulting `/dev/...` here.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::Path;

use super::{optional, required, Backend, Geometry, Kind, ParamType, Params};
use crate::units::format_size;

pub const FILE_KIND: Kind = Kind {
    name: "file",
    summary: "an image file on the DPU, created sparse if it does not exist",
    params: &[
        required("path", ParamType::Str, "image file, e.g. /srv/vm1.img"),
        optional("size", ParamType::Size, "needed to create the file; must match an existing one"),
        optional("block_size", ParamType::Uint, "logical block size: 512 (default) or 4096"),
    ],
    open: open_file,
};

pub const BLOCK_KIND: Kind = Kind {
    name: "block",
    summary: "a block device on the DPU: a partition, /dev/nbdN, a disk the DPU kernel attached",
    params: &[required("path", ParamType::Str, "device, e.g. /dev/nbd0")],
    open: open_block,
};

// <linux/fs.h>; the encoding is the same on x86_64 and aarch64.
const BLKSSZGET: u64 = 0x1268;
const BLKDISCARD: u64 = 0x1277;
const BLKGETSIZE64: u64 = 0x8008_1272;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Discard {
    PunchHole,
    BlkDiscard,
    No,
}

pub struct FileBackend {
    file: File,
    geo: Geometry,
    discard: Discard,
}

fn err(path: &str, e: impl std::fmt::Display) -> String {
    format!("{path}: {e}")
}

fn open_file(p: &Params) -> Result<Box<dyn Backend>, String> {
    let path = p.required_str("path")?;
    let read_only = p.flag("read_only")?;
    let block_size = p.block_size()?;
    let want = p.size("size")?;

    match std::fs::metadata(path) {
        Ok(m) if m.file_type().is_block_device() => {
            return Err(err(path, "is a block device; use type `block` for devices"))
        }
        Ok(m) if !m.is_file() => return Err(err(path, "is not a regular file")),
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if read_only {
                return Err(err(path, "does not exist, and a read-only volume cannot create it"));
            }
            let size = want.ok_or_else(|| err(path, "does not exist; set `size` to create it"))?;
            if size == 0 || size % block_size as u64 != 0 {
                return Err(err(path, format!("size {size} is not a positive multiple of {block_size}")));
            }
            if let Some(dir) = Path::new(path).parent().filter(|d| !d.as_os_str().is_empty()) {
                std::fs::create_dir_all(dir).map_err(|e| err(&dir.display().to_string(), e))?;
            }
            let f = OpenOptions::new().write(true).create_new(true).open(path).map_err(|e| err(path, e))?;
            f.set_len(size).map_err(|e| err(path, e))?;
        }
        Err(e) => return Err(err(path, e)),
    }

    let file = OpenOptions::new().read(true).write(!read_only).open(path).map_err(|e| err(path, e))?;
    lock(&file, read_only).map_err(|e| err(path, e))?;
    let size = file.metadata().map_err(|e| err(path, e))?.len();
    if let Some(want) = want.filter(|&w| w != size) {
        return Err(err(
            path,
            format!(
                "is {} but `size` says {}; resize it yourself (truncate -s) if that is intended",
                format_size(size),
                format_size(want)
            ),
        ));
    }
    if size == 0 || size % block_size as u64 != 0 {
        return Err(err(path, format!("its size ({size} bytes) is not a positive multiple of {block_size}")));
    }
    let discard = if read_only { Discard::No } else { Discard::PunchHole };
    Ok(Box::new(FileBackend { file, geo: Geometry { size, block_size, read_only }, discard }))
}

/// One writer, or any number of readers, per image -- two daemons (or a
/// leftover test) writing the same file would corrupt it quietly.
fn lock(file: &File, shared: bool) -> io::Result<()> {
    let op = if shared { libc::LOCK_SH } else { libc::LOCK_EX };
    // SAFETY: plain syscall on an fd we own.
    if unsafe { libc::flock(file.as_raw_fd(), op | libc::LOCK_NB) } == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::EWOULDBLOCK) {
        return Err(io::Error::new(io::ErrorKind::WouldBlock, "in use by another process"));
    }
    Err(e)
}

fn open_block(p: &Params) -> Result<Box<dyn Backend>, String> {
    let path = p.required_str("path")?;
    let read_only = p.flag("read_only")?;
    let meta = std::fs::metadata(path).map_err(|e| err(path, e))?;
    if !meta.file_type().is_block_device() {
        return Err(err(path, "is not a block device; use type `file` for image files"));
    }
    // O_EXCL on a block device is an exclusive claim: it fails while the
    // device is mounted or claimed by another exclusive opener.
    let file = OpenOptions::new()
        .read(true)
        .write(!read_only)
        .custom_flags(libc::O_EXCL)
        .open(path)
        .map_err(|e| match e.raw_os_error() {
            Some(libc::EBUSY) => err(path, "is in use (mounted, or claimed by another program)"),
            _ => err(path, e),
        })?;

    let mut size: u64 = 0;
    let mut lbs: libc::c_int = 0;
    // SAFETY: both ioctls write one value of the type passed.
    unsafe {
        if libc::ioctl(file.as_raw_fd(), BLKGETSIZE64 as _, &mut size as *mut u64) != 0
            || libc::ioctl(file.as_raw_fd(), BLKSSZGET as _, &mut lbs as *mut libc::c_int) != 0
        {
            return Err(err(path, io::Error::last_os_error()));
        }
    }
    let discard = if !read_only && device_discards(meta.rdev()) { Discard::BlkDiscard } else { Discard::No };
    Ok(Box::new(FileBackend { file, geo: Geometry { size, block_size: lbs as u32, read_only }, discard }))
}

/// Whether the kernel accepts discards for this device. A partition has no
/// `queue/` of its own; its disk's is one directory up.
fn device_discards(rdev: u64) -> bool {
    let major = ((rdev >> 8) & 0xfff) | ((rdev >> 32) & !0xfff);
    let minor = (rdev & 0xff) | ((rdev >> 12) & !0xff);
    let dev = Path::new("/sys/dev/block").join(format!("{major}:{minor}"));
    let candidates = [
        dev.join("queue/discard_max_bytes"),
        dev.canonicalize().map(|d| d.join("../queue/discard_max_bytes")).unwrap_or_default(),
    ];
    candidates.iter().any(|p| {
        std::fs::read_to_string(p).ok().and_then(|s| s.trim().parse::<u64>().ok()).is_some_and(|n| n > 0)
    })
}

impl Backend for FileBackend {
    fn geometry(&self) -> Geometry {
        self.geo
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        self.file.read_exact_at(buf, offset)
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        if self.geo.read_only {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        self.file.write_all_at(buf, offset)
    }

    fn flush(&self) -> io::Result<()> {
        if self.geo.read_only {
            return Ok(());
        }
        self.file.sync_data()
    }

    fn supports_discard(&self) -> bool {
        self.discard != Discard::No
    }

    fn discard(&self, offset: u64, len: u64) -> io::Result<()> {
        let fd = self.file.as_raw_fd();
        // SAFETY: plain syscalls; BLKDISCARD reads a [start, length] pair.
        let rc = unsafe {
            match self.discard {
                Discard::PunchHole => libc::fallocate(
                    fd,
                    libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                    offset as libc::off_t,
                    len as libc::off_t,
                ),
                Discard::BlkDiscard => {
                    let range: [u64; 2] = [offset, len];
                    libc::ioctl(fd, BLKDISCARD as _, range.as_ptr())
                }
                Discard::No => return Err(io::ErrorKind::Unsupported.into()),
            }
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    struct TempDir(std::path::PathBuf);
    impl TempDir {
        fn new(name: &str) -> TempDir {
            let d = std::env::temp_dir().join(format!("bf2-storage-test-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            TempDir(d)
        }
        fn path(&self, f: &str) -> String {
            self.0.join(f).display().to_string()
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn params(kv: &[(&str, &str)]) -> Params {
        let m: BTreeMap<String, String> = kv.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        Params::new("file", m).unwrap()
    }

    fn open(kv: &[(&str, &str)]) -> Result<Box<dyn Backend>, String> {
        super::super::open(&params(kv))
    }

    fn open_err(kv: &[(&str, &str)]) -> String {
        match open(kv) {
            Ok(_) => panic!("expected {kv:?} to fail"),
            Err(e) => e,
        }
    }

    #[test]
    fn conformance() {
        let d = TempDir::new("conf");
        let b = open(&[("path", &d.path("a.img")), ("size", "8M"), ("block_size", "4096")]).unwrap();
        assert_eq!(b.geometry(), Geometry { size: 8 << 20, block_size: 4096, read_only: false });
        super::super::conformance::check(b.as_ref());
    }

    #[test]
    fn creates_sparse_then_reopens_by_its_own_size() {
        let d = TempDir::new("create");
        let path = d.path("sub/dir/b.img");
        drop(open(&[("path", &path), ("size", "64M")]).unwrap());
        let m = std::fs::metadata(&path).unwrap();
        assert_eq!(m.len(), 64 << 20);
        assert!(m.blocks() * 512 < 1 << 20, "should be sparse");

        let b = open(&[("path", &path)]).unwrap();
        assert_eq!(b.geometry().size, 64 << 20);
        drop(b);

        let e = open_err(&[("path", &path), ("size", "128M")]);
        assert!(e.contains("truncate"), "{e}");
    }

    #[test]
    fn missing_without_size_or_read_only() {
        let d = TempDir::new("missing");
        let e = open_err(&[("path", &d.path("x.img"))]);
        assert!(e.contains("set `size`"), "{e}");
        let e = open_err(&[("path", &d.path("x.img")), ("size", "1M"), ("read_only", "true")]);
        assert!(e.contains("read-only"), "{e}");
    }

    #[test]
    fn one_writer_at_a_time() {
        let d = TempDir::new("lock");
        let path = d.path("c.img");
        let a = open(&[("path", &path), ("size", "1M")]).unwrap();
        let e = open_err(&[("path", &path)]);
        assert!(e.contains("in use"), "{e}");
        drop(a);
        let r1 = open(&[("path", &path), ("read_only", "true")]).unwrap();
        let r2 = open(&[("path", &path), ("read_only", "true")]).unwrap();
        assert!(r1.geometry().read_only && r2.write_at(&[0; 512], 0).is_err());
    }

    #[test]
    fn rejects_devices_and_bad_sizes() {
        let d = TempDir::new("bad");
        let path = d.path("odd.img");
        std::fs::write(&path, vec![0u8; 1000]).unwrap();
        let e = open_err(&[("path", &path)]);
        assert!(e.contains("multiple of 512"), "{e}");

        if Path::new("/dev/loop0").exists() {
            let e = open_err(&[("path", "/dev/loop0")]);
            assert!(e.contains("type `block`"), "{e}");
        }
    }
}

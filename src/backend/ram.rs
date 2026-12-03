//! `ram`: a volume in DPU memory. Fast, and gone when the daemon stops.
//!
//! Memory is allocated in 1 MiB chunks on first write, so an 8 GiB volume costs
//! only what has actually been written to it. Untouched space reads as zeros,
//! and so does discarded space.

use std::io;
use std::sync::{Mutex, MutexGuard};

use super::{optional, required, Backend, Geometry, Kind, ParamType, Params};
use crate::units::format_size;

const CHUNK: u64 = 1 << 20;

pub const KIND: Kind = Kind {
    name: "ram",
    summary: "DPU memory, allocated on first write; contents are lost when the daemon stops",
    params: &[
        required("size", ParamType::Size, "volume size, e.g. 8G"),
        optional("block_size", ParamType::Uint, "logical block size: 512 (default) or 4096"),
    ],
    open,
};

fn open(p: &Params) -> Result<Box<dyn Backend>, String> {
    let size = p.size("size")?.ok_or("`size` is required")?;
    let block_size = p.block_size()?;
    if let Some(mem) = physical_memory() {
        if size > mem {
            return Err(format!(
                "size {} is more than this machine's memory ({})",
                format_size(size),
                format_size(mem)
            ));
        }
    }
    Ok(Box::new(Ram::new(Geometry { size, block_size, read_only: false })))
}

fn physical_memory() -> Option<u64> {
    // SAFETY: sysconf has no preconditions.
    let (pages, page) = unsafe { (libc::sysconf(libc::_SC_PHYS_PAGES), libc::sysconf(libc::_SC_PAGESIZE)) };
    (pages > 0 && page > 0).then(|| pages as u64 * page as u64)
}

pub struct Ram {
    geo: Geometry,
    chunks: Box<[Mutex<Option<Box<[u8]>>>]>,
}

impl Ram {
    pub fn new(geo: Geometry) -> Ram {
        let n = geo.size.div_ceil(CHUNK) as usize;
        Ram { geo, chunks: (0..n).map(|_| Mutex::new(None)).collect() }
    }

    fn chunk(&self, idx: usize) -> MutexGuard<'_, Option<Box<[u8]>>> {
        // A panic while holding the lock leaves plain bytes behind, nothing
        // half-updated that matters more than torn data would.
        self.chunks[idx].lock().unwrap_or_else(|e| e.into_inner())
    }

    fn chunk_len(&self, idx: usize) -> usize {
        (self.geo.size - idx as u64 * CHUNK).min(CHUNK) as usize
    }

    fn check(&self, offset: u64, len: usize) -> io::Result<()> {
        match offset.checked_add(len as u64) {
            Some(end) if end <= self.geo.size => Ok(()),
            _ => Err(io::Error::new(io::ErrorKind::InvalidInput, "outside the volume")),
        }
    }
}

/// Split `[offset, offset + len)` into per-chunk pieces:
/// (chunk index, offset in the chunk, offset in the buffer, length).
fn spans(offset: u64, len: usize) -> impl Iterator<Item = (usize, usize, usize, usize)> {
    let mut done = 0usize;
    std::iter::from_fn(move || {
        if done == len {
            return None;
        }
        let pos = offset + done as u64;
        let within = (pos % CHUNK) as usize;
        let n = (CHUNK as usize - within).min(len - done);
        let span = ((pos / CHUNK) as usize, within, done, n);
        done += n;
        Some(span)
    })
}

impl Backend for Ram {
    fn geometry(&self) -> Geometry {
        self.geo
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        self.check(offset, buf.len())?;
        for (idx, within, at, n) in spans(offset, buf.len()) {
            let dst = &mut buf[at..at + n];
            match &*self.chunk(idx) {
                Some(c) => dst.copy_from_slice(&c[within..within + n]),
                None => dst.fill(0),
            }
        }
        Ok(())
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        self.check(offset, buf.len())?;
        for (idx, within, at, n) in spans(offset, buf.len()) {
            let src = &buf[at..at + n];
            let mut guard = self.chunk(idx);
            if guard.is_none() {
                // Zeros into an untouched chunk change nothing (mkfs writes a lot of them).
                if src.iter().all(|&b| b == 0) {
                    continue;
                }
                *guard = Some(vec![0u8; self.chunk_len(idx)].into_boxed_slice());
            }
            guard.as_mut().unwrap()[within..within + n].copy_from_slice(src);
        }
        Ok(())
    }

    fn supports_discard(&self) -> bool {
        true
    }

    fn discard(&self, offset: u64, len: u64) -> io::Result<()> {
        let len = usize::try_from(len).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        self.check(offset, len)?;
        for (idx, within, _, n) in spans(offset, len) {
            let full = within == 0 && n == self.chunk_len(idx);
            let mut guard = self.chunk(idx);
            if full {
                *guard = None;
            } else if let Some(c) = guard.as_mut() {
                c[within..within + n].fill(0);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ram(size: u64) -> Ram {
        Ram::new(Geometry { size, block_size: 512, read_only: false })
    }

    #[test]
    fn conformance() {
        super::super::conformance::check(&ram(8 << 20));
    }

    #[test]
    fn untouched_and_discarded_space_reads_zero() {
        let r = ram(4 << 20);
        let mut buf = vec![0xffu8; 4096];
        r.read_at(&mut buf, 1 << 20).unwrap();
        assert!(buf.iter().all(|&b| b == 0));

        r.write_at(&[7u8; 4096], 0).unwrap();
        r.discard(0, 4 << 20).unwrap();
        assert!(r.chunk(0).is_none(), "whole-chunk discard frees the memory");
        r.read_at(&mut buf, 0).unwrap();
        assert!(buf.iter().all(|&b| b == 0));
    }

    #[test]
    fn zero_writes_do_not_allocate() {
        let r = ram(2 << 20);
        r.write_at(&[0u8; 8192], 0).unwrap();
        assert!(r.chunk(0).is_none());
    }

    #[test]
    fn last_chunk_may_be_short() {
        let size = (1 << 20) + 4096;
        let r = ram(size);
        r.write_at(&[1u8; 512], size - 512).unwrap();
        assert_eq!(r.chunk(1).as_ref().unwrap().len(), 4096);
        assert!(r.write_at(&[1u8; 512], size).is_err());
    }
}

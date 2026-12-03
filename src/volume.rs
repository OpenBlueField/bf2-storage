//! A volume: a named, opened backend, plus the checks the daemon applies to
//! every host request before a backend sees it. Backends can then trust that
//! what they are asked to do is aligned, in range and allowed.

use std::io;

use crate::backend::{self, Backend, Geometry, Params};

pub struct Volume {
    name: String,
    backend: Box<dyn Backend>,
    geo: Geometry,
    read_only: bool,
}

/// Why a request was refused or failed. The NVMe layer maps these to status codes.
#[derive(Debug)]
pub enum IoError {
    /// Past the end of the volume.
    OutOfRange,
    /// Length not a whole number of blocks.
    Misaligned,
    ReadOnly,
    Unsupported,
    Backend(io::Error),
}

impl Volume {
    pub fn open(name: &str, params: Params) -> Result<Volume, String> {
        let backend = backend::open(&params).map_err(|e| format!("volume `{name}`: {e}"))?;
        let geo = backend.geometry();
        let read_only = geo.read_only || params.flag("read_only")?;
        Ok(Volume { name: name.to_string(), backend, geo, read_only })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn geometry(&self) -> Geometry {
        self.geo
    }

    pub fn read_only(&self) -> bool {
        self.read_only
    }

    pub fn details(&self) -> Option<String> {
        self.backend.details()
    }

    pub fn supports_discard(&self) -> bool {
        !self.read_only && self.backend.supports_discard()
    }

    /// Byte offset of `lba`, after checking that `nblocks` from there fit.
    fn range(&self, lba: u64, nblocks: u64) -> Result<u64, IoError> {
        match lba.checked_add(nblocks) {
            Some(end) if end <= self.geo.blocks() => Ok(lba * self.geo.block_size as u64),
            _ => Err(IoError::OutOfRange),
        }
    }

    fn blocks_in(&self, len: usize) -> Result<u64, IoError> {
        let bs = self.geo.block_size as usize;
        if len % bs != 0 {
            return Err(IoError::Misaligned);
        }
        Ok((len / bs) as u64)
    }

    pub fn read(&self, lba: u64, buf: &mut [u8]) -> Result<(), IoError> {
        let off = self.range(lba, self.blocks_in(buf.len())?)?;
        self.backend.read_at(buf, off).map_err(IoError::Backend)
    }

    pub fn write(&self, lba: u64, buf: &[u8]) -> Result<(), IoError> {
        let off = self.range(lba, self.blocks_in(buf.len())?)?;
        if self.read_only {
            return Err(IoError::ReadOnly);
        }
        self.backend.write_at(buf, off).map_err(IoError::Backend)
    }

    pub fn flush(&self) -> Result<(), IoError> {
        self.backend.flush().map_err(IoError::Backend)
    }

    pub fn discard(&self, lba: u64, nblocks: u64) -> Result<(), IoError> {
        let off = self.range(lba, nblocks)?;
        if self.read_only {
            return Err(IoError::ReadOnly);
        }
        if !self.backend.supports_discard() {
            return Err(IoError::Unsupported);
        }
        self.backend.discard(off, nblocks * self.geo.block_size as u64).map_err(IoError::Backend)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ram(extra: &[(&str, &str)]) -> Volume {
        let mut m: std::collections::BTreeMap<String, String> =
            [("size".to_string(), "1M".to_string())].into_iter().collect();
        m.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        Volume::open("t", Params::new("ram", m).unwrap()).unwrap()
    }

    #[test]
    fn requests_are_checked_before_the_backend() {
        let v = ram(&[]);
        let blocks = v.geometry().blocks();
        assert_eq!(blocks, 2048);
        assert!(v.write(blocks - 1, &[1; 512]).is_ok());
        assert!(matches!(v.write(blocks - 1, &[1; 1024]), Err(IoError::OutOfRange)));
        assert!(matches!(v.read(u64::MAX, &mut [0; 512]), Err(IoError::OutOfRange)));
        assert!(matches!(v.read(0, &mut [0; 100]), Err(IoError::Misaligned)));
        assert!(v.discard(0, blocks).is_ok());
        assert!(matches!(v.discard(1, blocks), Err(IoError::OutOfRange)));
    }

    #[test]
    fn read_only_is_enforced_for_any_backend() {
        let v = ram(&[("read_only", "true")]);
        assert!(v.read_only() && !v.supports_discard());
        assert!(matches!(v.write(0, &[1; 512]), Err(IoError::ReadOnly)));
        assert!(matches!(v.discard(0, 1), Err(IoError::ReadOnly)));
        assert!(v.read(0, &mut [0; 512]).is_ok());
    }
}

//! Storage backends: where a volume's bytes actually live.
//!
//! A backend knows nothing about NVMe (or, later, virtio-blk). It answers three
//! questions -- how big am I, read these bytes, write these bytes -- and the
//! daemon does everything else: queues, DMA to and from the host, completions,
//! bounds and read-only checks (see `volume.rs`).
//!
//! # Adding a backend type
//!
//! 1. Write a type that implements [`Backend`].
//! 2. Describe how it is configured with a [`Kind`]: its name (the `type:` in
//!    the config file), its settings, and a function that opens it.
//! 3. Add the `Kind` to [`KINDS`].
//! 4. Run [`conformance::check`] against it in a unit test.
//!
//! Nothing else changes. The config file, `bf2-storage backends` and the
//! volume commands all work from [`KINDS`].
//!
//! # Contract
//!
//! - Calls are blocking. The daemon makes them from worker threads, so a slow
//!   backend (network, HTTP) delays only the requests waiting on it, never the
//!   controller as a whole.
//! - Calls may arrive concurrently from several threads, hence `Send + Sync`
//!   and `&self`. Two in-flight requests for overlapping ranges have no defined
//!   order -- the same rule NVMe gives the host -- but must not corrupt data
//!   outside those ranges.
//! - `offset` and the buffer length are always multiples of the block size and
//!   inside the volume: the daemon checks before calling.
//! - A completed `write_at` is visible to every later `read_at`. It does not
//!   have to be durable until `flush` returns.

use std::collections::BTreeMap;
use std::io;

use crate::units::parse_size;

mod file;
mod http_iso;
mod ram;

/// Every backend type the daemon knows. Add new ones here.
pub static KINDS: &[Kind] = &[ram::KIND, file::FILE_KIND, file::BLOCK_KIND, http_iso::KIND];

/// Settings every type accepts. The daemon acts on them itself; a backend may
/// read them too (`file` opens read-only when `read_only` is set).
pub static COMMON_PARAMS: &[ParamSpec] =
    &[optional("read_only", ParamType::Bool, "refuse writes from the host (true/false)")];

pub trait Backend: Send + Sync {
    /// Fixed for the life of the backend.
    fn geometry(&self) -> Geometry;

    /// Fill `buf` from byte `offset`.
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()>;

    /// Store `buf` at byte `offset`.
    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()>;

    /// Make every completed write durable.
    fn flush(&self) -> io::Result<()> {
        Ok(())
    }

    /// Whether [`Backend::discard`] does anything. Decides if the host is told
    /// the namespace supports TRIM.
    fn supports_discard(&self) -> bool {
        false
    }

    /// The host no longer needs these bytes (TRIM / NVMe Deallocate). Purely
    /// advisory: reads afterwards may return old data or zeros.
    fn discard(&self, _offset: u64, _len: u64) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    /// One line for `status` and `volume list` about the backend's own state
    /// (an ISO's label, how full a cache is), if it has any.
    fn details(&self) -> Option<String> {
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    /// Bytes; a multiple of `block_size`.
    pub size: u64,
    /// The logical block size the host sees: 512, 1024, 2048 or 4096.
    pub block_size: u32,
    /// The backend itself cannot write (opened read-only).
    pub read_only: bool,
}

impl Geometry {
    pub fn blocks(&self) -> u64 {
        self.size / self.block_size as u64
    }

    pub fn check(&self) -> Result<(), String> {
        if !matches!(self.block_size, 512 | 1024 | 2048 | 4096) {
            return Err(format!("block size {} is not 512, 1024, 2048 or 4096", self.block_size));
        }
        if self.size == 0 {
            return Err("size is zero".into());
        }
        if self.size % self.block_size as u64 != 0 {
            return Err(format!("size {} is not a multiple of the block size {}", self.size, self.block_size));
        }
        Ok(())
    }
}

/// A backend type: what the config file and the CLI need to know about it.
pub struct Kind {
    /// The `type:` value in the config file.
    pub name: &'static str,
    /// One line for `bf2-storage backends`.
    pub summary: &'static str,
    /// Settings specific to this type. [`COMMON_PARAMS`] come on top.
    pub params: &'static [ParamSpec],
    /// Open (and, where that makes sense, create) the storage. Only called with
    /// [`Params`] that passed validation against `params`.
    pub open: fn(&Params) -> Result<Box<dyn Backend>, String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParamType {
    Str,
    /// A byte size: `8G`, `4096`.
    Size,
    Uint,
    Bool,
}

pub struct ParamSpec {
    /// snake_case in the config file; `--kebab-case` on the command line.
    pub name: &'static str,
    pub ty: ParamType,
    pub required: bool,
    pub help: &'static str,
}

pub const fn required(name: &'static str, ty: ParamType, help: &'static str) -> ParamSpec {
    ParamSpec { name, ty, required: true, help }
}

pub const fn optional(name: &'static str, ty: ParamType, help: &'static str) -> ParamSpec {
    ParamSpec { name, ty, required: false, help }
}

pub fn find_kind(name: &str) -> Option<&'static Kind> {
    KINDS.iter().find(|k| k.name == name)
}

/// A volume's settings, checked against its type: every key is known, every
/// required key is there, every value parses as its type.
#[derive(Clone)]
pub struct Params {
    kind: &'static Kind,
    values: BTreeMap<String, String>,
}

impl PartialEq for Params {
    fn eq(&self, other: &Params) -> bool {
        self.kind.name == other.kind.name && self.values == other.values
    }
}

impl std::fmt::Debug for Params {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Params").field("kind", &self.kind.name).field("values", &self.values).finish()
    }
}

impl Params {
    pub fn new(kind: &str, values: BTreeMap<String, String>) -> Result<Params, String> {
        let kind = find_kind(kind).ok_or_else(|| {
            let names: Vec<_> = KINDS.iter().map(|k| k.name).collect();
            format!("unknown volume type `{kind}` (available: {})", names.join(", "))
        })?;
        for (key, value) in &values {
            let spec = kind.params.iter().chain(COMMON_PARAMS).find(|s| s.name == key).ok_or_else(|| {
                let names: Vec<_> = kind.params.iter().chain(COMMON_PARAMS).map(|s| s.name).collect();
                format!("type `{}` has no setting `{key}` (it has: {})", kind.name, names.join(", "))
            })?;
            check_value(spec, value).map_err(|e| format!("`{key}`: {e}"))?;
        }
        if let Some(missing) = kind.params.iter().find(|s| s.required && !values.contains_key(s.name)) {
            return Err(format!("type `{}` needs `{}` ({})", kind.name, missing.name, missing.help));
        }
        Ok(Params { kind, values })
    }

    pub fn kind(&self) -> &'static Kind {
        self.kind
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.values.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.values.get(name).map(String::as_str)
    }

    pub fn required_str(&self, name: &str) -> Result<&str, String> {
        self.get(name).ok_or_else(|| format!("`{name}` is required"))
    }

    pub fn size(&self, name: &str) -> Result<Option<u64>, String> {
        self.get(name).map(parse_size).transpose()
    }

    pub fn uint(&self, name: &str) -> Result<Option<u64>, String> {
        self.get(name).map(parse_uint).transpose()
    }

    pub fn flag(&self, name: &str) -> Result<bool, String> {
        Ok(self.get(name).map(parse_bool).transpose()?.unwrap_or(false))
    }

    /// The `block_size` setting, for types that let the user choose; 512 if unset.
    pub fn block_size(&self) -> Result<u32, String> {
        match self.uint("block_size")? {
            None => Ok(512),
            Some(n @ (512 | 1024 | 2048 | 4096)) => Ok(n as u32),
            Some(n) => Err(format!("block_size {n} is not 512, 1024, 2048 or 4096")),
        }
    }
}

fn check_value(spec: &ParamSpec, value: &str) -> Result<(), String> {
    match spec.ty {
        ParamType::Str if value.is_empty() => Err("is empty".into()),
        ParamType::Str => Ok(()),
        ParamType::Size => parse_size(value).map(drop),
        ParamType::Uint => parse_uint(value).map(drop),
        ParamType::Bool => parse_bool(value).map(drop),
    }
}

fn parse_uint(s: &str) -> Result<u64, String> {
    s.parse().map_err(|_| format!("`{s}` is not a whole number"))
}

fn parse_bool(s: &str) -> Result<bool, String> {
    match s {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(format!("`{s}` is not true or false")),
    }
}

/// Open the storage described by `params` and check what it reports.
pub fn open(params: &Params) -> Result<Box<dyn Backend>, String> {
    let backend = (params.kind.open)(params)?;
    backend.geometry().check()?;
    Ok(backend)
}

/// Shared tests every backend should pass. Call [`conformance::check`] from the
/// backend's own unit tests.
#[cfg(test)]
pub mod conformance {
    use super::Backend;

    fn pattern(seed: u64, len: usize) -> Vec<u8> {
        let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    }

    /// Needs a writable backend of at least 4 MiB.
    pub fn check(b: &dyn Backend) {
        let g = b.geometry();
        g.check().unwrap();
        assert!(!g.read_only);
        assert!(g.size >= 4 << 20, "conformance needs at least 4 MiB");
        let bs = g.block_size as usize;

        // First block, last block, and a span crossing a 1 MiB boundary.
        let cases = [(0u64, bs), (g.size - bs as u64, bs), ((1 << 20) - 3 * bs as u64, 8 * bs)];
        for (i, &(off, len)) in cases.iter().enumerate() {
            let data = pattern(i as u64 + 1, len);
            b.write_at(&data, off).unwrap();
            let mut back = vec![0u8; len];
            b.read_at(&mut back, off).unwrap();
            assert!(back == data, "readback mismatch at offset {off}");
        }

        // Overwriting part of a span leaves the rest alone.
        let base = (2u64 << 20) as usize;
        let old = pattern(10, 4 * bs);
        b.write_at(&old, base as u64).unwrap();
        let new = pattern(11, bs);
        b.write_at(&new, (base + bs) as u64).unwrap();
        let mut back = vec![0u8; 4 * bs];
        b.read_at(&mut back, base as u64).unwrap();
        assert!(back[..bs] == old[..bs] && back[bs..2 * bs] == new[..] && back[2 * bs..] == old[2 * bs..]);

        // Concurrent writers to distinct blocks.
        let base = 3u64 << 20;
        std::thread::scope(|s| {
            for t in 0..4u64 {
                s.spawn(move || {
                    for k in 0..16u64 {
                        let blk = k * 4 + t;
                        b.write_at(&pattern(100 + blk, bs), base + blk * bs as u64).unwrap();
                    }
                });
            }
        });
        for blk in 0..64u64 {
            let mut back = vec![0u8; bs];
            b.read_at(&mut back, base + blk * bs as u64).unwrap();
            assert!(back == pattern(100 + blk, bs), "concurrent write to block {blk} lost");
        }

        b.flush().unwrap();
        if b.supports_discard() {
            b.discard(base, 64 * bs as u64).unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(kv: &[(&str, &str)]) -> BTreeMap<String, String> {
        kv.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn params_are_validated_against_the_kind() {
        assert!(Params::new("ram", map(&[("size", "8M")])).is_ok());
        assert!(Params::new("ram", map(&[("size", "8M"), ("read_only", "true")])).is_ok());

        let e = Params::new("tape", map(&[])).unwrap_err();
        assert!(e.contains("unknown volume type") && e.contains("ram"), "{e}");
        let e = Params::new("ram", map(&[])).unwrap_err();
        assert!(e.contains("needs `size`"), "{e}");
        let e = Params::new("ram", map(&[("size", "8M"), ("colour", "red")])).unwrap_err();
        assert!(e.contains("no setting `colour`"), "{e}");
        let e = Params::new("ram", map(&[("size", "lots")])).unwrap_err();
        assert!(e.contains("not a size"), "{e}");
        let e = Params::new("ram", map(&[("size", "8M"), ("read_only", "yes")])).unwrap_err();
        assert!(e.contains("true or false"), "{e}");
    }

    #[test]
    fn kind_names_are_unique() {
        for (i, a) in KINDS.iter().enumerate() {
            assert!(KINDS[i + 1..].iter().all(|b| b.name != a.name), "duplicate kind {}", a.name);
        }
    }
}

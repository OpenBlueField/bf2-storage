//! `http-iso`: an ISO image on an HTTP server, served to the host read-only.
//!
//! The host sees a write-protected disk whose blocks are the ISO's bytes, the
//! same as a USB stick the image was `dd`'d to: Linux mounts it, and a UEFI
//! host boots it if the ISO is a hybrid image (most Linux installers are).
//!
//! Every host read becomes, at most, one HTTP Range request -- and usually
//! none, because what is fetched is cached:
//!
//! - The ISO is split into `chunk_size` pieces (default 1 MiB), the unit that
//!   is cached. A read that misses fetches whole chunks, and at least
//!   `readahead` bytes (default 1 MiB) from the missed one onward, in a single
//!   request. Two readers missing the same chunk wait for one fetch.
//! - `cache: ram` (the default) keeps up to `cache_size` bytes and drops the
//!   least recently used chunks. `cache: /some/dir` keeps a sparse copy of the
//!   ISO there that survives restarts; once it is complete, the volume opens
//!   and serves even with the server gone.
//!
//! The file must not change under a running volume: its ETag (or
//! Last-Modified) is recorded at open and sent with every request as
//! `If-Range`, so a replaced ISO fails reads instead of mixing two releases.
//!
//! Plain HTTP only, HTTP/1.1 with keep-alive; no TLS, no authentication.

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use super::{optional, required, Backend, Geometry, Kind, ParamType, Params};
use crate::units::format_size;

pub const KIND: Kind = Kind {
    name: "http-iso",
    summary: "an ISO image on an HTTP server, read-only, fetched in cached chunks",
    params: &[
        required("url", ParamType::Str, "http://server/path/image.iso (plain HTTP; https is not supported)"),
        optional("chunk_size", ParamType::Size, "the piece that is fetched and cached: 64K to 64M, default 1M"),
        optional("readahead", ParamType::Size, "fetch at least this much per request, default 1M (up to 64M)"),
        optional("cache", ParamType::Str, "`ram` (default) or a directory that keeps the cache across restarts"),
        optional("cache_size", ParamType::Size, "limit of the RAM cache, default 512M"),
    ],
    open,
};

const MIN_CHUNK: u64 = 64 << 10;
const MAX_FETCH: u64 = 64 << 20;
const DEFAULT_CHUNK: u64 = 1 << 20;
const DEFAULT_READAHEAD: u64 = 1 << 20;
const DEFAULT_RAM_CACHE: u64 = 512 << 20;

/// Where the ISO volume descriptors start (sector 16 of 2048 bytes).
const VD_OFFSET: usize = 32768;

/// A fetch gives up after this long, so the host (30 s per command) sees a
/// read error rather than a timeout and a controller reset.
const FETCH_DEADLINE: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 20 });
const CONNECT_TIMEOUT: Duration = Duration::from_secs(4);
const IO_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_IDLE_CONNECTIONS: usize = 4;
const MAX_REDIRECTS: usize = 5;

fn open(p: &Params) -> Result<Box<dyn Backend>, String> {
    let url = Url::parse(p.required_str("url")?)?;
    let chunk = p.size("chunk_size")?.unwrap_or(DEFAULT_CHUNK);
    if !(MIN_CHUNK..=MAX_FETCH).contains(&chunk) || chunk % 512 != 0 {
        return Err(format!("chunk_size {} must be 64K to 64M, a multiple of 512", format_size(chunk)));
    }
    let readahead = p.size("readahead")?.unwrap_or(DEFAULT_READAHEAD);
    if readahead > MAX_FETCH {
        return Err(format!("readahead {} is more than 64M", format_size(readahead)));
    }
    // Chunks per request on a miss: at least one.
    let span = readahead.div_ceil(chunk).max(1);
    let cache = match p.get("cache").unwrap_or("ram") {
        "ram" => {
            let limit = p.size("cache_size")?.unwrap_or(DEFAULT_RAM_CACHE);
            if limit < 2 * span * chunk {
                return Err(format!(
                    "cache_size {} is too small: it must hold at least two fetches ({} each)",
                    format_size(limit),
                    format_size(span * chunk)
                ));
            }
            CacheKind::Ram { limit }
        }
        dir if dir.starts_with('/') => {
            if p.get("cache_size").is_some() {
                return Err("cache_size limits the RAM cache; a directory cache holds at most the whole ISO".into());
            }
            CacheKind::Dir(PathBuf::from(dir))
        }
        other => return Err(format!("cache `{other}` is neither `ram` nor an absolute directory path")),
    };
    HttpIso::open(url, chunk, span, cache).map(|b| Box::new(b) as Box<dyn Backend>)
}

enum CacheKind {
    Ram { limit: u64 },
    Dir(PathBuf),
}

pub struct HttpIso {
    http: Client,
    size: u64,
    chunk: u64,
    chunks: u64,
    span: u64,
    cache: Cache,
    state: Mutex<State>,
    fetched: Condvar,
    label: String,
    boot: &'static str,
    requests: AtomicU64,
    bytes: AtomicU64,
}

enum Cache {
    Ram { limit: u64 },
    Dir { data: File, map: File, path: PathBuf },
}

#[derive(Default)]
struct State {
    /// Chunks some thread is fetching right now.
    in_flight: HashSet<u64>,
    /// RAM cache: chunk -> (bytes, last use).
    ram: HashMap<u64, (Arc<Vec<u8>>, u64)>,
    ram_bytes: u64,
    tick: u64,
    /// Directory cache: which chunks the data file holds.
    present: Vec<bool>,
}

enum Lookup {
    Ram(Arc<Vec<u8>>),
    Disk,
    Busy,
    Missing,
}

impl HttpIso {
    fn open(url: Url, chunk: u64, span: u64, kind: CacheKind) -> Result<HttpIso, String> {
        // Chunk 0 holds the boot records and the volume descriptors: fetching
        // it answers every question at once -- does the server do ranges, how
        // big is the file, which version is it, is it an ISO.
        let configured = url.text.clone();
        let first = Client::probe(url.clone(), chunk);
        let (http, size, head) = match (first, &kind) {
            (Ok(x), _) => x,
            // A complete directory cache serves without the server.
            (Err(e), CacheKind::Dir(dir)) if e.offline => match offline(&url, chunk, dir) {
                Some(x) => x,
                None => return Err(e.msg),
            },
            (Err(e), _) => return Err(e.msg),
        };
        let (label, boot) = inspect(&head)?;
        let chunks = size.div_ceil(chunk);

        let mut state = State::default();
        let cache = match kind {
            CacheKind::Ram { limit } => Cache::Ram { limit },
            CacheKind::Dir(dir) => {
                let (data, map, path, present) = open_dir_cache(&dir, &configured, &http, size, chunk, chunks)?;
                state.present = present;
                Cache::Dir { data, map, path }
            }
        };
        let iso = HttpIso {
            http,
            size,
            chunk,
            chunks,
            span,
            cache,
            state: Mutex::new(state),
            fetched: Condvar::new(),
            label,
            boot,
            requests: AtomicU64::new(1),
            bytes: AtomicU64::new(head.len() as u64),
        };
        iso.store(0, &head).map_err(|e| format!("cache: {e}"))?;
        Ok(iso)
    }

    fn chunk_len(&self, idx: u64) -> u64 {
        self.chunk.min(self.size - idx * self.chunk)
    }

    fn lookup(&self, st: &mut State, idx: u64) -> Lookup {
        if st.in_flight.contains(&idx) {
            return Lookup::Busy;
        }
        match &self.cache {
            Cache::Ram { .. } => {
                st.tick += 1;
                let tick = st.tick;
                match st.ram.get_mut(&idx) {
                    Some((data, used)) => {
                        *used = tick;
                        Lookup::Ram(data.clone())
                    }
                    None => Lookup::Missing,
                }
            }
            Cache::Dir { .. } if st.present[idx as usize] => Lookup::Disk,
            Cache::Dir { .. } => Lookup::Missing,
        }
    }

    /// Copy `dst.len()` bytes from chunk `idx`, starting `within` bytes into
    /// it. A miss fetches up to `want_last` (the request's last chunk) or the
    /// readahead, whichever reaches further.
    fn read_chunk(&self, idx: u64, within: u64, dst: &mut [u8], want_last: u64) -> io::Result<()> {
        let mut st = self.state.lock().unwrap();
        loop {
            match self.lookup(&mut st, idx) {
                Lookup::Ram(data) => {
                    drop(st);
                    dst.copy_from_slice(&data[within as usize..within as usize + dst.len()]);
                    return Ok(());
                }
                Lookup::Disk => {
                    drop(st);
                    let Cache::Dir { data, .. } = &self.cache else { unreachable!() };
                    return data.read_exact_at(dst, idx * self.chunk + within);
                }
                Lookup::Busy => st = self.fetched.wait(st).unwrap(),
                Lookup::Missing => break,
            }
        }

        // Claim a run of missing chunks no one else is fetching.
        let last = want_last.max(idx + self.span - 1).min(self.chunks - 1);
        let mut end = idx;
        while end < last && matches!(self.lookup(&mut st, end + 1), Lookup::Missing) {
            end += 1;
        }
        for c in idx..=end {
            st.in_flight.insert(c);
        }
        drop(st);

        let from = idx * self.chunk;
        let to = (end + 1) * self.chunk;
        let to = to.min(self.size);
        let result = self.http.fetch(from, to - from);
        if let Ok(data) = &result {
            self.requests.fetch_add(1, Relaxed);
            self.bytes.fetch_add(data.len() as u64, Relaxed);
            for c in idx..=end {
                let at = ((c - idx) * self.chunk) as usize;
                // The bytes are here either way; a full cache disk costs only
                // a refetch later.
                if let Err(e) = self.store(c, &data[at..at + self.chunk_len(c) as usize]) {
                    eprintln!("http-iso: {}: caching chunk {c}: {e}", self.http.url.text);
                    break;
                }
            }
        }

        let mut st = self.state.lock().unwrap();
        for c in idx..=end {
            st.in_flight.remove(&c);
        }
        drop(st);
        self.fetched.notify_all();

        let data = result.map_err(io::Error::other)?;
        dst.copy_from_slice(&data[within as usize..within as usize + dst.len()]);
        Ok(())
    }

    /// Keep a fetched chunk.
    fn store(&self, idx: u64, bytes: &[u8]) -> io::Result<()> {
        match &self.cache {
            Cache::Ram { limit } => {
                let mut st = self.state.lock().unwrap();
                if st.ram.contains_key(&idx) {
                    return Ok(());
                }
                while st.ram_bytes + bytes.len() as u64 > *limit {
                    // Least recently used first; a scan is fine at a few
                    // thousand chunks, and runs only once the cache is full.
                    let Some((&old, _)) = st.ram.iter().min_by_key(|(_, (_, used))| *used) else { break };
                    let (data, _) = st.ram.remove(&old).unwrap();
                    st.ram_bytes -= data.len() as u64;
                }
                st.tick += 1;
                let tick = st.tick;
                st.ram_bytes += bytes.len() as u64;
                st.ram.insert(idx, (Arc::new(bytes.to_vec()), tick));
                Ok(())
            }
            Cache::Dir { data, map, .. } => {
                if self.state.lock().unwrap().present[idx as usize] {
                    return Ok(());
                }
                // Data first, durably; only then the map entry that vouches
                // for it. A crash in between costs a refetch, never garbage.
                data.write_all_at(bytes, idx * self.chunk)?;
                data.sync_data()?;
                map.write_all_at(&[1], idx)?;
                self.state.lock().unwrap().present[idx as usize] = true;
                Ok(())
            }
        }
    }

    fn cache_line(&self) -> String {
        let st = self.state.lock().unwrap();
        match &self.cache {
            Cache::Ram { limit } => format!("cache ram {} of {}", format_size(st.ram_bytes), format_size(*limit)),
            Cache::Dir { path, .. } => {
                let have = st.present.iter().enumerate().filter(|(_, p)| **p).map(|(i, _)| self.chunk_len(i as u64)).sum::<u64>();
                format!(
                    "cache {} holds {} of {} ({}%)",
                    path.display(),
                    format_size(have),
                    format_size(self.size),
                    have * 100 / self.size
                )
            }
        }
    }
}

impl Backend for HttpIso {
    fn geometry(&self) -> Geometry {
        Geometry { size: self.size, block_size: 512, read_only: true }
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        let end = offset + buf.len() as u64;
        if end == offset {
            return Ok(());
        }
        let want_last = (end - 1) / self.chunk;
        let mut pos = offset;
        while pos < end {
            let idx = pos / self.chunk;
            let within = pos - idx * self.chunk;
            let n = (end - pos).min(self.chunk_len(idx) - within);
            let at = (pos - offset) as usize;
            self.read_chunk(idx, within, &mut buf[at..at + n as usize], want_last)?;
            pos += n;
        }
        Ok(())
    }

    fn write_at(&self, _buf: &[u8], _offset: u64) -> io::Result<()> {
        Err(io::Error::new(io::ErrorKind::PermissionDenied, "an ISO volume is read-only"))
    }

    fn details(&self) -> Option<String> {
        let mut s = format!("label \"{}\", {}; {}", self.label, self.boot, self.cache_line());
        s += &format!(
            "; {} requests, {} fetched from {}",
            self.requests.load(Relaxed),
            format_size(self.bytes.load(Relaxed)),
            self.http.url.host
        );
        if self.http.validator.is_none() {
            s += "; the server sends no ETag or Last-Modified, so a changed file goes unnoticed";
        }
        Some(s)
    }
}

/// The volume label, and whether a UEFI host can boot the ISO as a disk.
fn inspect(head: &[u8]) -> Result<(String, &'static str), String> {
    let vd = &head[VD_OFFSET..VD_OFFSET + 2048];
    let label = match &vd[1..6] {
        // Primary volume descriptor: the label is at 40, 32 characters.
        b"CD001" if vd[0] == 1 => {
            String::from_utf8_lossy(&vd[40..72]).trim_end_matches([' ', '\0']).replace('"', "'")
        }
        b"CD001" => String::new(),
        b"BEA01" => "(UDF)".into(),
        _ => {
            return Err("this is not an ISO image (no ISO 9660 or UDF volume descriptor at 32 KiB) -- check the url".into())
        }
    };
    let mbr = head[510] == 0x55 && head[511] == 0xaa;
    let gpt = &head[512..520] == b"EFI PART";
    let boot = match (mbr, gpt) {
        (_, true) => "hybrid with GPT: UEFI-bootable as a disk",
        (true, false) => "hybrid with MBR: bootable as a disk",
        _ => "not hybrid: readable, but not bootable as a disk",
    };
    Ok((label, boot))
}

// --- directory cache --------------------------------------------------------

/// Files in `dir` named after the URL: `<name>.<hash>.iso`, `.chunks` (one
/// byte per chunk, 1 = present) and `.meta` (which ISO the cache is of).
fn cache_paths(dir: &Path, url: &str) -> (PathBuf, PathBuf, PathBuf) {
    let name: String = url
        .rsplit('/')
        .next()
        .unwrap_or("")
        .trim_end_matches(".iso")
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || "-_.".contains(c) { c } else { '_' })
        .take(64)
        .collect();
    let base = format!("{}.{:016x}", if name.is_empty() { "iso" } else { &name }, fnv1a(url.as_bytes()));
    (dir.join(format!("{base}.iso")), dir.join(format!("{base}.chunks")), dir.join(format!("{base}.meta")))
}

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| (h ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3))
}

fn meta_text(url: &str, size: u64, validator: Option<&str>, chunk: u64) -> String {
    format!(
        "bf2-storage http-iso cache v1\nurl {url}\nsize {size}\nvalidator {}\nchunk_size {chunk}\n",
        validator.unwrap_or("-")
    )
}

type DirCache = (File, File, PathBuf, Vec<bool>);

/// Keyed by the url as configured, not where it redirected to: that is what a
/// restart with the server gone still knows.
fn open_dir_cache(dir: &Path, url: &str, http: &Client, size: u64, chunk: u64, chunks: u64) -> Result<DirCache, String> {
    let e = |p: &Path, e: io::Error| format!("cache {}: {e}", p.display());
    std::fs::create_dir_all(dir).map_err(|x| e(dir, x))?;
    let (data_path, map_path, meta_path) = cache_paths(dir, url);
    let data = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&data_path).map_err(|x| e(&data_path, x))?;
    // SAFETY: plain syscall on an fd we own.
    if unsafe { libc::flock(data.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(format!("cache {}: in use by another volume or process", data_path.display()));
    }
    let map = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&map_path).map_err(|x| e(&map_path, x))?;

    let want = meta_text(url, size, http.validator.as_deref(), chunk);
    let same = std::fs::read_to_string(&meta_path).is_ok_and(|m| m == want);
    let mut present = vec![false; chunks as usize];
    if same {
        let mut bytes = Vec::new();
        (&map).read_to_end(&mut bytes).map_err(|x| e(&map_path, x))?;
        for (p, b) in present.iter_mut().zip(bytes) {
            *p = b == 1;
        }
    } else {
        // A different file (or none yet): start over. The meta file goes last,
        // so an interrupted reset is still recognised as not matching.
        let _ = std::fs::remove_file(&meta_path);
        data.set_len(0).and_then(|_| data.set_len(size)).map_err(|x| e(&data_path, x))?;
        map.set_len(0).and_then(|_| map.set_len(chunks)).map_err(|x| e(&map_path, x))?;
        std::fs::write(&meta_path, want).map_err(|x| e(&meta_path, x))?;
    }
    Ok((data, map, data_path, present))
}

/// The server is unreachable: if the directory cache holds the whole ISO, open
/// from it and serve without the server.
fn offline(url: &Url, chunk: u64, dir: &Path) -> Option<(Client, u64, Vec<u8>)> {
    let (data_path, map_path, meta_path) = cache_paths(dir, &url.text);
    let meta = std::fs::read_to_string(meta_path).ok()?;
    let field = |k: &str| meta.lines().find_map(|l| l.strip_prefix(k)?.strip_prefix(' ')).map(str::to_string);
    let size: u64 = field("size")?.parse().ok()?;
    let validator = field("validator").filter(|v| v != "-");
    if meta != meta_text(&url.text, size, validator.as_deref(), chunk) {
        return None;
    }
    let map = std::fs::read(map_path).ok()?;
    if map.len() as u64 != size.div_ceil(chunk) || map.iter().any(|&b| b != 1) {
        return None;
    }
    let mut head = vec![0u8; chunk.min(size) as usize];
    File::open(&data_path).ok()?.read_exact_at(&mut head, 0).ok()?;
    eprintln!("http-iso: {} unreachable; serving the complete copy in {}", url.text, data_path.display());
    Some((Client::new(url.clone(), validator), size, head))
}

// --- HTTP -------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
struct Url {
    /// As given (or as redirected to).
    text: String,
    host: String,
    port: u16,
    /// Path and query: what goes in the request line.
    target: String,
}

impl Url {
    fn parse(s: &str) -> Result<Url, String> {
        let bad = |why: &str| format!("url `{s}`: {why}");
        if s.starts_with("https://") {
            return Err(bad("https is not supported; use an http:// url"));
        }
        let rest = s.strip_prefix("http://").ok_or_else(|| bad("must start with http://"))?;
        let (authority, target) = match rest.find(['/', '?']) {
            Some(i) if rest.as_bytes()[i] == b'/' => (&rest[..i], rest[i..].to_string()),
            Some(i) => (&rest[..i], format!("/{}", &rest[i..])),
            None => (rest, "/".to_string()),
        };
        let target = target.split('#').next().unwrap_or("/").to_string();
        if authority.contains('@') {
            return Err(bad("user names and passwords in the url are not supported"));
        }
        if target.bytes().any(|b| b <= b' ' || b == 0x7f) {
            return Err(bad("contains spaces or control characters; percent-encode them"));
        }
        let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
            let (h, after) = v6.split_once(']').ok_or_else(|| bad("unclosed [ in the host"))?;
            (h.to_string(), after.strip_prefix(':'))
        } else {
            match authority.rsplit_once(':') {
                Some((h, p)) => (h.to_string(), Some(p)),
                None => (authority.to_string(), None),
            }
        };
        if host.is_empty() {
            return Err(bad("has no host"));
        }
        let port = match port {
            None => 80,
            Some(p) => p.parse().ok().filter(|&p| p > 0).ok_or_else(|| bad("the port is not a number from 1 to 65535"))?,
        };
        Ok(Url { text: s.to_string(), host, port, target })
    }

    fn host_header(&self) -> String {
        let host = if self.host.contains(':') { format!("[{}]", self.host) } else { self.host.clone() };
        if self.port == 80 {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }

    /// A Location header, absolute or relative to this URL.
    fn join(&self, location: &str) -> Result<Url, String> {
        if location.contains("://") {
            return Url::parse(location);
        }
        let target = if location.starts_with('/') {
            location.to_string()
        } else {
            let dir = &self.target[..self.target.split('?').next().unwrap_or("/").rfind('/').unwrap_or(0) + 1];
            format!("{dir}{location}")
        };
        Url::parse(&format!("http://{}{target}", self.host_header()))
    }
}

/// Why a request failed, and whether the server simply was not there (which a
/// complete directory cache can stand in for).
#[derive(Debug)]
struct ProbeError {
    msg: String,
    offline: bool,
}

struct Client {
    url: Url,
    validator: Option<String>,
    idle: Mutex<Vec<BufReader<TcpStream>>>,
}

struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Response {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

impl Client {
    fn new(url: Url, validator: Option<String>) -> Client {
        Client { url, validator, idle: Mutex::new(Vec::new()) }
    }

    /// Fetch the first chunk, following redirects: the server, the size and
    /// the version of the file, and the bytes that say whether it is an ISO.
    fn probe(mut url: Url, chunk: u64) -> Result<(Client, u64, Vec<u8>), ProbeError> {
        let fatal = |msg: String| ProbeError { msg, offline: false };
        for _ in 0..=MAX_REDIRECTS {
            let client = Client::new(url.clone(), None);
            let r = match client.attempt_until(0, chunk, None, Instant::now() + FETCH_DEADLINE) {
                Ok(r) => r,
                Err(msg) => return Err(ProbeError { msg: format!("{}: {msg}", url.text), offline: true }),
            };
            match r.status {
                301 | 302 | 303 | 307 | 308 => {
                    let to = r.header("location").ok_or_else(|| fatal(format!("{}: redirect without a Location", url.text)))?;
                    url = url.join(to).map_err(|e| fatal(format!("{} redirects: {e}", url.text)))?;
                    continue;
                }
                206 => {}
                200 => {
                    return Err(fatal(format!(
                        "{}: the server ignores Range requests, which http-iso needs (it would send the whole file for every read)",
                        url.text
                    )))
                }
                s => return Err(fatal(format!("{}: HTTP {s}", url.text))),
            }
            let total = content_range(&r, 0, r.body.len() as u64)
                .map_err(|e| fatal(format!("{}: {e}", url.text)))?
                .ok_or_else(|| fatal(format!("{}: the server does not say how big the file is", url.text)))?;
            if total % 2048 != 0 || total < (VD_OFFSET + 2048) as u64 {
                return Err(fatal(format!(
                    "{}: {total} bytes is not the size of an ISO image (a multiple of 2048, at least 34 KiB)",
                    url.text
                )));
            }
            if r.body.len() as u64 != chunk.min(total) {
                return Err(fatal(format!("{}: the server answered a different range than asked for", url.text)));
            }
            // A strong ETag, else Last-Modified: what If-Range compares.
            let validator = r
                .header("etag")
                .filter(|e| !e.starts_with("W/"))
                .or_else(|| r.header("last-modified"))
                .map(str::to_string);
            let client = Client { url, validator, idle: client.idle };
            return Ok((client, total, r.body));
        }
        Err(fatal(format!("{}: more than {MAX_REDIRECTS} redirects", url.text)))
    }

    /// `len` bytes from `offset`, retrying transient failures until the deadline.
    fn fetch(&self, offset: u64, len: u64) -> Result<Vec<u8>, String> {
        let r = self.attempt_until(offset, len, self.validator.as_deref(), Instant::now() + FETCH_DEADLINE)?;
        match r.status {
            206 => {}
            // If-Range did not match: the server sends the whole (new) file.
            200 => return Err(format!("{} changed on the server since the volume was opened", self.url.text)),
            s => return Err(format!("{}: HTTP {s} for bytes {offset}+{len}", self.url.text)),
        }
        content_range(&r, offset, len)?;
        if r.body.len() as u64 != len {
            return Err(format!("{}: asked for {len} bytes, got {}", self.url.text, r.body.len()));
        }
        Ok(r.body)
    }

    fn attempt_until(&self, offset: u64, len: u64, validator: Option<&str>, deadline: Instant) -> Result<Response, String> {
        let mut wait = Duration::from_millis(250);
        loop {
            // Connection trouble and 5xx answers are worth another try.
            match self.attempt(offset, len, validator) {
                Ok(r) => return Ok(r),
                Err(e) if Instant::now() + wait >= deadline => return Err(e),
                Err(_) => {
                    std::thread::sleep(wait);
                    wait = (wait * 2).min(Duration::from_secs(4));
                }
            }
        }
    }

    fn attempt(&self, offset: u64, len: u64, validator: Option<&str>) -> Result<Response, String> {
        let mut req = format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: bf2-storage/{} (http-iso)\r\nRange: bytes={}-{}\r\n",
            self.url.target,
            self.url.host_header(),
            env!("CARGO_PKG_VERSION"),
            offset,
            offset + len - 1
        );
        if let Some(v) = validator {
            req += &format!("If-Range: {v}\r\n");
        }
        req += "\r\n";

        // An idle keep-alive connection may have been closed by the server
        // meanwhile; that is no failure, just a reason for a new one.
        let reused = self.idle.lock().unwrap().pop();
        if let Some(mut conn) = reused {
            if let Ok(r) = self.exchange(&mut conn, &req, len) {
                return self.finish(conn, r);
            }
        }
        let mut conn = self.connect()?;
        let r = self.exchange(&mut conn, &req, len)?;
        self.finish(conn, r)
    }

    fn finish(&self, conn: BufReader<TcpStream>, r: (Response, bool)) -> Result<Response, String> {
        let (r, reusable) = r;
        if reusable {
            let mut idle = self.idle.lock().unwrap();
            if idle.len() < MAX_IDLE_CONNECTIONS {
                idle.push(conn);
            }
        }
        if r.status >= 500 {
            return Err(format!("{}: HTTP {}", self.url.text, r.status));
        }
        Ok(r)
    }

    fn connect(&self) -> Result<BufReader<TcpStream>, String> {
        let addrs = (self.url.host.as_str(), self.url.port)
            .to_socket_addrs()
            .map_err(|e| format!("cannot resolve {}: {e}", self.url.host))?;
        let mut last = format!("{} has no address", self.url.host);
        for a in addrs {
            match TcpStream::connect_timeout(&a, CONNECT_TIMEOUT) {
                Ok(s) => {
                    let _ = s.set_nodelay(true);
                    s.set_read_timeout(Some(IO_TIMEOUT)).and_then(|_| s.set_write_timeout(Some(IO_TIMEOUT))).map_err(|e| e.to_string())?;
                    return Ok(BufReader::with_capacity(256 << 10, s));
                }
                Err(e) => last = format!("cannot connect to {a}: {e}"),
            }
        }
        Err(last)
    }

    /// Send one request, read its response. Also says whether the connection
    /// can carry another request.
    fn exchange(&self, conn: &mut BufReader<TcpStream>, req: &str, len: u64) -> Result<(Response, bool), String> {
        let io = |e: io::Error| format!("{}: {e}", self.url.host_header());
        conn.get_mut().write_all(req.as_bytes()).map_err(io)?;

        let mut line = String::new();
        let mut total = 0;
        let mut read_line = |conn: &mut BufReader<TcpStream>, line: &mut String| -> Result<(), String> {
            line.clear();
            let n = conn.by_ref().take(8192).read_line(line).map_err(io)?;
            total += n;
            if n == 0 {
                return Err(format!("{}: connection closed", self.url.host_header()));
            }
            if total > 64 << 10 || !line.ends_with('\n') {
                return Err(format!("{}: malformed response header", self.url.host_header()));
            }
            Ok(())
        };
        read_line(conn, &mut line)?;
        let status: u16 = line
            .strip_prefix("HTTP/1.")
            .and_then(|l| l.get(2..5))
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| format!("{}: not an HTTP response: {:?}", self.url.host_header(), line.trim_end()))?;
        let http10 = line.starts_with("HTTP/1.0");
        let mut headers = Vec::new();
        loop {
            read_line(conn, &mut line)?;
            let l = line.trim_end();
            if l.is_empty() {
                break;
            }
            if let Some((k, v)) = l.split_once(':') {
                headers.push((k.trim().to_string(), v.trim().to_string()));
            }
        }
        let mut r = Response { status, headers, body: Vec::new() };
        let close = r.header("connection").is_some_and(|c| c.eq_ignore_ascii_case("close")) || http10;
        let length: Option<u64> = r.header("content-length").and_then(|l| l.parse().ok());
        let chunked = r.header("transfer-encoding").is_some_and(|t| t.to_ascii_lowercase().contains("chunked"));

        // Only a range answer's body is wanted. Anything else (a redirect, an
        // error page, a whole-file 200) is not read: the connection is dropped.
        if status != 206 {
            let small = length.is_some_and(|l| l <= 64 << 10) && !chunked;
            if small {
                let mut sink = vec![0; length.unwrap() as usize];
                conn.read_exact(&mut sink).map_err(io)?;
            }
            return Ok((r, small && !close));
        }
        let length = match (length, chunked) {
            (Some(l), false) => l,
            _ => return Err(format!("{}: a range response without Content-Length", self.url.host_header())),
        };
        if length > len {
            return Err(format!("{}: asked for {len} bytes, the server sends {length}", self.url.host_header()));
        }
        r.body = vec![0; length as usize];
        conn.read_exact(&mut r.body).map_err(io)?;
        Ok((r, !close))
    }
}

/// Check `Content-Range: bytes a-b/total` against what was asked; the total,
/// if the server gives one.
fn content_range(r: &Response, offset: u64, len: u64) -> Result<Option<u64>, String> {
    let cr = r.header("content-range").ok_or("a range response without Content-Range")?;
    let bad = || format!("unexpected Content-Range `{cr}`");
    let spec = cr.strip_prefix("bytes ").ok_or_else(bad)?;
    let (range, total) = spec.split_once('/').ok_or_else(bad)?;
    let (a, b) = range.split_once('-').ok_or_else(bad)?;
    let (a, b): (u64, u64) = (a.parse().map_err(|_| bad())?, b.parse().map_err(|_| bad())?);
    if a != offset || b < a || b + 1 - a != len {
        return Err(bad());
    }
    Ok(if total == "*" { None } else { Some(total.parse().map_err(|_| bad())?) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    /// A small HTTP/1.1 server with keep-alive, Range and If-Range.
    struct Server {
        port: u16,
        data: Arc<Mutex<Vec<u8>>>,
        etag: Arc<Mutex<String>>,
        requests: Arc<AtomicUsize>,
        ranges: Arc<AtomicBool>,
        up: Arc<AtomicBool>,
    }

    impl Server {
        fn start(data: Vec<u8>) -> Server {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let s = Server {
                port: listener.local_addr().unwrap().port(),
                data: Arc::new(Mutex::new(data)),
                etag: Arc::new(Mutex::new("\"v1\"".into())),
                requests: Arc::new(AtomicUsize::new(0)),
                ranges: Arc::new(AtomicBool::new(true)),
                up: Arc::new(AtomicBool::new(true)),
            };
            let (data, etag, requests, ranges, up) =
                (s.data.clone(), s.etag.clone(), s.requests.clone(), s.ranges.clone(), s.up.clone());
            std::thread::spawn(move || {
                for conn in listener.incoming() {
                    let Ok(conn) = conn else { continue };
                    if !up.load(Relaxed) {
                        continue; // dropped: "connection closed"
                    }
                    let (data, etag, requests, ranges) = (data.clone(), etag.clone(), requests.clone(), ranges.clone());
                    std::thread::spawn(move || serve(conn, data, etag, requests, ranges));
                }
            });
            s
        }

        fn url(&self, path: &str) -> String {
            format!("http://127.0.0.1:{}{path}", self.port)
        }

        fn requests(&self) -> usize {
            self.requests.load(Relaxed)
        }
    }

    fn serve(
        conn: TcpStream,
        data: Arc<Mutex<Vec<u8>>>,
        etag: Arc<Mutex<String>>,
        requests: Arc<AtomicUsize>,
        ranges: Arc<AtomicBool>,
    ) {
        let mut r = BufReader::new(conn.try_clone().unwrap());
        let mut w = conn;
        loop {
            let mut line = String::new();
            if r.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            let path = line.split(' ').nth(1).unwrap_or("").to_string();
            let mut range = None;
            let mut if_range = None;
            loop {
                let mut h = String::new();
                r.read_line(&mut h).unwrap();
                let h = h.trim_end();
                if h.is_empty() {
                    break;
                }
                let (k, v) = h.split_once(": ").unwrap();
                match k.to_ascii_lowercase().as_str() {
                    "range" => range = Some(v.trim_start_matches("bytes=").to_string()),
                    "if-range" => if_range = Some(v.to_string()),
                    _ => {}
                }
            }
            requests.fetch_add(1, Relaxed);
            let data = data.lock().unwrap().clone();
            let etag = etag.lock().unwrap().clone();
            let head = |status: &str, extra: String, len: usize| {
                format!("HTTP/1.1 {status}\r\nContent-Length: {len}\r\nETag: {etag}\r\n{extra}\r\n")
            };
            let out: Vec<u8> = if path == "/moved" {
                head("302 Found", "Location: /dir/x.iso\r\n".into(), 0).into_bytes()
            } else if path == "/missing" {
                head("404 Not Found", String::new(), 3).into_bytes().into_iter().chain(*b"no\n").collect()
            } else {
                let honour = ranges.load(Relaxed) && if_range.as_ref().is_none_or(|v| *v == etag);
                match range.filter(|_| honour) {
                    Some(spec) => {
                        let (a, b) = spec.split_once('-').unwrap();
                        let (a, b): (usize, usize) = (a.parse().unwrap(), b.parse().unwrap());
                        let b = b.min(data.len() - 1);
                        let mut o =
                            head("206 Partial Content", format!("Content-Range: bytes {a}-{b}/{}\r\n", data.len()), b + 1 - a)
                                .into_bytes();
                        o.extend_from_slice(&data[a..=b]);
                        o
                    }
                    None => {
                        let mut o = head("200 OK", String::new(), data.len()).into_bytes();
                        o.extend_from_slice(&data);
                        o
                    }
                }
            };
            if w.write_all(&out).is_err() {
                return;
            }
        }
    }

    /// An "ISO": pattern bytes, an MBR signature, a GPT header and a primary
    /// volume descriptor -- and a size that is not a whole number of chunks.
    fn iso(size: usize) -> Vec<u8> {
        let mut x = 0x1234_5678_9abc_def1u64;
        let mut d: Vec<u8> = (0..size)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect();
        d[510] = 0x55;
        d[511] = 0xaa;
        d[512..520].copy_from_slice(b"EFI PART");
        d[VD_OFFSET] = 1;
        d[VD_OFFSET + 1..VD_OFFSET + 6].copy_from_slice(b"CD001");
        let label = format!("{:<32}", "TEST_ISO 1.0");
        d[VD_OFFSET + 40..VD_OFFSET + 72].copy_from_slice(label.as_bytes());
        d
    }

    const SIZE: usize = 3 * (1 << 20) + 5 * 2048;

    fn open(url: &str, extra: &[(&str, &str)]) -> Result<Box<dyn Backend>, String> {
        let mut kv: std::collections::BTreeMap<String, String> =
            extra.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        kv.insert("url".into(), url.into());
        super::super::open(&Params::new("http-iso", kv)?)
    }

    fn read(b: &dyn Backend, offset: u64, len: usize) -> Vec<u8> {
        let mut buf = vec![0; len];
        b.read_at(&mut buf, offset).unwrap();
        buf
    }

    fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("bf2s-http-iso-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn serves_the_iso_read_only() {
        let data = iso(SIZE);
        let s = Server::start(data.clone());
        let b = open(&s.url("/a.iso"), &[]).unwrap();
        let g = b.geometry();
        assert_eq!((g.size, g.block_size, g.read_only), (SIZE as u64, 512, true));
        // Within a chunk, across chunk boundaries, the short last chunk, all of it.
        for (off, len) in [(0, 512), ((1 << 20) - 1024, 4096), (SIZE as u64 - 2560, 2560), (0, SIZE)] {
            assert!(read(&*b, off, len) == data[off as usize..off as usize + len], "{off}+{len}");
        }
        assert!(b.write_at(&[0; 512], 0).is_err());
        let d = b.details().unwrap();
        assert!(d.contains("label \"TEST_ISO 1.0\"") && d.contains("UEFI-bootable"), "{d}");
    }

    #[test]
    fn fetches_each_chunk_once_and_reads_ahead() {
        let s = Server::start(iso(SIZE));
        let b = open(&s.url("/a.iso"), &[("readahead", "2M")]).unwrap();
        assert_eq!(s.requests(), 1, "open fetches chunk 0");
        read(&*b, 0, 4096);
        assert_eq!(s.requests(), 1, "chunk 0 is cached");
        read(&*b, 1 << 20, 4096); // chunk 1 missing: 1 and 2 in one request
        read(&*b, 2 << 20, 4096);
        assert_eq!(s.requests(), 2);
        read(&*b, 0, SIZE);
        assert_eq!(s.requests(), 3, "only the short last chunk was left");
    }

    #[test]
    fn concurrent_misses_share_one_fetch() {
        let s = Server::start(iso(SIZE));
        let b = open(&s.url("/a.iso"), &[]).unwrap();
        std::thread::scope(|t| {
            for _ in 0..8 {
                t.spawn(|| read(&*b, (2 << 20) + 8192, 4096));
            }
        });
        assert_eq!(s.requests(), 2);
    }

    #[test]
    fn ram_cache_drops_the_least_recently_used() {
        let s = Server::start(iso(SIZE));
        let b = open(&s.url("/a.iso"), &[("cache_size", "2M")]).unwrap();
        read(&*b, 1 << 20, 512); // cache: 0, 1
        read(&*b, 0, 512); // 0 is now the most recent
        read(&*b, 2 << 20, 512); // evicts 1
        assert_eq!(s.requests(), 3);
        read(&*b, 0, 512);
        assert_eq!(s.requests(), 3, "chunk 0 stayed");
        read(&*b, 1 << 20, 512);
        assert_eq!(s.requests(), 4, "chunk 1 was dropped");
        assert!(b.details().unwrap().contains("cache ram 2 MiB of 2 MiB"), "{}", b.details().unwrap());
    }

    #[test]
    fn directory_cache_survives_and_serves_offline_once_complete() {
        let data = iso(SIZE);
        let s = Server::start(data.clone());
        let dir = temp_dir("dir");
        let cache = dir.to_str().unwrap();
        let url = s.url("/b.iso");
        {
            let b = open(&url, &[("cache", cache)]).unwrap();
            read(&*b, 1 << 20, 512);
            let e = open(&url, &[("cache", cache)]).err().unwrap();
            assert!(e.contains("in use"), "{e}");
        }
        // Reopened: chunks 0 and 1 come from the cache.
        let b = open(&url, &[("cache", cache)]).unwrap();
        let before = s.requests();
        read(&*b, 0, 2 << 20);
        assert_eq!(s.requests(), before);
        drop(b);

        // Server gone with the cache incomplete: no.
        s.up.store(false, Relaxed);
        let e = open(&url, &[("cache", cache)]).err().unwrap();
        assert!(e.starts_with(&url) && !e.contains("in use"), "{e}");

        // Complete it, then the server goes away: still served.
        s.up.store(true, Relaxed);
        let b = open(&url, &[("cache", cache)]).unwrap();
        read(&*b, 0, SIZE);
        assert!(b.details().unwrap().contains("(100%)"));
        drop(b);
        s.up.store(false, Relaxed);
        let b = open(&url, &[("cache", cache)]).unwrap();
        assert!(read(&*b, 0, SIZE) == data);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_new_file_on_the_server_resets_the_directory_cache() {
        let s = Server::start(iso(SIZE));
        let dir = temp_dir("reset");
        let cache = dir.to_str().unwrap();
        let url = s.url("/c.iso");
        drop(open(&url, &[("cache", cache)]).unwrap());
        let mut new = iso(SIZE);
        new[100] ^= 0xff;
        *s.data.lock().unwrap() = new.clone();
        *s.etag.lock().unwrap() = "\"v2\"".into();
        let b = open(&url, &[("cache", cache)]).unwrap();
        assert_eq!(read(&*b, 0, 512), new[..512]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_file_changed_while_open_fails_reads() {
        let s = Server::start(iso(SIZE));
        let b = open(&s.url("/a.iso"), &[]).unwrap();
        *s.etag.lock().unwrap() = "\"v2\"".into();
        let mut buf = vec![0; 512];
        let e = b.read_at(&mut buf, 2 << 20).unwrap_err().to_string();
        assert!(e.contains("changed on the server"), "{e}");
    }

    #[test]
    fn refuses_what_it_cannot_serve() {
        let s = Server::start(iso(SIZE));
        let e = open(&s.url("/missing"), &[]).err().unwrap();
        assert!(e.contains("HTTP 404"), "{e}");
        s.ranges.store(false, Relaxed);
        let e = open(&s.url("/a.iso"), &[]).err().unwrap();
        assert!(e.contains("ignores Range"), "{e}");

        let mut not_iso = iso(SIZE);
        not_iso[VD_OFFSET + 1] = b'X';
        let s = Server::start(not_iso);
        let e = open(&s.url("/a.iso"), &[]).err().unwrap();
        assert!(e.contains("not an ISO image"), "{e}");
        let s = Server::start(iso(SIZE)[..SIZE - 100].to_vec());
        let e = open(&s.url("/a.iso"), &[]).err().unwrap();
        assert!(e.contains("not the size of an ISO"), "{e}");

        for (k, v, want) in [
            ("chunk_size", "1000", "64K to 64M"),
            ("readahead", "128M", "more than 64M"),
            ("cache", "disk", "neither `ram`"),
            ("cache_size", "1M", "too small"),
        ] {
            let e = open(&s.url("/a.iso"), &[(k, v)]).err().unwrap();
            assert!(e.contains(want), "{k}={v}: {e}");
        }
        let e = open(&s.url("/a.iso"), &[("cache", "/tmp/x"), ("cache_size", "8M")]).err().unwrap();
        assert!(e.contains("limits the RAM cache"), "{e}");
    }

    #[test]
    fn follows_redirects() {
        let s = Server::start(iso(SIZE));
        let b = open(&s.url("/moved"), &[]).unwrap();
        assert!(b.details().unwrap().contains("127.0.0.1"));
        assert_eq!(read(&*b, 0, 512), iso(SIZE)[..512]);
    }

    #[test]
    fn urls() {
        let u = Url::parse("http://mirror.lan/debian/x.iso").unwrap();
        assert_eq!((u.host.as_str(), u.port, u.target.as_str()), ("mirror.lan", 80, "/debian/x.iso"));
        assert_eq!(u.host_header(), "mirror.lan");
        let u = Url::parse("http://[fd00::1]:8080?f=x.iso#top").unwrap();
        assert_eq!((u.host.as_str(), u.port, u.target.as_str()), ("fd00::1", 8080, "/?f=x.iso"));
        assert_eq!(u.host_header(), "[fd00::1]:8080");
        assert_eq!(u.join("/y.iso").unwrap().text, "http://[fd00::1]:8080/y.iso");
        let u = Url::parse("http://h:81/a/b.iso").unwrap();
        assert_eq!(u.join("c.iso").unwrap().target, "/a/c.iso");
        for (bad, want) in [
            ("https://h/x.iso", "https is not supported"),
            ("ftp://h/x.iso", "must start with http://"),
            ("http://u:p@h/x.iso", "passwords"),
            ("http://h:99999/x", "port"),
            ("http:///x", "no host"),
            ("http://h/a b.iso", "percent-encode"),
        ] {
            let e = Url::parse(bad).unwrap_err();
            assert!(e.contains(want), "{bad}: {e}");
        }
    }

    #[test]
    fn cache_file_names_are_tame() {
        let (d, m, t) = cache_paths(Path::new("/c"), "http://h/x/debian 13 netinst.iso?a=1");
        let d = d.to_str().unwrap();
        assert!(d.starts_with("/c/debian_13_netinst.iso_a_1.") && d.ends_with(".iso"), "{d}");
        assert!(m.to_str().unwrap().ends_with(".chunks") && t.to_str().unwrap().ends_with(".meta"));
    }
}

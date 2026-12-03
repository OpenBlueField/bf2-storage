//! The control socket: how `bf2-storage status`, `attach`, ... talk to the
//! running daemon.
//!
//! The client sends its arguments, NUL-separated, then shuts down its sending
//! side. The daemon answers with `ok` or `error` on the first line, then text.
//! `trace` and `stats --interval` keep sending until the client goes away.
//! Arguments are parsed here, in the daemon, so the client stays a pipe.
//!
//! The socket is root-only (mode 0600).

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::backend::Params;
use crate::config;
use crate::nvme::controller::Shared;
use crate::nvme::regs::{CSTS_CFS, CSTS_RDY, CSTS_SHST_DONE};
use crate::store::Store;
use crate::trace::{Filter, Tracer};
use crate::units::format_size;

pub const DEFAULT_SOCKET: &str = "/run/bf2-storage.sock";

/// The socket path: $BF2_STORAGE_SOCKET, or the default.
pub fn socket_path() -> String {
    std::env::var("BF2_STORAGE_SOCKET").unwrap_or_else(|_| DEFAULT_SOCKET.to_string())
}

pub struct Daemon {
    pub store: Mutex<Store>,
    pub tracer: Arc<Tracer>,
    pub config_path: String,
    pub started: Instant,
}

impl Daemon {
    pub fn store(&self) -> MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Re-read the config file and apply it.
    pub fn reload(&self) -> Result<String, String> {
        let cfg = config::load(&self.config_path)?;
        let (done, errors) = self.store().apply(&cfg);
        let mut out = String::new();
        for d in &done {
            out += &format!("{d}\n");
        }
        if done.is_empty() && errors.is_empty() {
            out += "no changes\n";
        }
        if errors.is_empty() {
            Ok(out)
        } else {
            Err(format!("{out}{}", errors.join("\n")))
        }
    }
}

// ---- server ---------------------------------------------------------------

/// Bind the socket. Refuses if another daemon answers on it.
pub fn listen(path: &str) -> Result<UnixListener, String> {
    if UnixStream::connect(path).is_ok() {
        return Err(format!("another bf2-storage daemon is running (it answers on {path})"));
    }
    let _ = std::fs::remove_file(path);
    // SAFETY: umask only changes this process's file creation mask.
    let old = unsafe { libc::umask(0o077) };
    let l = UnixListener::bind(path);
    // SAFETY: as above.
    unsafe { libc::umask(old) };
    l.map_err(|e| format!("control socket {path}: {e}"))
}

pub fn serve(listener: UnixListener, daemon: Arc<Daemon>) {
    for conn in listener.incoming() {
        let Ok(conn) = conn else { continue };
        let d = daemon.clone();
        let _ = std::thread::Builder::new().name("control".into()).spawn(move || {
            let _ = handle(conn, &d);
        });
    }
}

fn handle(mut conn: UnixStream, d: &Daemon) -> io::Result<()> {
    let mut req = Vec::new();
    (&mut conn).take(64 << 10).read_to_end(&mut req)?;
    let args: Vec<String> = if req.is_empty() {
        Vec::new()
    } else {
        req.split(|&b| b == 0).map(|a| String::from_utf8_lossy(a).into_owned()).collect()
    };
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["trace", rest @ ..] => match trace_filter(rest) {
            Ok(f) => {
                conn.write_all(b"ok\n")?;
                stream_trace(conn, d, f)
            }
            Err(e) => reply(conn, Err(e)),
        },
        ["stats", rest @ ..] => match interval(rest) {
            Ok(Some(every)) => {
                conn.write_all(b"ok\n")?;
                stream_stats(conn, d, every)
            }
            Ok(None) => reply(conn, Ok(stats_table(d))),
            Err(e) => reply(conn, Err(e)),
        },
        _ => {
            let result = command(d, &words);
            reply(conn, result)
        }
    }
}

fn reply(mut conn: UnixStream, r: Result<String, String>) -> io::Result<()> {
    let (head, body) = match r {
        Ok(b) => ("ok", b),
        Err(b) => ("error", b),
    };
    conn.write_all(format!("{head}\n{body}").as_bytes())
}

fn command(d: &Daemon, args: &[&str]) -> Result<String, String> {
    match args {
        ["status"] => Ok(status(d)),
        ["volume", "list"] | ["volume"] => Ok(volume_list(d)),
        ["volume", "create", name, kind, settings @ ..] => {
            let mut values = BTreeMap::new();
            for s in settings {
                let (k, v) = s.split_once('=').ok_or_else(|| format!("`{s}`: settings are KEY=VALUE"))?;
                if values.insert(k.to_string(), v.to_string()).is_some() {
                    return Err(format!("`{k}` given twice"));
                }
            }
            let params = Params::new(kind, values).map_err(|e| format!("volume `{name}`: {e}"))?;
            let g = {
                let mut st = d.store();
                st.create_volume(name, params)?;
                st.volumes[*name].volume.geometry()
            };
            Ok(format!("created volume `{name}`: {kind}, {}, {}-byte blocks\n", format_size(g.size), g.block_size))
        }
        ["volume", "rm", name] => {
            d.store().remove_volume(name)?;
            Ok(format!("removed volume `{name}`\n"))
        }
        ["volume", ..] => Err(VOLUME_USAGE.into()),
        ["attach", rest @ ..] => {
            let (pos, nsid) = take_nsid(rest)?;
            let (volume, function) = match pos.as_slice() {
                [v] => (*v, None),
                [v, f] => (*v, Some(*f)),
                _ => return Err(ATTACH_USAGE.into()),
            };
            let (f, n) = d.store().attach(volume, function, nsid)?;
            Ok(format!("attached `{volume}` as {f} nsid {n}\n"))
        }
        ["detach", rest @ ..] => {
            let (pos, nsid) = take_nsid(rest)?;
            let mut st = d.store();
            let volume = match (pos.as_slice(), nsid) {
                ([v], None) => v.to_string(),
                ([f], Some(n)) => st.volume_at(f, n)?,
                _ => return Err(DETACH_USAGE.into()),
            };
            let (f, n) = st.detach(&volume)?;
            Ok(format!("detached `{volume}` ({f} nsid {n})\n"))
        }
        ["config", "save"] => save(d, &d.config_path),
        ["config", "save", path] => save(d, path),
        ["config", "reload"] => d.reload(),
        [] => Err("no command".into()),
        other => Err(format!("the daemon does not know `{}`", other.join(" "))),
    }
}

pub const VOLUME_USAGE: &str = "\
usage: bf2-storage volume list
       bf2-storage volume create NAME TYPE [KEY=VALUE ...]
       bf2-storage volume rm NAME
(`bf2-storage backends` lists the types and their settings)";
pub const ATTACH_USAGE: &str = "usage: bf2-storage attach VOLUME [FUNCTION] [--nsid N]";
pub const DETACH_USAGE: &str = "usage: bf2-storage detach VOLUME | bf2-storage detach FUNCTION --nsid N";

fn take_nsid<'a>(args: &[&'a str]) -> Result<(Vec<&'a str>, Option<u32>), String> {
    let mut pos = Vec::new();
    let mut nsid = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if *a == "--nsid" {
            let v = it.next().ok_or("--nsid needs a number")?;
            nsid = Some(v.parse().map_err(|_| format!("--nsid `{v}` is not a number"))?);
        } else if a.starts_with("--") {
            return Err(format!("unknown option `{a}`"));
        } else {
            pos.push(*a);
        }
    }
    Ok((pos, nsid))
}

fn save(d: &Daemon, path: &str) -> Result<String, String> {
    let cfg = d.store().to_config();
    let text = config::to_yaml(
        &cfg,
        &format!(
            "bf2-storage configuration, written by `bf2-storage config save` ({}).\n\
             Comments and layout of the earlier file are not kept.",
            env!("CARGO_PKG_VERSION")
        ),
    );
    // Check that it reads back before replacing anything.
    config::parse(&text).map_err(|e| format!("internal error: the saved config does not parse: {e}"))?;
    let tmp = format!("{path}.new");
    let written = std::fs::write(&tmp, &text).and_then(|()| std::fs::rename(&tmp, path));
    match written {
        Ok(()) => Ok(format!("saved to {path}\n")),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            if e.raw_os_error() == Some(libc::EROFS) {
                Err(format!("{path}: read-only filesystem -- run `rw`, then `bf2-storage config save`, then `ro`"))
            } else {
                Err(format!("{path}: {e}"))
            }
        }
    }
}

// ---- status ---------------------------------------------------------------

fn state(sh: &Shared) -> String {
    let r = match sh.dev.registers() {
        Ok(r) => r,
        Err(e) => return format!("unknown ({e})"),
    };
    let (cc, csts) = (r.cc(), r.csts());
    if csts & CSTS_CFS != 0 {
        if sh.stale.load(Relaxed) {
            // Cannot tell whether a driver is bound: an unbound one leaves the
            // controller enabled, and so does a bound one across a restart.
            return format!(
                "not ready: still enabled from before this daemon started\n  \
                 (a bound host driver resets it at its next command timeout, up to 60 s;\n  \
                 with no driver bound, bind one: echo 0000:{} > /sys/bus/pci/drivers/nvme/bind)",
                sh.function.host_address()
            );
        }
        return "fatal error reported; waiting for the host to reset the controller".into();
    }
    if !cc.enabled() {
        return "no host driver (controller disabled)".into();
    }
    if csts & CSTS_SHST_DONE != 0 {
        return "shut down by the host".into();
    }
    if csts & CSTS_RDY == 0 {
        return "starting".into();
    }
    let n = sh.state().sqs.len();
    format!("ready, {n} I/O queue{}", if n == 1 { "" } else { "s" })
}

fn status(d: &Daemon) -> String {
    let st = d.store();
    let up = d.started.elapsed().as_secs();
    let mut out = format!(
        "bf2-storage {}, pid {}, up {}, config {}\n",
        env!("CARGO_PKG_VERSION"),
        std::process::id(),
        duration(up),
        d.config_path
    );
    for f in &st.functions {
        let sh = &f.shared;
        out += &format!(
            "\n{}  host {}  {}\n  model \"{}\"  serial {}  firmware {}\n",
            f.config.name,
            sh.function.host_address(),
            state(sh),
            sh.identity.model,
            sh.identity.serial,
            sh.identity.firmware
        );
        if f.restart_needed {
            out += "  (the config file has a different identity: restart the daemon to apply it)\n";
        }
        let nss = sh.namespaces();
        if nss.is_empty() {
            out += "  no namespaces\n";
        }
        for ns in nss {
            out += &format!("  nsid {:<4} {}\n", ns.nsid, describe(&st, ns.volume.name()));
        }
    }
    let loose: Vec<_> = st.volumes.iter().filter(|(_, v)| v.attached.is_none()).collect();
    if !loose.is_empty() {
        out += "\nnot attached\n";
        for (name, _) in loose {
            out += &format!("  {}\n", describe(&st, name));
        }
    }
    out
}

/// One line about a volume: name, type, size, block size, ro/rw, settings.
fn describe(st: &Store, name: &str) -> String {
    let Some(v) = st.volumes.get(name) else { return name.to_string() };
    let g = v.volume.geometry();
    let settings: Vec<String> =
        v.params.iter().filter(|(k, _)| !matches!(*k, "size" | "block_size")).map(|(k, v)| format!("{k}={v}")).collect();
    let line = format!(
        "{name:<12} {:<8} {:>9}  {:>4}  {}  {}",
        v.params.kind().name,
        format_size(g.size),
        g.block_size,
        if v.volume.read_only() { "ro" } else { "rw" },
        settings.join(" ")
    );
    let line = line.trim_end();
    match v.volume.details() {
        Some(d) => format!("{line}\n         {d}"),
        None => line.to_string(),
    }
}

fn volume_list(d: &Daemon) -> String {
    let st = d.store();
    if st.volumes.is_empty() {
        return "no volumes\n".into();
    }
    let mut out = format!("{:<12} {:<8} {:>9}  {:>4}  {:<2}  {:<14} SETTINGS\n", "VOLUME", "TYPE", "SIZE", "BS", "", "ATTACHED");
    for (name, v) in &st.volumes {
        let g = v.volume.geometry();
        let at = v.attached.as_ref().map_or("-".to_string(), |(f, n)| format!("{f} nsid {n}"));
        let settings: Vec<String> = v
            .params
            .iter()
            .filter(|(k, _)| !matches!(*k, "size" | "block_size"))
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        out += &format!(
            "{name:<12} {:<8} {:>9}  {:>4}  {}  {at:<14} {}\n",
            v.params.kind().name,
            format_size(g.size),
            g.block_size,
            if v.volume.read_only() { "ro" } else { "rw" },
            settings.join(" ")
        );
        if let Some(d) = v.volume.details() {
            out += &format!("             {d}\n");
        }
    }
    out
}

fn duration(s: u64) -> String {
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m{:02}s", s / 60, s % 60),
        3600..=86399 => format!("{}h{:02}m", s / 3600, s % 3600 / 60),
        _ => format!("{}d{:02}h", s / 86400, s % 86400 / 3600),
    }
}

// ---- stats ----------------------------------------------------------------

/// One namespace's counters at one moment.
struct Sample {
    key: (String, u32, usize),
    volume: String,
    reads: u64,
    writes: u64,
    read_bytes: u64,
    write_bytes: u64,
    other: u64,
    errors: u64,
    busy_ns: u64,
}

fn sample(d: &Daemon) -> Vec<Sample> {
    let st = d.store();
    let mut out = Vec::new();
    for f in &st.functions {
        for ns in f.shared.namespaces() {
            let s = &ns.stats;
            out.push(Sample {
                key: (f.config.name.clone(), ns.nsid, Arc::as_ptr(&ns) as usize),
                volume: ns.volume.name().to_string(),
                reads: s.reads.load(Relaxed),
                writes: s.writes.load(Relaxed),
                read_bytes: s.read_bytes.load(Relaxed),
                write_bytes: s.write_bytes.load(Relaxed),
                other: s.other.load(Relaxed),
                errors: s.errors.load(Relaxed),
                busy_ns: s.busy_ns.load(Relaxed),
            });
        }
    }
    out
}

fn latency(busy_ns: u64, ops: u64) -> String {
    if ops == 0 {
        "-".into()
    } else {
        format!("{}us", busy_ns / ops / 1000)
    }
}

fn stats_table(d: &Daemon) -> String {
    let samples = sample(d);
    if samples.is_empty() {
        return "no namespaces\n".into();
    }
    let mut out = format!(
        "{:<8} {:>4}  {:<12} {:>10} {:>10} {:>10} {:>10} {:>8} {:>6} {:>8}\n",
        "FUNCTION", "NSID", "VOLUME", "READS", "READ", "WRITES", "WRITTEN", "OTHER", "ERRORS", "LATENCY"
    );
    for s in samples {
        out += &format!(
            "{:<8} {:>4}  {:<12} {:>10} {:>10} {:>10} {:>10} {:>8} {:>6} {:>8}\n",
            s.key.0,
            s.key.1,
            s.volume,
            s.reads,
            format_size(s.read_bytes),
            s.writes,
            format_size(s.write_bytes),
            s.other,
            s.errors,
            latency(s.busy_ns, s.reads + s.writes)
        );
    }
    out += "(since each volume was attached; LATENCY: average time per read or write on the DPU)\n";
    out
}

fn interval(args: &[&str]) -> Result<Option<Duration>, String> {
    match args {
        [] => Ok(None),
        ["--interval" | "-i", secs] => {
            let s: f64 = secs.parse().map_err(|_| format!("interval `{secs}` is not a number of seconds"))?;
            if !(0.1..=3600.0).contains(&s) {
                return Err("interval must be 0.1 to 3600 seconds".into());
            }
            Ok(Some(Duration::from_secs_f64(s)))
        }
        _ => Err("usage: bf2-storage stats [--interval SECONDS]".into()),
    }
}

fn stream_stats(mut conn: UnixStream, d: &Daemon, every: Duration) -> io::Result<()> {
    conn.write_all(
        format!(
            "{:<8} {:>4}  {:<12} {:>9} {:>11} {:>9} {:>11} {:>6} {:>8}\n",
            "FUNCTION", "NSID", "VOLUME", "READS/s", "READ/s", "WRITES/s", "WRITTEN/s", "ERR", "LATENCY"
        )
        .as_bytes(),
    )?;
    let mut last = sample(d);
    let mut at = Instant::now();
    loop {
        std::thread::sleep(every);
        if peer_gone(&conn) {
            return Ok(());
        }
        let now = sample(d);
        let secs = at.elapsed().as_secs_f64();
        at = Instant::now();
        let mut out = String::new();
        for s in &now {
            let Some(p) = last.iter().find(|p| p.key == s.key) else { continue };
            let rate = |a: u64, b: u64| a.saturating_sub(b) as f64 / secs;
            out += &format!(
                "{:<8} {:>4}  {:<12} {:>9.0} {:>11} {:>9.0} {:>11} {:>6} {:>8}\n",
                s.key.0,
                s.key.1,
                s.volume,
                rate(s.reads, p.reads),
                format_size(rate(s.read_bytes, p.read_bytes) as u64),
                rate(s.writes, p.writes),
                format_size(rate(s.write_bytes, p.write_bytes) as u64),
                s.errors.saturating_sub(p.errors),
                latency(s.busy_ns.saturating_sub(p.busy_ns), (s.reads + s.writes).saturating_sub(p.reads + p.writes))
            );
        }
        if now.len() > 1 {
            out += "\n";
        }
        conn.write_all(out.as_bytes())?;
        last = now;
    }
}

// ---- trace ----------------------------------------------------------------

fn trace_filter(args: &[&str]) -> Result<Filter, String> {
    let mut f = Filter::default();
    for a in args {
        match *a {
            "--admin" => f.admin_only = true,
            s if s.starts_with('-') => return Err(format!("unknown option `{s}`\nusage: bf2-storage trace [--admin] [FUNCTION]")),
            s => f.function = Some(s.to_string()),
        }
    }
    Ok(f)
}

fn stream_trace(mut conn: UnixStream, d: &Daemon, filter: Filter) -> io::Result<()> {
    let sub = d.tracer.subscribe(filter);
    let mut reported = 0;
    loop {
        match sub.rx.recv_timeout(Duration::from_secs(1)) {
            Ok(line) => {
                let mut text = line + "\n";
                while let Ok(more) = sub.rx.try_recv() {
                    text += &more;
                    text += "\n";
                }
                let dropped = sub.dropped.load(Relaxed);
                if dropped > reported {
                    text += &format!("({} lines dropped: the trace could not keep up)\n", dropped - reported);
                    reported = dropped;
                }
                conn.write_all(text.as_bytes())?;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if peer_gone(&conn) {
                    return Ok(());
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
        }
    }
}

/// The client closed the connection (it shut down its sending side right
/// after the request, so only a full close shows as a hang-up).
fn peer_gone(conn: &UnixStream) -> bool {
    let mut p = libc::pollfd { fd: conn.as_raw_fd(), events: 0, revents: 0 };
    // SAFETY: one valid pollfd.
    unsafe { libc::poll(&mut p, 1, 0) == 1 && p.revents & (libc::POLLHUP | libc::POLLERR) != 0 }
}

// ---- client ---------------------------------------------------------------

/// Run a command in the daemon, copying its answer to stdout as it comes.
pub fn request(args: &[String]) -> Result<(), String> {
    let path = socket_path();
    let mut conn = UnixStream::connect(&path).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
            format!("the daemon is not running (nothing answers on {path})")
        }
        io::ErrorKind::PermissionDenied => format!("{path}: permission denied (run as root)"),
        _ => format!("{path}: {e}"),
    })?;
    conn.write_all(args.join("\0").as_bytes()).map_err(|e| format!("{path}: {e}"))?;
    conn.shutdown(std::net::Shutdown::Write).map_err(|e| format!("{path}: {e}"))?;

    let mut head = [0u8; 1];
    let mut first = Vec::new();
    loop {
        match conn.read(&mut head) {
            Ok(0) => return Err("the daemon closed the connection without an answer".into()),
            Ok(_) if head[0] == b'\n' => break,
            Ok(_) => first.push(head[0]),
            Err(e) => return Err(format!("{path}: {e}")),
        }
    }
    match first.as_slice() {
        b"ok" => {
            let mut out = io::stdout().lock();
            let mut buf = [0u8; 16 << 10];
            loop {
                match conn.read(&mut buf) {
                    Ok(0) => return Ok(()),
                    Ok(n) => {
                        // stdout gone (`| head`): stop quietly.
                        if out.write_all(&buf[..n]).and_then(|()| out.flush()).is_err() {
                            return Ok(());
                        }
                    }
                    Err(e) => return Err(format!("{path}: {e}")),
                }
            }
        }
        _ => {
            let mut body = String::new();
            let _ = conn.read_to_string(&mut body);
            Err(body.trim_end().to_string())
        }
    }
}

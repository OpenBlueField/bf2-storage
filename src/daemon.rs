//! `bf2-storage daemon`: present the configured controllers to the host until
//! told to stop (SIGTERM / SIGINT). SIGHUP re-reads the config file.

use std::os::fd::RawFd;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::config;
use crate::control::{self, Daemon};
use crate::mlx5::Context;
use crate::nvme::controller::Controller;
use crate::nvme::fw;
use crate::store::Store;
use crate::trace::Tracer;

pub const USAGE: &str = "\
bf2-storage daemon -- run the storage emulation

USAGE:
    bf2-storage daemon [--config FILE] [--device NAME] [--trace]

    --config FILE   default /etc/bf2-storage/config.yaml
    --device NAME   RDMA device of the emulation manager (default mlx5_0)
    --trace         log every NVMe command to stderr

Needs root and the mlx5_ib module. Listens on /run/bf2-storage.sock (or
$BF2_STORAGE_SOCKET) for the other commands. SIGHUP re-reads the config file
(as `bf2-storage config reload` does); SIGTERM or SIGINT stop it cleanly.
";

pub fn run(args: &[String]) -> Result<(), String> {
    let mut path = config::DEFAULT_PATH.to_string();
    let mut device = "mlx5_0".to_string();
    let mut trace = false;
    let mut i = 0;
    while i < args.len() {
        let value = |i: usize| args.get(i + 1).cloned().ok_or_else(|| format!("{} needs a value", args[i]));
        match args[i].as_str() {
            "--config" => {
                path = value(i)?;
                i += 1;
            }
            "--device" => {
                device = value(i)?;
                i += 1;
            }
            "--trace" => trace = true,
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(());
            }
            other => return Err(format!("unknown option `{other}`\n\n{USAGE}")),
        }
        i += 1;
    }

    let cfg = config::load(&path)?;
    let socket = control::socket_path();
    let listener = control::listen(&socket)?;
    let signals = Signals::block()?;
    let ctx = Context::open(&device)?;
    let available = fw::nvme_functions(&ctx)?;
    let machine_id = std::fs::read_to_string("/etc/machine-id").ok();
    let tracer = Tracer::new(trace);

    let wanted: Vec<config::Function> = if cfg.functions.is_empty() {
        vec![config::Function { name: "nvme0".into(), ..Default::default() }]
    } else {
        cfg.functions.clone()
    };

    let mut store = Store::default();
    let mut controllers = Vec::new();
    for f in &wanted {
        let index: usize = f.name["nvme".len()..].parse().map_err(|_| format!("bad function name {}", f.name))?;
        let function = *available.get(index).ok_or_else(|| {
            format!(
                "function `{}`: the firmware emulates {} NVMe function(s) (mlxconfig NVME_EMULATION_NUM_PF)",
                f.name,
                available.len()
            )
        })?;
        let identity = f.identity(machine_id.as_deref())?;
        let c = Controller::new(&ctx, &f.name, function, identity, tracer.clone())
            .map_err(|e| format!("function `{}`: {e}", f.name))?;
        let pci = c.shared().dev.pci();
        eprintln!(
            "{}: host {} [{:04x}:{:04x}], vhca {}",
            f.name,
            function.host_address(),
            pci.vendor,
            pci.device,
            function.vhca_id
        );
        store.add_function(f.clone(), c.shared().clone());
        controllers.push(c);
    }

    // Volumes that fail to open are reported, and the rest is served: a
    // missing image file should not take every other namespace down with it.
    let (done, errors) = store.apply(&cfg);
    for d in done {
        eprintln!("{d}");
    }
    for e in errors {
        eprintln!("error: {e}");
    }

    let daemon = Arc::new(Daemon { store: Mutex::new(store), tracer, config_path: path, started: Instant::now() });
    {
        let d = daemon.clone();
        std::thread::Builder::new()
            .name("control".into())
            .spawn(move || control::serve(listener, d))
            .map_err(|e| format!("control thread: {e}"))?;
    }

    eprintln!("bf2-storage {} running, control socket {socket}", env!("CARGO_PKG_VERSION"));
    let result = event_loop(&mut controllers, &signals, &daemon);
    eprintln!("stopping");
    drop(controllers);
    let _ = std::fs::remove_file(&socket);
    result
}

fn event_loop(controllers: &mut [Controller], signals: &Signals, daemon: &Daemon) -> Result<(), String> {
    loop {
        let mut fds: Vec<libc::pollfd> = controllers
            .iter()
            .map(|c| libc::pollfd { fd: c.event_fd(), events: libc::POLLIN, revents: 0 })
            .collect();
        fds.push(libc::pollfd { fd: signals.fd, events: libc::POLLIN, revents: 0 });
        // A one-second tick re-reads the registers even without an event, and
        // reports a queue that failed.
        // SAFETY: fds is a valid array of pollfds.
        let r = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 1000) };
        if r < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("poll: {e}"));
        }
        if fds.last().is_some_and(|p| p.revents != 0) {
            match signals.take() {
                s if s == libc::SIGHUP as u32 => {
                    eprintln!("SIGHUP: reloading {}", daemon.config_path);
                    match daemon.reload() {
                        Ok(text) => eprint!("{text}"),
                        Err(e) => eprintln!("reload: {e}"),
                    }
                }
                s => {
                    eprintln!("signal {s}");
                    return Ok(());
                }
            }
        }
        for (c, p) in controllers.iter_mut().zip(&fds) {
            let r = if p.revents != 0 { c.on_event() } else { c.step() };
            if let Err(e) = r {
                eprintln!("{e}");
            }
        }
    }
}

/// SIGTERM, SIGINT and SIGHUP, delivered on a file descriptor. Blocked before
/// any thread starts, so every thread inherits the mask and none is killed.
struct Signals {
    fd: RawFd,
}

impl Signals {
    fn block() -> Result<Signals, String> {
        // SAFETY: plain signal-mask and signalfd syscalls on a local sigset.
        unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
                libc::sigaddset(&mut set, s);
            }
            if libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) != 0 {
                return Err("block signals failed".into());
            }
            let fd = libc::signalfd(-1, &set, libc::SFD_CLOEXEC);
            if fd < 0 {
                return Err(format!("signalfd: {}", std::io::Error::last_os_error()));
            }
            Ok(Signals { fd })
        }
    }

    fn take(&self) -> u32 {
        // SAFETY: reads one signalfd_siginfo into a zeroed struct of that type.
        unsafe {
            let mut info: libc::signalfd_siginfo = std::mem::zeroed();
            libc::read(
                self.fd,
                &mut info as *mut _ as *mut libc::c_void,
                std::mem::size_of::<libc::signalfd_siginfo>(),
            );
            info.ssi_signo
        }
    }
}

//! One emulated NVMe controller: the register state machine, and the queues it
//! brings up and tears down.
//!
//! The host drives everything through registers. Writing CC raises a firmware
//! event; we then read the registers and react:
//!
//! - CC.EN 0 -> 1: create the admin queues from AQA/ASQ/ACQ, then CSTS.RDY = 1
//! - CC.SHN set:   delete the I/O queues, flush every volume, CSTS.SHST = done
//! - CC.EN 1 -> 0: delete every queue, CSTS = 0
//!
//! The admin queue thread creates and deletes I/O queues as the host asks.
//!
//! Namespaces can be attached and detached at any time (`bf2-storage attach`);
//! the host is told with a Namespace Attribute Changed event.

use std::collections::BTreeMap;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::thread::JoinHandle;
use std::time::Instant;

use super::fw::{self, CqParams, Device, Function, SqParams};
use super::identify::{self, Identity};
use super::queue::{Completion, CqTail, QueuePair, Wake};
use super::regs::{self, Regs, CSTS_CFS, CSTS_RDY, CSTS_SHST_DONE};
use super::{admin, io, Command};
use crate::mlx5::{Context, DevxObj, EventChannel, Pd};
use crate::trace::{Event, Tracer};
use crate::volume::Volume;

/// I/O queue pairs we offer (Set Features, Number of Queues), as SNAP does.
pub const MAX_IO_QUEUES: u16 = 31;
/// Max transfer size as 2^MDTS pages of 4 KiB: 128 KiB.
pub const MDTS: u8 = 5;
pub const MAX_TRANSFER: usize = 4096 << MDTS;
/// Highest namespace id; also Identify Controller's NN.
pub const MAX_NSID: u32 = crate::config::MAX_NSID;

pub struct Namespace {
    pub nsid: u32,
    pub volume: Arc<Volume>,
    pub nguid: [u8; 16],
    pub eui64: [u8; 8],
    pub stats: Stats,
}

/// I/O counters of a namespace, since it was attached.
#[derive(Default)]
pub struct Stats {
    pub reads: AtomicU64,
    pub writes: AtomicU64,
    pub read_bytes: AtomicU64,
    pub write_bytes: AtomicU64,
    /// Flush and Dataset Management.
    pub other: AtomicU64,
    pub errors: AtomicU64,
    /// Time spent on reads and writes, for the average latency.
    pub busy_ns: AtomicU64,
}

/// Namespace Attribute Changed events (NVMe 1.4, 5.2 and 5.14.1.4).
#[derive(Default)]
struct Notices {
    /// Namespaces changed since the host last read the log page.
    changed: Vec<u32>,
    /// An event is due.
    pending: bool,
    /// One was sent; no more until the host reads the log page.
    masked: bool,
}

/// Async Event Configuration bit: Namespace Attribute Notices.
const AEC_NAMESPACE_ATTRIBUTE: u32 = 1 << 8;
/// Completion dword 0 of the event: type Notice, info Namespace Attribute
/// Changed, log page 04h.
pub const AEN_NAMESPACE_CHANGED: u32 = 0x02 | 0x04 << 16;

/// What every queue thread of the controller can reach.
pub struct Shared {
    /// nvme0, ...
    pub name: String,
    pub function: Function,
    pub ctx: Arc<Context>,
    pub pd: Arc<Pd>,
    pub dev: Device,
    /// The crossing mkey's key: rkey for host memory.
    pub rkey: u32,
    pub identity: Identity,
    namespaces: RwLock<BTreeMap<u32, Arc<Namespace>>>,
    notices: Mutex<Notices>,
    /// Wakes the admin queue thread to send an event.
    pub notify: EventFd,
    pub tracer: Arc<Tracer>,
    /// Host memory page size (CC.MPS), set on enable.
    pub page: AtomicU32,
    /// A queue failed; the controller reports a fatal status until reset.
    pub fatal: AtomicBool,
    /// The controller was still enabled when this daemon started (an earlier
    /// session's), and is waiting for the host to reset it. For `status`.
    pub stale: AtomicBool,
    pub state: Mutex<State>,
}

impl Shared {
    pub fn namespace(&self, nsid: u32) -> Option<Arc<Namespace>> {
        self.namespaces.read().unwrap_or_else(|e| e.into_inner()).get(&nsid).cloned()
    }

    /// Every namespace, by nsid.
    pub fn namespaces(&self) -> Vec<Arc<Namespace>> {
        self.namespaces.read().unwrap_or_else(|e| e.into_inner()).values().cloned().collect()
    }

    pub fn nsids(&self) -> Vec<u32> {
        self.namespaces.read().unwrap_or_else(|e| e.into_inner()).keys().copied().collect()
    }

    /// Make `volume` namespace `nsid`; the host hears of it.
    pub fn attach(&self, nsid: u32, volume: Arc<Volume>) -> Result<(), String> {
        if !(1..=MAX_NSID).contains(&nsid) {
            return Err(format!("nsid {nsid} is not 1..={MAX_NSID}"));
        }
        let (nguid, eui64) = identify::namespace_ids(&self.identity.serial, volume.name());
        {
            let mut map = self.namespaces.write().unwrap_or_else(|e| e.into_inner());
            if let Some(ns) = map.get(&nsid) {
                return Err(format!("nsid {nsid} on {} is taken by `{}`", self.name, ns.volume.name()));
            }
            map.insert(nsid, Arc::new(Namespace { nsid, volume, nguid, eui64, stats: Stats::default() }));
        }
        self.changed(nsid);
        Ok(())
    }

    /// Remove namespace `nsid`; the host hears of it. Commands already
    /// running on it finish first (they hold the namespace).
    pub fn detach(&self, nsid: u32) -> Option<Arc<Namespace>> {
        let ns = self.namespaces.write().unwrap_or_else(|e| e.into_inner()).remove(&nsid)?;
        self.changed(nsid);
        Some(ns)
    }

    fn notices(&self) -> MutexGuard<'_, Notices> {
        self.notices.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn changed(&self, nsid: u32) {
        let mut n = self.notices();
        if !n.changed.contains(&nsid) {
            n.changed.push(nsid);
        }
        n.pending = true;
        drop(n);
        self.notify.signal();
    }

    /// Whether a namespace event should go out now (the admin thread holds an
    /// Async Event Request to complete). Taking it masks further ones.
    pub fn take_notice(&self) -> bool {
        let enabled = self.state().features.get(&0x0b).is_some_and(|v| v & AEC_NAMESPACE_ATTRIBUTE != 0);
        let mut n = self.notices();
        if n.pending && !n.masked && enabled {
            n.pending = false;
            n.masked = true;
            return true;
        }
        false
    }

    /// Log page 04h, Changed Namespace List. Reading it re-arms the event
    /// unless `retain` is set.
    pub fn changed_namespace_log(&self, retain: bool) -> Vec<u8> {
        let mut n = self.notices();
        let mut ids = n.changed.clone();
        ids.sort_unstable();
        if ids.len() > identify::PAGE / 4 {
            ids = vec![0xffff_ffff];
        }
        let mut page = vec![0u8; identify::PAGE];
        for (i, id) in ids.iter().enumerate() {
            page[i * 4..i * 4 + 4].copy_from_slice(&id.to_le_bytes());
        }
        if !retain {
            n.changed.clear();
            n.masked = false;
        }
        page
    }

    pub fn page(&self) -> u32 {
        self.page.load(Ordering::Relaxed)
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn identify_controller(&self) -> Vec<u8> {
        let pci = self.dev.pci();
        identify::controller(&identify::Controller {
            identity: &self.identity,
            vid: pci.vendor,
            ssvid: pci.subsystem_vendor,
            cntlid: 0,
            mdts: MDTS,
            nn: MAX_NSID,
            // Advertised always: whether a namespace can discard may change as
            // volumes are attached, and Deallocate is advisory anyway.
            dsm: true,
            volatile_write_cache: true,
            sgl: false,
        })
    }

    pub fn fail(&self, why: &str) {
        eprintln!("{}: {why}", self.name);
        self.fatal.store(true, Ordering::Relaxed);
    }
}

/// Queue state the admin queue changes.
#[derive(Default)]
pub struct State {
    /// I/O queues granted by Set Features (0's based), if the host asked.
    pub granted: Option<(u16, u16)>,
    pub features: BTreeMap<u8, u32>,
    pub cqs: BTreeMap<u16, HostCq>,
    pub sqs: BTreeMap<u16, Runner>,
}

/// A completion queue in host memory, as the firmware knows it.
pub struct HostCq {
    _obj: DevxObj,
    pub obj_id: u32,
    pub tail: Arc<Mutex<CqTail>>,
}

impl HostCq {
    pub fn create(sh: &Shared, p: &CqParams) -> Result<HostCq, String> {
        let (obj, obj_id) = fw::create_cq(&sh.ctx, &sh.dev, p)?;
        Ok(HostCq { _obj: obj, obj_id, tail: CqTail::new(p.entries) })
    }
}

/// A running submission queue: its firmware object and the thread serving it.
/// Dropping it stops the thread and deletes the queue.
pub struct Runner {
    thread: Option<JoinHandle<()>>,
    stop: EventFd,
    fw_qpn: u32,
    sq_id: u32,
    pub cqid: u16,
    sq: DevxObj,
}

impl Runner {
    pub fn start(sh: &Arc<Shared>, p: &SqParams, cqid: u16, cq: &HostCq) -> Result<Runner, String> {
        // The queue pair first, then the SQ object -- the order matters if the
        // daemon dies (SIGKILL, a panic). The kernel then destroys the
        // process's objects oldest first. QPs before the SQ, as in a clean
        // stop, is fine. The SQ first (while its QP still exists) leaves the
        // firmware unable to serve new queues on the function for a minute or
        // more: the restarted daemon's admin queue never receives a command,
        // and the host gives up on the device after its reset times out.
        // Tested on the DPU with kill -9 and an immediate host reset.
        let qp = QueuePair::new(&sh.ctx, &sh.pd, p.qid, p.entries, MAX_TRANSFER, sh.rkey, cq.tail.clone())?;
        let (sq, sq_id) = fw::create_sq(&sh.ctx, &sh.dev, p)?;
        let fw_qpn = qp.fw_qpn();
        fw::set_sq_network(&sq, sq_id, fw_qpn, 1)?;
        let stop = EventFd::new()?;
        let fd = stop.fd();
        let shared = sh.clone();
        let thread = std::thread::Builder::new()
            .name(format!("nvme-sq{}", p.qid))
            .spawn(move || serve(shared, qp, fd))
            .map_err(|e| format!("start SQ {} thread: {e}", p.qid))?;
        Ok(Runner { thread: Some(thread), stop, fw_qpn, sq_id, cqid, sq })
    }
}

impl Drop for Runner {
    fn drop(&mut self) {
        // Stop the firmware delivering entries, then the thread (which destroys
        // the QPs); the SQ object goes last, with the struct.
        let _ = fw::set_sq_network(&self.sq, self.sq_id, self.fw_qpn, 2);
        self.stop.signal();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The loop of one SQ thread.
fn serve(sh: Arc<Shared>, mut qp: QueuePair, stop: RawFd) {
    let sqid = qp.sqid();
    let mut aer: Vec<u16> = Vec::new();
    // The admin queue also wakes for namespace events.
    let notify = (sqid == 0).then(|| sh.notify.fd());
    loop {
        match qp.wait(stop, notify) {
            Ok(Wake::Stop) => return,
            Ok(Wake::Work) => {}
            Err(e) => return sh.fail(&format!("SQ {sqid}: {e}")),
        }
        if sqid == 0 && !aer.is_empty() && sh.take_notice() {
            let cid = aer.remove(0);
            if let Err(e) = qp.complete(cid, Completion::ok(AEN_NAMESPACE_CHANGED)) {
                return sh.fail(&e);
            }
            if sh.tracer.active() {
                eprintln!("{}: sent Namespace Attribute Changed event", sh.name);
            }
        }
        loop {
            let (slot, entry) = match qp.next_sqe() {
                Ok(Some(x)) => x,
                Ok(None) => break,
                Err(e) => return sh.fail(&e),
            };
            if let Err(e) = qp.repost(slot) {
                return sh.fail(&format!("SQ {sqid}: {e}"));
            }
            let cmd = Command::parse(&entry);
            let started = Instant::now();
            let result = if sqid == 0 {
                admin::handle(&sh, &mut qp, &cmd, &mut aer)
            } else {
                io::handle(&sh, &mut qp, &cmd).map(Some)
            };
            let done = match result {
                Ok(done) => done,
                Err(e) => return sh.fail(&format!("SQ {sqid}: {e}")),
            };
            if let Some(c) = done {
                if let Err(e) = qp.complete(cmd.cid, c) {
                    return sh.fail(&e);
                }
            }
            if sh.tracer.active() {
                sh.tracer.record(&Event {
                    function: &sh.name,
                    sqid,
                    cmd: &cmd,
                    result: done.map(|c| (c.status, c.dw0)),
                    took: started.elapsed(),
                });
            }
            if readable(stop) {
                return;
            }
        }
    }
}

fn readable(fd: RawFd) -> bool {
    let mut p = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    // SAFETY: one valid pollfd.
    unsafe { libc::poll(&mut p, 1, 0) == 1 }
}

pub struct EventFd {
    fd: RawFd,
}

impl EventFd {
    pub fn new() -> Result<EventFd, String> {
        // SAFETY: plain syscall.
        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if fd < 0 {
            return Err(format!("eventfd: {}", std::io::Error::last_os_error()));
        }
        Ok(EventFd { fd })
    }

    pub fn fd(&self) -> RawFd {
        self.fd
    }

    /// Reset the counter, so the fd stops polling readable.
    pub fn drain(&self) {
        let mut v = 0u64;
        // SAFETY: reads 8 bytes into a valid u64; non-blocking.
        unsafe { libc::read(self.fd, &mut v as *mut u64 as *mut libc::c_void, 8) };
    }

    pub fn signal(&self) {
        let one = 1u64;
        // SAFETY: writes 8 bytes from a valid u64.
        unsafe { libc::write(self.fd, &one as *const u64 as *const libc::c_void, 8) };
    }
}

impl Drop for EventFd {
    fn drop(&mut self) {
        // SAFETY: we own the fd.
        unsafe { libc::close(self.fd) };
    }
}

/// The admin queue pair, kept outside `State` so that stopping it never waits
/// on a lock its own thread may hold.
struct AdminQueue {
    runner: Runner,
    _cq: HostCq,
}

pub struct Controller {
    shared: Arc<Shared>,
    events: EventChannel,
    _mkey: DevxObj,
    admin: Option<AdminQueue>,
    /// CC.EN has been seen clear since we started (or since a failed enable).
    /// Until then a set CC.EN is a leftover from before, not a request.
    seen_disabled: bool,
}

impl Controller {
    /// Present `function` to the host, without namespaces yet (`shared().attach`).
    pub fn new(
        ctx: &Arc<Context>,
        name: &str,
        function: Function,
        identity: Identity,
        tracer: Arc<Tracer>,
    ) -> Result<Controller, String> {
        let dev = Device::create(ctx, &function)?;
        let pd = ctx.alloc_pd()?;
        let (mkey, rkey) = dev.crossing_mkey(ctx, pd.number())?;
        let events = ctx.event_channel()?;
        events.subscribe(dev.obj(), fw::EVENT_OBJECT_CHANGE, 1)?;

        let shared = Arc::new(Shared {
            name: name.to_string(),
            function,
            ctx: ctx.clone(),
            pd,
            dev,
            rkey,
            identity,
            namespaces: RwLock::new(BTreeMap::new()),
            notices: Mutex::new(Notices::default()),
            notify: EventFd::new()?,
            tracer,
            page: AtomicU32::new(4096),
            fatal: AtomicBool::new(false),
            stale: AtomicBool::new(false),
            state: Mutex::new(State::default()),
        });
        let mut c = Controller { shared, events, _mkey: mkey, admin: None, seen_disabled: false };

        // CC.EN may still be set from an earlier daemon (or SNAP), whose queues
        // are gone. Enabling now would pick up mid-stream: stale queue
        // addresses, or a host SQ tail far from our head, which would replay
        // old commands. So ask for a reset and wait for CC.EN to go to 0.
        let r = c.shared.dev.registers()?;
        c.seen_disabled = !r.cc().enabled();
        if c.seen_disabled {
            c.write_csts(r, 0)?;
        } else {
            c.request_reset(r)?;
            c.shared.stale.store(true, Ordering::Relaxed);
        }
        Ok(c)
    }

    /// Report a fatal status, with RDY kept set. The fatal status makes a host
    /// reset the controller; RDY makes it wait for us to see CC.EN = 0 before it
    /// sets CC.EN again -- with RDY clear, Linux toggles CC.EN back to back and
    /// the reset can go unseen.
    fn request_reset(&mut self, r: Regs) -> Result<(), String> {
        self.seen_disabled = false;
        self.write_csts(r, CSTS_RDY | CSTS_CFS)
    }

    pub fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }

    pub fn event_fd(&self) -> RawFd {
        self.events.fd()
    }

    /// Writes CSTS, with our CAP and VS (the firmware takes all three).
    fn write_csts(&self, mut r: Regs, csts: u32) -> Result<(), String> {
        r.set_u64(regs::CAP, regs::cap());
        r.set_u32(regs::VS, regs::VERSION_1_4);
        r.set_u32(regs::CSTS, csts);
        self.shared.dev.write_registers(&r)
    }

    /// Firmware events arrived: drain them and act on the registers.
    pub fn on_event(&mut self) -> Result<(), String> {
        self.events.drain()?;
        self.step()
    }

    /// Read the registers and make CSTS follow CC.
    pub fn step(&mut self) -> Result<(), String> {
        let r = self.shared.dev.registers()?;
        let cc = r.cc();
        let csts = r.csts();

        if self.shared.fatal.load(Ordering::Relaxed) && csts & CSTS_CFS == 0 {
            eprintln!("{}: fatal status set; waiting for the host to reset the controller", self.shared.name);
            return self.request_reset(r);
        }

        if !cc.enabled() {
            self.seen_disabled = true;
            self.shared.stale.store(false, Ordering::Relaxed);
            if csts != 0 || self.admin.is_some() {
                self.disable();
                self.write_csts(r, 0)?;
                eprintln!("{}: controller disabled", self.shared.name);
            }
            return Ok(());
        }

        if self.admin.is_none() {
            if !self.seen_disabled {
                return Ok(());
            }
            match self.enable(&r) {
                Ok(()) => {
                    eprintln!("{}: controller enabled ({:?})", self.shared.name, r);
                    return self.write_csts(r, CSTS_RDY);
                }
                Err(e) => {
                    self.disable();
                    eprintln!("{}: enable failed: {e}", self.shared.name);
                    return self.request_reset(r);
                }
            }
        }

        if cc.shutdown() != 0 && csts & CSTS_SHST_DONE == 0 {
            self.shutdown();
            eprintln!("{}: controller shut down", self.shared.name);
            return self.write_csts(r, csts | CSTS_SHST_DONE);
        }
        Ok(())
    }

    fn enable(&mut self, r: &Regs) -> Result<(), String> {
        let page = r.cc().page_size();
        if page != 4096 {
            return Err(format!("host page size {page} (only 4096 is offered)"));
        }
        self.shared.page.store(page, Ordering::Relaxed);
        self.shared.fatal.store(false, Ordering::Relaxed);
        *self.shared.state() = State::default();
        // A host that resets scans all namespaces anyway.
        *self.shared.notices() = Notices::default();
        self.shared.notify.drain();

        let (sq_entries, cq_entries) = r.admin_sizes();
        let cq = HostCq::create(
            &self.shared,
            &CqParams { qid: 0, base: r.u64(regs::ACQ), entries: cq_entries, vector: 0, interrupts: true },
        )?;
        let sq = SqParams { qid: 0, base: r.u64(regs::ASQ), entries: sq_entries, cq_obj: cq.obj_id };
        let runner = Runner::start(&self.shared, &sq, 0, &cq)?;
        self.admin = Some(AdminQueue { runner, _cq: cq });
        Ok(())
    }

    /// Delete the I/O queues and make the volumes durable.
    fn shutdown(&mut self) {
        {
            let mut st = self.shared.state();
            st.sqs.clear();
            st.cqs.clear();
        }
        for ns in self.shared.namespaces() {
            if let Err(e) = ns.volume.flush() {
                eprintln!("{}: flush of volume `{}` failed: {e:?}", self.shared.name, ns.volume.name());
            }
        }
    }

    fn disable(&mut self) {
        // Admin first, so nothing creates I/O queues while they are deleted.
        if let Some(a) = self.admin.take() {
            drop(a.runner);
        }
        self.shutdown();
        self.shared.fatal.store(false, Ordering::Relaxed);
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        self.disable();
        // A host still using the controller gets a fatal status, so it resets
        // and starts over with whichever daemon runs next.
        match self.shared.dev.registers() {
            Ok(r) => {
                let done = if r.cc().enabled() { self.request_reset(r) } else { self.write_csts(r, 0) };
                if let Err(e) = done {
                    eprintln!("{}: {e}", self.shared.name);
                }
            }
            Err(e) => eprintln!("{}: {e}", self.shared.name),
        }
    }
}

//! The live command log: `bf2-storage trace` and `daemon --trace`.
//!
//! Queue threads hand every finished command to the `Tracer`, which formats it
//! only if someone is listening. Listeners get lines through a bounded channel;
//! one that cannot keep up loses lines instead of slowing the queue down.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::nvme::Command;

/// Lines buffered per listener before lines are dropped.
const BACKLOG: usize = 8192;

pub struct Tracer {
    /// `daemon --trace`: log to stderr.
    stderr: bool,
    /// Any listener connected (cheap check for the hot path).
    active: AtomicBool,
    listeners: Mutex<Vec<Listener>>,
}

struct Listener {
    tx: SyncSender<String>,
    filter: Filter,
    dropped: Arc<AtomicU64>,
    closed: Arc<AtomicBool>,
}

#[derive(Clone, Default)]
pub struct Filter {
    pub admin_only: bool,
    /// Only this function (nvme0, ...).
    pub function: Option<String>,
}

/// One finished (or held) command.
pub struct Event<'a> {
    pub function: &'a str,
    pub sqid: u16,
    pub cmd: &'a Command,
    /// `None`: held (an Async Event Request).
    pub result: Option<(u16, u32)>,
    pub took: Duration,
}

pub struct Subscription {
    pub rx: Receiver<String>,
    pub dropped: Arc<AtomicU64>,
    closed: Arc<AtomicBool>,
}

impl Drop for Subscription {
    // A listener whose filter skips everything would otherwise never notice
    // that nobody reads any more, and keep the tracer active.
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Relaxed);
    }
}

impl Tracer {
    pub fn new(stderr: bool) -> Arc<Tracer> {
        Arc::new(Tracer { stderr, active: AtomicBool::new(stderr), listeners: Mutex::new(Vec::new()) })
    }

    pub fn active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    pub fn subscribe(&self, filter: Filter) -> Subscription {
        let (tx, rx) = mpsc::sync_channel(BACKLOG);
        let dropped = Arc::new(AtomicU64::new(0));
        let closed = Arc::new(AtomicBool::new(false));
        let mut l = self.listeners.lock().unwrap_or_else(|e| e.into_inner());
        l.push(Listener { tx, filter, dropped: dropped.clone(), closed: closed.clone() });
        self.active.store(true, Ordering::Relaxed);
        Subscription { rx, dropped, closed }
    }

    pub fn record(&self, e: &Event) {
        if !self.active() {
            return;
        }
        let line = format(e);
        if self.stderr {
            eprintln!("{line}");
        }
        let mut l = self.listeners.lock().unwrap_or_else(|e| e.into_inner());
        l.retain(|x| {
            if x.closed.load(Ordering::Relaxed) {
                return false;
            }
            if x.filter.admin_only && e.sqid != 0 {
                return true;
            }
            if x.filter.function.as_deref().is_some_and(|f| f != e.function) {
                return true;
            }
            match x.tx.try_send(line.clone()) {
                Ok(()) => true,
                Err(TrySendError::Full(_)) => {
                    x.dropped.fetch_add(1, Ordering::Relaxed);
                    true
                }
                Err(TrySendError::Disconnected(_)) => false,
            }
        });
        if l.is_empty() && !self.stderr {
            self.active.store(false, Ordering::Relaxed);
        }
    }
}

fn format(e: &Event) -> String {
    let c = e.cmd;
    let what = describe(e.sqid == 0, c);
    let result = match e.result {
        None => "held".to_string(),
        Some((0, 0)) => "ok".to_string(),
        Some((0, dw0)) => format!("ok dw0=0x{dw0:x}"),
        Some((status, _)) => format!("error 0x{status:03x} ({})", status_name(status)),
    };
    let us = e.took.as_micros();
    format!("{} q{:<2} cid {:<5} {what} -> {result} {us}us", e.function, e.sqid, c.cid)
}

/// The command in words, with the fields that matter for it.
pub fn describe(admin: bool, c: &Command) -> String {
    let lo16 = c.cdw10 & 0xffff;
    let hi16 = c.cdw10 >> 16;
    if admin {
        match c.opcode {
            0x00 => format!("Delete I/O SQ {lo16}"),
            0x01 => format!("Create I/O SQ {lo16} ({} entries, CQ {})", hi16 + 1, c.cdw11 >> 16),
            0x02 => format!("Get Log Page 0x{:02x} ({} bytes)", c.cdw10 & 0xff, ((hi16 | (c.cdw11 & 0xffff) << 16) + 1) * 4),
            0x04 => format!("Delete I/O CQ {lo16}"),
            0x05 => format!("Create I/O CQ {lo16} ({} entries, vector {})", hi16 + 1, c.cdw11 >> 16),
            0x06 => format!("Identify CNS 0x{:02x} nsid {}", c.cdw10 & 0xff, c.nsid),
            0x08 => format!("Abort cid {} on SQ {}", hi16, lo16),
            0x09 => format!("Set Features 0x{:02x} = 0x{:x}", c.cdw10 & 0xff, c.cdw11),
            0x0a => format!("Get Features 0x{:02x}", c.cdw10 & 0xff),
            0x0c => "Async Event Request".to_string(),
            0x18 => "Keep Alive".to_string(),
            op => format!("admin opcode 0x{op:02x}"),
        }
    } else {
        let slba = c.cdw10 as u64 | (c.cdw11 as u64) << 32;
        let blocks = (c.cdw12 & 0xffff) + 1;
        match c.opcode {
            0x00 => format!("Flush nsid {}", c.nsid),
            0x01 => format!(
                "Write nsid {} lba {slba} +{blocks}{}",
                c.nsid,
                if c.cdw12 & (1 << 30) != 0 { " FUA" } else { "" }
            ),
            0x02 => format!("Read  nsid {} lba {slba} +{blocks}", c.nsid),
            0x09 => format!("Dataset Management nsid {} ({} ranges)", c.nsid, (c.cdw10 & 0xff) + 1),
            op => format!("I/O opcode 0x{op:02x} nsid {}", c.nsid),
        }
    }
}

fn status_name(s: u16) -> &'static str {
    use crate::nvme::status::*;
    match s {
        INVALID_OPCODE => "invalid opcode",
        INVALID_FIELD => "invalid field",
        INTERNAL_ERROR => "internal error",
        INVALID_NAMESPACE => "invalid namespace",
        INVALID_PRP_OFFSET => "invalid PRP offset",
        NAMESPACE_WRITE_PROTECTED => "write protected",
        LBA_OUT_OF_RANGE => "LBA out of range",
        INVALID_CQ => "invalid CQ",
        INVALID_QID => "invalid queue id",
        INVALID_QUEUE_SIZE => "invalid queue size",
        ASYNC_EVENT_LIMIT => "async event limit",
        INVALID_VECTOR => "invalid vector",
        INVALID_LOG_PAGE => "invalid log page",
        INVALID_QUEUE_DELETION => "queue deletion refused",
        WRITE_FAULT => "write fault",
        UNRECOVERED_READ_ERROR => "unrecovered read error",
        _ => "?",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(opcode: u8, cdw10: u32, cdw12: u32) -> Command {
        Command { opcode, psdt: 0, cid: 7, nsid: 1, prp1: 0, prp2: 0, cdw10, cdw11: 0, cdw12, cdw13: 0 }
    }

    #[test]
    fn lines_and_filters() {
        let t = Tracer::new(false);
        assert!(!t.active());
        let all = t.subscribe(Filter::default());
        let admin = t.subscribe(Filter { admin_only: true, function: None });
        let read = cmd(0x02, 100, 7);
        t.record(&Event { function: "nvme0", sqid: 3, cmd: &read, result: Some((0, 0)), took: Duration::from_micros(12) });
        let ident = cmd(0x06, 1, 0);
        t.record(&Event { function: "nvme0", sqid: 0, cmd: &ident, result: Some((0x0b, 0)), took: Duration::ZERO });
        assert_eq!(all.rx.try_recv().unwrap(), "nvme0 q3  cid 7     Read  nsid 1 lba 100 +8 -> ok 12us");
        assert!(all.rx.try_recv().unwrap().ends_with("Identify CNS 0x01 nsid 1 -> error 0x00b (invalid namespace) 0us"));
        assert!(admin.rx.try_recv().unwrap().contains("Identify"));
        assert!(admin.rx.try_recv().is_err());

        // Listeners that went away are forgotten; with none left, tracing is off.
        drop((all, admin));
        t.record(&Event { function: "nvme0", sqid: 1, cmd: &read, result: None, took: Duration::ZERO });
        assert!(!t.active());
    }
}

//! One NVMe submission queue, from our side: the queue pair the firmware
//! delivers its entries on, the RDMA traffic to and from host memory, and the
//! completions we send back.
//!
//! Each SQ is served by its own thread, which owns its `QueuePair`. Commands on
//! one SQ are handled in order, one at a time; separate SQs (Linux makes one per
//! host CPU) run in parallel.

use std::os::fd::RawFd;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::fw;
use super::prp::{self, PrpError, Segment};
use crate::mlx5::{Buffer, CompChannel, Context, Cq, Pd, Qp, QpCaps, Wc};

/// An NVMe submission queue entry.
pub const SQE: usize = 64;
/// An NVMe completion queue entry.
pub const CQE: usize = 16;

/// The host's completion queue, as far as we track it: our completions decide
/// its phase bit. Shared by every SQ that completes into it.
pub struct CqTail {
    entries: u32,
    count: u64,
}

impl CqTail {
    pub fn new(entries: u32) -> Arc<Mutex<CqTail>> {
        Arc::new(Mutex::new(CqTail { entries, count: 0 }))
    }

    /// Phase for the next completion, which is then counted. It starts at 1
    /// and flips every time the queue wraps.
    fn next_phase(&mut self) -> u16 {
        let phase = 1 ^ ((self.count / self.entries as u64) & 1) as u16;
        self.count += 1;
        phase
    }
}

/// What a handled command reports back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Completion {
    pub dw0: u32,
    /// Status: SC | SCT << 8 | DNR << 14.
    pub status: u16,
}

impl Completion {
    pub fn ok(dw0: u32) -> Completion {
        Completion { dw0, status: 0 }
    }

    pub fn error(status: u16) -> Completion {
        Completion { dw0: 0, status }
    }
}

/// Build the 16-byte completion entry.
pub fn cqe(c: Completion, sq_head: u16, sqid: u16, cid: u16, phase: u16) -> [u8; CQE] {
    let mut e = [0u8; CQE];
    e[0..4].copy_from_slice(&c.dw0.to_le_bytes());
    e[8..10].copy_from_slice(&sq_head.to_le_bytes());
    e[10..12].copy_from_slice(&sqid.to_le_bytes());
    e[12..14].copy_from_slice(&cid.to_le_bytes());
    e[14..16].copy_from_slice(&(phase | c.status << 1).to_le_bytes());
    e
}

/// How long an RDMA operation may take before the queue is declared broken.
const RDMA_TIMEOUT: Duration = Duration::from_secs(5);

pub enum Wake {
    /// SQEs may be waiting.
    Work,
    /// The stop eventfd fired.
    Stop,
}

pub struct QueuePair {
    sqid: u16,
    /// Ours. Receives SQEs, carries our RDMA and our completions.
    sw: Qp,
    /// The firmware's end, connected to `sw`. We never post on it.
    fw: Qp,
    send_cq: Arc<Cq>,
    recv_cq: Arc<Cq>,
    channel: Arc<CompChannel>,
    sqes: Buffer,
    /// Staging for command data; its size is the max transfer size.
    pub data: Buffer,
    /// PRP lists read from host memory.
    lists: Buffer,
    rkey: u32,
    entries: u32,
    /// The host's SQ head as we consume entries.
    head: u16,
    cq: Arc<Mutex<CqTail>>,
}

impl QueuePair {
    /// Create the QP pair for an SQ of `entries`, connect it, and post a
    /// receive for every entry.
    pub fn new(
        ctx: &Arc<Context>,
        pd: &Arc<Pd>,
        sqid: u16,
        entries: u32,
        max_transfer: usize,
        rkey: u32,
        cq: Arc<Mutex<CqTail>>,
    ) -> Result<QueuePair, String> {
        let send_depth = 64;
        let channel = ctx.comp_channel()?;
        let send_cq = ctx.create_cq(send_depth, None)?;
        let recv_cq = ctx.create_cq(entries, Some(&channel))?;
        let caps = QpCaps { max_send_wr: send_depth, max_recv_wr: entries, max_send_sge: 1, max_inline: CQE as u32 };
        let sw = Qp::new(pd, &send_cq, &recv_cq, caps)?;
        let fw_send = ctx.create_cq(32, None)?;
        let fw_recv = ctx.create_cq(entries, None)?;
        let fw = Qp::new(
            pd,
            &fw_send,
            &fw_recv,
            QpCaps { max_send_wr: 32, max_recv_wr: entries, max_send_sge: 1, max_inline: 60 },
        )?;
        fw::connect_loopback(&sw, &fw)?;

        let sqes = Buffer::new(pd, entries as usize * SQE)?;
        for slot in 0..entries {
            sw.post_recv(slot as u64, &sqes, slot as usize * SQE, SQE as u32)?;
        }
        let data = Buffer::new(pd, max_transfer)?;
        let lists = Buffer::new(pd, 4096)?;
        Ok(QueuePair { sqid, sw, fw, send_cq, recv_cq, channel, sqes, data, lists, rkey, entries, head: 0, cq })
    }

    pub fn fw_qpn(&self) -> u32 {
        self.fw.num()
    }

    pub fn sqid(&self) -> u16 {
        self.sqid
    }

    /// Sleep until an SQE may have arrived, `stop` is signalled, or `notify`
    /// (an eventfd, which is then reset) is.
    pub fn wait(&self, stop: RawFd, notify: Option<RawFd>) -> Result<Wake, String> {
        self.recv_cq.arm()?;
        let mut fds = [
            libc::pollfd { fd: self.channel.fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: stop, events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: notify.unwrap_or(-1), events: libc::POLLIN, revents: 0 },
        ];
        loop {
            // SAFETY: three valid pollfds (poll ignores a negative fd).
            let r = unsafe { libc::poll(fds.as_mut_ptr(), 3, 1000) };
            if r < 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(format!("poll: {e}"));
            }
            if fds[1].revents != 0 {
                return Ok(Wake::Stop);
            }
            if fds[0].revents != 0 {
                self.channel.drain()?;
            }
            if fds[2].revents != 0 {
                let mut v = 0u64;
                // SAFETY: reads 8 bytes into a valid u64 from a non-blocking eventfd.
                unsafe { libc::read(fds[2].fd, &mut v as *mut u64 as *mut libc::c_void, 8) };
            }
            // Also on timeout: a completion that raced the arm is still found.
            return Ok(Wake::Work);
        }
    }

    /// The next SQE, if one has arrived: (receive slot, entry).
    pub fn next_sqe(&mut self) -> Result<Option<(u64, [u8; SQE])>, String> {
        let mut wc = [Wc::default(); 1];
        if self.recv_cq.poll(&mut wc)? == 0 {
            return Ok(None);
        }
        let wc = wc[0];
        if wc.status != 0 {
            return Err(format!("SQ {}: receive failed (status {}, vendor 0x{:x})", self.sqid, wc.status, wc.vendor_err));
        }
        let at = wc.wr_id as usize * SQE;
        let mut e = [0u8; SQE];
        e.copy_from_slice(&self.sqes.as_slice()[at..at + SQE]);
        self.head = ((self.head as u32 + 1) % self.entries) as u16;
        Ok(Some((wc.wr_id, e)))
    }

    /// Give a receive slot back once its SQE has been copied out.
    pub fn repost(&self, slot: u64) -> Result<(), String> {
        self.sw.post_recv(slot, &self.sqes, slot as usize * SQE, SQE as u32)
    }

    /// Send the completion for command `cid`.
    pub fn complete(&self, cid: u16, c: Completion) -> Result<(), String> {
        // Hold the CQ's lock across the send so that, with several SQs on one
        // CQ, completions reach the firmware in the order their phases assume.
        let mut cq = self.cq.lock().unwrap_or_else(|e| e.into_inner());
        let entry = cqe(c, self.head, self.sqid, cid, cq.next_phase());
        self.sw.post_send_inline(0, &entry)?;
        self.reap(1)
    }

    /// Wait for `n` send-side completions (RDMA or SEND).
    fn reap(&self, n: usize) -> Result<(), String> {
        let deadline = Instant::now() + RDMA_TIMEOUT;
        let mut done = 0;
        let mut wc = [Wc::default(); 16];
        while done < n {
            let got = self.send_cq.poll(&mut wc)?;
            for w in &wc[..got] {
                if w.status != 0 {
                    return Err(format!(
                        "SQ {}: RDMA operation failed (status {}, vendor 0x{:x})",
                        self.sqid, w.status, w.vendor_err
                    ));
                }
            }
            done += got;
            if got == 0 {
                if Instant::now() > deadline {
                    return Err(format!("SQ {}: RDMA operation timed out", self.sqid));
                }
                std::hint::spin_loop();
            }
        }
        Ok(())
    }

    /// Move `len` bytes between `data` and the host memory the PRPs describe:
    /// `to_host` writes host memory (a read command), otherwise reads it.
    pub fn transfer(&mut self, prp1: u64, prp2: u64, len: usize, page: u32, to_host: bool) -> Result<(), XferError> {
        if len > self.data.len() {
            return Err(XferError::TooLarge);
        }
        let segs = {
            let (sw, lists, rkey, send_cq) = (&self.sw, &self.lists, self.rkey, &self.send_cq);
            prp::segments(prp1, prp2, len, page, |addr, n| {
                sw.post_rdma(0, false, lists, 0, (n * 8) as u32, addr, rkey)?;
                reap_one(send_cq)?;
                Ok(lists.as_slice()[..n * 8].chunks(8).map(|c| u64::from_le_bytes(c.try_into().unwrap())).collect())
            })
        };
        let segs = segs.map_err(|e| match e {
            PrpError::BadOffset => XferError::BadPrp,
            PrpError::ListRead(m) => XferError::Rdma(m),
        })?;
        self.rdma(&segs, to_host).map_err(XferError::Rdma)
    }

    fn rdma(&self, segs: &[Segment], to_host: bool) -> Result<(), String> {
        // Keep well inside the send queue: post a batch, then reap it.
        const BATCH: usize = 32;
        let mut offset = 0usize;
        for batch in segs.chunks(BATCH) {
            for s in batch {
                self.sw.post_rdma(0, to_host, &self.data, offset, s.len, s.addr, self.rkey)?;
                offset += s.len as usize;
            }
            self.reap(batch.len())?;
        }
        Ok(())
    }
}

fn reap_one(cq: &Cq) -> Result<(), String> {
    let deadline = Instant::now() + RDMA_TIMEOUT;
    let mut wc = [Wc::default(); 1];
    loop {
        if cq.poll(&mut wc)? == 1 {
            return match wc[0].status {
                0 => Ok(()),
                s => Err(format!("reading a PRP list failed (status {s})")),
            };
        }
        if Instant::now() > deadline {
            return Err("reading a PRP list timed out".into());
        }
        std::hint::spin_loop();
    }
}

#[derive(Debug)]
pub enum XferError {
    /// More than the max transfer size.
    TooLarge,
    BadPrp,
    /// The queue pair failed; the queue is unusable.
    Rdma(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase_flips_on_every_wrap() {
        let mut t = CqTail { entries: 32, count: 0 };
        let phases: Vec<u16> = (0..70).map(|_| t.next_phase()).collect();
        assert!(phases[..32].iter().all(|&p| p == 1));
        assert!(phases[32..64].iter().all(|&p| p == 0));
        assert!(phases[64..].iter().all(|&p| p == 1));
    }

    #[test]
    fn cqe_layout() {
        let e = cqe(Completion { dw0: 0x1e001e, status: 0x0b }, 5, 1, 0x1234, 1);
        assert_eq!(&e[0..4], &[0x1e, 0, 0x1e, 0]);
        assert_eq!(u16::from_le_bytes([e[8], e[9]]), 5);
        assert_eq!(u16::from_le_bytes([e[10], e[11]]), 1);
        assert_eq!(u16::from_le_bytes([e[12], e[13]]), 0x1234);
        // DW3 bits 16 (phase) and 17.. (status): 1 | 0x0b << 1
        assert_eq!(u16::from_le_bytes([e[14], e[15]]), 1 | 0x0b << 1);
    }
}

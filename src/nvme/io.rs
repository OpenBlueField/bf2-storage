//! NVM I/O commands: Read, Write, Flush, Dataset Management. Data moves between
//! host memory and the queue's staging buffer by RDMA; the volume (any backend)
//! sees plain byte buffers.

use std::sync::atomic::Ordering::Relaxed;
use std::time::Instant;

use super::admin::transfer_status;
use super::controller::{Namespace, Shared};
use super::queue::{Completion, QueuePair};
use super::status::*;
use super::Command;
use crate::volume::IoError;

const FLUSH: u8 = 0x00;
const WRITE: u8 = 0x01;
const READ: u8 = 0x02;
const DATASET_MANAGEMENT: u8 = 0x09;

/// Force Unit Access: the write must be durable before it completes.
const FUA: u32 = 1 << 30;

pub fn handle(sh: &Shared, qp: &mut QueuePair, c: &Command) -> Result<Completion, String> {
    if c.opcode == FLUSH && c.nsid == 0xffff_ffff {
        return Ok(flush_all(sh));
    }
    // Held for the whole command: a detach waits for it.
    let Some(ns) = sh.namespace(c.nsid) else {
        return Ok(match c.opcode {
            FLUSH | READ | WRITE | DATASET_MANAGEMENT => Completion::error(INVALID_NAMESPACE),
            _ => Completion::error(INVALID_OPCODE),
        });
    };
    let started = Instant::now();
    let done = match c.opcode {
        FLUSH => flush(&ns),
        READ | WRITE => read_write(sh, qp, &ns, c)?,
        DATASET_MANAGEMENT => dataset_management(sh, qp, &ns, c)?,
        _ => Completion::error(INVALID_OPCODE),
    };
    let st = &ns.stats;
    if done.status != SUCCESS {
        st.errors.fetch_add(1, Relaxed);
    } else if c.opcode == READ || c.opcode == WRITE {
        let bytes = ((c.cdw12 & 0xffff) as u64 + 1) * ns.volume.geometry().block_size as u64;
        let (n, b) = if c.opcode == READ { (&st.reads, &st.read_bytes) } else { (&st.writes, &st.write_bytes) };
        n.fetch_add(1, Relaxed);
        b.fetch_add(bytes, Relaxed);
        st.busy_ns.fetch_add(started.elapsed().as_nanos() as u64, Relaxed);
    } else {
        st.other.fetch_add(1, Relaxed);
    }
    Ok(done)
}

fn status_of(e: &IoError, write: bool, volume: &str) -> u16 {
    match e {
        IoError::OutOfRange => LBA_OUT_OF_RANGE,
        IoError::Misaligned => INVALID_FIELD,
        IoError::ReadOnly => NAMESPACE_WRITE_PROTECTED,
        IoError::Unsupported => INVALID_OPCODE,
        IoError::Backend(err) => {
            eprintln!("nvme: volume `{volume}`: {} failed: {err}", if write { "write" } else { "read" });
            if write {
                WRITE_FAULT
            } else {
                UNRECOVERED_READ_ERROR
            }
        }
    }
}

fn flush_all(sh: &Shared) -> Completion {
    for ns in sh.namespaces() {
        let done = flush(&ns);
        if done.status != SUCCESS {
            return done;
        }
    }
    Completion::ok(0)
}

fn flush(ns: &Namespace) -> Completion {
    match ns.volume.flush() {
        Ok(()) => Completion::ok(0),
        Err(e) => Completion::error(status_of(&e, true, ns.volume.name())),
    }
}

fn read_write(sh: &Shared, qp: &mut QueuePair, ns: &Namespace, c: &Command) -> Result<Completion, String> {
    if c.psdt != 0 {
        return Ok(Completion::error(INVALID_FIELD));
    }
    let v = &ns.volume;
    let write = c.opcode == WRITE;
    let slba = c.cdw10 as u64 | (c.cdw11 as u64) << 32;
    let blocks = (c.cdw12 & 0xffff) as u64 + 1;
    let len = (blocks * v.geometry().block_size as u64) as usize;
    if len > qp.data.len() {
        return Ok(Completion::error(INVALID_FIELD));
    }
    if slba.checked_add(blocks).is_none_or(|end| end > v.geometry().blocks()) {
        return Ok(Completion::error(LBA_OUT_OF_RANGE));
    }

    if write {
        if v.read_only() {
            return Ok(Completion::error(NAMESPACE_WRITE_PROTECTED));
        }
        let moved = transfer_status(qp.transfer(c.prp1, c.prp2, len, sh.page(), false))?;
        if moved.status != SUCCESS {
            return Ok(moved);
        }
        if let Err(e) = v.write(slba, &qp.data.as_slice()[..len]) {
            return Ok(Completion::error(status_of(&e, true, v.name())));
        }
        if c.cdw12 & FUA != 0 {
            if let Err(e) = v.flush() {
                return Ok(Completion::error(status_of(&e, true, v.name())));
            }
        }
        Ok(Completion::ok(0))
    } else {
        if let Err(e) = v.read(slba, &mut qp.data.as_mut_slice()[..len]) {
            return Ok(Completion::error(status_of(&e, false, v.name())));
        }
        transfer_status(qp.transfer(c.prp1, c.prp2, len, sh.page(), true))
    }
}

/// Deallocate (TRIM). Ranges are 16 bytes: context attributes, length in
/// blocks, starting LBA.
fn dataset_management(sh: &Shared, qp: &mut QueuePair, ns: &Namespace, c: &Command) -> Result<Completion, String> {
    if c.psdt != 0 {
        return Ok(Completion::error(INVALID_FIELD));
    }
    let deallocate = c.cdw11 & (1 << 2) != 0;
    if !deallocate {
        // Only hints otherwise; nothing to do.
        return Ok(Completion::ok(0));
    }
    let ranges = (c.cdw10 & 0xff) as usize + 1;
    let moved = transfer_status(qp.transfer(c.prp1, c.prp2, ranges * 16, sh.page(), false))?;
    if moved.status != SUCCESS {
        return Ok(moved);
    }
    let v = &ns.volume;
    for r in qp.data.as_slice()[..ranges * 16].chunks(16) {
        let blocks = u32::from_le_bytes(r[4..8].try_into().unwrap()) as u64;
        let slba = u64::from_le_bytes(r[8..16].try_into().unwrap());
        match v.discard(slba, blocks) {
            Ok(()) => {}
            Err(IoError::OutOfRange) => return Ok(Completion::error(LBA_OUT_OF_RANGE)),
            // Deallocation is advisory: a backend that cannot is not an error.
            Err(e) => {
                if let IoError::Backend(err) = &e {
                    eprintln!("nvme: volume `{}`: discard failed: {err}", v.name());
                }
            }
        }
    }
    Ok(Completion::ok(0))
}

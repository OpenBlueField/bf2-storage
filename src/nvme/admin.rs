//! Admin commands: what a Linux host sends to bring a controller up and down
//! (observed with Linux 6.12: Identify, Set Features, the I/O queues, then
//! Async Event Requests and the namespace scan).

use std::sync::Arc;

use super::controller::{HostCq, Runner, Shared, MAX_IO_QUEUES, MAX_NSID};
use super::fw::{CqParams, SqParams};
use super::identify;
use super::queue::{Completion, QueuePair, XferError};
use super::regs::MAX_QUEUE_ENTRIES;
use super::status::*;
use super::Command;

const DELETE_SQ: u8 = 0x00;
const CREATE_SQ: u8 = 0x01;
const GET_LOG_PAGE: u8 = 0x02;
const DELETE_CQ: u8 = 0x04;
const CREATE_CQ: u8 = 0x05;
const IDENTIFY: u8 = 0x06;
const ABORT: u8 = 0x08;
const SET_FEATURES: u8 = 0x09;
const GET_FEATURES: u8 = 0x0a;
const ASYNC_EVENT_REQUEST: u8 = 0x0c;
const KEEP_ALIVE: u8 = 0x18;

const FEATURE_VOLATILE_WRITE_CACHE: u8 = 0x06;
const FEATURE_NUMBER_OF_QUEUES: u8 = 0x07;

/// Identify Controller's AERL + 1.
const MAX_ASYNC_EVENTS: usize = 4;

/// Handle one admin command. `None`: the command stays outstanding (an Async
/// Event Request). `Err`: the queue is broken.
pub fn handle(
    sh: &Arc<Shared>,
    qp: &mut QueuePair,
    c: &Command,
    aer: &mut Vec<u16>,
) -> Result<Option<Completion>, String> {
    let done = match c.opcode {
        IDENTIFY => identify(sh, qp, c)?,
        GET_LOG_PAGE => get_log_page(sh, qp, c)?,
        SET_FEATURES => set_features(sh, c),
        GET_FEATURES => get_features(sh, c),
        CREATE_CQ => create_cq(sh, c),
        CREATE_SQ => create_sq(sh, c),
        DELETE_SQ => delete_sq(sh, c),
        DELETE_CQ => delete_cq(sh, c),
        ASYNC_EVENT_REQUEST => {
            if aer.len() >= MAX_ASYNC_EVENTS {
                Completion::error(ASYNC_EVENT_LIMIT)
            } else {
                // Held until there is an event to report; none is generated yet.
                aer.push(c.cid);
                return Ok(None);
            }
        }
        // Bit 0 set: the command was not aborted. Commands complete in order
        // here, so there is never anything in flight to abort.
        ABORT => Completion::ok(1),
        KEEP_ALIVE => Completion::ok(0),
        _ => Completion::error(INVALID_OPCODE),
    };
    Ok(Some(done))
}

/// Copy `bytes` to the host buffer the command describes.
pub fn to_host(sh: &Shared, qp: &mut QueuePair, c: &Command, bytes: &[u8]) -> Result<Completion, String> {
    if c.psdt != 0 {
        return Ok(Completion::error(INVALID_FIELD));
    }
    if bytes.len() > qp.data.len() {
        return Ok(Completion::error(INVALID_FIELD));
    }
    qp.data.as_mut_slice()[..bytes.len()].copy_from_slice(bytes);
    transfer_status(qp.transfer(c.prp1, c.prp2, bytes.len(), sh.page(), true))
}

/// The NVMe status for a failed transfer; `Err` if the queue itself broke.
pub fn transfer_status(r: Result<(), XferError>) -> Result<Completion, String> {
    match r {
        Ok(()) => Ok(Completion::ok(0)),
        Err(XferError::TooLarge) => Ok(Completion::error(INVALID_FIELD)),
        Err(XferError::BadPrp) => Ok(Completion::error(INVALID_PRP_OFFSET)),
        Err(XferError::Rdma(e)) => Err(e),
    }
}

fn identify(sh: &Shared, qp: &mut QueuePair, c: &Command) -> Result<Completion, String> {
    let cns = c.cdw10 & 0xff;
    let page = match cns {
        0x01 => sh.identify_controller(),
        0x00 => match sh.namespace(c.nsid) {
            Some(ns) => identify::namespace(&namespace_info(&ns)),
            // An inactive but valid nsid reads as zeros.
            None if (1..=MAX_NSID).contains(&c.nsid) => vec![0; identify::PAGE],
            None => return Ok(Completion::error(INVALID_NAMESPACE)),
        },
        0x02 => {
            if c.nsid >= 0xffff_fffe {
                return Ok(Completion::error(INVALID_NAMESPACE));
            }
            identify::active_namespaces(&sh.nsids(), c.nsid)
        }
        0x03 => match sh.namespace(c.nsid) {
            Some(ns) => identify::namespace_descriptors(&namespace_info(&ns)),
            None => return Ok(Completion::error(INVALID_NAMESPACE)),
        },
        _ => return Ok(Completion::error(INVALID_FIELD)),
    };
    to_host(sh, qp, c, &page)
}

fn namespace_info(ns: &super::controller::Namespace) -> identify::Namespace {
    let g = ns.volume.geometry();
    identify::Namespace {
        blocks: g.blocks(),
        block_size: g.block_size,
        read_only: ns.volume.read_only(),
        nguid: ns.nguid,
        eui64: ns.eui64,
    }
}

fn get_log_page(sh: &Shared, qp: &mut QueuePair, c: &Command) -> Result<Completion, String> {
    let lid = c.cdw10 & 0xff;
    let dwords = (((c.cdw11 & 0xffff) << 16) | (c.cdw10 >> 16)) as usize + 1;
    let offset = c.cdw12 as usize | (c.cdw13 as usize) << 32;
    let len = dwords * 4;
    if len > qp.data.len() {
        return Ok(Completion::error(INVALID_FIELD));
    }
    let page = match lid {
        // Error information, SMART / health, firmware slots: nothing to report,
        // so all zeros (a SMART temperature of 0 means "no sensor").
        0x01..=0x03 => vec![0u8; 512],
        // Changed Namespace List; CDW10 bit 15: retain the event.
        0x04 => sh.changed_namespace_log(c.cdw10 & (1 << 15) != 0),
        _ => return Ok(Completion::error(INVALID_LOG_PAGE)),
    };
    // Past the end of the page reads as zeros.
    let mut out = vec![0u8; len];
    if offset < page.len() {
        let n = (page.len() - offset).min(len);
        out[..n].copy_from_slice(&page[offset..offset + n]);
    }
    to_host(sh, qp, c, &out)
}

fn set_features(sh: &Shared, c: &Command) -> Completion {
    let fid = (c.cdw10 & 0xff) as u8;
    let mut st = sh.state();
    match fid {
        FEATURE_NUMBER_OF_QUEUES => {
            let (nsqr, ncqr) = ((c.cdw11 & 0xffff) as u16, (c.cdw11 >> 16) as u16);
            if nsqr == 0xffff || ncqr == 0xffff {
                return Completion::error(INVALID_FIELD);
            }
            let max = MAX_IO_QUEUES - 1;
            let granted = *st.granted.get_or_insert((nsqr.min(max), ncqr.min(max)));
            Completion::ok(granted.0 as u32 | (granted.1 as u32) << 16)
        }
        0x01..=0x0f | 0x80..=0xff => {
            st.features.insert(fid, c.cdw11);
            Completion::ok(0)
        }
        _ => Completion::error(INVALID_FIELD),
    }
}

fn get_features(sh: &Shared, c: &Command) -> Completion {
    let fid = (c.cdw10 & 0xff) as u8;
    let st = sh.state();
    match fid {
        FEATURE_NUMBER_OF_QUEUES => {
            let (s, q) = st.granted.unwrap_or((MAX_IO_QUEUES - 1, MAX_IO_QUEUES - 1));
            Completion::ok(s as u32 | (q as u32) << 16)
        }
        // The write cache is on unless the host turned it off.
        FEATURE_VOLATILE_WRITE_CACHE => Completion::ok(st.features.get(&fid).copied().unwrap_or(1) & 1),
        0x01..=0x0f | 0x80..=0xff => Completion::ok(st.features.get(&fid).copied().unwrap_or(0)),
        _ => Completion::error(INVALID_FIELD),
    }
}

/// (queue id, entries) from CDW10, and whether the id is usable for a new I/O
/// queue given what was granted.
fn queue_args(c: &Command, granted: u16) -> Result<(u16, u32), Completion> {
    let qid = (c.cdw10 & 0xffff) as u16;
    let entries = (c.cdw10 >> 16) + 1;
    if qid == 0 || qid > granted + 1 {
        return Err(Completion::error(INVALID_QID));
    }
    if !(2..=MAX_QUEUE_ENTRIES).contains(&entries) {
        return Err(Completion::error(INVALID_QUEUE_SIZE));
    }
    // CAP.CQR: queues must be physically contiguous.
    if c.cdw11 & 1 == 0 {
        return Err(Completion::error(INVALID_FIELD));
    }
    Ok((qid, entries))
}

fn create_cq(sh: &Arc<Shared>, c: &Command) -> Completion {
    let mut st = sh.state();
    let granted = st.granted.map_or(MAX_IO_QUEUES - 1, |g| g.1);
    let (qid, entries) = match queue_args(c, granted) {
        Ok(a) => a,
        Err(e) => return e,
    };
    if st.cqs.contains_key(&qid) {
        return Completion::error(INVALID_QID);
    }
    let vector = (c.cdw11 >> 16) as u16;
    if vector >= sh.dev.pci().msix {
        return Completion::error(INVALID_VECTOR);
    }
    let interrupts = c.cdw11 & 2 != 0;
    match HostCq::create(sh, &CqParams { qid, base: c.prp1, entries, vector, interrupts }) {
        Ok(cq) => {
            st.cqs.insert(qid, cq);
            Completion::ok(0)
        }
        Err(e) => {
            eprintln!("nvme: create CQ {qid}: {e}");
            Completion::error(INTERNAL_ERROR)
        }
    }
}

fn create_sq(sh: &Arc<Shared>, c: &Command) -> Completion {
    let mut st = sh.state();
    let granted = st.granted.map_or(MAX_IO_QUEUES - 1, |g| g.0);
    let (qid, entries) = match queue_args(c, granted) {
        Ok(a) => a,
        Err(e) => return e,
    };
    if st.sqs.contains_key(&qid) {
        return Completion::error(INVALID_QID);
    }
    let cqid = (c.cdw11 >> 16) as u16;
    let Some(cq) = st.cqs.get(&cqid) else {
        return Completion::error(INVALID_CQ);
    };
    let p = SqParams { qid, base: c.prp1, entries, cq_obj: cq.obj_id };
    match Runner::start(sh, &p, cqid, cq) {
        Ok(r) => {
            st.sqs.insert(qid, r);
            Completion::ok(0)
        }
        Err(e) => {
            eprintln!("nvme: create SQ {qid}: {e}");
            Completion::error(INTERNAL_ERROR)
        }
    }
}

fn delete_sq(sh: &Shared, c: &Command) -> Completion {
    let qid = (c.cdw10 & 0xffff) as u16;
    // Dropping the runner stops its thread and deletes the queue.
    match sh.state().sqs.remove(&qid) {
        Some(r) => {
            drop(r);
            Completion::ok(0)
        }
        None => Completion::error(INVALID_QID),
    }
}

fn delete_cq(sh: &Shared, c: &Command) -> Completion {
    let qid = (c.cdw10 & 0xffff) as u16;
    let mut st = sh.state();
    if !st.cqs.contains_key(&qid) {
        return Completion::error(INVALID_QID);
    }
    if st.sqs.values().any(|r| r.cqid == qid) {
        return Completion::error(INVALID_QUEUE_DELETION);
    }
    st.cqs.remove(&qid);
    Completion::ok(0)
}

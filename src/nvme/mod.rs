//! NVMe controller emulation.
//!
//! - `fw`: the firmware objects (device, queues, memory key, loopback QPs)
//! - `regs`: the controller registers
//! - `queue`: one submission queue's QP pair, data transfer and completions
//! - `prp`: data pointers to host memory segments
//! - `admin`, `io`: the command handlers
//! - `identify`: the Identify data
//! - `controller`: the register state machine that ties them together

pub mod admin;
pub mod controller;
pub mod fw;
pub mod identify;
pub mod io;
pub mod prp;
pub mod queue;
pub mod regs;

/// Status codes: SC | SCT << 8 (NVMe Base Specification 1.4, 4.6.1.2).
pub mod status {
    pub const SUCCESS: u16 = 0x00;
    pub const INVALID_OPCODE: u16 = 0x01;
    pub const INVALID_FIELD: u16 = 0x02;
    pub const INTERNAL_ERROR: u16 = 0x06;
    pub const INVALID_NAMESPACE: u16 = 0x0b;
    pub const INVALID_PRP_OFFSET: u16 = 0x13;
    pub const NAMESPACE_WRITE_PROTECTED: u16 = 0x20;
    pub const LBA_OUT_OF_RANGE: u16 = 0x80;
    // Command specific (SCT 1)
    pub const INVALID_CQ: u16 = 0x100;
    pub const INVALID_QID: u16 = 0x101;
    pub const INVALID_QUEUE_SIZE: u16 = 0x102;
    pub const ASYNC_EVENT_LIMIT: u16 = 0x105;
    pub const INVALID_VECTOR: u16 = 0x108;
    pub const INVALID_LOG_PAGE: u16 = 0x109;
    pub const INVALID_QUEUE_DELETION: u16 = 0x10c;
    // Media and data integrity (SCT 2)
    pub const WRITE_FAULT: u16 = 0x280;
    pub const UNRECOVERED_READ_ERROR: u16 = 0x281;
}

/// A submission queue entry, decoded.
#[derive(Clone, Copy, Debug)]
pub struct Command {
    pub opcode: u8,
    /// PRP or SGL: 0 = PRPs.
    pub psdt: u8,
    pub cid: u16,
    pub nsid: u32,
    pub prp1: u64,
    pub prp2: u64,
    pub cdw10: u32,
    pub cdw11: u32,
    pub cdw12: u32,
    pub cdw13: u32,
}

impl Command {
    pub fn parse(e: &[u8; 64]) -> Command {
        let dw = |i: usize| u32::from_le_bytes(e[i * 4..i * 4 + 4].try_into().unwrap());
        let qw = |i: usize| u64::from_le_bytes(e[i * 4..i * 4 + 8].try_into().unwrap());
        let dw0 = dw(0);
        Command {
            opcode: dw0 as u8,
            psdt: ((dw0 >> 14) & 3) as u8,
            cid: (dw0 >> 16) as u16,
            nsid: dw(1),
            prp1: qw(6),
            prp2: qw(8),
            cdw10: dw(10),
            cdw11: dw(11),
            cdw12: dw(12),
            cdw13: dw(13),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_sqe() {
        let mut e = [0u8; 64];
        e[0] = 0x02; // Read
        e[2..4].copy_from_slice(&0x1234u16.to_le_bytes());
        e[4..8].copy_from_slice(&1u32.to_le_bytes());
        e[24..32].copy_from_slice(&0xdead_b000u64.to_le_bytes());
        e[40..44].copy_from_slice(&7u32.to_le_bytes());
        e[48..52].copy_from_slice(&15u32.to_le_bytes());
        let c = Command::parse(&e);
        assert_eq!((c.opcode, c.cid, c.nsid, c.prp1, c.cdw10, c.cdw12), (2, 0x1234, 1, 0xdead_b000, 7, 15));
        assert_eq!(c.psdt, 0);
    }
}

//! The NVMe controller registers (BAR0), as the firmware mirrors them to us:
//! raw bytes, little-endian, at the offsets the NVMe specification gives.

/// How much of BAR0 we read and write: everything up to and including ACQ.
pub const LEN: usize = 80;

pub const CAP: usize = 0x00;
pub const VS: usize = 0x08;
pub const CC: usize = 0x14;
pub const CSTS: usize = 0x1c;
pub const AQA: usize = 0x24;
pub const ASQ: usize = 0x28;
pub const ACQ: usize = 0x30;

/// Doorbells start at 0x1000; CAP.DSTRD = 0 means 4-byte stride.
pub fn sq_doorbell(qid: u16) -> u32 {
    0x1000 + 2 * qid as u32 * 4
}

pub fn cq_doorbell(qid: u16) -> u32 {
    0x1000 + (2 * qid as u32 + 1) * 4
}

/// Largest queue we accept, entries. CAP.MQES is this minus one.
pub const MAX_QUEUE_ENTRIES: u32 = 128;

/// CAP: MQES, contiguous queues required, 20 s ready timeout, NVM command set,
/// 4 KiB pages only.
pub fn cap() -> u64 {
    let mqes = (MAX_QUEUE_ENTRIES - 1) as u64;
    let cqr = 1u64 << 16;
    let to = 40u64 << 24; // units of 500 ms
    let css_nvm = 1u64 << 37;
    mqes | cqr | to | css_nvm
}

pub const VERSION_1_4: u32 = 0x0001_0400;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Regs(pub [u8; LEN]);

impl Regs {
    pub fn u32(&self, off: usize) -> u32 {
        u32::from_le_bytes(self.0[off..off + 4].try_into().unwrap())
    }

    pub fn u64(&self, off: usize) -> u64 {
        u64::from_le_bytes(self.0[off..off + 8].try_into().unwrap())
    }

    pub fn set_u32(&mut self, off: usize, v: u32) {
        self.0[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }

    pub fn set_u64(&mut self, off: usize, v: u64) {
        self.0[off..off + 8].copy_from_slice(&v.to_le_bytes());
    }

    pub fn cc(&self) -> Cc {
        Cc(self.u32(CC))
    }

    pub fn csts(&self) -> u32 {
        self.u32(CSTS)
    }

    /// (admin SQ entries, admin CQ entries), from AQA's 0's based sizes.
    pub fn admin_sizes(&self) -> (u32, u32) {
        let aqa = self.u32(AQA);
        ((aqa & 0xfff) + 1, ((aqa >> 16) & 0xfff) + 1)
    }
}

impl std::fmt::Debug for Regs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "CC={:08x} CSTS={:08x} AQA={:08x} ASQ={:x} ACQ={:x}",
            self.u32(CC),
            self.u32(CSTS),
            self.u32(AQA),
            self.u64(ASQ),
            self.u64(ACQ)
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Cc(pub u32);

impl Cc {
    pub fn enabled(self) -> bool {
        self.0 & 1 == 1
    }

    /// Host memory page size: 2^(12 + MPS).
    pub fn page_size(self) -> u32 {
        1 << (12 + ((self.0 >> 7) & 0xf))
    }

    /// Shutdown notification: 0 none, 1 normal, 2 abrupt.
    pub fn shutdown(self) -> u32 {
        (self.0 >> 14) & 3
    }
}

pub const CSTS_RDY: u32 = 1;
pub const CSTS_CFS: u32 = 1 << 1;
pub const CSTS_SHST_DONE: u32 = 2 << 2;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cap_matches_what_the_host_saw_from_snap() {
        // SNAP's CAP minus MPSMAX (we offer 4 KiB pages only): MQES 127, CQR,
        // TO 20 s, CSS NVM.
        assert_eq!(cap() & 0xffff, 127);
        assert_eq!((cap() >> 16) & 1, 1);
        assert_eq!((cap() >> 24) & 0xff, 0x28);
        assert_eq!((cap() >> 37) & 1, 1);
    }

    #[test]
    fn decode() {
        let mut r = Regs([0; LEN]);
        r.set_u32(CC, 0x0046_0001); // what Linux writes: EN, IOSQES 6, IOCQES 4
        r.set_u32(AQA, 0x001f_001f);
        assert!(r.cc().enabled());
        assert_eq!(r.cc().page_size(), 4096);
        assert_eq!(r.cc().shutdown(), 0);
        assert_eq!(r.admin_sizes(), (32, 32));
        assert_eq!(sq_doorbell(1), 0x1008);
        assert_eq!(cq_doorbell(1), 0x100c);
    }
}

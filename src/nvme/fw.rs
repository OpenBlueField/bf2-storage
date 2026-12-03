//! The firmware objects behind an emulated NVMe controller.
//!
//! The firmware does the PCIe side: it exposes BAR0, owns the doorbells, fetches
//! submission queue entries from host memory and writes completion entries back.
//! What it needs from us, as DEVX objects:
//!
//! - one NVME_DEVICE_EMULATION object per controller (its registers),
//! - an NVME_CQ / NVME_SQ object for every queue the host creates,
//! - a queue pair per SQ that the firmware delivers SQEs on and we answer on,
//! - a "crossing" memory key through which RDMA reaches host memory.
//!
//! Opcodes, object types and field offsets were learned by observing DEVX
//! traffic on BlueField-2 hardware (see NOTICE); offsets are PRM bit positions
//! (`mlx5::prm`).

use std::sync::Arc;

use super::regs::{self, Regs};
use crate::mlx5::{prm, Context, DevxObj, Qp};

const OP_CREATE_GENERAL_OBJECT: u64 = 0xa00;
const OP_MODIFY_GENERAL_OBJECT: u64 = 0xa01;
const OP_QUERY_GENERAL_OBJECT: u64 = 0xa02;
const OP_QUERY_EMULATED_FUNCTIONS_INFO: u64 = 0xb03;
const OP_CREATE_MKEY: u64 = 0x200;
const OP_RST2INIT_QP: u64 = 0x502;
const OP_INIT2RTR_QP: u64 = 0x503;
const OP_RTR2RTS_QP: u64 = 0x504;

const OBJ_NVME_DEVICE_EMULATION: u64 = 0x06;
const OBJ_NVME_SQ: u64 = 0x07;
const OBJ_NVME_CQ: u64 = 0x09;

/// Firmware event: an object we subscribed to changed (the host wrote CC).
pub const EVENT_OBJECT_CHANGE: u16 = 0x27;

/// General-object commands: a 128-bit header, then the object.
const HDR: usize = 128;
const HDR_BYTES: usize = HDR / 8;

fn header(buf: &mut [u8], opcode: u64, obj_type: u64, obj_id: u32) {
    prm::set(buf, 0, 16, opcode);
    prm::set(buf, 48, 16, obj_type);
    prm::set(buf, 64, 32, obj_id as u64);
}

/// The id the firmware gave a newly created general object.
fn created_id(out: &[u8]) -> u32 {
    prm::get(out, 64, 32) as u32
}

// --- emulated functions --------------------------------------------------------

/// An emulated NVMe PCIe function, as the firmware lists it.
#[derive(Clone, Copy, Debug)]
pub struct Function {
    /// Bus/device/function on the host, e.g. 0x0303 = 03:00.3.
    pub bdf: u16,
    pub vhca_id: u16,
}

impl Function {
    pub fn host_address(&self) -> String {
        format!("{:02x}:{:02x}.{:x}", self.bdf >> 8, (self.bdf >> 3) & 0x1f, self.bdf & 7)
    }
}

/// The NVMe PFs the firmware emulates (mlxconfig NVME_EMULATION_*).
pub fn nvme_functions(ctx: &Context) -> Result<Vec<Function>, String> {
    const ENTRY: usize = 64; // bits per emulated_function_info
    const MAX: usize = 32;
    let mut inp = [0u8; 16];
    let mut out = vec![0u8; 16 + MAX * ENTRY / 8];
    prm::set(&mut inp, 0, 16, OP_QUERY_EMULATED_FUNCTIONS_INFO);
    prm::set(&mut inp, 48, 16, 0); // op_mod 0: NVMe physical functions
    ctx.cmd("query emulated functions", &inp, &mut out)?;
    let n = (prm::get(&out, 112, 16) as usize).min(MAX);
    Ok((0..n)
        .map(|i| {
            let base = 128 + i * ENTRY;
            Function { bdf: prm::get(&out, base, 16) as u16, vhca_id: prm::get(&out, base + 16, 16) as u16 }
        })
        .collect())
}

// --- the device (controller registers) --------------------------------------------

mod dev {
    pub const MODIFY_SELECT: usize = 0;
    pub const VHCA_ID: usize = 80;
    pub const RESOURCES_ON_EMULATION_MANAGER: usize = 97;
    pub const CROSSED_MKEY: usize = 192;
    pub const PCI_DEVICE_ID: usize = 256;
    pub const PCI_VENDOR_ID: usize = 272;
    pub const PCI_SUBSYSTEM_VENDOR_ID: usize = 336;
    pub const PCI_NUM_MSIX: usize = 368;
    pub const REGISTERS: usize = 384;
    /// Size of the object without the registers.
    pub const BYTES: usize = 48;
    /// modify_field_select: the register image (CAP, VS, CSTS).
    pub const SELECT_REGISTERS: u64 = 0x1;
}

#[derive(Clone, Copy, Debug)]
pub struct PciIds {
    pub vendor: u16,
    pub device: u16,
    pub subsystem_vendor: u16,
    pub msix: u16,
}

/// NVME_DEVICE_EMULATION: the controller's register file.
pub struct Device {
    obj: DevxObj,
    id: u32,
    vhca_id: u16,
    crossed_mkey: u32,
    pci: PciIds,
}

impl Device {
    pub fn create(ctx: &Arc<Context>, f: &Function) -> Result<Device, String> {
        let mut inp = vec![0u8; HDR_BYTES + dev::BYTES + regs::LEN];
        let mut out = [0u8; 16];
        header(&mut inp, OP_CREATE_GENERAL_OBJECT, OBJ_NVME_DEVICE_EMULATION, 0);
        prm::set(&mut inp, HDR + dev::VHCA_ID, 16, f.vhca_id as u64);
        prm::set(&mut inp, HDR + dev::RESOURCES_ON_EMULATION_MANAGER, 1, 1);
        let obj = ctx.create("create NVMe device emulation object", &inp, &mut out)?;
        let id = created_id(&out);
        let mut d = Device {
            obj,
            id,
            vhca_id: f.vhca_id,
            crossed_mkey: 0,
            pci: PciIds { vendor: 0, device: 0, subsystem_vendor: 0, msix: 0 },
        };
        let raw = d.query_raw()?;
        let at = |bit, width| prm::get(&raw, HDR + bit, width);
        d.crossed_mkey = at(dev::CROSSED_MKEY, 32) as u32;
        d.pci = PciIds {
            vendor: at(dev::PCI_VENDOR_ID, 16) as u16,
            device: at(dev::PCI_DEVICE_ID, 16) as u16,
            subsystem_vendor: at(dev::PCI_SUBSYSTEM_VENDOR_ID, 16) as u16,
            msix: at(dev::PCI_NUM_MSIX, 16) as u16,
        };
        Ok(d)
    }

    pub fn obj(&self) -> &DevxObj {
        &self.obj
    }

    pub fn pci(&self) -> PciIds {
        self.pci
    }

    fn query_raw(&self) -> Result<Vec<u8>, String> {
        let mut inp = [0u8; HDR_BYTES];
        let mut out = vec![0u8; HDR_BYTES + dev::BYTES + regs::LEN + 64];
        header(&mut inp, OP_QUERY_GENERAL_OBJECT, OBJ_NVME_DEVICE_EMULATION, self.id);
        self.obj.query("query NVMe device emulation object", &inp, &mut out)?;
        Ok(out)
    }

    pub fn registers(&self) -> Result<Regs, String> {
        let raw = self.query_raw()?;
        let at = (HDR + dev::REGISTERS) / 8;
        let mut r = Regs([0; regs::LEN]);
        r.0.copy_from_slice(&raw[at..at + regs::LEN]);
        Ok(r)
    }

    /// Write CAP, VS and CSTS (the firmware takes those three from the image).
    pub fn write_registers(&self, r: &Regs) -> Result<(), String> {
        let mut inp = vec![0u8; HDR_BYTES + dev::BYTES + regs::LEN];
        let mut out = [0u8; 16];
        header(&mut inp, OP_MODIFY_GENERAL_OBJECT, OBJ_NVME_DEVICE_EMULATION, self.id);
        prm::set(&mut inp, HDR + dev::MODIFY_SELECT, 64, dev::SELECT_REGISTERS);
        prm::set(&mut inp, HDR + dev::VHCA_ID, 16, self.vhca_id as u64);
        let at = (HDR + dev::REGISTERS) / 8;
        inp[at..at + regs::LEN].copy_from_slice(&r.0);
        self.obj.modify("write controller registers", &inp, &mut out)
    }

    /// The crossing memory key: an rkey that addresses host memory by its
    /// IOVAs (the addresses in PRPs and queue base registers).
    pub fn crossing_mkey(&self, ctx: &Arc<Context>, pdn: u32) -> Result<(DevxObj, u32), String> {
        const MKC: usize = 128;
        const KEY_7_0: u64 = 0x42;
        let mut inp = [0u8; 272];
        let mut out = [0u8; 16];
        prm::set(&mut inp, 0, 16, OP_CREATE_MKEY);
        let f = |inp: &mut [u8], bit: usize, width: usize, v: u64| prm::set(inp, MKC + bit, width, v);
        f(&mut inp, 3, 3, 1); // access_mode_4_2: with access_mode_1_0 = 2, mode 6 = crossing
        f(&mut inp, 17, 1, 1); // a
        f(&mut inp, 18, 1, 1); // rw
        f(&mut inp, 19, 1, 1); // rr
        f(&mut inp, 20, 1, 1); // lw
        f(&mut inp, 21, 1, 1); // lr
        f(&mut inp, 22, 2, 2); // access_mode_1_0
        f(&mut inp, 32, 24, 0xff_ffff); // qpn: any
        f(&mut inp, 56, 8, KEY_7_0);
        f(&mut inp, 96, 1, 1); // length64: the whole address space
        f(&mut inp, 104, 24, pdn as u64);
        f(&mut inp, 384, 16, self.vhca_id as u64); // crossing_target_vhca_id
        f(&mut inp, 416, 32, self.crossed_mkey as u64); // crossing_target_mkey
        let obj = ctx.create("create crossing mkey", &inp, &mut out)?;
        let index = prm::get(&out, 72, 24) as u32;
        Ok((obj, index << 8 | KEY_7_0 as u32))
    }
}

// --- queues ---------------------------------------------------------------------------

mod q {
    pub const MODIFY_SELECT: usize = 0;
    pub const DEVICE_EMULATION_ID: usize = 64;
    pub const INTERRUPT_DISABLED: usize = 128;
    pub const NETWORK_STATE: usize = 128;
    pub const QPN: usize = 136;
    pub const MSIX_VECTOR: usize = 184;
    pub const BASE_ADDR: usize = 192;
    pub const LOG_ENTRY_SIZE: usize = 264;
    pub const NUM_OF_ENTRIES: usize = 272;
    pub const DOORBELL_OFFSET: usize = 288;
    pub const CQ_PERIOD: usize = 324;
    pub const CQ_MAX_COUNT: usize = 336;
    pub const SQ_CQ_ID: usize = 416;
    pub const BYTES: usize = 256;
    /// modify_field_select on NVME_SQ: network_state and qpn.
    pub const SELECT_NETWORK: u64 = 0x3;
}

pub struct CqParams {
    pub qid: u16,
    pub base: u64,
    pub entries: u32,
    pub vector: u16,
    pub interrupts: bool,
}

/// NVME_CQ. The firmware writes our completions into the host's queue and
/// raises its interrupt.
pub fn create_cq(ctx: &Arc<Context>, dev: &Device, p: &CqParams) -> Result<(DevxObj, u32), String> {
    let mut inp = vec![0u8; HDR_BYTES + q::BYTES];
    let mut out = [0u8; 16];
    header(&mut inp, OP_CREATE_GENERAL_OBJECT, OBJ_NVME_CQ, 0);
    let mut f = |bit: usize, width: usize, v: u64| prm::set(&mut inp, HDR + bit, width, v);
    f(q::DEVICE_EMULATION_ID, 32, dev.id as u64);
    f(q::INTERRUPT_DISABLED, 1, !p.interrupts as u64);
    f(q::MSIX_VECTOR, 8, p.vector as u64);
    f(q::BASE_ADDR, 64, p.base);
    f(q::LOG_ENTRY_SIZE, 8, 4); // 16-byte entries
    f(q::NUM_OF_ENTRIES, 16, p.entries as u64);
    f(q::DOORBELL_OFFSET, 32, regs::cq_doorbell(p.qid) as u64);
    if p.qid != 0 {
        // Interrupt moderation, as SNAP sets it on I/O queues.
        f(q::CQ_PERIOD, 12, 3);
        f(q::CQ_MAX_COUNT, 16, 6);
    }
    let obj = ctx.create(&format!("create NVMe CQ {}", p.qid), &inp, &mut out)?;
    Ok((obj, created_id(&out)))
}

pub struct SqParams {
    pub qid: u16,
    pub base: u64,
    pub entries: u32,
    /// The CQ's firmware object id (not its NVMe queue id).
    pub cq_obj: u32,
}

/// NVME_SQ. The firmware fetches the host's entries and sends them to the QP
/// we connect with [`connect_sq`].
pub fn create_sq(ctx: &Arc<Context>, dev: &Device, p: &SqParams) -> Result<(DevxObj, u32), String> {
    let mut inp = vec![0u8; HDR_BYTES + q::BYTES];
    let mut out = [0u8; 16];
    header(&mut inp, OP_CREATE_GENERAL_OBJECT, OBJ_NVME_SQ, 0);
    let mut f = |bit: usize, width: usize, v: u64| prm::set(&mut inp, HDR + bit, width, v);
    f(q::DEVICE_EMULATION_ID, 32, dev.id as u64);
    f(q::BASE_ADDR, 64, p.base);
    f(q::LOG_ENTRY_SIZE, 8, 6); // 64-byte entries
    f(q::NUM_OF_ENTRIES, 16, p.entries as u64);
    f(q::DOORBELL_OFFSET, 32, regs::sq_doorbell(p.qid) as u64);
    f(q::SQ_CQ_ID, 32, p.cq_obj as u64);
    let obj = ctx.create(&format!("create NVMe SQ {}", p.qid), &inp, &mut out)?;
    Ok((obj, created_id(&out)))
}

/// Point the SQ at the firmware-side QP and start (state 1) or stop (state 2) it.
pub fn set_sq_network(sq: &DevxObj, sq_id: u32, qpn: u32, state: u64) -> Result<(), String> {
    let mut inp = vec![0u8; HDR_BYTES + q::BYTES];
    let mut out = [0u8; 16];
    header(&mut inp, OP_MODIFY_GENERAL_OBJECT, OBJ_NVME_SQ, sq_id);
    prm::set(&mut inp, HDR + q::MODIFY_SELECT, 64, q::SELECT_NETWORK);
    prm::set(&mut inp, HDR + q::NETWORK_STATE, 4, state);
    prm::set(&mut inp, HDR + q::QPN, 24, qpn as u64);
    sq.modify("connect NVMe SQ", &inp, &mut out)
}

// --- loopback queue pairs ---------------------------------------------------------------

/// Connect two RC QPs on this device to each other, without addresses
/// (force-loopback), through the RESET -> INIT -> RTR -> RTS transitions.
pub fn connect_loopback(a: &Qp, b: &Qp) -> Result<(), String> {
    const PSN: u64 = 0x4242;
    let cmd = |op: u64, qp: &Qp| {
        let mut inp = vec![0u8; 272];
        prm::set(&mut inp, 0, 16, op);
        prm::set(&mut inp, 72, 24, qp.num() as u64);
        inp
    };
    for qp in [a, b] {
        let mut inp = cmd(OP_RST2INIT_QP, qp);
        prm::set(&mut inp, 211, 2, 3); // pm_state: migrated
        prm::set(&mut inp, 680, 8, 1); // primary_address_path.vhca_port_num
        prm::set(&mut inp, 1360, 1, 1); // rre
        prm::set(&mut inp, 1361, 1, 1); // rwe
        qp.modify("QP RST2INIT", &inp)?;
    }
    for (qp, peer) in [(a, b), (b, a)] {
        let mut inp = cmd(OP_INIT2RTR_QP, qp);
        prm::set(&mut inp, 256, 3, 3); // mtu 1 KiB
        prm::set(&mut inp, 259, 5, 30); // log_msg_max
        prm::set(&mut inp, 360, 24, peer.num() as u64); // remote_qpn
        prm::set(&mut inp, 384, 1, 1); // primary_address_path.fl: force loopback
        prm::set(&mut inp, 1352, 3, 4); // log_rra_max
        prm::set(&mut inp, 1379, 5, 12); // min_rnr_nak
        prm::set(&mut inp, 1384, 24, PSN); // next_rcv_psn
        qp.modify("QP INIT2RTR", &inp)?;
    }
    for qp in [a, b] {
        let mut inp = cmd(OP_RTR2RTS_QP, qp);
        prm::set(&mut inp, 448, 5, 14); // primary_address_path.ack_timeout
        prm::set(&mut inp, 1096, 3, 4); // log_sra_max
        prm::set(&mut inp, 1101, 3, 7); // retry_count
        prm::set(&mut inp, 1104, 3, 7); // rnr_retry
        prm::set(&mut inp, 1160, 24, PSN); // next_send_psn
        qp.modify("QP RTR2RTS", &inp)?;
    }
    Ok(())
}

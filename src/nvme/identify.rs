//! The Identify data structures: what the host learns when it asks the
//! controller and its namespaces who they are.
//!
//! The daemon answers Identify itself, so everything here -- model, serial,
//! firmware revision, NQN, namespace IDs, the features advertised -- is ours to
//! choose. Only the PCI IDs (`vid`, `ssvid`) are not: they come from the
//! firmware's NV config and must match what the host sees in config space.
//!
//! Byte offsets are from the NVMe Base Specification 1.4, Figures 247 (Identify
//! Controller), 249 (Identify Namespace) and 251 (Namespace Identification
//! Descriptor).

pub const PAGE: usize = 4096;

pub const MODEL_LEN: usize = 40;
pub const SERIAL_LEN: usize = 20;
pub const FIRMWARE_LEN: usize = 8;
/// Linux takes an NQN only if it is shorter than 223 bytes.
pub const NQN_LEN: usize = 222;

pub const DEFAULT_MODEL: &str = "BF2 Storage";

/// Who the controller says it is. Shown by `nvme list`, `lsblk -o MODEL,SERIAL`,
/// `smartctl`, and in `/dev/disk/by-id/nvme-<model>_<serial>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub model: String,
    pub serial: String,
    pub firmware: String,
    pub subnqn: String,
}

impl Identity {
    /// Fill in what was not configured. The default serial is derived from the
    /// machine id and the function name, so it is stable across restarts and
    /// differs between functions (identical serials would make the host treat
    /// two controllers as paths to one).
    pub fn resolve(
        function: &str,
        model: Option<&str>,
        serial: Option<&str>,
        firmware: Option<&str>,
        subnqn: Option<&str>,
        machine_id: Option<&str>,
    ) -> Result<Identity, String> {
        let serial = match serial {
            Some(s) => s.to_string(),
            None => {
                let id = machine_id
                    .map(str::trim)
                    .filter(|m| !m.is_empty())
                    .ok_or("no machine id to derive a serial from; set `serial`")?;
                format!("BF2S{:016X}", fnv1a(0, &[id.as_bytes(), function.as_bytes()]))
            }
        };
        let subnqn = match subnqn {
            Some(n) => n.to_string(),
            None => {
                let tail: String =
                    serial.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
                format!("nqn.2026-12.com.github.openbluefield:bf2-storage:{tail}")
            }
        };
        let firmware = firmware.map(str::to_string).unwrap_or_else(|| {
            let v = env!("CARGO_PKG_VERSION");
            v[..v.len().min(FIRMWARE_LEN)].to_string()
        });
        let id = Identity { model: model.unwrap_or(DEFAULT_MODEL).to_string(), serial, firmware, subnqn };
        id.check()?;
        Ok(id)
    }

    pub fn check(&self) -> Result<(), String> {
        check_text("model", &self.model, MODEL_LEN)?;
        check_text("serial", &self.serial, SERIAL_LEN)?;
        check_text("firmware", &self.firmware, FIRMWARE_LEN)?;
        check_text("subnqn", &self.subnqn, NQN_LEN)?;
        if !self.subnqn.starts_with("nqn.") {
            return Err(format!("subnqn `{}` must start with `nqn.`", self.subnqn));
        }
        Ok(())
    }
}

/// The text fields are fixed-width, space-padded, printable ASCII.
pub fn check_text(what: &str, value: &str, max: usize) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!("{what} is empty"));
    }
    if value.len() > max {
        return Err(format!("{what} `{value}` is {} characters; at most {max} fit", value.len()));
    }
    if let Some(c) = value.chars().find(|c| !(' '..='~').contains(c)) {
        return Err(format!("{what} `{value}` contains {c:?}; only printable ASCII is allowed"));
    }
    if value.starts_with(' ') || value.ends_with(' ') {
        return Err(format!("{what} `{value}` starts or ends with a space"));
    }
    Ok(())
}

/// Controller-wide facts for Identify Controller, beyond the identity.
pub struct Controller<'a> {
    pub identity: &'a Identity,
    /// PCI vendor / subsystem vendor ID, as the firmware reports them.
    pub vid: u16,
    pub ssvid: u16,
    pub cntlid: u16,
    /// Max transfer size as a power of two in units of 4 KiB pages; 0 = no limit.
    pub mdts: u8,
    /// Highest namespace id the host may use.
    pub nn: u32,
    /// Some namespace supports Dataset Management (TRIM).
    pub dsm: bool,
    /// Writes may sit in a volatile cache until Flush; makes the host send Flush.
    pub volatile_write_cache: bool,
    pub sgl: bool,
}

/// CNS 01h.
pub fn controller(c: &Controller) -> Vec<u8> {
    let mut d = vec![0u8; PAGE];
    put_u16(&mut d, 0, c.vid);
    put_u16(&mut d, 2, c.ssvid);
    put_text(&mut d, 4, SERIAL_LEN, &c.identity.serial);
    put_text(&mut d, 24, MODEL_LEN, &c.identity.model);
    put_text(&mut d, 64, FIRMWARE_LEN, &c.identity.firmware);
    d[72] = 0; // RAB: arbitration burst 2^0
    d[77] = c.mdts;
    put_u16(&mut d, 78, c.cntlid);
    put_u32(&mut d, 80, 0x0001_0400); // VER 1.4
    put_u32(&mut d, 92, 1 << 8); // OAES: Namespace Attribute Changed notices
    d[111] = 1; // CNTRLTYPE: I/O controller
    d[258] = 3; // ACL: 4 concurrent Aborts (0's based)
    d[259] = 3; // AERL: 4 outstanding Async Event Requests (0's based)
    d[260] = 0b011; // FRMW: one slot, read-only
    d[512] = 0x66; // SQES: 64-byte entries
    d[513] = 0x44; // CQES: 16-byte entries
    put_u32(&mut d, 516, c.nn);
    put_u16(&mut d, 520, if c.dsm { 1 << 2 } else { 0 }); // ONCS
    // VWC: bit 0 present; bits 2:1 = 10b, Flush to all namespaces (FFFFFFFFh) not supported.
    d[525] = 0b100 | c.volatile_write_cache as u8;
    put_u32(&mut d, 536, c.sgl as u32); // SGLS: supported, no alignment requirement
    // SUBNQN is a NUL-terminated string, not a space-padded field like the
    // others: Linux ignores one without a NUL in its first 223 bytes.
    d[768..768 + c.identity.subnqn.len()].copy_from_slice(c.identity.subnqn.as_bytes());
    // Power state 0 (2048..2080): max power 25.00 W, in centiwatts.
    put_u16(&mut d, 2048, 2500);
    d
}

/// Per-namespace facts for Identify Namespace.
pub struct Namespace {
    pub blocks: u64,
    pub block_size: u32,
    pub read_only: bool,
    pub nguid: [u8; 16],
    pub eui64: [u8; 8],
}

/// CNS 00h.
pub fn namespace(ns: &Namespace) -> Vec<u8> {
    let mut d = vec![0u8; PAGE];
    put_u64(&mut d, 0, ns.blocks); // NSZE
    put_u64(&mut d, 8, ns.blocks); // NCAP
    put_u64(&mut d, 16, ns.blocks); // NUSE
    d[25] = 0; // NLBAF: one LBA format (0's based)
    d[26] = 0; // FLBAS: format 0, no metadata
    d[99] = ns.read_only as u8; // NSATTR bit 0: write protected (Linux marks the disk read-only)
    d[104..120].copy_from_slice(&ns.nguid);
    d[120..128].copy_from_slice(&ns.eui64);
    // LBAF0: no metadata, LBADS = log2(block size), relative performance best.
    put_u32(&mut d, 128, ns.block_size.trailing_zeros() << 16);
    d
}

/// CNS 03h: the namespace's identifiers as a descriptor list.
pub fn namespace_descriptors(ns: &Namespace) -> Vec<u8> {
    let mut d = vec![0u8; PAGE];
    d[0] = 1; // NIDT: EUI-64
    d[1] = 8;
    d[4..12].copy_from_slice(&ns.eui64);
    d[12] = 2; // NIDT: NGUID
    d[13] = 16;
    d[16..32].copy_from_slice(&ns.nguid);
    d[32] = 3; // NIDT: UUID
    d[33] = 16;
    d[36..52].copy_from_slice(&uuid(&ns.nguid));
    d
}

/// A UUID for the namespace, from its NGUID: RFC 9562 version 8 (custom).
/// Linux prefers it over the NGUID for /dev/disk/by-id and `wwid`.
pub fn uuid(nguid: &[u8; 16]) -> [u8; 16] {
    let mut u = *nguid;
    u[6] = (u[6] & 0x0f) | 0x80;
    u[8] = (u[8] & 0x3f) | 0x80;
    u
}

/// CNS 02h: active namespace ids greater than `after`, ascending, at most 1024.
pub fn active_namespaces(nsids: &[u32], after: u32) -> Vec<u8> {
    let mut ids: Vec<u32> = nsids.iter().copied().filter(|&n| n > after).collect();
    ids.sort_unstable();
    let mut d = vec![0u8; PAGE];
    for (i, id) in ids.into_iter().take(PAGE / 4).enumerate() {
        put_u32(&mut d, i * 4, id);
    }
    d
}

/// Stable namespace ids (NGUID, EUI-64) for a volume on a controller: same
/// inputs, same ids, so `/dev/disk/by-id/` links survive restarts.
pub fn namespace_ids(serial: &str, volume: &str) -> ([u8; 16], [u8; 8]) {
    let parts: [&[u8]; 2] = [serial.as_bytes(), volume.as_bytes()];
    let mut nguid = [0u8; 16];
    nguid[..8].copy_from_slice(&fnv1a(1, &parts).to_be_bytes());
    nguid[8..].copy_from_slice(&fnv1a(2, &parts).to_be_bytes());
    let mut eui64 = fnv1a(3, &parts).to_be_bytes();
    // A locally administered EUI-64: we own no OUI.
    eui64[0] = (eui64[0] & 0xfc) | 0x02;
    (nguid, eui64)
}

/// FNV-1a over the parts, separated so ("ab","c") and ("a","bc") differ.
fn fnv1a(seed: u8, parts: &[&[u8]]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut eat = |b: u8| {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    };
    eat(seed);
    for p in parts {
        p.iter().for_each(|&b| eat(b));
        eat(0xff);
    }
    h
}

fn put_text(d: &mut [u8], off: usize, len: usize, s: &str) {
    let field = &mut d[off..off + len];
    field.fill(b' ');
    field[..s.len()].copy_from_slice(s.as_bytes());
}

fn put_u16(d: &mut [u8], off: usize, v: u16) {
    d[off..off + 2].copy_from_slice(&v.to_le_bytes());
}

fn put_u32(d: &mut [u8], off: usize, v: u32) {
    d[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

fn put_u64(d: &mut [u8], off: usize, v: u64) {
    d[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity() -> Identity {
        Identity::resolve("nvme0", Some("My Disk"), Some("SN123"), None, None, None).unwrap()
    }

    #[test]
    fn controller_fields_land_where_the_spec_puts_them() {
        let id = identity();
        let d = controller(&Controller {
            identity: &id,
            vid: 0x15b3,
            ssvid: 0x15b3,
            cntlid: 0,
            mdts: 5,
            nn: 1024,
            dsm: true,
            volatile_write_cache: true,
            sgl: false,
        });
        assert_eq!(d.len(), PAGE);
        assert_eq!(&d[0..2], &[0xb3, 0x15]);
        assert_eq!(&d[4..24], b"SN123               ");
        assert_eq!(&d[24..64], format!("{:<40}", "My Disk").as_bytes());
        assert_eq!(&d[64..72], format!("{:<8}", env!("CARGO_PKG_VERSION")).as_bytes());
        assert_eq!(d[77], 5);
        assert_eq!(&d[80..84], &[0x00, 0x04, 0x01, 0x00]);
        assert_eq!((d[512], d[513]), (0x66, 0x44));
        assert_eq!(u32::from_le_bytes(d[516..520].try_into().unwrap()), 1024);
        assert_eq!(d[520], 4);
        assert_eq!(d[525], 0b101);
        let nqn = "nqn.2026-12.com.github.openbluefield:bf2-storage:SN123";
        assert_eq!(&d[768..768 + nqn.len()], nqn.as_bytes());
        assert!(d[768 + nqn.len()..1024].iter().all(|&b| b == 0), "SUBNQN must be NUL-padded");
    }

    #[test]
    fn namespace_fields() {
        let (nguid, eui64) = namespace_ids("SN123", "vm1");
        let ns = Namespace { blocks: 1 << 20, block_size: 4096, read_only: true, nguid, eui64 };
        let d = namespace(&ns);
        assert_eq!(u64::from_le_bytes(d[0..8].try_into().unwrap()), 1 << 20);
        assert_eq!(d[99], 1);
        assert_eq!(d[130], 12, "LBADS = log2(4096)");
        assert_eq!(&d[104..120], &nguid);

        let l = namespace_descriptors(&ns);
        assert_eq!((l[0], l[1], l[12], l[13]), (1, 8, 2, 16));
        assert_eq!(&l[16..32], &nguid);
        assert_eq!((l[32], l[33]), (3, 16));
        let u = &l[36..52];
        assert_eq!((u[6] >> 4, u[8] >> 6), (8, 0b10), "version 8, RFC variant");
        assert!(l[52..].iter().all(|&b| b == 0), "list ends with a zero descriptor");
    }

    #[test]
    fn ids_are_stable_and_distinct() {
        assert_eq!(namespace_ids("S", "vm1"), namespace_ids("S", "vm1"));
        assert_ne!(namespace_ids("S", "vm1"), namespace_ids("S", "vm2"));
        assert_ne!(namespace_ids("S", "vm1"), namespace_ids("T", "vm1"));
        assert_eq!(namespace_ids("S", "vm1").1[0] & 0x03, 0x02);
    }

    #[test]
    fn default_serial_is_per_machine_and_function() {
        let a = Identity::resolve("nvme0", None, None, None, None, Some("0123abcd\n")).unwrap();
        let b = Identity::resolve("nvme1", None, None, None, None, Some("0123abcd")).unwrap();
        assert_eq!(a.serial.len(), SERIAL_LEN);
        assert!(a.serial.starts_with("BF2S"));
        assert_ne!(a.serial, b.serial);
        assert_eq!(a.model, DEFAULT_MODEL);
        assert!(Identity::resolve("nvme0", None, None, None, None, None).is_err());
    }

    #[test]
    fn text_fields_are_checked() {
        let bad = |m: &str, s: &str| Identity::resolve("nvme0", Some(m), Some(s), None, None, None).unwrap_err();
        assert!(bad(&"x".repeat(41), "S").contains("at most 40"));
        assert!(bad("M", "ä").contains("printable ASCII"));
        assert!(bad(" M", "S").contains("space"));
        let e = Identity::resolve("nvme0", None, Some("S"), None, Some("iqn.x"), None).unwrap_err();
        assert!(e.contains("nqn."), "{e}");
    }

    #[test]
    fn active_list_is_sorted_and_filtered() {
        let d = active_namespaces(&[5, 1, 3], 1);
        assert_eq!(&d[0..12], &[3, 0, 0, 0, 5, 0, 0, 0, 0, 0, 0, 0]);
    }
}

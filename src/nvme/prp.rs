//! Physical Region Pages: where in host memory a command's data lives.
//!
//! PRP1 points at the first piece (it may start mid-page). If the data spans
//! two pages, PRP2 is the second page; if more, PRP2 points at a list of page
//! addresses, whose last entry chains to the next list page when one page of
//! entries is not enough (NVMe Base Specification 1.4, 4.3).
//!
//! The result is a list of host segments; physically contiguous pages are
//! merged so each segment can be one RDMA operation.

/// Why a PRP could not be followed. Maps to NVMe "Invalid PRP Offset" (or a
/// data transfer error when the list could not be read).
#[derive(Debug, PartialEq, Eq)]
pub enum PrpError {
    /// A PRP entry other than PRP1 is not page aligned.
    BadOffset,
    /// Reading a PRP list from host memory failed.
    ListRead(String),
}

/// One contiguous piece of host memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Segment {
    pub addr: u64,
    pub len: u32,
}

/// Largest merged segment; keeps each RDMA operation a reasonable size.
const MAX_SEGMENT: u64 = 1 << 20;

/// Resolve `len` bytes described by `prp1`/`prp2`. `read_list(addr, n)` reads
/// `n` 8-byte PRP entries from host memory at `addr`.
pub fn segments(
    prp1: u64,
    prp2: u64,
    len: usize,
    page: u32,
    mut read_list: impl FnMut(u64, usize) -> Result<Vec<u64>, String>,
) -> Result<Vec<Segment>, PrpError> {
    let page = page as u64;
    let mut pages: Vec<(u64, u64)> = Vec::new(); // (addr, len)
    let first = (page - prp1 % page).min(len as u64);
    pages.push((prp1, first));
    let mut rest = len as u64 - first;

    if rest > 0 && rest <= page {
        if prp2 % page != 0 {
            return Err(PrpError::BadOffset);
        }
        pages.push((prp2, rest));
        rest = 0;
    }

    let mut list = prp2;
    while rest > 0 {
        // Entries left in this list page; PRP2 itself may point mid-page.
        let room = ((page - list % page) / 8) as usize;
        let needed = rest.div_ceil(page) as usize;
        let chained = needed > room;
        let take = if chained { room } else { needed };
        let entries = read_list(list, take).map_err(PrpError::ListRead)?;
        let data = if chained { &entries[..take - 1] } else { &entries[..] };
        for &e in data {
            if e % page != 0 {
                return Err(PrpError::BadOffset);
            }
            let n = rest.min(page);
            pages.push((e, n));
            rest -= n;
        }
        if chained {
            list = entries[take - 1];
            if list % 8 != 0 {
                return Err(PrpError::BadOffset);
            }
        }
    }

    let mut out: Vec<Segment> = Vec::new();
    for (addr, n) in pages {
        match out.last_mut() {
            Some(s) if s.addr + s.len as u64 == addr && s.len as u64 + n <= MAX_SEGMENT => s.len += n as u32,
            _ => out.push(Segment { addr, len: n as u32 }),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: u32 = 4096;

    fn no_list(_: u64, _: usize) -> Result<Vec<u64>, String> {
        panic!("no PRP list expected")
    }

    fn seg(addr: u64, len: u32) -> Segment {
        Segment { addr, len }
    }

    #[test]
    fn within_one_page() {
        assert_eq!(segments(0x10_0200, 0, 512, P, no_list).unwrap(), [seg(0x10_0200, 512)]);
        assert_eq!(segments(0x10_0000, 0, 4096, P, no_list).unwrap(), [seg(0x10_0000, 4096)]);
    }

    #[test]
    fn two_pages_use_prp2_directly() {
        // Not contiguous: two segments.
        assert_eq!(
            segments(0x10_0800, 0x50_0000, 4096, P, no_list).unwrap(),
            [seg(0x10_0800, 2048), seg(0x50_0000, 2048)]
        );
        // Contiguous: merged.
        assert_eq!(segments(0x10_0000, 0x10_1000, 8192, P, no_list).unwrap(), [seg(0x10_0000, 8192)]);
        assert_eq!(segments(0x10_0000, 0x50_0004, 8192, P, no_list), Err(PrpError::BadOffset));
    }

    #[test]
    fn list_of_scattered_pages() {
        // 64 KiB: PRP1 + 15 list entries, as Linux sends for 64 KiB (120-byte list read).
        let pages: Vec<u64> = (1..16u64).map(|i| 0x100_0000 + i * 0x2000).collect();
        let mut reads = Vec::new();
        let s = segments(0x10_0000, 0x77_0000, 64 << 10, P, |addr, n| {
            reads.push((addr, n));
            Ok(pages[..n].to_vec())
        })
        .unwrap();
        assert_eq!(reads, [(0x77_0000, 15)]);
        assert_eq!(s.len(), 16);
        assert_eq!(s.iter().map(|s| s.len as usize).sum::<usize>(), 64 << 10);
    }

    #[test]
    fn list_pages_chain() {
        // 2 MiB = 512 pages: PRP1 + 511 entries; a list page holds 512 entries,
        // but this list starts 8 entries before the end of its page.
        let start = 0x77_0000 + P as u64 - 8 * 8;
        let mut next_page = 0x200_0000u64;
        let mut reads = Vec::new();
        let s = segments(0x10_0000, start, 2 << 20, P, |addr, n| {
            reads.push((addr, n));
            Ok((0..n)
                .map(|_| {
                    next_page += 0x2000; // never contiguous
                    next_page
                })
                .collect::<Vec<_>>()
                .into_iter()
                .enumerate()
                .map(|(i, a)| if addr == start && i == n - 1 { 0x88_0000 } else { a })
                .collect())
        })
        .unwrap();
        // 8 entries in the first list page (7 data + chain), then 504 data entries.
        assert_eq!(reads, [(start, 8), (0x88_0000, 504)]);
        assert_eq!(s.iter().map(|s| s.len as usize).sum::<usize>(), 2 << 20);
        assert_eq!(s.len(), 1 + 7 + 504);
    }

    #[test]
    fn contiguous_list_merges_up_to_the_cap() {
        let s = segments(0x10_0000, 0x77_0000, 2 << 20, P, |_, n| {
            Ok((1..=n as u64).map(|i| 0x10_0000 + i * P as u64).collect())
        })
        .unwrap();
        assert_eq!(s, [seg(0x10_0000, 1 << 20), seg(0x20_0000, 1 << 20)]);
    }

    #[test]
    fn misaligned_list_entry() {
        let e = segments(0x10_0000, 0x77_0000, 16384, P, |_, n| Ok(vec![0x20_0010; n])).unwrap_err();
        assert_eq!(e, PrpError::BadOffset);
    }
}

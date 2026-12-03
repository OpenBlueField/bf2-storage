//! Firmware command layouts ("PRM" style): big-endian dwords, bit 0 is the most
//! significant bit of dword 0. Field offsets below are given in that numbering.

/// Set `width` bits at `bit` to the low bits of `v`.
pub fn set(buf: &mut [u8], bit: usize, width: usize, v: u64) {
    for i in 0..width {
        let pos = bit + width - 1 - i;
        let mask = 0x80u8 >> (pos % 8);
        if (v >> i) & 1 == 1 {
            buf[pos / 8] |= mask;
        } else {
            buf[pos / 8] &= !mask;
        }
    }
}

pub fn get(buf: &[u8], bit: usize, width: usize) -> u64 {
    (0..width).fold(0u64, |v, i| {
        let pos = bit + i;
        (v << 1) | ((buf[pos / 8] >> (7 - pos % 8)) & 1) as u64
    })
}

/// Status and syndrome of a failed command, from its output.
pub fn status(out: &[u8]) -> (u8, u32) {
    if out.len() < 8 {
        return (0, 0);
    }
    (out[0], u32::from_be_bytes([out[4], out[5], out[6], out[7]]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_matches_the_prm_convention() {
        let mut b = [0u8; 8];
        set(&mut b, 0, 16, 0xa00);
        assert_eq!(&b[..2], &[0x0a, 0x00]);
        set(&mut b, 48, 16, 0x6);
        assert_eq!(&b[6..8], &[0x00, 0x06]);
        set(&mut b, 17, 1, 1);
        assert_eq!(b[2], 0x40);
        assert_eq!(get(&b, 0, 16), 0xa00);
        assert_eq!(get(&b, 17, 1), 1);
        set(&mut b, 17, 1, 0);
        assert_eq!(b[2], 0);
    }

    #[test]
    fn wide_fields() {
        let mut b = [0u8; 16];
        set(&mut b, 64, 64, 0x0102_0304_0506_0708);
        assert_eq!(&b[8..], &[1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(get(&b, 64, 64), 0x0102_0304_0506_0708);
        set(&mut b, 3, 24, 0xabcdef);
        assert_eq!(get(&b, 3, 24), 0xabcdef);
    }
}

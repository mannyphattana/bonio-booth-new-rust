//! The DNP DS-RX1 driver's own block inside DEVMODE, where the 2-inch cut really lives.
//!
//! Ported from the v2 app (hardware/dnp_devmode.rs).
//!
//! Read from the driver files (v1.1.1.0 for Windows 7/8/10 and v1.2.3.0 for Windows 11, both
//! the same here): the driver's renderer (DSRX1rn.dll) takes the cut from its plugin block,
//! signed "TFSM", not from the CUTTERCONTROL feature Windows shows. Only the driver's Printing
//! Preferences window copies one into the other, so setting the feature alone prints uncut.
//! With the cut on, the driver's language monitor sends the printer `CNTRL CUTTER 120`.
//!
//! The block: 12-byte header (size 0x7C, "TFSM", version 4), then the plugin's settings;
//! the cut is a 0 / 1 dword at +0x78.

/// DEVMODEW.dmSize and DEVMODEW.dmDriverExtra: the public part's size, then the driver's.
const DM_SIZE_AT: usize = 0x44;
const DM_DRIVER_EXTRA_AT: usize = 0x46;

const BLOCK_SIZE: usize = 0x7C;
const SIGNATURE: &[u8; 4] = b"TFSM";
const CUT_AT: usize = 0x78;

fn u16_at(b: &[u8], at: usize) -> Option<usize> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?) as usize)
}

/// Where the block starts in this DEVMODE, if it is a DS-RX1 one.
fn block(devmode: &[u8]) -> Option<usize> {
    let start = u16_at(devmode, DM_SIZE_AT)?;
    let end = (start + u16_at(devmode, DM_DRIVER_EXTRA_AT)?).min(devmode.len());
    let header = [&(BLOCK_SIZE as u32).to_le_bytes()[..], SIGNATURE].concat();
    (start..end.checked_sub(BLOCK_SIZE)? + 1).find(|&at| devmode[at..at + 8] == header[..])
}

/// The cut this DEVMODE asks for; None when it is not the DS-RX1 driver's.
pub fn cut(devmode: &[u8]) -> Option<bool> {
    let at = block(devmode)? + CUT_AT;
    Some(devmode[at..at + 4] != [0; 4])
}

/// Sets the cut; false (and nothing changed) when this is not the DS-RX1 driver's DEVMODE.
pub fn set_cut(devmode: &mut [u8], on: bool) -> bool {
    let Some(at) = block(devmode).map(|b| b + CUT_AT) else { return false };
    devmode[at..at + 4].copy_from_slice(&(on as u32).to_le_bytes());
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A DEVMODEW (220 bytes) whose driver part has Unidrv's own bytes, then the DNP block.
    fn devmode(with_block: bool) -> Vec<u8> {
        let public = 0xDC;
        let mut extra = vec![0xAB; 0x40];
        if with_block {
            let mut b = vec![0u8; BLOCK_SIZE];
            b[..4].copy_from_slice(&(BLOCK_SIZE as u32).to_le_bytes());
            b[4..8].copy_from_slice(SIGNATURE);
            b[8..12].copy_from_slice(&4u32.to_le_bytes());
            extra.extend(b);
        }
        let mut dm = vec![0u8; public];
        dm[DM_SIZE_AT..DM_SIZE_AT + 2].copy_from_slice(&(public as u16).to_le_bytes());
        dm[DM_DRIVER_EXTRA_AT..DM_DRIVER_EXTRA_AT + 2].copy_from_slice(&(extra.len() as u16).to_le_bytes());
        dm.extend(extra);
        dm
    }

    #[test]
    fn finds_the_cut_and_sets_it() {
        let mut dm = devmode(true);
        assert_eq!(cut(&dm), Some(false));
        assert!(set_cut(&mut dm, true));
        assert_eq!(cut(&dm), Some(true));
        assert_eq!(dm[0xDC + 0x40 + CUT_AT], 1);
        assert!(set_cut(&mut dm, false));
        assert_eq!(cut(&dm), Some(false));
    }

    #[test]
    fn leaves_other_drivers_alone() {
        let mut dm = devmode(false);
        let before = dm.clone();
        assert_eq!(cut(&dm), None);
        assert!(!set_cut(&mut dm, true));
        assert_eq!(dm, before);
    }

    #[test]
    fn ignores_a_block_cut_short() {
        let mut dm = devmode(true);
        dm.truncate(dm.len() - 1);
        assert_eq!(cut(&dm), None);
        assert_eq!(cut(&[]), None);
    }
}

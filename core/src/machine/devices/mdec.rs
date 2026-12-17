pub use libmdec::device::*;

use super::{read_part, write_part};

pub(crate) fn read_mmio(device: &mut MdecDevice, dest: &mut [u8], addr: u32) {
    let word = match addr {
        0..4 => device.read_data(),
        4..8 => device.read_status(),
        _ => unreachable!(),
    };
    read_part::<4, 4>(dest, addr, word.to_le_bytes());
}

pub(crate) fn write_mmio(device: &mut MdecDevice, addr: u32, value: &[u8]) {
    let word = u32::from_le_bytes(write_part::<4, 4>(addr, value, [0; 4]));
    match addr {
        0..4 => device.write_command(word),
        4..8 => device.write_control(word),
        _ => unreachable!(),
    }
}

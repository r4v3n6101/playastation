use crate::{
    SystemTime,
    machine::interconnect::{RAM_SIZE, bus::Bus},
};

use super::{CDROM, CHANNELS, Direction, GPU, MDEC_IN, MDEC_OUT, OTC, PIO, SPU, Step};

/// Approximate timings of word transfer.
///
/// `MdecIn`: 0x110 clks per 0x100 words (1 cycle/word).
/// `MdecOut`: 0x110 clks per 0x100 words (1 cycle/word).
/// GPU: 0x110 clks per 0x100 words (1 cycle/word).
/// CDROM/BIOS: 0x1800 clks per 0x100 words (24 cycles/word).
/// CDROM/Games: 0x2800 clks per 0x100 words (40 cycles/word).
/// SPU: 0x420 clks per 0x100 (4 cycles/word).
/// PIO: 0x1400 clks per 0x100 (20 cycles/word).
/// OTC: 0x110 clks per 0x100 words (1 cycle/word).
const TIMINGS: [SystemTime; CHANNELS] = {
    let mut timings = [1; CHANNELS];
    timings[CDROM] = 30;
    timings[SPU] = 4;
    timings[PIO] = 20;
    timings
};

// https://psx-spx.consoledev.net/dmachannels/#1f801080hn10h-d_madr-dma-base-address-channel-06-rw
const MADR_MASK: u32 = (1 << 24) - 4;
const RAM_MASK: u32 = RAM_SIZE as u32 - 4;
const END_OF_LIST: u32 = 0xFFFFFF;

pub fn do_manual(bus: &mut Bus, ch: usize, ram_touched: &mut impl FnMut(u32)) -> SystemTime {
    let mut duration: SystemTime = 0;

    let chan = &mut bus.dma_ctrl.channels[ch];
    let step = match chan.chcr.step() {
        Step::Increment => 4,
        Step::Decrement => -4,
    };
    let words = chan.bcr.decode_word_count();

    for words_left in (0..words).rev() {
        let word = match chan.chcr.direction() {
            Direction::FromRam => todo!(),
            Direction::ToRam => match ch {
                CDROM => u32::from_le_bytes([
                    bus.cdrom.pop_data().unwrap_or(0),
                    bus.cdrom.pop_data().unwrap_or(0),
                    bus.cdrom.pop_data().unwrap_or(0),
                    bus.cdrom.pop_data().unwrap_or(0),
                ]),
                OTC => {
                    if words_left == 0 {
                        END_OF_LIST
                    } else {
                        (chan.madr & RAM_MASK).wrapping_sub(4)
                    }
                }
                _ => todo!("{ch}={chan:#?}"),
            },
        };
        store_direct_ram(&mut bus.ram, chan.madr, word, ram_touched);

        chan.madr = chan.madr.wrapping_add_signed(step);
        duration = duration.saturating_add(TIMINGS[ch]);
    }

    chan.madr &= MADR_MASK;
    chan.bcr.set_word_count(0);

    duration
}

////// # Returns
///
/// The elapsed cycles and whether all blocks have been transferred.
pub fn do_block(bus: &mut Bus, ch: usize, ram_touched: &mut impl FnMut(u32)) -> (SystemTime, bool) {
    let mut duration: SystemTime = 0;

    let chan = &bus.dma_ctrl.channels[ch];
    let direction = chan.chcr.direction();
    let step = match chan.chcr.step() {
        Step::Increment => 4,
        Step::Decrement => -4,
    };
    let block_size = chan.bcr.decode_word_count();
    let blocks = chan.bcr.decode_block_count();

    for blocks_left in (0..blocks).rev() {
        for _ in 0..block_size {
            let chan = &mut bus.dma_ctrl.channels[ch];
            match direction {
                Direction::FromRam => {
                    let word = load_direct_ram(&bus.ram, chan.madr);

                    match ch {
                        MDEC_IN => bus.mdec.write_command(word),
                        GPU => bus.gpu.dispatch_gp0(&mut bus.int_ctrl, word),
                        MDEC_OUT | SPU => continue,
                        _ => todo!("{ch} {direction:?}"),
                    }
                }
                Direction::ToRam => {
                    let (word, offset) = match ch {
                        MDEC_OUT => bus
                            .mdec
                            .dma_out_word()
                            .expect("MDEC requested a full block"),
                        GPU => (bus.gpu.gpuread(), 0),
                        MDEC_IN => continue,
                        _ => todo!("{ch} {direction:?}"),
                    };

                    store_direct_ram(
                        &mut bus.ram,
                        chan.madr.wrapping_add_signed(offset),
                        word,
                        ram_touched,
                    );
                }
            }
            chan.madr = chan.madr.wrapping_add_signed(step);
            duration = duration.saturating_add(TIMINGS[ch]);
        }

        // MADR register is 24 bit
        let chan = &mut bus.dma_ctrl.channels[ch];
        chan.madr &= MADR_MASK;
        chan.bcr.set_block_count(blocks_left as u16);

        if blocks_left != 0 && !bus.dma_ctrl.ready(bus, ch) {
            return (duration, false);
        }
    }

    (duration, true)
}

pub fn do_linked_list(bus: &mut Bus, ch: usize) -> SystemTime {
    debug_assert_eq!(ch, GPU);

    let mut duration: SystemTime = 0;

    let chan = &mut bus.dma_ctrl.channels[ch];
    loop {
        let header = load_direct_ram(&bus.ram, chan.madr);
        let size = header >> 24;
        for i in 1..=size {
            let command = load_direct_ram(&bus.ram, chan.madr.wrapping_add(i * 4));
            bus.gpu.dispatch_gp0(&mut bus.int_ctrl, command);

            duration = duration.saturating_add(TIMINGS[GPU]);
        }

        if header & END_OF_LIST == END_OF_LIST {
            chan.madr = END_OF_LIST;
            return duration;
        }

        chan.madr = header & MADR_MASK;
    }
}

#[inline]
fn load_direct_ram(ram: &[u8], addr: u32) -> u32 {
    let paddr = addr & RAM_MASK;
    let mut buf = [0; 4];

    // SAFETY: paddr <= ram.len() - 4 and the local buffer is disjoint from RAM.
    unsafe {
        core::ptr::copy_nonoverlapping(ram.as_ptr().byte_add(paddr as usize), buf.as_mut_ptr(), 4);
    }

    u32::from_le_bytes(buf)
}

#[inline]
fn store_direct_ram(ram: &mut [u8], addr: u32, value: u32, ram_touched: &mut impl FnMut(u32)) {
    let paddr = addr & RAM_MASK;
    let data = value.to_le_bytes();

    // SAFETY: paddr <= ram.len() - 4 and the local buffer is disjoint from RAM.
    unsafe {
        core::ptr::copy_nonoverlapping(data.as_ptr(), ram.as_mut_ptr().byte_add(paddr as usize), 4);
    }

    ram_touched(paddr);
}

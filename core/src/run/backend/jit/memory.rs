//! Bus stubs receive a computed guest address and a decoded register number.
//! A nonzero return stops the native block before the next instruction.
use core::mem;

use super::{super::StopReason, Runtime};
use crate::machine::{
    cpu::{Cpu, PendingLoad, TranslationResult},
    interconnect::bus::Bus,
};

pub(super) type Access = extern "C" fn(&mut Cpu, &mut Bus, &mut Runtime<'_>, u32, u32) -> u32;

pub(super) extern "C" fn load<const N: usize, const SIGNED: bool>(
    cpu: &mut Cpu,
    bus: &mut Bus,
    runtime: &mut Runtime<'_>,
    addr: u32,
    rt: u32,
) -> u32 {
    let bytes = match cpu.read_bus::<N>(bus, addr) {
        Ok(bytes) => bytes,
        Err(exc) => {
            runtime.result.stop_reason = StopReason::Exception(exc);
            return 1;
        }
    };
    let mut word = [0; 4];
    word[..N].copy_from_slice(&bytes);
    let mut value = u32::from_le_bytes(word);
    if SIGNED {
        let shift = (4 - N) * 8;
        value = ((value << shift).cast_signed() >> shift).cast_unsigned();
    }
    retire(
        cpu,
        PendingLoad {
            dest: rt as u8,
            value,
        },
    );
    runtime.result.cycles_elapsed = runtime.result.cycles_elapsed.saturating_add(3);
    0
}

pub(super) extern "C" fn store<const N: usize>(
    cpu: &mut Cpu,
    bus: &mut Bus,
    runtime: &mut Runtime<'_>,
    addr: u32,
    rt: u32,
) -> u32 {
    if cpu.cop0.status().isc() {
        retire(cpu, PendingLoad::default());
        return 0;
    }
    let bytes = cpu.gpr[rt as usize].to_le_bytes();
    if let Err(exc) = cpu.write_bus::<N>(bus, addr, bytes[..N].try_into().unwrap()) {
        runtime.result.stop_reason = StopReason::Exception(exc);
        return 1;
    }
    retire(cpu, PendingLoad::default());
    runtime.result.cycles_elapsed = runtime.result.cycles_elapsed.saturating_add(2);
    if let TranslationResult::PhysAddr(paddr) = cpu.mmu.translate_addr(addr)
        && runtime.cache.invalidate_block(paddr, &runtime.active)
    {
        cpu.pc = cpu.pc.wrapping_add(4);
        return 1;
    }
    0
}

fn retire(cpu: &mut Cpu, next: PendingLoad) {
    let old = mem::replace(&mut cpu.pending_load, next);
    if old.dest != 0 && old.dest != next.dest {
        cpu.gpr[old.dest as usize] = old.value;
    }
}

use alloc::boxed::Box;

use crate::{
    SystemTime,
    machine::{
        cpu::{Cpu, Exception},
        interconnect::bus::Bus,
    },
};

#[cfg(feature = "jit")]
pub use jit::JitStats;
#[cfg(feature = "jit")]
pub use policy::JitPolicy;
pub use policy::{DefaultPolicy, ExecutionMode, ExecutionPolicy, PolicyContext};

mod cache;
mod decoder;
mod interpreter;
#[cfg(feature = "jit")]
mod jit;
mod policy;

pub struct ExecutionResult {
    pub cycles_elapsed: SystemTime,
    pub stop_reason: StopReason,
}

#[derive(Debug, PartialEq, Eq)]
pub enum StopReason {
    UnitEnded,
    Stalled,
    ExeLoad,
    Print(char),
    Exception(Exception),
}

pub struct CpuEngine {
    pub policy: Box<dyn ExecutionPolicy>,
    cache: cache::CodeCache,
    #[cfg(feature = "jit")]
    compiler: Option<Box<jit::Compiler>>,
}

impl Default for CpuEngine {
    fn default() -> Self {
        Self {
            policy: Box::new(DefaultPolicy),
            cache: cache::CodeCache::default(),
            #[cfg(feature = "jit")]
            compiler: None,
        }
    }
}

impl CpuEngine {
    pub fn cache_invalidate_all(&mut self) {
        self.cache.invalidate_all();
        #[cfg(feature = "jit")]
        {
            self.compiler = None;
        }
    }

    pub fn cache_invalidate_by_addr(&mut self, paddr: u32) {
        self.cache.invalidate_addr(paddr);
    }

    pub fn run_for(&mut self, cpu: &mut Cpu, bus: &mut Bus, budget: SystemTime) -> ExecutionResult {
        let mut result = ExecutionResult {
            cycles_elapsed: 0,
            stop_reason: StopReason::UnitEnded,
        };
        let mut selected = None;

        while result.cycles_elapsed < budget {
            if cpu.refresh_interrupt_pending(bus) {
                result.stop_reason = StopReason::Exception(Exception::Interrupt);
                break;
            }

            let before = result.cycles_elapsed;
            self.run_unit(&mut result, cpu, bus, budget, &mut selected);
            Self::catch_bios_hook(&mut result, cpu);

            if let StopReason::UnitEnded = result.stop_reason {
                // Prevent deadloop
                if result.cycles_elapsed == before {
                    result.stop_reason = StopReason::Stalled;
                } else {
                    continue;
                }
            }

            break;
        }

        result
    }

    fn run_unit(
        &mut self,
        result: &mut ExecutionResult,
        cpu: &mut Cpu,
        bus: &mut Bus,
        budget: SystemTime,
        selected: &mut Option<ExecutionMode>,
    ) {
        #[cfg(feature = "jit")]
        if self.compiler.as_ref().is_some_and(|jit| jit.is_full()) {
            self.cache_invalidate_all();
        }

        let block = self.cache.get(cpu);
        let mode = selected.take().unwrap_or_else(|| {
            self.policy.select(PolicyContext {
                budget: budget - result.cycles_elapsed,
                hits: block.as_ref().map_or(0, |block| block.hits()),
            })
        });

        if mode == ExecutionMode::Interpreter {
            interpreter::run_single(result, cpu, bus, &mut self.cache);
            return;
        }

        let block = if let Some(block) = block {
            block
        } else if let Some(paddr) = cache::cacheable_pc(cpu) {
            let ops = decoder::fetch_and_decode_block(cpu, bus, cache::MAX_BLOCK_LEN);
            self.cache.insert(paddr, cache::CodeBlock::new(ops))
        } else {
            return interpreter::run_single(result, cpu, bus, &mut self.cache);
        };
        block.record_hit();

        #[cfg(feature = "jit")]
        if matches!(mode, ExecutionMode::Jit | ExecutionMode::JitUnlinked)
            && let Some(entry) = self.native_entry(cpu, &block)
        {
            let limit = if mode == ExecutionMode::Jit {
                budget
            } else {
                0
            };
            *selected = self.run_jit(result, cpu, bus, block, entry, limit);
            return;
        }
        interpreter::run_block(result, cpu, bus, &mut self.cache, &block);
    }

    fn catch_bios_hook(result: &mut ExecutionResult, cpu: &Cpu) {
        if cpu.pc == 0x80030000 {
            result.stop_reason = StopReason::ExeLoad;
        } else if (cpu.pc == 0xA0 && cpu.gpr[9] == 0x3C) || (cpu.pc == 0xB0 && cpu.gpr[9] == 0x3D) {
            result.stop_reason = StopReason::Print(cpu.gpr[4] as u8 as char);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scratchpad_code_is_fetched_live() {
        let mut bus = Bus::default();
        let mut cpu = Cpu::default();
        let mut engine = CpuEngine {
            policy: Box::new(ExecutionMode::CachedInterpreter),
            ..CpuEngine::default()
        };
        for value in [1, 7] {
            cpu.pc = 0x1f80_0000;
            let addiu = 0x2408_0000u32 | value;
            bus.scratchpad[..4].copy_from_slice(&addiu.to_le_bytes());
            assert_eq!(engine.run_for(&mut cpu, &mut bus, 1).cycles_elapsed, 1);
            assert_eq!(cpu.gpr[8], value);
        }
    }
}

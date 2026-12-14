//! Native code belongs to the engine. A cache entry only holds the result of
//! compiling one decoded block, including a negative result for unsupported ops.
use alloc::boxed::Box;
use core::mem;

use cranelift_codegen::ir::{AbiParam, UserFuncName};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{Module, ModuleResult, default_libcall_names};

use crate::machine::{cpu::Cpu, interconnect::bus::Bus};

use super::{
    CpuEngine, ExecutionResult,
    cache::{CodeBlock, CodeBlockHandle, CodeCache},
};

mod emit;
mod memory;

const MAX_BLOCKS: usize = 8192;
const MAX_CODE_BYTES: usize = 16 * 1024 * 1024;

type Invoke = unsafe extern "C" fn(&mut Cpu, &mut Bus, &mut Runtime<'_>);

pub(super) struct CompiledBlock {
    invoke: Invoke,
}

struct Runtime<'a> {
    result: &'a mut ExecutionResult,
    cache: &'a mut CodeCache,
    active: &'a CodeBlockHandle,
}

pub(super) struct Compiler {
    module: Option<JITModule>,
    blocks: usize,
    bytes: usize,
}

impl Compiler {
    fn new() -> ModuleResult<Self> {
        let builder = JITBuilder::with_flags(&[("opt_level", "speed")], default_libcall_names())?;
        Ok(Self {
            module: Some(JITModule::new(builder)),
            blocks: 0,
            bytes: 0,
        })
    }

    pub(super) fn is_full(&self) -> bool {
        self.blocks >= MAX_BLOCKS || self.bytes >= MAX_CODE_BYTES
    }

    fn compile(&mut self, block: &CodeBlock) -> ModuleResult<Option<CompiledBlock>> {
        let module = self.module.as_mut().unwrap();
        let config = module.target_config();
        let mut ctx = module.make_context();
        ctx.func
            .signature
            .params
            .extend([AbiParam::new(config.pointer_type()); 3]);

        let mut frontend = FunctionBuilderContext::new();
        let mut b = FunctionBuilder::new(&mut ctx.func, &mut frontend);
        if emit::block(&mut b, block).is_none() {
            return Ok(None);
        }
        b.seal_all_blocks();
        b.finalize(config);

        let id = module.declare_anonymous_function(&ctx.func.signature)?;
        ctx.func.name = UserFuncName::user(0, id.as_u32());
        module.define_function(id, &mut ctx)?;
        module.finalize_definitions()?;
        self.blocks += 1;
        self.bytes += ctx.compiled_code().unwrap().code_buffer().len();
        let entry = module.get_finalized_function(id);
        // SAFETY: emit::block uses the host C ABI with three pointer arguments.
        let invoke = unsafe { mem::transmute::<*const u8, Invoke>(entry) };
        Ok(Some(CompiledBlock { invoke }))
    }
}

impl Drop for Compiler {
    fn drop(&mut self) {
        // SAFETY: the engine only discards the module outside native execution,
        // after removing all cache entries that can call into it.
        unsafe { self.module.take().unwrap().free_memory() }
    }
}

impl CpuEngine {
    pub(super) fn run_jit(
        &mut self,
        result: &mut ExecutionResult,
        cpu: &mut Cpu,
        bus: &mut Bus,
        block: &CodeBlockHandle,
    ) -> bool {
        // The native entry assumes a clean pipeline. The cached interpreter
        // also handles entry in the middle of a load or branch delay.
        if cpu.pending_jump.is_some()
            || cpu.pending_load.dest != 0
            || cpu.pending_load.value != 0
            || cpu.gpr[0] != 0
        {
            return false;
        }
        let Some(native) = block.native.get_or_init(|| {
            let compiler = match &mut self.compiler {
                Some(compiler) => compiler,
                None => self.compiler.insert(Box::new(Compiler::new().ok()?)),
            };
            match compiler.compile(block) {
                Ok(code) => code,
                Err(error) => {
                    tracing::warn!(%error, "JIT compilation failed");
                    None
                }
            }
        }) else {
            return false;
        };

        let mut runtime = Runtime {
            result,
            cache: &mut self.cache,
            active: block,
        };
        // SAFETY: the handle pins this block even if a store evicts its entry.
        // No callback can reset the engine or free its executable memory.
        unsafe { (native.invoke)(cpu, bus, &mut runtime) };
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        machine::{cpu::Exception, interconnect::RAM_SIZE},
        run::{ExecutionMode, JitPolicy, StopReason},
    };

    const PC: u32 = 0x8001_0000;
    const JR_RA: u32 = 0x03e0_0008;

    fn write(bus: &mut Bus, pc: u32, words: &[u32]) {
        for (i, word) in words.iter().enumerate() {
            let at = (pc as usize + 4 * i) & (RAM_SIZE - 1);
            bus.ram[at..at + 4].copy_from_slice(&word.to_le_bytes());
        }
    }

    fn fixture(words: &[u32]) -> (CpuEngine, Cpu, Bus) {
        let mut engine = CpuEngine::default();
        engine.policy = Box::new(ExecutionMode::Jit);
        let mut bus = Bus::default();
        write(&mut bus, PC, words);
        let mut cpu = Cpu {
            pc: PC,
            ..Cpu::default()
        };
        cpu.gpr[31] = PC + 0x100;
        (engine, cpu, bus)
    }

    #[test]
    fn promotes_once_per_block_and_clears_the_module_with_the_cache() {
        let (mut engine, mut cpu, mut bus) = fixture(&[
            0x2508_0001,
            0,
            0,
            0,
            0,
            0,
            0x1000_fff9,
            0, // branch back to start
        ]);
        engine.policy = Box::new(JitPolicy { threshold: 2 });
        assert_eq!(engine.run_for(&mut cpu, &mut bus, 16).cycles_elapsed, 16);
        assert!(engine.compiler.is_none());
        assert_eq!(engine.run_for(&mut cpu, &mut bus, 24).cycles_elapsed, 24);
        assert_eq!(cpu.gpr[8], 5);
        assert_eq!(engine.cache.get(&cpu).unwrap().hits(), 5);
        assert_eq!(engine.compiler.as_ref().unwrap().blocks, 1);
        engine.cache_invalidate_all();
        assert!(engine.cache.get(&cpu).is_none());
        assert!(engine.compiler.is_none());
    }

    #[test]
    fn aliases_share_code_but_jump_and_link_use_the_live_pc() {
        let (mut engine, mut cpu, mut bus) = fixture(&[
            0x0c00_4000, // jal 0x10000
            0x27e8_0000, // copy ra in the delay slot
        ]);
        for pc in [PC, 0xa001_0000, 0x10000] {
            cpu.pc = pc;
            assert_eq!(engine.run_for(&mut cpu, &mut bus, 1).cycles_elapsed, 2);
            assert_eq!(cpu.pc, pc);
            assert_eq!(cpu.gpr[8], pc + 8);
        }
        assert_eq!(engine.compiler.as_ref().unwrap().blocks, 1);
    }

    #[test]
    fn self_write_through_a_mirror_exits_before_stale_code() {
        let (mut engine, mut cpu, mut bus) = fixture(&[
            0xaca9_0004, // sw t1,4(a1)
            0x2508_0001, // overwritten before execution
            JR_RA,
            0,
        ]);
        cpu.gpr[5] = PC + RAM_SIZE as u32;
        cpu.gpr[9] = 0x2508_0007;
        let start = cpu;
        assert_eq!(engine.run_for(&mut cpu, &mut bus, 1).cycles_elapsed, 3);
        assert_eq!(engine.compiler.as_ref().unwrap().blocks, 1);
        assert!(engine.cache.get(&start).is_none());
        assert_eq!((cpu.pc, cpu.gpr[8]), (PC + 4, 0));
        engine.run_for(&mut cpu, &mut bus, 1);
        assert_eq!((cpu.pc, cpu.gpr[8]), (cpu.gpr[31], 7));
    }

    #[test]
    fn native_load_delay_and_bus_faults_match_cached_execution() {
        for words in [
            &[0x8ca8_0000, 0x2509_0001, 0x250a_0001, 0xacaa_0004, JR_RA, 0][..],
            &[0x80a8_0000, 0x84a8_0000, 0x2508_0001, JR_RA, 0],
            &[0x90a8_0000, 0x94a9_0000, 0xa0a8_0004, 0xa4a9_0006, JR_RA, 0],
            &[0x8ca8_0000, 0x8ca9_0001, JR_RA, 0],
            &[0x8ca8_0000, 0xaca9_0002, JR_RA, 0],
            &[0x8ca8_0000, 0x1100_0004, 0x2509_0001],
            &[0x0109_0018, 0x0000_5010, 0x0000_5812, JR_RA, 0x2508_0001],
        ] {
            let (mut native, mut cpu, mut bus) = fixture(words);
            let (mut cached, _, mut reference) = fixture(words);
            cached.policy = Box::new(ExecutionMode::CachedInterpreter);
            cpu.gpr[5] = 0x8000_2000;
            cpu.gpr[8] = 0xff00_0001;
            cpu.gpr[9] = 0x7fff_ffff;
            let mut expected = cpu;
            for b in [&mut bus, &mut reference] {
                write(b, 0x2000, &[0x1234_80ff]);
            }
            let a = native.run_for(&mut cpu, &mut bus, 1);
            let b = cached.run_for(&mut expected, &mut reference, 1);
            assert_eq!(native.compiler.as_ref().unwrap().blocks, 1);
            assert_eq!(a.stop_reason, b.stop_reason);
            assert_eq!(a.cycles_elapsed, b.cycles_elapsed);
            assert_eq!(cpu.gpr, expected.gpr);
            assert_eq!(
                (cpu.pc, cpu.hi, cpu.lo),
                (expected.pc, expected.hi, expected.lo)
            );
            assert_eq!(cpu.pending_load.dest, expected.pending_load.dest);
            assert_eq!(cpu.pending_load.value, expected.pending_load.value);
            assert!(cpu.pending_jump.is_none());
            assert!(bus.ram == reference.ram);
        }
    }

    #[test]
    fn unsupported_blocks_keep_interpreter_exceptions_and_delay_slots() {
        let (mut engine, mut cpu, mut bus) = fixture(&[
            0x1000_0003,
            0x8c08_0001, // unaligned lw in a delay slot
        ]);
        let start = cpu;
        let result = engine.run_for(&mut cpu, &mut bus, 1);
        assert_eq!(result.cycles_elapsed, 2);
        assert_eq!(
            result.stop_reason,
            StopReason::Exception(Exception::UnalignedLoad { bad_vaddr: 1 })
        );
        assert_eq!(cpu.pc, PC + 4);
        assert_eq!(cpu.pending_jump.unwrap().target(), PC + 16);
        assert!(matches!(
            engine.cache.get(&start).unwrap().native.get(),
            Some(None)
        ));
    }
}

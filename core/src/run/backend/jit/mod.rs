//! Native code belongs to the engine. A cache entry only holds the result of
//! compiling one decoded block, including a negative result for unsupported ops.
use alloc::boxed::Box;
use core::{
    cell::{OnceCell, RefCell},
    mem, ptr,
};

use cranelift_codegen::{
    ir::{AbiParam, InstBuilder, Signature, UserFuncName},
    isa::CallConv,
};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{Module, ModuleError, default_libcall_names};

use super::{
    CpuEngine, ExecutionMode, ExecutionPolicy, ExecutionResult, PolicyContext, StopReason,
    cache::{BlockLink, CodeBlock, CodeBlockHandle, CodeCache},
};
use crate::{
    SystemTime,
    machine::{
        cpu::{Cpu, Exception},
        interconnect::bus::Bus,
    },
};

mod emit;
mod memory;

const MAX_BLOCKS: usize = 8192;
const MAX_CODE_BYTES: usize = 16 * 1024 * 1024;
type CompileResult<T> = Result<T, Box<ModuleError>>;

/// Counters for the current executable module, reset on full invalidation.
#[derive(Clone, Copy, Debug, Default)]
pub struct JitStats {
    pub compiled_blocks: usize,
    /// Generated instructions, excluding page padding and the entry trampoline.
    pub code_bytes: usize,
    pub dispatcher_entries: u64,
    pub tail_calls: u64,
}

// Only the entry trampoline has a C ABI. Compiled blocks call each other
// using Cranelift's Tail convention, which is not ABI-compatible with Rust.
type Invoke = unsafe extern "C" fn(&mut Cpu, &mut Bus, &mut Runtime<'_>, Entry);

#[repr(transparent)]
#[derive(Clone, Copy)]
pub(super) struct Entry(*const u8);

pub(super) type NativeCode = OnceCell<Option<Box<CompiledBlock>>>;

pub(super) struct CompiledBlock {
    entry: Entry,
    exits: RefCell<[Option<BlockLink>; 2]>,
}

struct Runtime<'a> {
    result: &'a mut ExecutionResult,
    cache: &'a mut CodeCache,
    active: CodeBlockHandle,
    policy: &'a mut dyn ExecutionPolicy,
    stats: &'a mut JitStats,
    limit: SystemTime,
    selected: Option<ExecutionMode>,
}

impl CodeBlock {
    fn compiled(&self) -> Option<&CompiledBlock> {
        self.native.get()?.as_deref()
    }
}

impl CompiledBlock {
    fn successor(&self, cache: &CodeCache, cpu: &Cpu) -> Option<CodeBlockHandle> {
        let mut exits = self.exits.borrow_mut();
        if let Some(target) = exits.iter().flatten().find_map(|link| link.resolve(cpu.pc)) {
            return Some(target);
        }
        let target = cache.get(cpu)?;
        target.compiled()?;
        // Two destinations cover both arms of a conditional branch. Indirect
        // jumps can replace either slot, always guarded by the actual PC.
        exits.swap(0, 1);
        exits[0] = Some(BlockLink::new(cpu.pc, &target));
        Some(target)
    }
}

fn clean_entry(cpu: &Cpu) -> bool {
    cpu.pending_jump.is_none()
        && cpu.pending_load.dest == 0
        && cpu.pending_load.value == 0
        && cpu.gpr[0] == 0
}

// Called only on normal completion, with budget left for another whole block.
// A null pointer returns to the dispatcher. Never compile from the native stack.
extern "C" fn next_block(cpu: &mut Cpu, bus: &mut Bus, runtime: &mut Runtime<'_>) -> *const u8 {
    runtime
        .follow(cpu, bus)
        .map_or(ptr::null(), |entry| entry.0)
}

impl Runtime<'_> {
    fn follow(&mut self, cpu: &mut Cpu, bus: &mut Bus) -> Option<Entry> {
        CpuEngine::catch_bios_hook(self.result, cpu);
        if !matches!(self.result.stop_reason, StopReason::UnitEnded) || !clean_entry(cpu) {
            return None;
        }
        let target = self.active.compiled()?.successor(self.cache, cpu)?;
        if cpu.refresh_interrupt_pending(bus) {
            self.result.stop_reason = StopReason::Exception(Exception::Interrupt);
            return None;
        }
        let mode = self.policy.select(PolicyContext {
            budget: self.limit - self.result.cycles_elapsed,
            hits: target.hits(),
        });
        if mode != ExecutionMode::Jit {
            // A stateful policy must only be consulted once per guest block.
            self.selected = Some(mode);
            return None;
        }
        target.record_hit();
        self.stats.tail_calls += 1;
        let entry = target.compiled()?.entry;
        self.active = target;
        Some(entry)
    }
}

pub(super) struct Compiler {
    module: Option<JITModule>,
    invoke: Invoke,
    stats: JitStats,
}

impl Compiler {
    fn new() -> CompileResult<Self> {
        let builder = JITBuilder::with_flags(&[("opt_level", "speed")], default_libcall_names())?;
        let mut module = JITModule::new(builder);
        let config = module.target_config();
        let mut sig = module.make_signature();
        sig.params.extend([AbiParam::new(config.pointer_type()); 4]);
        let id = module.declare_anonymous_function(&sig)?;
        let mut ctx = module.make_context();
        ctx.func.signature = sig;
        ctx.func.name = UserFuncName::user(0, id.as_u32());
        let mut frontend = FunctionBuilderContext::new();
        let mut b = FunctionBuilder::new(&mut ctx.func, &mut frontend);
        let start = b.create_block();
        b.append_block_params_for_function_params(start);
        b.switch_to_block(start);
        let [cpu, bus, runtime, entry] = *b.block_params(start) else {
            unreachable!()
        };
        let sig = b.import_signature(Self::block_signature(&module));
        b.ins().call_indirect(sig, entry, &[cpu, bus, runtime]);
        b.ins().return_(&[]);
        b.seal_all_blocks();
        b.finalize(config);
        module.define_function(id, &mut ctx)?;
        module.finalize_definitions()?;
        // SAFETY: this trampoline has the platform ABI with four pointer arguments.
        let invoke =
            unsafe { mem::transmute::<*const u8, Invoke>(module.get_finalized_function(id)) };
        Ok(Self {
            module: Some(module),
            invoke,
            stats: JitStats::default(),
        })
    }

    fn block_signature(module: &JITModule) -> Signature {
        let mut sig = Signature::new(CallConv::Tail);
        sig.params
            .extend([AbiParam::new(module.target_config().pointer_type()); 3]);
        sig
    }

    pub(super) fn is_full(&self) -> bool {
        self.stats.compiled_blocks >= MAX_BLOCKS || self.stats.code_bytes >= MAX_CODE_BYTES
    }

    fn compile(&mut self, block: &CodeBlock) -> CompileResult<Option<Box<CompiledBlock>>> {
        let module = self.module.as_mut().unwrap();
        let config = module.target_config();
        let mut ctx = module.make_context();
        ctx.func.signature = Self::block_signature(module);
        let mut frontend = FunctionBuilderContext::new();
        let mut b = FunctionBuilder::new(&mut ctx.func, &mut frontend);
        if emit::block(&mut b, block, config.default_call_conv).is_none() {
            return Ok(None);
        }
        b.seal_all_blocks();
        b.finalize(config);

        let id = module.declare_anonymous_function(&ctx.func.signature)?;
        ctx.func.name = UserFuncName::user(0, id.as_u32());
        module.define_function(id, &mut ctx)?;
        module.finalize_definitions()?;
        self.stats.compiled_blocks += 1;
        self.stats.code_bytes += ctx.compiled_code().unwrap().code_buffer().len();
        Ok(Some(Box::new(CompiledBlock {
            entry: Entry(module.get_finalized_function(id)),
            exits: RefCell::default(),
        })))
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
    pub fn jit_stats(&self) -> JitStats {
        self.compiler
            .as_ref()
            .map_or_else(JitStats::default, |jit| jit.stats)
    }

    pub(super) fn native_entry(&mut self, cpu: &Cpu, block: &CodeBlock) -> Option<Entry> {
        if !clean_entry(cpu) {
            return None;
        }
        let native = block.native.get_or_init(|| {
            self.compile_block(block).unwrap_or_else(|error| {
                tracing::warn!(%error, "JIT compilation failed");
                None
            })
        });
        native.as_ref().map(|code| code.entry)
    }

    fn compile_block(&mut self, block: &CodeBlock) -> CompileResult<Option<Box<CompiledBlock>>> {
        let compiler = match &mut self.compiler {
            Some(compiler) => compiler,
            None => self.compiler.insert(Box::new(Compiler::new()?)),
        };
        compiler.compile(block)
    }

    pub(super) fn run_jit(
        &mut self,
        result: &mut ExecutionResult,
        cpu: &mut Cpu,
        bus: &mut Bus,
        active: CodeBlockHandle,
        entry: Entry,
        limit: SystemTime,
    ) -> Option<ExecutionMode> {
        let compiler = self.compiler.as_mut().unwrap();
        compiler.stats.dispatcher_entries += 1;
        let mut runtime = Runtime {
            result,
            cache: &mut self.cache,
            active,
            policy: &mut *self.policy,
            limit,
            selected: None,
            stats: &mut compiler.stats,
        };
        // SAFETY: the handle pins the active block even if a store evicts it.
        // No callback can reset the engine or free its executable memory.
        unsafe { (compiler.invoke)(cpu, bus, &mut runtime, entry) };
        runtime.selected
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
        let engine = CpuEngine {
            policy: Box::new(ExecutionMode::Jit),
            ..CpuEngine::default()
        };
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
        assert_eq!(engine.jit_stats().compiled_blocks, 1);
        engine.cache_invalidate_all();
        assert!(engine.cache.get(&cpu).is_none());
        assert!(engine.compiler.is_none());
    }

    #[test]
    fn module_rollover_drops_links_before_recompiling() {
        let (mut engine, mut cpu, mut bus) = fixture(&[0x1000_ffff, 0x2508_0001]);
        engine.run_for(&mut cpu, &mut bus, 4);
        assert_eq!(engine.jit_stats().tail_calls, 1);
        let old = BlockLink::new(cpu.pc, &engine.cache.get(&cpu).unwrap());
        engine.compiler.as_mut().unwrap().stats.code_bytes = MAX_CODE_BYTES;

        engine.run_for(&mut cpu, &mut bus, 4);
        assert!(old.resolve(cpu.pc).is_none());
        assert_eq!(engine.jit_stats().compiled_blocks, 1);
        assert_eq!(engine.jit_stats().tail_calls, 1);
        assert_eq!(engine.cache.get(&cpu).unwrap().hits(), 2);
        assert_eq!(cpu.gpr[8], 4);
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
        assert_eq!(engine.jit_stats().compiled_blocks, 1);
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
        assert_eq!(engine.jit_stats().compiled_blocks, 1);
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
            assert_eq!(native.jit_stats().compiled_blocks, 1);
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
    fn tail_calls_run_a_long_cycle_with_one_entry_per_cold_block() {
        let (mut engine, mut cpu, mut bus) = fixture(&[0x0800_4400, 0x2508_0001]);
        write(&mut bus, PC + 0x1000, &[0x0800_4000, 0x2529_0001]);
        let first = cpu;
        let result = engine.run_for(&mut cpu, &mut bus, 1_000_001);
        assert_eq!(result.cycles_elapsed, 1_000_002);
        assert_eq!(result.stop_reason, StopReason::UnitEnded);
        assert_eq!(cpu.pc, PC + 0x1000);
        assert_eq!((cpu.gpr[8], cpu.gpr[9]), (250_001, 250_000));
        assert_eq!(engine.cache.get(&first).unwrap().hits(), 250_001);
        assert_eq!(engine.cache.get(&cpu).unwrap().hits(), 250_000);
        assert_eq!(engine.jit_stats().dispatcher_entries, 2);
        assert_eq!(engine.jit_stats().tail_calls, 499_999);

        engine.policy = Box::new(ExecutionMode::JitUnlinked);
        engine.run_for(&mut cpu, &mut bus, 32);
        assert_eq!(engine.jit_stats().dispatcher_entries, 18);
        assert_eq!(engine.jit_stats().tail_calls, 499_999);
    }

    #[test]
    fn unmapped_indirect_target_reports_a_guest_fetch_exception() {
        let (mut engine, mut cpu, mut bus) = fixture(&[JR_RA, 0]);
        cpu.gpr[31] = 0xc000_0000;
        let result = engine.run_for(&mut cpu, &mut bus, 16);
        assert_eq!(result.cycles_elapsed, 3);
        assert_eq!(
            result.stop_reason,
            StopReason::Exception(Exception::InstructionBus {
                bad_vaddr: 0xc000_0000,
            })
        );
    }

    #[test]
    fn linked_store_evicts_the_original_caller_and_cannot_reenter_it() {
        let (mut engine, mut cpu, mut bus) = fixture(&[0x0800_4400, 0x2508_0001]);
        write(&mut bus, PC + 0x1000, &[0xaca9_0004, 0x0800_4000, 0]);
        cpu.gpr[5] = 0x8000_2000;
        cpu.gpr[9] = 0x2508_0009;
        engine.run_for(&mut cpu, &mut bus, 14);
        assert_eq!((cpu.pc, cpu.gpr[8]), (PC, 2));
        assert!(engine.jit_stats().tail_calls > 0);

        cpu.gpr[5] = PC + RAM_SIZE as u32;
        engine.run_for(&mut cpu, &mut bus, 9);
        assert_eq!((cpu.pc, cpu.gpr[8]), (PC + 0x1000, 12));
        assert_eq!(engine.jit_stats().compiled_blocks, 3);
    }

    #[test]
    fn stateful_policy_can_leave_a_chain_without_double_selection() {
        use alloc::rc::Rc;
        use core::cell::Cell;
        struct Switch(Rc<Cell<u32>>);
        impl ExecutionPolicy for Switch {
            fn select(&mut self, _: PolicyContext) -> ExecutionMode {
                self.0.update(|n| n + 1);
                if self.0.get() == 2 {
                    ExecutionMode::Interpreter
                } else {
                    ExecutionMode::Jit
                }
            }
        }
        let (mut engine, mut cpu, mut bus) = fixture(&[0x1000_ffff, 0x2508_0001]);
        let calls = Rc::new(Cell::new(0));
        engine.policy = Box::new(Switch(calls.clone()));
        assert_eq!(engine.run_for(&mut cpu, &mut bus, 3).cycles_elapsed, 3);
        assert_eq!(calls.get(), 2);
        assert_eq!(cpu.pc, PC + 4);
        assert_eq!(cpu.pending_jump.unwrap().target(), PC);
    }

    #[test]
    fn linked_destinations_still_observe_bios_hooks_and_irqs() {
        use crate::machine::{cpu::Cop0, devices::int::InterruptFlags};
        let (mut engine, mut cpu, mut bus) = fixture(&[0xaca9_0000, JR_RA, 0]);
        let hook = 0x8003_0000;
        write(&mut bus, hook, &[0x0800_c000, 0]); // already compiled target
        cpu.pc = hook;
        engine.run_for(&mut cpu, &mut bus, 1);
        cpu.pc = PC;
        cpu.gpr[31] = hook;
        cpu.gpr[5] = 0x1f80_1074; // I_MASK
        let result = engine.run_for(&mut cpu, &mut bus, 32);
        assert_eq!(
            (result.cycles_elapsed, result.stop_reason),
            (5, StopReason::ExeLoad)
        );

        cpu.pc = PC;
        cpu.gpr[31] = PC;
        cpu.gpr[9] = 1;
        cpu.cop0.regs[Cop0::STATUS_IDX] = 0x401;
        bus.int_ctrl.raise(InterruptFlags::VBLANK);
        let result = engine.run_for(&mut cpu, &mut bus, 32);
        assert_eq!(result.cycles_elapsed, 5);
        assert_eq!(
            result.stop_reason,
            StopReason::Exception(Exception::Interrupt)
        );
        assert_eq!(engine.jit_stats().tail_calls, 0);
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

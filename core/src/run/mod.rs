use alloc::{boxed::Box, string::String};
use core::mem;

pub use backend::{
    CpuEngine, DefaultPolicy, ExecutionMode, ExecutionPolicy, ExecutionResult, PolicyContext,
    StopReason,
};
#[cfg(feature = "jit")]
pub use backend::{JitPolicy, JitStats};

use crate::{
    SystemTime,
    formats::psexe::{BoxedExeFile, ExeHeader},
    machine::cpu::{Cpu, Exception, PendingJump},
    machine::interconnect::bus::Bus,
};

mod backend;

#[derive(Default)]
pub struct Console {
    pub cpu: Cpu,
    pub bus: Bus,
    pub pending_exe: Option<BoxedExeFile>,
    pub printf: Option<Box<dyn FnMut(char)>>,
    /// CPU engine for code execution, with `some` optimizations.
    engine: backend::CpuEngine,
}

impl Console {
    #[cfg(feature = "jit")]
    pub fn jit_stats(&self) -> JitStats {
        self.engine.jit_stats()
    }

    pub fn set_exec_policy(&mut self, new: impl ExecutionPolicy + 'static) {
        self.engine.policy = Box::new(new);
    }

    pub fn step(&mut self) -> SystemTime {
        let budget = self
            .bus
            .scheduler
            .delay_till_next_event()
            .expect("at least one event must be scheduled");

        let backend::ExecutionResult {
            cycles_elapsed: elapsed,
            stop_reason,
        } = self.engine.run_for(&mut self.cpu, &mut self.bus, budget);

        self.bus.scheduler.advance(elapsed);
        let mut total_elapsed = elapsed;

        while let Some(event) = self.bus.scheduler.pop() {
            let duration = self
                .bus
                .handle_event(event, |paddr| self.engine.cache_invalidate_by_addr(paddr));

            self.bus.scheduler.advance(duration);
            total_elapsed += duration;
        }

        match stop_reason {
            backend::StopReason::Print(ch) => self.print_char(ch),
            backend::StopReason::ExeLoad => self.load_exe(),
            backend::StopReason::Exception(exc) => self.handle_exception(exc),
            backend::StopReason::Stalled => tracing::warn!("CPU has no progress"),
            backend::StopReason::UnitEnded => {}
        }

        total_elapsed
    }

    fn print_char(&mut self, ch: char) {
        if let Some(printf) = &mut self.printf {
            (printf)(ch);
        }
    }

    fn load_exe(&mut self) {
        if let Some(exe) = self.pending_exe.take() {
            let hdr @ ExeHeader {
                ipc,
                igp,
                file_size,
                ispb,
                ispoff,
                ram_dest,
                text,
                ..
            } = exe.header;
            let prog = &exe.prog;

            for i in 0..file_size.get() {
                self.cpu
                    .write_bus(
                        &mut self.bus,
                        ram_dest.get().wrapping_add(i),
                        [prog[i as usize]],
                    )
                    .expect("valid ram dest in exe file");
            }
            self.engine.cache_invalidate_all();

            self.cpu.pc = ipc.get();
            self.cpu.gpr[28] = igp.get();
            if ispb.get() != 0 {
                self.cpu.gpr[29] = ispb.get().wrapping_add(ispoff.get());
                self.cpu.gpr[30] = self.cpu.gpr[29];
            }

            let text = text
                .iter()
                .copied()
                .take_while(|&c| c != 0)
                .map(|c| c as char)
                .collect::<String>();
            tracing::info!(?hdr, %text, "PS-EXE loaded");
        }
    }

    fn handle_exception(&mut self, exception: Exception) {
        // Commit pending load in a slow, but safe way
        // Safe guard if one writes a garbage
        let pending_load = mem::take(&mut self.cpu.pending_load);
        self.cpu.gpr[pending_load.dest as usize] = pending_load.value;
        self.cpu.gpr[0] = 0;

        tracing::debug!(?exception, cpu=?self.cpu, "entering exception handler");
        self.cpu.cop0.exception_enter(
            exception,
            self.cpu.pc,
            self.cpu.pending_jump.map(PendingJump::target),
        );
        self.cpu.pc = self.cpu.cop0.exception_handler();
    }
}

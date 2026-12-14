//! Compare the first three emulated seconds of a BIOS boot, including compilation.
use std::{env, fs, time::Instant};

use playastation::{
    interfaces::render::software::SoftwareRenderer,
    machine::cpu::CPU_FREQ,
    run::{Console, DefaultPolicy, ExecutionMode, JitPolicy},
};

const CYCLES: u64 = 3 * CPU_FREQ;
const TRIALS: usize = 7;

#[derive(Clone, Copy, Debug)]
enum Case {
    Fixed(ExecutionMode),
    Default,
    Hot(u64),
}

impl Case {
    fn boot(self, bios: &[u8]) -> Console {
        let mut c = Console::default();
        c.bus.bios.copy_from_slice(bios);
        c.bus.gpu.renderer = Box::new(SoftwareRenderer::default());
        match self {
            Self::Fixed(mode) => c.set_exec_policy(mode),
            Self::Default => c.set_exec_policy(DefaultPolicy),
            Self::Hot(threshold) => c.set_exec_policy(JitPolicy { threshold }),
        }
        c
    }
}

fn validate(bios: &[u8], reference: Case, candidate: Case) {
    let mut a = reference.boot(bios);
    let mut b = candidate.boot(bios);
    let mut elapsed = 0;
    let mut step = 0;
    while elapsed < CYCLES {
        let pc = a.cpu.pc;
        let ticks = a.step();
        assert_eq!(ticks, b.step(), "cycles at step {step}, PC {pc:#x}");
        assert_eq!(a.cpu.pc, b.cpu.pc, "PC at step {step}");
        assert_eq!(a.cpu.gpr, b.cpu.gpr, "GPR at step {step}");
        assert_eq!(a.cpu.cop0.regs, b.cpu.cop0.regs, "COP0 at step {step}");
        assert_eq!((a.cpu.hi, a.cpu.lo), (b.cpu.hi, b.cpu.lo));
        assert_eq!(a.cpu.pending_load.dest, b.cpu.pending_load.dest);
        assert_eq!(a.cpu.pending_load.value, b.cpu.pending_load.value);
        assert_eq!(
            a.cpu.pending_jump.map(|p| (p.cond, p.then, p.otherwise)),
            b.cpu.pending_jump.map(|p| (p.cond, p.then, p.otherwise))
        );
        if step % 4096 == 0 {
            assert!(a.bus.ram == b.bus.ram, "RAM at step {step}");
        }
        step += 1;
        elapsed += ticks;
    }
    assert!(a.bus.ram == b.bus.ram);
    assert!(a.bus.scratchpad == b.bus.scratchpad);
    assert!(a.bus.gpu.renderer.framebuffer() == b.bus.gpu.renderer.framebuffer());
    println!("{candidate:?} matched {reference:?} for {step} steps ({elapsed} cycles)");
}

fn main() {
    use Case::*;
    use ExecutionMode::*;
    let bios = fs::read(env::args_os().nth(1).expect("BIOS path")).unwrap();
    const CASES: [Case; 6] = [
        Fixed(CachedInterpreter),
        Fixed(JitUnlinked),
        Fixed(Jit),
        Default,
        Hot(64),
        Hot(1024),
    ];
    for candidate in CASES {
        match candidate {
            Fixed(JitUnlinked | Jit) => validate(&bios, Fixed(CachedInterpreter), candidate),
            Hot(_) => validate(&bios, Default, candidate),
            _ => {}
        }
    }
    let mut times = CASES.map(|_| Vec::with_capacity(TRIALS));
    for trial in 0..TRIALS {
        // Rotate the order to spread start-up and thermal effects across modes.
        for offset in 0..CASES.len() {
            let i = (trial + offset) % CASES.len();
            let mut c = CASES[i].boot(&bios);
            let mut cycles = 0;
            let start = Instant::now();
            while cycles < CYCLES {
                cycles += c.step();
            }
            times[i].push(start.elapsed().as_micros());
            if trial == 0 {
                println!("{:?} {:?}", CASES[i], c.jit_stats());
            }
        }
    }
    for (case, mut samples) in CASES.into_iter().zip(times) {
        samples.sort_unstable();
        println!(
            "{case:?} median {} us, samples {samples:?}",
            samples[TRIALS / 2]
        );
    }
}

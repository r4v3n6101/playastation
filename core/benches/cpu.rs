use std::{hint::black_box, time::Duration};

use criterion::{BatchSize, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use playastation::run::ExecutionMode;

mod support;

const MODES: &[(&str, ExecutionMode)] = &[
    ("interpreter", ExecutionMode::Interpreter),
    ("cached", ExecutionMode::CachedInterpreter),
    #[cfg(feature = "jit")]
    ("jit", ExecutionMode::JitUnlinked),
    #[cfg(feature = "jit")]
    ("jit_linked", ExecutionMode::Jit),
];

fn cpu(c: &mut Criterion) {
    for w in support::workloads() {
        for &(_, mode) in MODES {
            w.validate(mode);
        }
        for cold in [false, true] {
            let phase = if cold { "cold" } else { "warm" };
            let mut group = c.benchmark_group(format!("cpu/{phase}/{}", w.name));
            group.throughput(Throughput::Elements(w.instructions));
            for &(name, mode) in MODES {
                let mut bus = w.bus();
                group.bench_function(BenchmarkId::from_parameter(name), |b| {
                    if cold {
                        b.iter_batched_ref(
                            || (support::engine(mode), w.cpu),
                            |(engine, cpu)| {
                                let result = engine.run_for(cpu, &mut bus, black_box(w.cycles));
                                black_box((&*cpu, &bus.ram, result));
                            },
                            BatchSize::PerIteration,
                        );
                    } else {
                        let mut engine = support::engine(mode);
                        // The first pass compiles targets. The next can link
                        // edges whose destinations were cold on first visit.
                        for _ in 0..2 {
                            let mut cpu = w.cpu;
                            let result = engine.run_for(&mut cpu, &mut bus, w.cycles);
                            w.check(&cpu, &bus, &result);
                        }
                        #[cfg(feature = "jit")]
                        if matches!(mode, ExecutionMode::Jit | ExecutionMode::JitUnlinked) {
                            let stats = engine.jit_stats();
                            assert!(stats.compiled_blocks > 0 && stats.dispatcher_entries > 0);
                            let linked = mode == ExecutionMode::Jit && w.name != "invalidation";
                            assert_eq!(stats.tail_calls > 0, linked, "{}", w.name);
                        }
                        b.iter_batched_ref(
                            || w.cpu,
                            |cpu| {
                                let result = engine.run_for(cpu, &mut bus, black_box(w.cycles));
                                black_box((&*cpu, &bus.ram, result));
                            },
                            BatchSize::PerIteration,
                        );
                    }
                });
            }
            group.finish();
        }
    }
}

criterion_group! {
    name = benches;
    config = Criterion::default()
        .sample_size(50)
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(3));
    targets = cpu
}
criterion_main!(benches);

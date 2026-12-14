# CPU benchmarks

Run from the repository root, using the project's Rust toolchain:

```sh
cargo test -p playastation --lib --locked
cargo bench -p playastation --bench cpu --locked -- --test
cargo bench -p playastation --bench cpu --locked -- --save-baseline hashmap
cargo bench -p playastation --bench cpu_memory --locked
```

After changing the cache implementation, use the same toolchain, build options,
machine and target directory:

```sh
cargo bench -p playastation --bench cpu --locked -- --baseline hashmap
```

Criterion keeps the full samples and estimates under
`$CARGO_TARGET_DIR/criterion` (or `target/criterion` by default). Committed
baseline summaries are in `baselines/`.

The [three-way cache comparison](baselines/cache-index-2026-11-16.md) records
HashMap, blart and the custom page table, including allocation measurements.
The [JIT comparison](baselines/jit-2026-12-14.md) includes a BIOS boot and
the cost of linking on both small and large working sets.

On a native host, enable the optional JIT modes with

```sh
cargo test -p playastation --lib --locked --features jit
cargo bench -p playastation --locked --features jit --bench cpu -- --test
cargo bench -p playastation --locked --features jit --bench cpu
```

## What is measured

`cpu.rs` runs identical MIPS programs through `CpuEngine`. Each mode uses a
fixed policy and the engine's normal policy lookup.

| Label | Policy | Execution |
|---|---|---|
| `interpreter` | `Interpreter` | Fetch and execute a single instruction |
| `cached` | `CachedInterpreter` | Execute a decoded block |
| `jit` | `JitUnlinked` | Compile on first use and return after each block |
| `jit_linked` | `Jit` | Allow tail calls to already compiled targets |

Both JIT policies use the same generated code and fall back to decoded blocks
for unsupported instructions. The default console policy selects single
instructions when the remaining budget is below eight cycles. The separate
BIOS example also exercises that policy and JIT promotion by hit count.

The MIPS programs and reference results live in `support/mod.rs` and are shared
by the timing and memory executables.

Every program finishes at a `BREAK` instruction. Before measuring, all modes
are checked against independently computed register and RAM results, expected
PC, pending load/branch state, and exact guest cycles. Validation runs with a
fresh cache, the same cache again, and after `invalidate_all`. The budget is
the known total cycle count, including `BREAK`. All modes must reach it with
the same stop reason. The budget is checked between blocks.

| Workload | Work per iteration | Guest instructions | Guest cycles |
|---|---|---:|---:|
| `alu` | 4096 xorshift32 and wrapping-sum iterations | 40961 | 40961 |
| `branches` | 4096 data-dependent branch iterations | 40961 | 40961 |
| `ram_copy` | Copy and sum 4096 words (16 KiB), respecting load delay | 32769 | 53249 |
| `dispatch_64` | Visit 64 distinct blocks in a fixed permutation | 513 | 513 |
| `dispatch_4096` | Visit 4096 distinct blocks in a fixed permutation | 32769 | 32769 |
| `invalidation` | 256 stores into the currently executing code page | 1281 | 1793 |

Instruction counts include branch-delay NOPs and the final `BREAK`. Criterion's
elements/second is **guest instructions/second**, not guest cycles/second.
The dispatch workloads execute eight instructions per block and put block
starts 64 bytes apart. They cover both a small and a larger cache working set.
The invalidation workload writes the same instruction value back: it measures
page invalidation, early exit and decoding again, without changing the workload
between repeats.

## Timing boundaries

- **Warm** runs two complete passes before timing and retains the engine.
  The first pass compiles targets. The second can link edges to targets that
  were cold on first visit. The harness checks that native code ran and that
  linked runs actually used tail calls, except in `invalidation`. That workload
  evicts the active block and pays for recompilation even after warm-up.
  CPU registers are reset outside each timed iteration.
- **Cold** creates an engine with an empty code cache outside every timed
  iteration. The timer includes decoding, insertion, JIT setup, compilation
  and execution. Engine destruction is excluded. Repeated visits within that
  first pass can already hit the cache.
- Bus creation, RAM loading, reference calculations and validation are outside
  the timer in all modes. Input/code are fixed and outputs are overwritten on
  each pass, so the bus can be reused. Host CPU caches are not flushed.

The harness uses Criterion's `iter_batched_ref` with `PerIteration` to keep
setup/destruction outside the timer without retaining many large engine
instances. The measured routine is a complete program pass, not a single
lookup. See [Criterion's timing-loop documentation](https://bheisler.github.io/criterion.rs/book/user_guide/timing_loops.html).

The defaults are 50 samples, one second of warm-up and three seconds of
measurement per case. Both the program and the resulting state are observable
through `std::hint::black_box`. No tracing subscriber is installed.

## Memory measurements

`cpu_memory` is a separate executable with a counting allocator. It does not
measure time, and the Criterion executable does not use that allocator.
It reports bytes requested from the heap while the CPU engine is empty, after
one program pass, and after `invalidate_all`, plus the number of successful
allocations/reallocations during that pass. CPU/Bus construction, RAM images and
reference results are outside the measured allocation interval. Dropping the
engine must return the live allocation count to its starting value.

The heap totals include the index, decoded blocks and page tracking, not just
the index. `engine_size` is the separate inline size of `CpuEngine`. The numbers
exclude allocator bookkeeping, size-class rounding and resident-memory effects;
they are not process RSS. The invalidation case reports the surviving cache
after repeated stores, and its allocation count captures the churn.

## Scope

These are synthetic CPU/cache benchmarks, not BIOS boot, game frame times or
whole-console benchmarks. GPU, audio, DMA scheduling, GTE-heavy programs,
and indirect jumps are not measured. A change should
be evaluated across the cases, including cold execution and invalidation,
rather than by the fastest loop alone.

## BIOS comparison

Supply a local 512 KiB BIOS image to run the first three emulated seconds
with the software renderer and no disc.

```sh
cargo run -p playastation --release --locked --features jit --example compare_jit -- /path/to/bios.bin
```

The example checks both fixed JIT modes against the cached interpreter and
both threshold policies against the default scheduler policy. It compares
cycles, PC, GPRs, HI/LO, COP0 and pending loads and branches on every step,
RAM every 4096 steps and at the end, and final scratchpad and framebuffer.
Timing is separate from validation. Each of seven trials starts with a fresh
console and includes all JIT compilation. The order rotates between trials.
The example prints the samples, medians and native execution counters.

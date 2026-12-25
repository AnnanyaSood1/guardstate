![CI](https://github.com/AnnanyaSood1/guardstate/actions/workflows/ci.yml/badge.svg)
# guardstate

**The Rust side of CLSC, the Context-Lattice Sleepability Checker: an
atomic-context typestate analyzer that finds sleep-in-atomic violations at the
Rust-to-C FFI boundary of Rust-for-Linux.**

`guardstate` decides, for each foreign call in a MIR-shaped program, whether a
preemption-disabling lock guard may be live there, and joins that with the
C-side summary written by the
[Sleepability pass](https://github.com/AnnanyaSood1/sleepability-pass). A
violation is reported when the guard is held and the C callee may sleep, with
the flags passed at the call taken into account.

> **Status:** research prototype, version 0.2.2. Standard library only. 18 of 18
> tests pass, and an end-to-end demo runs the C pass and this analysis
> together. The input is MIR-shaped text, not real `rustc` MIR; real MIR is the
> successor project
> [`guardstate-mir`](https://github.com/AnnanyaSood1/guardstate-mir).

---

## Versions

| Version | Tests | What it is |
| --- | ---: | --- |
| `v0.2.0` (15 November 2026) | 13 | the state described in my Master's application |
| 0.2.1 (25 December 2026) | 17 | A review with an AI assistant found missing lock names (for example `spin_trylock` by name, the `_irq` variants and rwlocks). I applied the fix and checked it with new tests, `t14` to `t17`. |
| 0.2.2 (25 December 2026) | 18 | A further review with an AI assistant found that direct C calls, such as `mutex_lock` in a build without lockdep, had no summary record. The pass (0.3.0) now writes one for each function in its table. I applied the change and checked it with test `t18`. |

---

## The problem: a split invariant

Calling a function that may sleep while holding a spinlock can hang the
machine. In Rust-for-Linux the rule is split across two languages:

- the **atomic context** is set on the Rust side by a live guard, such as a
  `SpinLockGuard`;
- the **sleepability** of the callee is on the C side, reached through an
  `unsafe` call, usually a `rust_helper_*` shim.

klint tracks Rust-side context but needs manual annotation at the FFI; DSAC
finds sleep-in-atomic bugs in C but never sees the Rust guard. The violation
lives between them. CLSC computes each half over its own IR and joins them at
the call site:

```
report(site)  ⇔  State(site) = AtomicHeld  ∧  Summary(callee) = CanSleep
```

| CLSC objective | Where |
| --- | --- |
| O1: Rust-side atomic-context typestate | here, on MIR-shaped input |
| O2: C-side summary over LLVM IR | the Sleepability pass, read here as a `.clsc_summary` file |
| O3: the call-site join and diagnostics | here |

---

## Quick start

Requires Rust 1.75 or newer; no other dependencies.

```sh
cargo build
./run_tests.sh                     # every test, diffed against tests_mir/expected/

./target/debug/guardstate tests_mir/t11_alloc_flags.mir \
    --summary tests_mir/linux-6.18-helpers.clsc_summary
```

```
== sleep-in-atomic violations (State=AtomicHeld & callee=CanSleep) ==
VIOLATION driver_alloc::bb0 calls rust_helper_krealloc_node_align while holding atomic context
    why:   argument 3 = 0xcc0 has the reclaim bit 0x400
    guard: g0 = spin_lock acquired in driver_alloc::bb0
    c-side: rust_helper_krealloc_node_align -> krealloc_node_align_noprof
POSSIBLE  driver_alloc::bb2 calls rust_helper_krealloc_node_align while holding atomic context
    why:   callee may sleep iff argument 3 has bit 0x400; not a constant here
    guard: g0 = spin_lock acquired in driver_alloc::bb0
    c-side: rust_helper_krealloc_node_align -> krealloc_node_align_noprof

summary: 3 call site(s), 1 violation(s), 1 possible, 0 callee(s) not in the summary
```

The same allocation with `GFP_ATOMIC` (block `bb1`) is not reported.
`tests_mir/linux-6.18-helpers.clsc_summary` is the real summary of the Linux
6.18 Rust helpers, produced by the Sleepability pass.

## End-to-end demo

`demo/` runs the whole pipeline: kernel-shaped C helpers, compiled to LLVM IR,
summarised by the Sleepability pass, then joined with a driver written in the
MIR-shaped format.

```sh
git clone https://github.com/AnnanyaSood1/sleepability-pass ../sleepability-pass
(cd ../sleepability-pass && ./scripts/build.sh)
make -C demo          # build and run
make -C demo check    # compare with demo/expected.txt (also run in CI)
```

The summary is rebuilt only when the C side changes: `make` tracks the files,
and the pass itself skips the work when the IR hash in the existing summary
matches.

---

## The input format

A line-oriented, MIR-shaped text format; `#` starts a comment.

| Form | Meaning |
| --- | --- |
| `fn NAME` | begins a function; its first block is the entry |
| `bbN:` | begins a basic block |
| `g = acquire KIND` | guard acquisition |
| `drop g` | the guard's elaborated `Drop`: releases it |
| `storage_dead g` | the storage ends; does **not** release a guard |
| `call SYM -> bbN`, `call SYM(ARGS) -> bbN` | direct foreign call |
| `call_indirect {S1, S2}(ARGS) -> bbN` | call through a function pointer with a known target set |
| `drop_call g -> bbN` | `core::mem::drop(g)`: releases the guard |
| `forget_call g -> bbN` | `core::mem::forget(g)`: the guard stays held |
| `try g = KIND -> bbS bbF` | conditional acquire: the guard is live only on `bbS` |
| `branch bbA bbB ...` | multi-way branch, e.g. matching the `Result` of a `?` |
| `goto bbN`, `ret` | control flow |

Arguments are `_` (not a constant at this call), integers, named gfp constants
(`GFP_KERNEL`, `GFP_ATOMIC`, `GFP_NOWAIT`, `GFP_NOIO`, `GFP_NOFS`, with Linux 6.18
values), or an `|` of these.

**Guard kinds.** On non-PREEMPT_RT kernels every lock of the spinlock and
rwlock families disables preemption: `spin_lock`, `spin_trylock`,
`raw_spin_lock`, `raw_spin_trylock`, `read_lock`, `read_trylock`, `write_lock`
and `write_trylock`, each with an optional `_irq`, `_irqsave` or `_bh` suffix,
as well as `local_irq_save`, `local_irq_disable` and `preempt_disable`. Other
acquires (`mutex_lock`, `down_read`), and **any name not listed here**, are
treated as sleepable.

---

## How it works

1. **Parse** (`src/parse.rs`) the text into a CFG.
2. **Typestate** (`src/analysis.rs`). The lattice is two points,
   `Sleepable ⊑ AtomicHeld`; the state at a point is the set of live
   preemption-disabling guards. A forward dataflow runs to a least fixpoint,
   with the union at merges (a guard held on any incoming path is live). Only a
   guard's `Drop` releases it; `storage_dead` and `mem::forget` do not.
   `try_lock` raises the state only on its success edge.
3. **Join** (`src/analysis.rs`, `src/summary.rs`). For each call in atomic
   context, each possible target is looked up in the summary:

   | Target's summary | Report |
   | --- | --- |
   | `may_sleep` | VIOLATION |
   | `if_arg i` and argument *i* is a constant with the reclaim bit | VIOLATION |
   | `if_arg i` and argument *i* is a constant without it | none |
   | `if_arg i` and argument *i* is not a constant here | POSSIBLE |
   | `unknown` (the C side reaches an unresolved call) | POSSIBLE |
   | `atomic_safe`, or not in the summary | none |

   An indirect call is reported if any of its targets is. The legacy summary
   format, one CanSleep symbol per line, is still accepted.

[`DESIGN.md`](DESIGN.md) gives the transfer table, the design decisions, and
the soundness argument with its scope.

---

## The tests

| Test | Behaviour | Expected |
| --- | --- | --- |
| `t1_spinlock_sleep` | spinlock held, sleeping callee | violation |
| `t2_trylock_pathsens` | `try_lock` success against failure | violation on success only |
| `t3_early_drop` | `mem::drop` before the call | none |
| `t4_mutex_guard` | sleepable-lock guard | none |
| `t5_nonsleeping_callee` | spinlock held, non-sleeping callee | none |
| `t6_forget` | `mem::forget` keeps the lock | violation |
| `t7_trylock_with_drop` | a try-acquire under a held guard, outer guard dropped on failure | violation on the held path only |
| `t8_forget_storage_dead` | `mem::forget`, then the storage ends | violation |
| `t9_nested_guards` | two guards, the inner one dropped | violation while the outer is held |
| `t10_early_return` | the `?` shape: the error arm drops and returns | violation on the Ok arm only |
| `t11_alloc_flags` | allocation with `GFP_KERNEL`, `GFP_ATOMIC`, unknown flags | violation, none, possible |
| `t12_known_targets` | function pointer with a known target set | violation with three targets, none with two |
| `t13_unknown_callee` | C callee with an unresolved indirect call | possible |
| `t14_trylock_name` | `spin_trylock` by name | violation on success only |
| `t15_spin_lock_irq` | `_irq` variant held | violation |
| `t16_rwlock` | `read_lock`, then `write_lock` | two violations |
| `t17_sleeping_locks` | `down_read` and `mutex_trylock` | none |
| `t18_direct_call` | `mutex_lock`, `msleep`, `synchronize_rcu` called with no helper; one callee in no record | three violations, one not summarised |

t11 to t13 and t18 use the real Linux 6.18 helper summary.

---

## Scope and limitations

- **MIR-shaped input**, not real `rustc` MIR (see `guardstate-mir`).
- **Per function.** A guard taken in a caller, or flags passed through Rust
  wrappers before the foreign call, are not followed; in real Rust-for-Linux
  code both are common, and both are Master's work.
- **Locks are recognised by name.** Only the names under *Guard kinds* count.
  Any other acquire, such as `rcu_read_lock` or a guard type that holds a
  spinlock inside it, is treated as sleepable, so a violation under it is
  **silently missed**.
- **Destructors are not analysed.** Releasing a guard is modelled, but code run
  by a `Drop` is not, so a sleeping destructor under a lock is missed.
- **A callee missing from the summary is not reported**; the tool prints how
  many there were. Direct C calls are judged only if the function is in the
  pass's primitive table, which lists a few of them.
- **Function pointers** only with a known target set.
- **Atomic context entered from C** (interrupt handlers, callbacks) and
  **PREEMPT_RT** are out of scope.
- Within this scope, which includes the lock names listed above, the analysis
  never drops a guard the execution still holds, and it reports both definite
  and possible violations. See `DESIGN.md` §8.

---

## Project layout

```
guardstate/
├── src/
│   ├── main.rs       command line, deterministic output
│   ├── ir.rs         IR types, guard kinds, gfp constants
│   ├── parse.rs      text to CFG
│   ├── summary.rs    reads .clsc_summary and legacy summaries
│   └── analysis.rs   typestate, fixpoint, join
├── tests_mir/        t1..t18, expected outputs, summaries
├── demo/             C helpers + Sleepability pass + this analysis, end to end
├── run_tests.sh      build, run every test, diff
├── DESIGN.md         design document
└── CONTRIBUTING.md
```

---

## Roadmap

1. Real MIR, in `guardstate-mir`.
2. Rust-side summaries across function boundaries, for guards and for flags.
3. In-band checks such as `in_atomic()`, added where the evaluation shows they
   reduce false reports.
4. Beyond v1, as in the research plan: atomic context entered from C, and the
   IRQ-disabled and RCU read-side contexts.

---

## References

- J.-J. Bai, J. Lawall, S.-M. Hu. Effective detection of sleep-in-atomic-context
  bugs in the Linux kernel. ACM TOCS 36(4), 2020. (DSAC.)
- J. Corbet. Preventing atomic-context violations in Rust code with klint.
  LWN.net, 2023.
- K. Suzuki, K. Ishiguro, K. Kono. Balancing analysis time and bug detection:
  daily development-friendly bug detection in Linux. USENIX ATC 2024. (FiTx.)
- R. E. Strom, S. Yemini. Typestate: a programming language concept for
  enhancing software reliability. IEEE TSE, 1986.

---

## Authorship, license, and citation

**Author:** Annanya Sood — <annanyas0142@gmail.com>

I scoped this project and own its design. The decisions are mine: to implement
the Rust half and the join, so that the two artifacts share a contract — the
summary file — and together demonstrate the split invariant end to end; to
represent the abstract state as the *set* of live preemption-disabling guards
rather than a single bit, so nested guards drop precisely; to take the union at
control-flow merges, which is the sound direction for a detector; to key guard
liveness on the guard's elaborated `Drop` rather than lexical scope; to treat
`mem::forget` conservatively, since the guard's `Drop` never runs and preemption
stays disabled; to make conditional acquisition branch-sensitive so `try_lock`
fires only where it succeeded; and to test the lattice on MIR-shaped input,
as the C-side pass is tested on kernel-shaped `.c` files, rather
than claiming a `rustc` frontend the artifact does not have. Each test isolates
one behaviour of the lattice or the join, with a near-miss control for
precision.

The implementation was written with AI assistance (Claude, by Anthropic) working
to that direction. I can account for each component and the reasoning behind it,
and I take responsibility for the artifact as published.

**License:** GPL-2.0 (see [`LICENSE`](LICENSE)). GPL-2.0 is chosen to match the
Linux kernel, since this work targets Rust-for-Linux. Each source file carries an
`SPDX-License-Identifier: GPL-2.0` header per kernel convention.

**Design document:** see [`DESIGN.md`](DESIGN.md) for the architecture, the
lattice and transfer functions, the design decisions and their rationale, the
soundness argument, the testing strategy, and the roadmap.

**Citing this work:** if you reference `guardstate`, please cite it as the
Rust-side component (objective O1 and the call-site join) of CLSC, the
Context-Lattice Sleepability Checker, by
Annanya Sood, and see the research proposal for the full design and evaluation
plan.

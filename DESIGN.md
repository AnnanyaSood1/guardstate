<!--
SPDX-License-Identifier: GPL-2.0
Author: Annanya Sood <annanyas0142@gmail.com>
-->

# guardstate: design document

**Author:** Annanya Sood &lt;annanyas0142@gmail.com&gt;
**Component:** the Rust-side atomic-context typestate and the call-site join of
CLSC, the Context-Lattice Sleepability Checker
**Version:** 0.2.2, research prototype on MIR-shaped input

---

## Contents

1. [Purpose and context](#1-purpose-and-context)
2. [Goals and non-goals](#2-goals-and-non-goals)
3. [Architecture](#3-architecture)
4. [The input: MIR-shaped IR](#4-the-input-mir-shaped-ir)
5. [The analysis](#5-the-analysis)
6. [The call-site join](#6-the-call-site-join)
7. [Design decisions](#7-design-decisions)
8. [Soundness argument](#8-soundness-argument)
9. [Precision](#9-precision)
10. [Testing](#10-testing)
11. [Limitations](#11-limitations)
12. [Map to the research plan and future work](#12-map-to-the-research-plan-and-future-work)
13. [References](#13-references)

---

## 1. Purpose and context

In the Linux kernel, calling a function that **may sleep** while in **atomic
context** (holding a spinlock, in an interrupt handler, in an RCU read-side
section) can hang the machine. In Rust-for-Linux this one contract is split
across two languages:

- the **atomic context** is established on the Rust side by a live lock guard,
  such as a `SpinLockGuard`;
- the **sleepability** of the called routine lives on the C side, reached
  through an `unsafe` foreign call, usually a `rust_helper_*` shim.

Existing tools see one half each. klint tracks Rust-side context but needs
manual annotation at the FFI; DSAC finds sleep-in-atomic bugs in C but never
sees the Rust guard. This is the **Split-Invariant Problem**.

CLSC decides the split invariant by computing each half over its own IR and
joining them at the foreign call site. This repository is the **Rust half and
the join**. The C half, a per-function summary over LLVM IR, is the companion
[Sleepability pass](https://github.com/AnnanyaSood1/sleepability-pass); its
`.clsc_summary` file is the only interface between the two.

Mapping to the research plan's objectives: O1 (the Rust-side typestate) on
MIR-shaped input; O3 (the join and its diagnostics) in full; O2 (the C-side
summary) is read from the companion pass.

---

## 2. Goals and non-goals

**Goals.**

- **G1.** For each foreign call site, decide whether a preemption-disabling
  guard may be live, precisely across branches, drops, early returns, nested
  guards and conditional (`try_lock`) acquisition.
- **G2.** Join that context with the C-side summary, deciding conditional
  summaries with the constant arguments at the call site, and report
  violations with a witness: which guard, acquired where, and the C-side chain
  to the primitive.
- **G3.** Be sound within the stated scope: never lose a guard that the
  concrete execution still holds.
- **G4.** Be deterministic and diff-tested; no dependencies beyond the Rust
  standard library.

**Non-goals for this artifact.**

- **N1.** Reading real `rustc` MIR. The front end is a MIR-shaped text format;
  real MIR is the successor project
  [`guardstate-mir`](https://github.com/AnnanyaSood1/guardstate-mir).
- **N2.** Following guards and flags across Rust function boundaries (the
  analysis is per function; see §11).
- **N3.** Atomic context that begins outside the function: interrupt handlers
  and C-to-Rust callbacks (doctoral scope in the research plan).

---

## 3. Architecture

```
 input.mir ─▶ parse.rs ─▶ CFG (ir.rs) ─▶ analysis.rs: fixpoint ─▶ call sites ─┐
                                                                              ├─▶ join ─▶ reports
 helpers.clsc_summary ─▶ summary.rs ──────────────────────────────────────────┘
        (written by the Sleepability pass from the C helpers' LLVM IR)
```

| Module | Responsibility |
| --- | --- |
| `src/ir.rs` | IR types, guard classification, named gfp constants (Linux 6.18 values) |
| `src/parse.rs` | line-oriented parser: text to CFG |
| `src/summary.rs` | reads `.clsc_summary` files and the legacy one-symbol-per-line list |
| `src/analysis.rs` | the typestate lattice, the fixpoint, and the join |
| `src/main.rs` | command line and deterministic output |
| `demo/` | the full pipeline: C helpers, the pass, the summary, this analysis |

---

## 4. The input: MIR-shaped IR

**Why MIR.** The property depends on where a guard is actually released, not
on its lexical scope: early `core::mem::drop`, the drops inserted on `?` and
early-return paths, and `mem::forget` all move the release point. After drop
elaboration, MIR states each release explicitly as a `Drop` terminator, so the
analysis targets that stage. This prototype models its shape, which is enough
to exercise the lattice without `rustc` internals.

**Grammar** (`src/parse.rs`):

| Form | Meaning |
| --- | --- |
| `g = acquire KIND` | guard acquisition |
| `drop g` | the guard's elaborated `Drop`: releases it |
| `storage_dead g` | the local's storage ends; **does not** release a guard |
| `call SYM(ARGS) -> bb` | direct foreign call; arguments optional |
| `call_indirect {S1, S2, ...}(ARGS) -> bb` | call through a function pointer with a known target set |
| `drop_call g -> bb` | `core::mem::drop(g)` |
| `forget_call g -> bb` | `core::mem::forget(g)` |
| `try g = KIND -> bbS bbF` | conditional acquire (`spin_trylock`) |
| `branch bb1 bb2 ...` | multi-way branch (MIR `SwitchInt`), e.g. on a `Result` |
| `goto bb`, `ret` | control flow |

An argument is `_` (not a constant at this call site), an integer, a named gfp
constant (`GFP_KERNEL`, `GFP_ATOMIC`, `GFP_NOWAIT`, `GFP_NOIO`, `GFP_NOFS`, with
the values of Linux 6.18's `gfp_types.h`), or an `|` of these.

**Guard classification.** On non-PREEMPT_RT kernels every lock of the spinlock
and rwlock families disables preemption, so `spin_lock`, `spin_trylock`,
`raw_spin_lock`, `raw_spin_trylock`, `read_lock`, `read_trylock`, `write_lock`
and `write_trylock`, each with an optional `_irq`, `_irqsave` or `_bh` suffix,
raise the state, as do `local_irq_save`, `local_irq_disable` and
`preempt_disable`. Every other acquire (`mutex_lock`, `down_read`) is sleepable
and does not. The match is by name, so a lock behind a different wrapper name is
missed; classifying by guard type is the job of `guardstate-mir`.

---

## 5. The analysis

**Lattice.** Two points, `Sleepable ⊑ AtomicHeld`. The abstract state at a
point is the **set of live preemption-disabling guards**; the point is
AtomicHeld iff the set is non-empty. The two-point lattice is the image of the
set under "non-empty?", and the set keeps releases exact when guards nest.

**Transfer** (state `S`):

| Construct | Effect |
| --- | --- |
| `g = acquire K` | `S ∪ {g}` if `K` disables preemption, else `S` |
| `drop g`, `drop_call g` | `S \ {g}` |
| `storage_dead g` | `S` (no change) |
| `forget_call g` | `S` (no change: the `Drop` never runs) |
| `try g = K -> s f` | `s` gets `S ∪ {g}` if `K` disables preemption; `f` gets `S` |
| `call`, `call_indirect`, `goto`, `branch` | `S` to every successor; a call records the site |
| `ret` | no successor |

**Fixpoint.** Forward, to a least fixpoint, with the entry state empty and the
union of predecessor states at merges (may-held). The state is a subset of the
function's guards, so the lattice height is the number of guards and the
iteration terminates.

**Witness.** Every guard is mapped to its acquire block and kind, so a report
lists each live guard and where it was taken.

---

## 6. The call-site join

For each call site whose state is AtomicHeld, each possible target is decided
against its summary:

| Summary of the target | Arguments at the site | Report |
| --- | --- | --- |
| `may_sleep` | any | **VIOLATION** |
| `if_arg i` | argument *i* is a constant with the reclaim bit | **VIOLATION** |
| `if_arg i` | argument *i* is a constant without it | none |
| `if_arg i` | argument *i* is not a constant here (`_`) | **POSSIBLE** |
| `unknown` | any | **POSSIBLE** |
| `atomic_safe` | any | none |
| not in the summary | any | none; counted in the closing tally |

For `call_indirect`, the site is reported if **any** target would be, with the
strongest result and the target that causes it. This is the v1 scope of the
research plan for function pointers: a statically known target set, such as
`ReallocFunc` in `rust/kernel/alloc/allocator.rs`, which holds one of
`krealloc_node_align`, `vrealloc_node_align` and `kvrealloc_node_align`.

The predicate is the plan's
`report ⇔ State(site) = AtomicHeld ∧ Summary(callee) = CanSleep`, with
CanSleep decided per target and per argument. VIOLATION and POSSIBLE separate
"the C side says it sleeps" from "it may, depending on something this analysis
does not know", so neither is hidden.

Each report prints the reason, every live guard with its acquire site, and the
C-side witness chain from the summary:

```
VIOLATION driver_alloc::bb0 calls rust_helper_krealloc_node_align while holding atomic context
    why:   argument 3 = 0xcc0 has the reclaim bit 0x400
    guard: g0 = spin_lock acquired in driver_alloc::bb0
    c-side: rust_helper_krealloc_node_align -> krealloc_node_align_noprof
```

---

## 7. Design decisions

**D1. Text IR before real MIR.** Real MIR needs `rustc_private` and a pinned
nightly. Proving the lattice on MIR-shaped input first keeps the algorithm
separate from toolchain plumbing; the parser is the only part a real front end
replaces.

**D2. A set of live guards, not a bit or a counter.** A bit cannot say which
guard was dropped; a counter cannot tell a double drop of one guard from drops
of two. The set is exact.

**D3. Union at merges.** For a detector the sound direction over-approximates
the context: a guard held on any incoming path is live.

**D4. Only `Drop` releases a guard.** `mem::forget` suppresses the `Drop`, so
the lock stays held. Real MIR can still mark the forgotten local's storage
dead, so `storage_dead` must not release it either. Version 0.1 treated
`storage_dead` as a release and missed this case; test `t8_forget_storage_dead`
pins the fix.

**D5. Branch-sensitive `try_lock`.** A failed `try_lock` holds nothing, so the
guard is live only on the success edge. This is branch sensitivity (the two
edges of one branch), not full path sensitivity.

**D6. Conditional summaries decided at the call site.** The C side says
"may sleep iff argument *i* has the reclaim bit"; the Rust side knows the
constant at the call. Deciding there is what separates `GFP_ATOMIC` from
`GFP_KERNEL` allocations under a spinlock.

**D7. VIOLATION and POSSIBLE are separate.** An unresolved C-side call or a
non-constant flag is reported, not dropped, but marked so a reader can triage
the definite reports first.

**D8. Determinism and no dependencies.** Output is sorted by function and
block; only the standard library is used.

---

## 8. Soundness argument

**Claim.** For a function in the modelled fragment, if some execution reaches
a foreign call while a preemption-disabling guard of that function is held,
the abstract state at that call contains the guard; and if the C-side summary
is sound for the callee (see the Sleepability pass's design, §6), a sleeping
callee produces a VIOLATION or POSSIBLE report.

**Argument.**

- Acquire inserts the guard; only its `Drop` removes it. `storage_dead` and
  `forget_call` remove nothing, so no concrete release is missing from the
  abstraction, and no abstract release happens without a concrete one.
- Merges take the union, so a guard held on any predecessor path is in the
  in-state.
- `try` adds the guard on the success edge, where the concrete lock is held.
- At the join, `may_sleep` always reports; `if_arg` reports unless the
  argument is a constant without the bit, which is exactly when the C side
  guarantees no sleep; `unknown` reports; a known target set reports if any
  target does.

**Scope.** The claim covers guards acquired in the same function as the call.
It does not cover a guard taken by a caller (N2), atomic context entered from C
(N3), function pointers whose targets are not known, or PREEMPT_RT, where
`spinlock_t` becomes a sleeping lock.

---

## 9. Precision

Soundness is cheap; precision is the hard part. This analysis contributes:

- sleepable-lock guards never raise the state;
- `try_lock` raises the state only on success;
- releases are exact, so a guard dropped before a call clears the state;
- conditional summaries let `GFP_ATOMIC` allocations pass;
- a known target set is checked target by target, instead of being unknown.

Not yet modelled: in-band checks such as `in_atomic()` or `in_interrupt()`
guarding a call, which DSAC's path check uses to remove false reports. They
should be added only where the evaluation shows they matter.

---

## 10. Testing

Golden files, one behaviour per test, each diffed by `run_tests.sh`. Positive
cases (must report) are paired with near-miss negatives (must not).

| Test | Behaviour | Expected |
| --- | --- | --- |
| `t1_spinlock_sleep` | spinlock held, sleeping callee | violation |
| `t2_trylock_pathsens` | `try_lock` success against failure | violation on success only |
| `t3_early_drop` | `mem::drop` before the call | none |
| `t4_mutex_guard` | sleepable-lock guard | none |
| `t5_nonsleeping_callee` | spinlock held, non-sleeping callee | none |
| `t6_forget` | `mem::forget` keeps the lock | violation |
| `t7_trylock_with_drop` | a try-acquire nested under a held guard, outer guard dropped on the failure path | violation on the held path only |
| `t8_forget_storage_dead` | `mem::forget`, then the storage ends | violation (missed by version 0.1) |
| `t9_nested_guards` | two guards, the inner one dropped | violation while the outer is held |
| `t10_early_return` | the `?` shape: the error arm drops and returns | violation on the Ok arm only |
| `t11_alloc_flags` | allocation under a spinlock with `GFP_KERNEL`, `GFP_ATOMIC`, unknown flags | violation, none, possible |
| `t12_known_targets` | function pointer with three targets, then two | violation (`vrealloc` always may sleep), none |
| `t13_unknown_callee` | callee with an unresolved C-side call | possible |
| `t14_trylock_name` | `spin_trylock` by name | violation on success only |
| `t15_spin_lock_irq` | `_irq` variant held | violation |
| `t16_rwlock` | `read_lock`, then `write_lock` | two violations |
| `t17_sleeping_locks` | `down_read` and `mutex_trylock` | none |
| `t18_direct_call` | direct C calls with no helper, judged by name; one callee in no record | three violations, one not summarised |

Tests t1 to t10 use the legacy summary `tests_mir/can_sleep.txt`. Tests t14 to t17 also use the legacy summary. Tests t11 to
t13 and t18 use `tests_mir/linux-6.18-helpers.clsc_summary`, the real summary of the
Linux 6.18 Rust helpers written by the Sleepability pass. The `demo/` pipeline
is checked in CI against `demo/expected.txt`.

---

## 11. Limitations

- **Model fidelity.** The input is hand-written MIR-shaped text, not real
  `rustc` MIR. The chief threat is a construct real MIR produces that the text
  does not model.
- **Intraprocedural.** In real Rust-for-Linux code the guard is often taken in a
  driver while the foreign call happens inside a `kernel`-crate wrapper, and the
  gfp flags travel through Rust functions before reaching `ReallocFunc`. Both
  need Rust-side summaries across function boundaries: Master's work.
- **Function pointers** are handled only with a known target set.
- **Summary quality.** The join is as good as the C-side summary, which is
  sound relative to its primitive table.
- **Configuration.** Guard classification assumes non-PREEMPT_RT semantics.

---

## 12. Map to the research plan and future work

| Research-plan element | Here |
| --- | --- |
| Two-point lattice bound to guard liveness, keyed on the elaborated `Drop` | implemented on MIR-shaped input |
| Early return via `?`, `core::mem::drop`, branch-sensitive `spin_trylock`, conservative `mem::forget` | implemented and tested (t2, t3, t6, t8, t10) |
| Only spinlock-family guards raise the state | implemented (t4) |
| Join at the call site through a `rust_helper_*` shim or direct `extern` symbol | implemented; a direct symbol is judged only if the pass's table names it (t11, t18) |
| Function pointers with a statically known target set (v1) | implemented (t12) |
| Diagnostics | VIOLATION / POSSIBLE with guard and C-side witnesses |
| Real post-drop-elaboration MIR | the successor `guardstate-mir` |

Next, in order: real MIR in `guardstate-mir`; Rust-side summaries across
function boundaries for guards and flags; in-band `in_atomic()` checks; then
the doctoral extensions of the plan (IRQ-disabled and RCU read-side contexts,
and enforcement through types).

---

## 13. References

- J.-J. Bai, J. Lawall, S.-M. Hu. Effective detection of sleep-in-atomic-context
  bugs in the Linux kernel. ACM TOCS 36(4), 2020. (DSAC.)
- J. Corbet. Preventing atomic-context violations in Rust code with klint.
  LWN.net, 2023.
- K. Suzuki, K. Ishiguro, K. Kono. Balancing analysis time and bug detection:
  daily development-friendly bug detection in Linux. USENIX ATC 2024, pp.
  493–508. (FiTx.)
- R. E. Strom, S. Yemini. Typestate: a programming language concept for
  enhancing software reliability. IEEE TSE, 1986.
- C. Lattner, V. Adve. LLVM: a compilation framework for lifelong program
  analysis and transformation. CGO 2004.

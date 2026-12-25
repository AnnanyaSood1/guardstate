// SPDX-License-Identifier: GPL-2.0
// Author: Annanya Sood <annanyas0142@gmail.com>

//! MIR-shaped intermediate representation consumed by the typestate analysis.
//!
//! This is deliberately a small, standalone model of the fragment of Rust MIR
//! that the atomic-context typestate lattice cares about: guard acquisition,
//! the guard's `Drop`, storage markers, foreign calls (direct, or through a
//! function pointer with a known target set), and control flow. It is the
//! Rust-side analogue of the `.c -> LLVM IR` inputs used by the C-side
//! Sleepability pass: no rustc, no kernel build, just enough IR to exercise O1.

use std::collections::BTreeMap;

/// A MIR local (e.g. the slot holding a lock guard).
pub type Local = String;

/// Basic-block identifier, e.g. "bb0".
pub type BbId = String;

/// How a lock guard relates to atomic (preemption-disabling) context.
///
/// On non-PREEMPT_RT kernels every lock of the spinlock family disables
/// preemption, so its guard raises the lattice to AtomicHeld. Sleepable locks
/// (mutex, rw_semaphore) do not forbid sleeping: their guards are tracked but
/// never raise context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardKind {
    /// spin_lock / raw_spin_lock / spin_lock_irqsave / spin_lock_bh /
    /// local_irq_save / preempt_disable: raises context.
    PreemptDisabling,
    /// mutex_lock / down / anything else: does not raise context.
    Sleepable,
}

impl GuardKind {
    pub fn from_acquire_name(name: &str) -> GuardKind {
        if disables_preemption(name) {
            GuardKind::PreemptDisabling
        } else {
            GuardKind::Sleepable // mutex_lock, down_read, etc.
        }
    }
    pub fn raises_atomic(self) -> bool {
        matches!(self, GuardKind::PreemptDisabling)
    }
}

/// Whether an acquire name disables preemption (non-PREEMPT_RT).
///
/// The spinlock and rwlock families come with optional `_irq`, `_irqsave` and
/// `_bh` suffixes, so strip the suffix and compare the base name.
fn disables_preemption(name: &str) -> bool {
    if matches!(
        name,
        "preempt_disable" | "local_irq_save" | "local_irq_disable"
    ) {
        return true;
    }
    let base = name
        .strip_suffix("_irqsave")
        .or_else(|| name.strip_suffix("_irq"))
        .or_else(|| name.strip_suffix("_bh"))
        .unwrap_or(name);
    matches!(
        base,
        "spin_lock"
            | "spin_trylock"
            | "raw_spin_lock"
            | "raw_spin_trylock"
            | "read_lock"
            | "read_trylock"
            | "write_lock"
            | "write_trylock"
    )
}

/// An argument of a foreign call, as far as the Rust side knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Arg {
    /// Not a compile-time constant at this call site (`_` in the text format).
    Unknown,
    /// An integer constant, e.g. a gfp flags value.
    Const(u64),
}

/// Straight-line statements inside a basic block.
#[derive(Debug, Clone)]
pub enum Stmt {
    /// `LOCAL = acquire KIND` — unconditional guard acquisition.
    Acquire {
        local: Local,
        kind: GuardKind,
        name: String,
    },
    /// `drop LOCAL` — the guard's elaborated `Drop`: releases it.
    Drop { local: Local },
    /// `storage_dead LOCAL` — the local's storage ends. It does NOT release a
    /// guard: a guard is released only by its `Drop`. After `mem::forget`
    /// MIR still marks the storage dead, but the lock stays held.
    StorageDead {
        #[allow(dead_code)] // kept so the input round-trips; not used for liveness
        local: Local,
    },
}

/// Block terminators (control flow and calls, which in MIR are terminators).
#[derive(Debug, Clone)]
pub enum Term {
    /// `call SYMBOL(ARGS) -> BB` : a direct foreign call we may report on.
    Call {
        symbol: String,
        args: Vec<Arg>,
        target: BbId,
    },
    /// `call_indirect {T1, T2, ...}(ARGS) -> BB` : a call through a function
    /// pointer whose possible targets are known (e.g. the three realloc
    /// functions behind `ReallocFunc` in rust/kernel/alloc/allocator.rs).
    CallIndirect {
        targets: Vec<String>,
        args: Vec<Arg>,
        target: BbId,
    },
    /// `drop_call LOCAL -> BB` : `core::mem::drop(LOCAL)`, releases the guard.
    MemDrop { local: Local, target: BbId },
    /// `forget_call LOCAL -> BB` : `core::mem::forget(LOCAL)`. The guard's
    /// `Drop` never runs, so the lock stays held (conservative).
    MemForget {
        #[allow(dead_code)] // the forgotten guard simply stays live
        local: Local,
        target: BbId,
    },
    /// `try LOCAL = KIND -> SUCC FAIL` : conditional acquire (`spin_trylock`).
    /// The guard is live only on the success edge (branch-sensitive).
    TryAcquire {
        local: Local,
        kind: GuardKind,
        name: String,
        success: BbId,
        fail: BbId,
    },
    /// `branch BB1 BB2 ...` : a multi-way branch on a value the analysis does
    /// not track (MIR `SwitchInt`), e.g. matching the `Result` of a `?`.
    Branch { targets: Vec<BbId> },
    /// `goto BB`
    Goto { target: BbId },
    /// `ret`
    Ret,
}

#[derive(Debug, Clone)]
pub struct Block {
    pub id: BbId,
    pub stmts: Vec<Stmt>,
    pub term: Term,
}

#[derive(Debug, Clone)]
pub struct Function {
    pub name: String,
    pub entry: BbId,
    pub blocks: BTreeMap<BbId, Block>,
    /// Source order of blocks, for deterministic iteration.
    pub order: Vec<BbId>,
}

/// Named gfp constants accepted in call arguments. Values are those of
/// include/linux/gfp_types.h in Linux 6.18 (__GFP_DIRECT_RECLAIM is 0x400).
pub fn gfp_constant(name: &str) -> Option<u64> {
    match name {
        "GFP_KERNEL" => Some(0xcc0),  // __GFP_RECLAIM | __GFP_IO | __GFP_FS
        "GFP_NOFS" => Some(0xc40),    // __GFP_RECLAIM | __GFP_IO
        "GFP_NOIO" => Some(0xc00),    // __GFP_RECLAIM
        "GFP_ATOMIC" => Some(0x820),  // __GFP_HIGH | __GFP_KSWAPD_RECLAIM
        "GFP_NOWAIT" => Some(0x2800), // __GFP_KSWAPD_RECLAIM | __GFP_NOWARN
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_names() {
        for name in [
            "spin_lock",
            "spin_lock_irq",
            "spin_lock_irqsave",
            "spin_lock_bh",
            "spin_trylock",
            "raw_spin_lock_irqsave",
            "read_lock",
            "write_lock_bh",
            "preempt_disable",
            "local_irq_save",
        ] {
            assert!(GuardKind::from_acquire_name(name).raises_atomic(), "{name}");
        }
        for name in [
            "mutex_lock",
            "mutex_trylock",
            "down_read",
            "down_read_trylock",
        ] {
            assert!(
                !GuardKind::from_acquire_name(name).raises_atomic(),
                "{name}"
            );
        }
    }
}

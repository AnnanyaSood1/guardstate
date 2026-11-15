// SPDX-License-Identifier: GPL-2.0
// Author: Annanya Sood <annanyas0142@gmail.com>

//! Atomic-context typestate analysis (Rust side of CLSC, objective O1) and the
//! call-site join with the C-side summary (objective O3).
//!
//! Lattice: two points, Sleepable ⊑ AtomicHeld. The abstract state at a
//! program point is the SET of live preemption-disabling guard locals; the
//! state is AtomicHeld iff the set is non-empty. The set (not a single bit)
//! keeps drops precise when guards nest.
//!
//! Transfer: a forward dataflow to a least fixpoint over the block CFG. At
//! merges we take the UNION of predecessor states (a guard held on any
//! incoming path is live): the may-held direction, sound for a detector.
//! `spin_trylock` is branch-sensitive: the guard becomes live only on the
//! success edge. A guard is released only by its `Drop` (`drop`, `drop_call`);
//! `storage_dead` and `forget_call` never release it.

use crate::ir::*;
use crate::summary::{Summary, Verdict};
use std::collections::{BTreeMap, BTreeSet};

/// Set of live preemption-disabling guard locals at a program point.
type State = BTreeSet<Local>;

/// Where a guard was acquired, for the witness in a report.
#[derive(Debug, Clone)]
pub struct AcquireSite {
    pub bb: BbId,
    pub kind: String,
}

/// A foreign call site and the context in which it executes.
#[derive(Debug, Clone)]
pub struct CallSite {
    pub func: String,
    pub bb: BbId,
    /// One target for a direct call; the known target set for an indirect one.
    pub targets: Vec<String>,
    pub indirect: bool,
    pub args: Vec<Arg>,
    /// The live preemption-disabling guards here, with their acquire sites.
    pub held: Vec<(Local, AcquireSite)>,
}

impl CallSite {
    pub fn atomic_held(&self) -> bool {
        !self.held.is_empty()
    }
    pub fn callee_text(&self) -> String {
        if self.indirect {
            format!("{{{}}}", self.targets.join(", "))
        } else {
            self.targets[0].clone()
        }
    }
}

fn acquire_sites(f: &Function) -> BTreeMap<Local, AcquireSite> {
    let mut m = BTreeMap::new();
    for id in &f.order {
        let b = &f.blocks[id];
        for s in &b.stmts {
            if let Stmt::Acquire { local, name, .. } = s {
                m.entry(local.clone()).or_insert(AcquireSite {
                    bb: id.clone(),
                    kind: name.clone(),
                });
            }
        }
        if let Term::TryAcquire { local, name, .. } = &b.term {
            m.entry(local.clone()).or_insert(AcquireSite {
                bb: id.clone(),
                kind: name.clone(),
            });
        }
    }
    m
}

/// Apply a block's straight-line statements to `st`.
fn apply_stmts(b: &Block, st: &mut State) {
    for s in &b.stmts {
        match s {
            Stmt::Acquire { local, kind, .. } => {
                if kind.raises_atomic() {
                    st.insert(local.clone());
                }
            }
            Stmt::Drop { local } => {
                st.remove(local);
            }
            // Storage ending is not a release: after mem::forget the storage
            // is dead but the lock is still held.
            Stmt::StorageDead { .. } => {}
        }
    }
}

/// Successor states of a block, given its state after the statements.
fn successors(term: &Term, st: &State) -> Vec<(BbId, State)> {
    match term {
        Term::Call { target, .. } | Term::CallIndirect { target, .. } | Term::Goto { target } => {
            vec![(target.clone(), st.clone())]
        }
        Term::MemDrop { local, target } => {
            let mut s2 = st.clone();
            s2.remove(local); // core::mem::drop runs the guard's Drop
            vec![(target.clone(), s2)]
        }
        // forget: the guard's Drop never runs, so the lock stays held.
        Term::MemForget { target, .. } => vec![(target.clone(), st.clone())],
        Term::TryAcquire {
            local,
            kind,
            success,
            fail,
            ..
        } => {
            let mut succ = st.clone();
            if kind.raises_atomic() {
                succ.insert(local.clone()); // live only on the success edge
            }
            vec![(success.clone(), succ), (fail.clone(), st.clone())]
        }
        Term::Branch { targets } => targets.iter().map(|t| (t.clone(), st.clone())).collect(),
        Term::Ret => Vec::new(),
    }
}

/// Run the forward fixpoint. Returns the in-state of each block.
fn fixpoint(f: &Function) -> BTreeMap<BbId, State> {
    let mut in_state: BTreeMap<BbId, State> = f
        .order
        .iter()
        .map(|id| (id.clone(), State::new()))
        .collect();
    let mut changed = true;
    while changed {
        changed = false;
        let mut incoming: BTreeMap<BbId, State> = f
            .order
            .iter()
            .map(|id| (id.clone(), State::new()))
            .collect();
        for id in &f.order {
            let b = &f.blocks[id];
            let mut st = in_state[id].clone();
            apply_stmts(b, &mut st);
            for (t, s) in successors(&b.term, &st) {
                if let Some(dst) = incoming.get_mut(&t) {
                    dst.extend(s);
                }
            }
        }
        for id in &f.order {
            let merged = if *id == f.entry {
                State::new()
            } else {
                incoming[id].clone()
            };
            if merged != in_state[id] {
                in_state.insert(id.clone(), merged);
                changed = true;
            }
        }
    }
    in_state
}

/// Analyze one function: every foreign call site with its atomic context.
pub fn analyze_fn(f: &Function) -> Vec<CallSite> {
    let acq = acquire_sites(f);
    let in_state = fixpoint(f);
    let mut sites = Vec::new();
    for id in &f.order {
        let b = &f.blocks[id];
        let mut st = in_state[id].clone();
        apply_stmts(b, &mut st);
        let (targets, args, indirect) = match &b.term {
            Term::Call { symbol, args, .. } => (vec![symbol.clone()], args.clone(), false),
            Term::CallIndirect { targets, args, .. } => (targets.clone(), args.clone(), true),
            _ => continue,
        };
        let held = st.iter().map(|g| (g.clone(), acq[g].clone())).collect();
        sites.push(CallSite {
            func: f.name.clone(),
            bb: id.clone(),
            targets,
            indirect,
            args,
            held,
        });
    }
    sites
}

/// How sure a report is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Certainty {
    /// The callee may sleep (or does with these constant flags).
    Violation,
    /// It may sleep depending on something the analysis does not know: flags
    /// that are not constant here, or an unresolved call inside the callee.
    Possible,
}

/// A reported split-invariant violation.
#[derive(Debug, Clone)]
pub struct Report {
    pub site: CallSite,
    pub certainty: Certainty,
    /// The target that triggers the report (for an indirect call, the worst).
    pub target: String,
    pub why: String,
    pub via: Option<String>,
}

/// Decide one target at one call site.
fn decide(
    target: &str,
    args: &[Arg],
    sum: &Summary,
) -> Option<(Certainty, String, Option<String>)> {
    let e = sum.entries.get(target)?; // unsummarised: no claim either way
    match &e.verdict {
        Verdict::AtomicSafe => None,
        Verdict::MaySleep => Some((
            Certainty::Violation,
            "callee may sleep".into(),
            e.via.clone(),
        )),
        Verdict::Unknown => Some((
            Certainty::Possible,
            "callee reaches an unresolved indirect call".into(),
            e.via.clone(),
        )),
        Verdict::IfArg { args: idx, mask } => {
            let mut unknown_arg = None;
            for &i in idx {
                match args.get(i) {
                    Some(Arg::Const(c)) if c & mask != 0 => {
                        return Some((
                            Certainty::Violation,
                            format!("argument {} = {:#x} has the reclaim bit {:#x}", i, c, mask),
                            e.via.clone(),
                        ))
                    }
                    Some(Arg::Const(_)) => {}
                    _ => unknown_arg = Some(i),
                }
            }
            unknown_arg.map(|i| {
                (
                    Certainty::Possible,
                    format!(
                        "callee may sleep iff argument {} has bit {:#x}; not a constant here",
                        i, mask
                    ),
                    e.via.clone(),
                )
            })
        }
    }
}

/// The call-site join: `State(site) = AtomicHeld ∧ Summary(callee) = CanSleep`,
/// with CanSleep decided per target and per argument.
pub fn join(sites: &[CallSite], sum: &Summary) -> Vec<Report> {
    let mut out = Vec::new();
    for s in sites.iter().filter(|s| s.atomic_held()) {
        let mut best: Option<(Certainty, String, String, Option<String>)> = None;
        for t in &s.targets {
            if let Some((c, why, via)) = decide(t, &s.args, sum) {
                let better = match &best {
                    None => true,
                    Some(b) => c < b.0,
                };
                if better {
                    best = Some((c, t.clone(), why, via));
                }
            }
        }
        if let Some((certainty, target, why, via)) = best {
            out.push(Report {
                site: s.clone(),
                certainty,
                target,
                why,
                via,
            });
        }
    }
    out
}

/// Targets that the summary does not mention, for the closing tally.
pub fn unsummarised(sites: &[CallSite], sum: &Summary) -> BTreeSet<String> {
    sites
        .iter()
        .flat_map(|s| s.targets.iter())
        .filter(|t| !sum.entries.contains_key(*t))
        .cloned()
        .collect()
}

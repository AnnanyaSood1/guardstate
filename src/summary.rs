// SPDX-License-Identifier: GPL-2.0
// Author: Annanya Sood <annanyas0142@gmail.com>

//! Reading the C-side summary written by the Sleepability pass.
//!
//! Two formats are accepted.
//!
//! 1. `.clsc_summary` (format 1), one record per C function:
//!
//!        # clsc-summary 1
//!        # reclaim-mask: 0x400
//!        may_sleep   rust_helper_mutex_lock via=rust_helper_mutex_lock>mutex_lock
//!        if_arg      rust_helper_krealloc_node_align arg=3 mask=0x400 via=...
//!        unknown     rust_helper_poll_wait via=rust_helper_poll_wait>(indirect)
//!        atomic_safe rust_helper_spin_unlock
//!
//! 2. The legacy list: one CanSleep symbol per line. Every listed symbol is
//!    `may_sleep`; every other symbol is unsummarised.

use std::collections::BTreeMap;

/// What the C side says about one callee.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    AtomicSafe,
    MaySleep,
    /// May sleep iff one of these arguments has a bit of the mask.
    IfArg {
        args: Vec<usize>,
        mask: u64,
    },
    /// The callee reaches a call the C side could not resolve.
    Unknown,
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub verdict: Verdict,
    /// Witness chain from the summary, e.g. `f>g>mutex_lock`.
    pub via: Option<String>,
}

#[derive(Debug, Default)]
pub struct Summary {
    pub entries: BTreeMap<String, Entry>,
    /// Header lines kept for reporting (`ir-sha256`, `producer`).
    pub ir_sha256: Option<String>,
}

fn parse_hex(s: &str) -> Result<u64, String> {
    let h = s.strip_prefix("0x").unwrap_or(s);
    u64::from_str_radix(h, 16).map_err(|_| format!("bad hex value `{}`", s))
}

pub fn parse(text: &str) -> Result<Summary, String> {
    let mut sum = Summary::default();
    let mut default_mask: u64 = 0x400;
    for (no, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if let Some(h) = line.strip_prefix('#') {
            let h = h.trim();
            if let Some(m) = h.strip_prefix("reclaim-mask:") {
                default_mask = parse_hex(m.trim())?;
            } else if let Some(x) = h.strip_prefix("ir-sha256:") {
                sum.ir_sha256 = Some(x.trim().to_string());
            }
            continue;
        }
        if line.is_empty() {
            continue;
        }
        let err = |m: &str| format!("summary line {}: {} (`{}`)", no + 1, m, line);
        let toks: Vec<&str> = line.split_whitespace().collect();
        let (tag, name, rest) = match toks.len() {
            1 => ("may_sleep", toks[0], &toks[1..]), // legacy list
            _ => (toks[0], toks[1], &toks[2..]),
        };
        let mut args: Vec<usize> = Vec::new();
        let mut mask = default_mask;
        let mut via = None;
        for kv in rest {
            if let Some(v) = kv.strip_prefix("arg=") {
                for a in v.split(',') {
                    args.push(a.parse().map_err(|_| err("bad arg index"))?);
                }
            } else if let Some(v) = kv.strip_prefix("mask=") {
                mask = parse_hex(v).map_err(|e| err(&e))?;
            } else if let Some(v) = kv.strip_prefix("via=") {
                via = Some(v.to_string());
            } else {
                return Err(err("unknown field"));
            }
        }
        let verdict = match tag {
            "may_sleep" => Verdict::MaySleep,
            "atomic_safe" => Verdict::AtomicSafe,
            "unknown" => Verdict::Unknown,
            "if_arg" => {
                if args.is_empty() {
                    return Err(err("if_arg needs arg="));
                }
                Verdict::IfArg { args, mask }
            }
            _ => return Err(err("unknown verdict")),
        };
        sum.entries.insert(name.to_string(), Entry { verdict, via });
    }
    Ok(sum)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_formats() {
        let s = parse("# clsc-summary 1\n# reclaim-mask: 0x400\nif_arg k arg=3 mask=0x400 via=k>kmalloc\nmutex_helper\n").unwrap();
        assert_eq!(
            s.entries["k"].verdict,
            Verdict::IfArg {
                args: vec![3],
                mask: 0x400
            }
        );
        assert_eq!(s.entries["k"].via.as_deref(), Some("k>kmalloc"));
        assert_eq!(s.entries["mutex_helper"].verdict, Verdict::MaySleep);
    }
}

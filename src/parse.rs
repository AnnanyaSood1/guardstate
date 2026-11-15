// SPDX-License-Identifier: GPL-2.0
// Author: Annanya Sood <annanyas0142@gmail.com>

//! A tiny, line-oriented parser for the MIR-shaped input format.
//!
//! Grammar (one statement per line, `#` starts a comment):
//!
//!   fn NAME                         -- begins a function; first bb is the entry
//!   bbN:                            -- begins a basic block
//!     LOCAL = acquire KIND          -- unconditional guard acquire (statement)
//!     drop LOCAL                    -- the guard's elaborated Drop: releases it
//!     storage_dead LOCAL            -- storage ends; does NOT release a guard
//!     call SYMBOL -> bbN            -- direct foreign call (terminator)
//!     call SYMBOL(A, B, ...) -> bbN -- same, with arguments
//!     call_indirect {S1, S2}(A, ...) -> bbN
//!                                   -- call through a function pointer whose
//!                                      possible targets are S1, S2, ...
//!     drop_call LOCAL -> bbN        -- core::mem::drop(LOCAL)
//!     forget_call LOCAL -> bbN      -- core::mem::forget(LOCAL)
//!     try LOCAL = KIND -> bbS bbF   -- conditional acquire (spin_trylock)
//!     branch bbA bbB ...            -- multi-way branch (MIR SwitchInt)
//!     goto bbN                      -- unconditional branch
//!     ret                           -- return
//!
//! KIND is a kernel acquire name (spin_lock, raw_spin_lock, mutex_lock, ...).
//! An argument A is `_` (not a constant here), an integer (`0x820`, `2048`), a
//! named gfp constant (`GFP_KERNEL`), or several of these joined by `|`.

use crate::ir::*;
use std::collections::BTreeMap;

fn parse_arg(tok: &str) -> Result<Arg, String> {
    let tok = tok.trim();
    if tok == "_" || tok.is_empty() {
        return Ok(Arg::Unknown);
    }
    let mut v: u64 = 0;
    for part in tok.split('|') {
        let p = part.trim();
        if p == "_" {
            return Ok(Arg::Unknown); // OR with an unknown value is unknown
        }
        let n = if let Some(hex) = p.strip_prefix("0x") {
            u64::from_str_radix(hex, 16).map_err(|_| format!("bad hex argument `{}`", p))?
        } else if let Ok(d) = p.parse::<u64>() {
            d
        } else if let Some(c) = gfp_constant(p) {
            c
        } else {
            return Err(format!("unknown constant `{}`", p));
        };
        v |= n;
    }
    Ok(Arg::Const(v))
}

/// Split `HEAD(ARGS)` into HEAD and parsed arguments; no parentheses -> no args.
fn split_call(callee: &str) -> Result<(String, Vec<Arg>), String> {
    match callee.find('(') {
        None => Ok((callee.trim().to_string(), Vec::new())),
        Some(open) => {
            let close = callee.rfind(')').ok_or("missing `)` in call")?;
            let head = callee[..open].trim().to_string();
            let inner = &callee[open + 1..close];
            let args = if inner.trim().is_empty() {
                Vec::new()
            } else {
                inner
                    .split(',')
                    .map(parse_arg)
                    .collect::<Result<Vec<_>, _>>()?
            };
            Ok((head, args))
        }
    }
}

pub fn parse_module(src: &str) -> Result<Vec<Function>, String> {
    let mut funcs = Vec::new();
    let mut cur: Option<Function> = None;
    let mut cur_bb: Option<Block> = None;

    fn flush_bb(f: &mut Function, bb: &mut Option<Block>) {
        if let Some(b) = bb.take() {
            f.order.push(b.id.clone());
            f.blocks.insert(b.id.clone(), b);
        }
    }
    fn flush_fn(funcs: &mut Vec<Function>, cur: &mut Option<Function>, bb: &mut Option<Block>) {
        if let Some(mut f) = cur.take() {
            flush_bb(&mut f, bb);
            funcs.push(f);
        }
    }

    for (lineno, raw) in src.lines().enumerate() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let toks: Vec<&str> = line.split_whitespace().collect();
        let err = |m: &str| format!("line {}: {} (`{}`)", lineno + 1, m, line);

        if toks[0] == "fn" {
            flush_fn(&mut funcs, &mut cur, &mut cur_bb);
            let name = toks.get(1).ok_or_else(|| err("missing function name"))?;
            cur = Some(Function {
                name: name.to_string(),
                entry: String::new(),
                blocks: BTreeMap::new(),
                order: Vec::new(),
            });
            continue;
        }

        let f = cur
            .as_mut()
            .ok_or_else(|| err("statement outside a function"))?;

        if line.ends_with(':') {
            flush_bb(f, &mut cur_bb);
            let id = line.trim_end_matches(':').to_string();
            if f.entry.is_empty() {
                f.entry = id.clone();
            }
            cur_bb = Some(Block {
                id,
                stmts: Vec::new(),
                term: Term::Ret,
            });
            continue;
        }

        let b = cur_bb
            .as_mut()
            .ok_or_else(|| err("statement outside a basic block"))?;

        // LOCAL = acquire KIND
        if toks.len() >= 3 && toks[1] == "=" && toks[2] == "acquire" {
            let name = toks
                .get(3)
                .ok_or_else(|| err("acquire needs a kind"))?
                .to_string();
            let kind = GuardKind::from_acquire_name(&name);
            b.stmts.push(Stmt::Acquire {
                local: toks[0].to_string(),
                kind,
                name,
            });
            continue;
        }

        // The text before and after `->`, for terminators that have a target.
        let arrow = |what: &str| -> Result<(String, Vec<String>), String> {
            let (lhs, rhs) = line
                .split_once("->")
                .ok_or_else(|| err(&format!("{} needs ->", what)))?;
            let targets: Vec<String> = rhs.split_whitespace().map(|s| s.to_string()).collect();
            if targets.is_empty() {
                return Err(err(&format!("{} needs a target block", what)));
            }
            Ok((lhs.trim().to_string(), targets))
        };
        let need_local = || {
            toks.get(1)
                .map(|s| s.to_string())
                .ok_or_else(|| err("missing local"))
        };

        match toks[0] {
            "drop" => b.stmts.push(Stmt::Drop {
                local: need_local()?,
            }),
            "storage_dead" => b.stmts.push(Stmt::StorageDead {
                local: need_local()?,
            }),
            "goto" => {
                b.term = Term::Goto {
                    target: toks
                        .get(1)
                        .ok_or_else(|| err("goto needs a target"))?
                        .to_string(),
                }
            }
            "branch" => {
                if toks.len() < 2 {
                    return Err(err("branch needs at least one target"));
                }
                b.term = Term::Branch {
                    targets: toks[1..].iter().map(|s| s.to_string()).collect(),
                };
            }
            "ret" => b.term = Term::Ret,
            "call" => {
                let (lhs, t) = arrow("call")?;
                let (symbol, args) = split_call(lhs["call".len()..].trim()).map_err(|e| err(&e))?;
                b.term = Term::Call {
                    symbol,
                    args,
                    target: t[0].clone(),
                };
            }
            "call_indirect" => {
                let (lhs, t) = arrow("call_indirect")?;
                let rest = lhs["call_indirect".len()..].trim();
                let open = rest
                    .find('{')
                    .ok_or_else(|| err("call_indirect needs {TARGETS}"))?;
                let close = rest.find('}').ok_or_else(|| err("call_indirect needs }"))?;
                let targets: Vec<String> = rest[open + 1..close]
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                if targets.is_empty() {
                    return Err(err("call_indirect needs at least one target"));
                }
                let (_, args) =
                    split_call(&format!("f{}", &rest[close + 1..])).map_err(|e| err(&e))?;
                b.term = Term::CallIndirect {
                    targets,
                    args,
                    target: t[0].clone(),
                };
            }
            "drop_call" => {
                let (_, t) = arrow("drop_call")?;
                b.term = Term::MemDrop {
                    local: need_local()?,
                    target: t[0].clone(),
                };
            }
            "forget_call" => {
                let (_, t) = arrow("forget_call")?;
                b.term = Term::MemForget {
                    local: need_local()?,
                    target: t[0].clone(),
                };
            }
            "try" => {
                if toks.get(2) != Some(&"=") {
                    return Err(err("try syntax: try LOCAL = KIND -> succ fail"));
                }
                let (_, t) = arrow("try")?;
                let name = toks
                    .get(3)
                    .ok_or_else(|| err("try needs a kind"))?
                    .to_string();
                b.term = Term::TryAcquire {
                    local: toks[1].to_string(),
                    kind: GuardKind::from_acquire_name(&name),
                    name,
                    success: t[0].clone(),
                    fail: t
                        .get(1)
                        .ok_or_else(|| err("try needs a fail target"))?
                        .clone(),
                };
            }
            _ => return Err(err("unrecognised statement")),
        }
    }

    flush_fn(&mut funcs, &mut cur, &mut cur_bb);
    Ok(funcs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_and_constants() {
        assert_eq!(parse_arg("_").unwrap(), Arg::Unknown);
        assert_eq!(parse_arg("0x820").unwrap(), Arg::Const(0x820));
        assert_eq!(parse_arg("GFP_KERNEL").unwrap(), Arg::Const(0xcc0));
        assert_eq!(parse_arg("GFP_ATOMIC|0x100").unwrap(), Arg::Const(0x920));
        assert_eq!(parse_arg("GFP_ATOMIC|_").unwrap(), Arg::Unknown);
        assert!(parse_arg("GFP_BOGUS").is_err());
    }

    #[test]
    fn indirect_call() {
        let src = "fn f\nbb0:\n  call_indirect {a, b}(_, GFP_ATOMIC) -> bb1\nbb1:\n  ret\n";
        let m = parse_module(src).unwrap();
        match &m[0].blocks["bb0"].term {
            Term::CallIndirect { targets, args, .. } => {
                assert_eq!(targets, &vec!["a".to_string(), "b".to_string()]);
                assert_eq!(args, &vec![Arg::Unknown, Arg::Const(0x820)]);
            }
            t => panic!("unexpected {:?}", t),
        }
    }
}

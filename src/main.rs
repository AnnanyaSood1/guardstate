// SPDX-License-Identifier: GPL-2.0
// Author: Annanya Sood <annanyas0142@gmail.com>

//! guardstate — the Rust-side atomic-context typestate analyzer of CLSC
//! (Context-Lattice Sleepability Checker), with the call-site join against
//! the C-side summary written by the Sleepability pass.
//!
//! Usage:
//!   guardstate <input.mir> [--summary <file>]
//!
//! The input is MIR-shaped text (see src/parse.rs). The summary is either a
//! `.clsc_summary` file from the Sleepability pass or a legacy list of
//! CanSleep symbols, one per line (see src/summary.rs). Without a summary,
//! guardstate prints only the atomic context at each foreign call site.

mod analysis;
mod ir;
mod parse;
mod summary;

use analysis::Certainty;
use std::process::exit;

fn die(msg: String) -> ! {
    eprintln!("error: {}", msg);
    exit(2);
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        eprintln!("usage: {} <input.mir> [--summary <file>]", args[0]);
        exit(2);
    }
    let input = &args[1];
    let mut summary_path: Option<String> = None;
    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "--summary" => {
                summary_path = Some(
                    args.get(i + 1)
                        .cloned()
                        .unwrap_or_else(|| die("--summary needs a path".into())),
                );
                i += 2;
            }
            a => die(format!("unknown argument {}", a)),
        }
    }

    let src = std::fs::read_to_string(input)
        .unwrap_or_else(|e| die(format!("cannot read {}: {}", input, e)));
    let funcs = parse::parse_module(&src).unwrap_or_else(|e| die(format!("parse error: {}", e)));

    let mut sites = Vec::new();
    for f in &funcs {
        sites.extend(analysis::analyze_fn(f));
    }
    sites.sort_by(|a, b| (a.func.as_str(), a.bb.as_str()).cmp(&(b.func.as_str(), b.bb.as_str())));

    println!("== atomic-context at FFI call sites ==");
    for s in &sites {
        println!(
            "{}::{} -> {:<28} [{}]",
            s.func,
            s.bb,
            s.callee_text(),
            if s.atomic_held() {
                "ATOMIC-HELD"
            } else {
                "SLEEPABLE"
            }
        );
    }

    let Some(path) = summary_path else { return };
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| die(format!("cannot read summary {}: {}", path, e)));
    let sum = summary::parse(&text).unwrap_or_else(|e| die(e));

    let reports = analysis::join(&sites, &sum);
    println!("\n== sleep-in-atomic violations (State=AtomicHeld & callee=CanSleep) ==");
    if reports.is_empty() {
        println!("(none)");
    }
    for r in &reports {
        let tag = match r.certainty {
            Certainty::Violation => "VIOLATION",
            Certainty::Possible => "POSSIBLE ",
        };
        let what = if r.site.indirect {
            format!("{} (via function pointer)", r.target)
        } else {
            r.target.clone()
        };
        println!(
            "{} {}::{} calls {} while holding atomic context",
            tag, r.site.func, r.site.bb, what
        );
        println!("    why:   {}", r.why);
        for (g, a) in &r.site.held {
            println!(
                "    guard: {} = {} acquired in {}::{}",
                g, a.kind, r.site.func, a.bb
            );
        }
        if let Some(v) = &r.via {
            println!("    c-side: {}", v.replace('>', " -> "));
        }
    }
    let violations = reports
        .iter()
        .filter(|r| r.certainty == Certainty::Violation)
        .count();
    let possible = reports.len() - violations;
    let unsum = analysis::unsummarised(&sites, &sum);
    println!(
        "\nsummary: {} call site(s), {} violation(s), {} possible, {} callee(s) not in the summary",
        sites.len(),
        violations,
        possible,
        unsum.len()
    );
}

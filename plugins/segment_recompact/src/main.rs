//! Thin CLI over the recompact library — see lib.rs for the actual surgery.

use std::env;
use std::process::exit;

use recompact::{
    cmd_assemble, cmd_auto, cmd_continue, cmd_doctor, cmd_eval, cmd_extract, cmd_gateway, cmd_handoff, cmd_hook, cmd_inproc_twin, cmd_install, cmd_job_compact, cmd_job_handoff, cmd_mcp, cmd_prewarm, cmd_probe, cmd_recall,
    cmd_pty_leader, cmd_rehydrate, cmd_resume, cmd_scan, cmd_shell, cmd_statusline, cmd_uninstall, cmd_update, cmd_verify, USAGE,
};

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        eprintln!("{USAGE}");
        exit(2);
    }
    let rc = match args[1].as_str() {
        "extract" => cmd_extract(&args[2..]),
        "assemble" => cmd_assemble(&args[2..]),
        "verify" => cmd_verify(&args[2..]),
        "probe" => cmd_probe(&args[2..]),
        "rehydrate" => cmd_rehydrate(&args[2..]),
        "mcp" => cmd_mcp(&args[2..]),
        "recall" => cmd_recall(&args[2..]),
        "hook" => cmd_hook(&args[2..]),
        "handoff" => cmd_handoff(&args[2..]),
        "prewarm" => cmd_prewarm(&args[2..]),
        "job-handoff" => cmd_job_handoff(&args[2..]),
        "job-compact" => cmd_job_compact(&args[2..]),
        "inproc-twin" => cmd_inproc_twin(&args[2..]),
        "gateway" => cmd_gateway(&args[2..]),
        "install" => cmd_install(&args[2..]),
        "auto" => cmd_auto(&args[2..]),
        "doctor" => cmd_doctor(&args[2..]),
        "update" => cmd_update(&args[2..]),
        "uninstall" => cmd_uninstall(&args[2..]),
        "version" | "--version" | "-V" => {
            println!("recompact {}", env!("CARGO_PKG_VERSION"));
            0
        }
        "continue" => cmd_continue(&args[2..]),
        "shell" => cmd_shell(&args[2..]),
        "pty-leader" => cmd_pty_leader(&args[2..]),
        "statusline" => cmd_statusline(&args[2..]),
        "resume" => cmd_resume(&args[2..]),
        "scan" => cmd_scan(&args[2..]),
        "eval" => cmd_eval(&args[2..]),
        "state" => recompact::state::cmd_state(&args[2..]),
        "push" => recompact::cmd_push(&args[2..]),
        _ => {
            eprintln!("{USAGE}");
            2
        }
    };
    exit(rc);
}

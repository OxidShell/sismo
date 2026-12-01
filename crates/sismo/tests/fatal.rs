//! A fatal signal in a child process leaves a crash report with the
//! history recorded before it, and the process still dies of the signal.
#![cfg(all(feature = "crash", unix))]
#![allow(unsafe_code, reason = "the child faults on purpose")]

use std::fs::File;
use std::os::unix::process::ExitStatusExt;
use std::process::Command;

use sismo::format::{FileReader, ReadOutcome, Record};

const CHILD: &str = "SISMO_FATAL_CHILD";

#[sismo::function]
fn before_the_crash() -> u32 {
    std::hint::black_box(7)
}

#[test]
fn a_segfault_leaves_a_crash_report() {
    if let Ok(dumps) = std::env::var(CHILD) {
        let _handle = sismo::install(
            sismo::config!()
                .flight_recorder(1 << 20)
                .dump_dir(dumps)
                .capture_crashes(true),
        )
        .unwrap();
        before_the_crash();
        // The collector seals what the thread flushed.
        sismo::handle().unwrap().flush();
        // SAFETY: none; this child exists to fault.
        unsafe { std::ptr::null_mut::<u32>().write_volatile(1) };
        unreachable!("the write above faults");
    }

    let root = std::env::temp_dir().join(format!("sismo-fatal-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    // Missing at install: the handler creates it.
    let dumps = root.join("nested").join("dumps");
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "a_segfault_leaves_a_crash_report", "--nocapture"])
        .env(CHILD, &dumps)
        .status()
        .unwrap();
    assert_eq!(status.signal(), Some(libc::SIGSEGV), "{status:?}");

    let reports = sismo::crash_reports(&dumps);
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert!(
        reports[0].name.ends_with("-sigsegv-crash.sismo"),
        "{}",
        reports[0].name
    );
    let records: Vec<Record> = FileReader::new(File::open(&reports[0].path).unwrap())
        .unwrap()
        .flat_map(|outcome| match outcome {
            ReadOutcome::Chunk(records) => records,
            ReadOutcome::Damaged { error, .. } => panic!("damaged: {error}"),
        })
        .collect();
    let named = records.iter().any(|record| {
        matches!(record, Record::Callsite(callsite) if callsite.name.contains("before_the_crash"))
    });
    let recorded = records
        .iter()
        .any(|record| matches!(record, Record::Batch { events, .. } if !events.is_empty()));
    assert!(named && recorded, "{records:?}");
    let _ = std::fs::remove_dir_all(root);
}

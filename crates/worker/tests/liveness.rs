//! Slice 0027, scenarios 5 to 9: the three signals ADR-0024 records are read correctly, and
//! each of its four classification cases reaches the verdict the ADR assigns it.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::process::{Child, Command};

use contributron_domain::task::WorkerLiveness;
use contributron_worker::liveness::{LostReason, Ownership, ProcFs};
use tempfile::TempDir;

/// Reads field 22 of a stat record the way the module under test must not: by splitting on
/// whitespace after the executable name, written out longhand here so the test's arithmetic
/// is visible rather than borrowed from the implementation.
fn independent_start_time_ticks(pid: u32) -> u64 {
    let raw = std::fs::read_to_string(format!("/proc/{pid}/stat")).expect("a stat record");
    let after_name = raw
        .rsplit_once(')')
        .expect("the comm field is parenthesised")
        .1;
    let fields: Vec<&str> = after_name.split_whitespace().collect();
    // Field 22 of the record, with fields 1 and 2 (pid and comm) already consumed, so the
    // twentieth remaining field, zero-indexed as 19.
    fields[19].parse().expect("a tick count")
}

fn host_boot_id() -> String {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .expect("a boot id")
        .trim()
        .to_owned()
}

/// A child that outlives the assertion, so its pid is alive while it is being classified.
struct LiveChild {
    child: Child,
}

impl LiveChild {
    fn spawn() -> Self {
        let child = Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("sleep is available");
        Self { child }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }
}

impl Drop for LiveChild {
    fn drop(&mut self) {
        // The child may already be gone, which is not a failure here. What matters is that a
        // successful kill is followed by a reap, so the test process leaves no zombie behind
        // for the next test's pid assertions to trip over.
        if self.child.kill().is_ok() && self.child.wait().is_err() {
            eprintln!("the fixture child could not be reaped");
        }
    }
}

#[test]
fn the_current_processs_record_carries_the_three_signals_read_independently() {
    let read = ProcFs::host().current().expect("this process is readable");

    assert_eq!(read.pid(), std::process::id());
    assert_eq!(
        read.start_time_ticks(),
        independent_start_time_ticks(std::process::id()),
        "the start time is field 22 of /proc/<pid>/stat",
    );
    assert_eq!(read.boot_id(), host_boot_id());
}

#[test]
fn a_record_from_another_boot_is_lost_without_consulting_the_process_table() {
    // The fixture process table is empty, so a classification that reached the pid lookup
    // would answer `ProcessGone`. Reaching `DifferentBoot` is what proves the boot id is
    // compared first, which ADR-0024 requires: a start time is measured since boot, so after
    // a reboot the pid and start-time pair can legitimately collide with a dead worker's.
    let proc_root = TempDir::new().expect("tmp");
    let boot_id_path = proc_root.path().join("boot_id");
    std::fs::write(&boot_id_path, "c0ffee00-0000-4000-8000-000000000001\n").expect("write");
    let proc_fs = ProcFs::rooted_at(proc_root.path(), &boot_id_path);
    let recorded = WorkerLiveness::new(4_321, 760_852, "deadbeef-0000-4000-8000-000000000002")
        .expect("a well-formed record");

    match proc_fs.classify(&recorded).expect("classify") {
        Ownership::Lost(LostReason::DifferentBoot { recorded, current }) => {
            assert_eq!(recorded, "deadbeef-0000-4000-8000-000000000002");
            assert_eq!(current, "c0ffee00-0000-4000-8000-000000000001");
        }
        other => panic!("expected a DifferentBoot verdict, got {other:?}"),
    }
}

#[test]
fn a_record_naming_a_dead_pid_is_lost() {
    // A reaped child's pid is genuinely absent. Pids are allocated sequentially up to
    // `pid_max`, which ADR-0024 measured at 4194304 on this host, so the pid cannot be
    // reissued between the reap and the classification a few microseconds later; and were it
    // reissued the verdict would be `PidReused`, which is still lost rather than live.
    let mut child = Command::new("true").spawn().expect("true is available");
    let pid = child.id();
    child.wait().expect("reap");
    let recorded = WorkerLiveness::new(pid, 760_852, host_boot_id()).expect("a well-formed record");

    match ProcFs::host().classify(&recorded).expect("classify") {
        Ownership::Lost(LostReason::ProcessGone { pid: reported }) => {
            assert_eq!(reported, pid);
        }
        other => panic!("expected a ProcessGone verdict, got {other:?}"),
    }
}

#[test]
fn a_live_pid_with_a_different_start_time_is_a_reused_pid_and_lost() {
    let child = LiveChild::spawn();
    let actual_ticks = independent_start_time_ticks(child.pid());
    // The same pid, the same boot, a different start time: this is what a reused pid looks
    // like, and it is the case a pid-only comparison would report as a live owner.
    let recorded = WorkerLiveness::new(child.pid(), actual_ticks.wrapping_add(1), host_boot_id())
        .expect("a well-formed record");

    match ProcFs::host().classify(&recorded).expect("classify") {
        Ownership::Lost(LostReason::PidReused {
            pid,
            recorded_ticks,
            actual_ticks: reported,
        }) => {
            assert_eq!(pid, child.pid());
            assert_eq!(recorded_ticks, actual_ticks.wrapping_add(1));
            assert_eq!(reported, actual_ticks);
        }
        other => panic!("expected a PidReused verdict, got {other:?}"),
    }
}

#[test]
fn a_record_whose_three_signals_all_match_is_live() {
    let proc_fs = ProcFs::host();
    let recorded = proc_fs.current().expect("this process is readable");

    assert_eq!(
        proc_fs.classify(&recorded).expect("classify"),
        Ownership::Live,
        "a record of a running process is its owner's, and its task is left alone",
    );
}

#[test]
fn a_stat_record_whose_command_name_holds_spaces_and_parentheses_still_parses() {
    // Field 2 of /proc/<pid>/stat is the executable name in parentheses and is not escaped,
    // so a process named `(my cmd)` shifts every field a whitespace split would count. A
    // misread here would compare a start time against some unrelated number and report a
    // living worker's task as a reused pid.
    let proc_root = TempDir::new().expect("tmp");
    let boot_id_path = proc_root.path().join("boot_id");
    let boot_id = "c0ffee00-0000-4000-8000-000000000001";
    std::fs::write(&boot_id_path, format!("{boot_id}\n")).expect("write");
    let pid = 4_321_u32;
    let pid_dir = proc_root.path().join(pid.to_string());
    std::fs::create_dir_all(&pid_dir).expect("mkdir");
    // Field 3 is the state letter and fields 4 to 21 are placeholders, so field 22 is the
    // nineteenth value after the command name.
    let padding = vec!["0"; 18].join(" ");
    std::fs::write(
        pid_dir.join("stat"),
        format!("{pid} ((my cmd) with spaces) S {padding} 760852 rest\n"),
    )
    .expect("write");
    let proc_fs = ProcFs::rooted_at(proc_root.path(), &boot_id_path);

    let recorded = WorkerLiveness::new(pid, 760_852, boot_id).expect("a well-formed record");
    assert_eq!(
        proc_fs.classify(&recorded).expect("classify"),
        Ownership::Live,
        "field 22 was read past the parenthesised command name",
    );
}

//! Slice 0027, scenario 14: the Linux-only guard ADR-0024 requires is present and loud.
//!
//! This reads the source rather than compiling for another target, and that is a deliberate
//! trade with a stated limit. The real proof is
//! `cargo check -p contributron-worker --target <non-linux>`, which needs that target's
//! standard library installed: on this machine only `x86_64-unknown-linux-gnu` is, so wiring
//! it would mean a toolchain download in every CI run for a check that would otherwise skip
//! every time, and a check that always skips is worse than one that is honest about its
//! scope.
//!
//! What this test covers is the risk that actually exists: the guard being deleted or
//! relaxed into a silent fallback by a later pass that wants the crate to build elsewhere.
//! What it does not cover is whether the compiler honours `compile_error!` under a `cfg`,
//! which is a language guarantee rather than a property of this repository.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

const LIVENESS_SOURCE: &str = include_str!("../src/liveness.rs");

#[test]
fn the_non_linux_build_fails_loudly_instead_of_degrading() {
    let guard = LIVENESS_SOURCE
        .find("#[cfg(not(target_os = \"linux\"))]")
        .expect("the liveness reader carries a non-Linux cfg guard (ADR-0024)");
    let after_guard = LIVENESS_SOURCE
        .get(guard..)
        .expect("the guard is inside the file");
    let next_item = after_guard
        .lines()
        .nth(1)
        .expect("the guard annotates something");
    assert!(
        next_item.trim_start().starts_with("compile_error!"),
        "the non-Linux cfg must guard a compile_error! and nothing else, so the build stops \
         rather than selecting a fallback. It currently guards: {next_item}",
    );

    // The message is what a developer on another platform reads, so it has to say where the
    // constraint comes from rather than merely that there is one.
    let message_start = guard;
    let message = LIVENESS_SOURCE
        .get(message_start..)
        .and_then(|rest| rest.split_once(");"))
        .map(|(message, _)| message)
        .expect("the compile_error! is terminated");
    assert!(
        message.contains("/proc"),
        "the message names the unportable thing, message was:\n{message}",
    );
    assert!(
        message.contains("ADR-0024"),
        "the message cites the decision, so the next reader finds the reasoning rather than \
         guessing at it, message was:\n{message}",
    );
}

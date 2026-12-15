//! The command's options: what it refuses before it runs.
#![cfg(feature = "cli")]
#![allow(clippy::unwrap_used)] // test helpers fail loudly

use std::process::Command;

/// `nestor-satellite run` with `args`: whether it ran, and what it said on stderr.
fn run(args: &[&str]) -> (bool, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_nestor-satellite"))
        .args(["run", "--core", "http://127.0.0.1:9", "--room", "salon"])
        .args(args)
        .output()
        .unwrap();
    (output.status.success(), String::from_utf8(output.stderr).unwrap())
}

#[test]
fn the_options_that_cannot_go_together_are_refused_before_anything_runs() {
    let cases: [(&[&str], &str); 9] = [
        (&["--test-audio", "--wake-word", "Nestor"], "--test-audio"),
        (&["--wake-variants", "Nester"], "--wake-word"),
        (&["--wake-sensitivity", "0.7"], "--wake-word"),
        (&["--wake-word", "Nestor", "--wake-sensitivity", "1.5"], "from 0 to 1"),
        (&["--wake-word", &"n".repeat(65)], "1 to 64"),
        (&["--test-audio", "--keywords-model", "kws/"], "--test-audio"),
        (&["--text-only", "--keywords-model", "kws/"], "--text-only"),
        (&["--text-only", "--no-heard-cue"], "--text-only"),
        (&["--test-audio", "--no-heard-cue"], "--test-audio"),
    ];
    for (args, named) in cases {
        let (ran, said) = run(args);
        assert!(!ran, "{args:?}");
        assert!(said.contains(named), "{args:?}: {said}");
    }
}

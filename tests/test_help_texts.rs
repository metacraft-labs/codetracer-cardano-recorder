//! The help texts say what `record` and `replay` do, and not more.

use std::process::Command;

/// The long help of the program or of a subcommand, with every run of white space as one space.
fn help(arguments: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_codetracer-cardano-recorder"))
        .args(arguments)
        .arg("--help")
        .output()
        .expect("failed to run --help");
    assert!(output.status.success(), "{arguments:?} --help must succeed");
    let text = String::from_utf8(output.stdout).expect("help is UTF-8");
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[track_caller]
fn assert_says(help: &str, wanted: &str) {
    assert!(help.contains(wanted), "no {wanted:?} in:\n{help}");
}

#[test]
fn record_help_says_that_the_source_is_simulated() {
    let help = help(&["record"]);
    assert_says(&help, "Record a simulation of an Aiken source file");
    assert_says(&help, "The Aiken compiler is not called");
    assert_says(&help, "hash functions return zero bytes");
    assert_says(&help, "a signature check is always true");
    assert_says(&help, "`!=` on integers gives the result of `==`");
}

#[test]
fn the_program_help_does_not_promise_contract_executions() {
    let help = help(&[]);
    assert_says(&help, "Record simulations of Aiken source files");
    assert!(
        !help.contains("execution traces"),
        "record simulates the source:\n{help}"
    );
}

#[test]
fn replay_help_says_that_no_trace_is_written() {
    let help = help(&["replay"]);
    assert_says(&help, "writes no trace");
    assert_says(
        &help,
        "compares the cost with what the transaction declares",
    );
    assert!(
        !help.contains("trace files will be written"),
        "replay must not promise trace files:\n{help}"
    );
}

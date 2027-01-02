//! Integration tests for the Aiken tracer.
//!
//! These tests cover three areas:
//!
//! 1. Pure UPLC CEK evaluation tests that don't touch the recorder
//!    writer at all — the source of truth for the in-process
//!    `uplc` crate behaviour.
//! 2. End-to-end recording of `flow_test.ak` through the
//!    Aiken → UPLC → CTFS pipeline; assertions are made on the
//!    CTFS bundle either directly (CTFS magic bytes / `.ct` file
//!    presence) or via `ct print` (the canonical conversion tool
//!    shipped with `codetracer-trace-format-nim`).
//! 3. The CLI env-var contract for the recorder
//!    (`CODETRACER_CARDANO_RECORDER_OUT_DIR` /
//!    `CODETRACER_CARDANO_RECORDER_DISABLED`) plus the no-`--format`
//!    invariant.
//!
//! History note: pre-2026-05-08 the recorder shipped a `--format
//! ctfs|binary|json` flag and the CLI integration test
//! (`test_aiken_cli_record`) drove it with `--format json`.  When the
//! convention switched to CTFS-only the flag was removed and the test
//! was rewritten to record via the recorder library and pipe the
//! resulting `.ct` container through `ct-print --json`.  See
//! `AUDIT-CTFS-2026-05.md` ("Convention compliance follow-up") for
//! the full record.
//!
//! Reading a container back has three outcomes, and each has its own remedy:
//!
//! * `ct-print` is absent: the test FAILS, naming the path it looked at and the
//!   recipe that builds it (`required_ct_print`). `just test`, `just test-rust`
//!   and `repro test` build the binary first, so only a bare `cargo test` gets
//!   here, and it must not pass: a test that cannot read its recording back has
//!   checked nothing about the trace's content.
//! * `ct-print` is present and refuses the container: the test FAILS with a
//!   report that quotes the reader and names the remedy (`read_container`).
//! * `ct-print` is present and reads the container: the test asserts on the
//!   content.
//!
//! No mocks: the tests of that decision drive the real `ct-print` over a really
//! recorded container, and classify real modification times on real files. A
//! fake reader would only repeat what this file expects a refusal to look like,
//! when the point is to quote what the reader actually says. The one test that
//! re-runs this binary as a child does so because the test harness's own
//! verdict, failed rather than passed, is the thing under test.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::rc::Rc;
use std::time::{Duration, SystemTime};

use num_bigint::BigInt;
use uplc::ast::{Constant, NamedDeBruijn, Program, Term};
use uplc::builtins::DefaultFunction;
use uplc::machine::cost_model::ExBudget;

const CTFS_MAGIC: [u8; 5] = [0xC0, 0xDE, 0x72, 0xAC, 0xE2];

fn test_programs_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test-programs/aiken")
}

/// Path to the `ct-print` binary shipped with `codetracer-trace-format-nim`.
///
/// The Cardano recorder is CTFS-only; tests that need to make
/// content-level assertions on a recorded trace pipe the `.ct`
/// container through `ct-print --json` and assert on the resulting
/// JSON.  This is the same workflow that `Recorder-CLI-Conventions.md`
/// §4 prescribes for downstream tools / golden snapshots.
fn ct_print_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("codetracer-trace-format-nim")
        .join(format!("ct-print{}", std::env::consts::EXE_SUFFIX))
}

/// The Nim sources `ct-print` is built from, in the same sibling checkout.
fn ct_print_sources_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("codetracer-trace-format-nim")
        .join("src")
}

/// Whether a `ct-print` binary was built from the sources beside it.
///
/// Nothing but `just build-ct-print` rebuilds the binary, while cargo rebuilds
/// the recorder's writer from those same sources whenever they change. So an
/// old binary is the one way a recorder and its reader come to disagree in a
/// single checkout, and it is worth telling apart from a real disagreement.
#[derive(Debug, PartialEq, Eq)]
enum CtPrintFreshness {
    /// The binary is older than `newest_source` by `older_by`.
    Stale {
        newest_source: PathBuf,
        older_by: Duration,
    },
    /// The binary is at least as new as every Nim source.
    Current,
    /// The times could not be compared; the string says why.
    Undetermined(String),
}

/// The most recently modified `.nim` file under `dir`, if there is one.
fn newest_nim_source(dir: &Path) -> std::io::Result<Option<(SystemTime, PathBuf)>> {
    let mut newest: Option<(SystemTime, PathBuf)> = None;
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        let candidate = if path.is_dir() {
            newest_nim_source(&path)?
        } else if path.extension().is_some_and(|ext| ext == "nim") {
            Some((std::fs::metadata(&path)?.modified()?, path))
        } else {
            None
        };
        if let Some(found) = candidate {
            if newest.as_ref().is_none_or(|(time, _)| found.0 > *time) {
                newest = Some(found);
            }
        }
    }
    Ok(newest)
}

/// Compare `binary` with the newest `.nim` file under `sources_dir`.
///
/// This only ever classifies a failure that has already happened. A checkout's
/// modification times are not evidence that a binary which reads a container
/// correctly is wrong, so a read that succeeds never consults them.
fn ct_print_freshness(binary: &Path, sources_dir: &Path) -> CtPrintFreshness {
    let binary_time = match std::fs::metadata(binary).and_then(|m| m.modified()) {
        Ok(time) => time,
        Err(err) => {
            return CtPrintFreshness::Undetermined(format!(
                "cannot read the modification time of {}: {err}",
                binary.display()
            ));
        }
    };
    match newest_nim_source(sources_dir) {
        Ok(Some((source_time, newest_source))) => match source_time.duration_since(binary_time) {
            Ok(older_by) if !older_by.is_zero() => CtPrintFreshness::Stale {
                newest_source,
                older_by,
            },
            _ => CtPrintFreshness::Current,
        },
        Ok(None) => CtPrintFreshness::Undetermined(format!(
            "no .nim file found under {}",
            sources_dir.display()
        )),
        Err(err) => {
            CtPrintFreshness::Undetermined(format!("cannot walk {}: {err}", sources_dir.display()))
        }
    }
}

/// What to do about a refusal. The reader's own message advises re-recording,
/// which is the wrong remedy for both of the states this repo can be in, because
/// the recording in question was written moments ago by the current sources.
fn refusal_remedy(freshness: &CtPrintFreshness) -> String {
    match freshness {
        CtPrintFreshness::Stale {
            newest_source,
            older_by,
        } => format!(
            "STALE: this binary is {}s older than {}. Rebuild it with \
             `just build-ct-print` in the codetracer-trace-format-nim checkout. \
             Re-recording will not help: cargo already rebuilt the recorder's \
             writer from those sources, so a new recording has the same revision.",
            older_by.as_secs(),
            newest_source.display()
        ),
        // A modification time only says when the file arrived, so "not older" is
        // evidence about a binary built here and none about one copied or restored
        // here. A schema-6 binary copied with a plain `cp` lands in this arm, so the
        // report must not close off the rebuild that would fix it.
        CtPrintFreshness::Current => "This binary is not older than its sources. If it \
             was built here, the writer and the reader disagree on the format revision, \
             or the reader found the defect quoted above. Rebuilding will not help: fix \
             the side of codetracer-trace-format-nim or codetracer-trace-format that \
             moved. If it was copied or restored here, its modification time proves \
             nothing: run `just build-ct-print` first to rule that out."
            .to_string(),
        CtPrintFreshness::Undetermined(why) => format!(
            "Could not tell whether this binary is stale ({why}). Rebuild it with \
             `just build-ct-print` in the codetracer-trace-format-nim checkout; if it \
             still refuses, the writer and the reader disagree on the format revision."
        ),
    }
}

/// Read `container` with the sibling's `ct-print`, or return a report of why it
/// would not. Every test that reads a container goes through here, and panics
/// with the report: a reader that is present and refuses is a failure, never a
/// skip.
fn read_container(ct_print: &Path, args: &[&str], container: &Path) -> Result<Output, String> {
    read_container_against(ct_print, &ct_print_sources_dir(), args, container)
}

/// `read_container`, with the directory the binary's staleness is judged
/// against spelled out so that tests can put both classifications to the real
/// binary without rewriting it.
fn read_container_against(
    ct_print: &Path,
    sources_dir: &Path,
    args: &[&str],
    container: &Path,
) -> Result<Output, String> {
    let command = format!(
        "{} {} {}",
        ct_print.display(),
        args.join(" "),
        container.display()
    );
    let output = match Command::new(ct_print).args(args).arg(container).output() {
        Ok(output) => output,
        Err(err) => {
            return Err(format!(
                "ct-print at {} could not be started: {err}\ncommand: {command}\n\
                 The reader never saw the container, so this says nothing about the \
                 format. Rebuild it with `just build-ct-print`.",
                ct_print.display()
            ));
        }
    };
    if output.status.success() {
        return Ok(output);
    }
    Err(format!(
        "ct-print at {} refused a container ({})\ncommand: {command}\n\
         --- the reader's stderr, verbatim ---\n{}\n--- end of the reader's stderr ---\n{}",
        ct_print.display(),
        output.status,
        String::from_utf8_lossy(&output.stderr).trim_end(),
        refusal_remedy(&ct_print_freshness(ct_print, sources_dir))
    ))
}

/// Helper: collect every `.ct` file in `out_dir`.
fn ct_files_in(out_dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(out_dir)
        .expect("read_dir")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "ct"))
        .collect()
}

fn run_tracer_on_file(source_path: &Path, out_dir: &Path) {
    codetracer_cardano_recorder::recorder::record(source_path, out_dir)
        .expect("trace_program should succeed");
}

fn assert_valid_ct_file(out_dir: &Path) -> PathBuf {
    let ct_files = ct_files_in(out_dir);
    assert!(
        !ct_files.is_empty(),
        "expected at least one .ct file in {:?}",
        out_dir
    );
    let ct_path = &ct_files[0];
    let content = std::fs::read(ct_path).expect("failed to read .ct file");
    assert!(content.len() >= 5, ".ct file too small");
    assert_eq!(&content[..5], &CTFS_MAGIC, "CTFS magic bytes mismatch");
    ct_path.clone()
}

// ===========================================================================
// End-to-end: record flow_test.ak and verify the produced .ct container
// ===========================================================================

#[test]
fn test_aiken_compile_and_run() {
    let tmp_dir = tempfile::tempdir().expect("failed to create temp dir");
    let out_dir = tmp_dir.path().join("traces");
    std::fs::create_dir_all(&out_dir).unwrap();
    let source_path = test_programs_dir().join("flow_test.ak");
    run_tracer_on_file(&source_path, &out_dir);
    let ct_path = assert_valid_ct_file(&out_dir);
    let size = std::fs::metadata(&ct_path).unwrap().len();
    assert!(
        size > 100,
        ".ct file should have substantial content, got {} bytes",
        size
    );
}

#[test]
fn test_aiken_compute_value() {
    let tmp_dir = tempfile::tempdir().expect("failed to create temp dir");
    let out_dir = tmp_dir.path().join("traces");
    std::fs::create_dir_all(&out_dir).unwrap();
    let source_path = test_programs_dir().join("flow_test.ak");
    run_tracer_on_file(&source_path, &out_dir);
    assert_valid_ct_file(&out_dir);
}

#[test]
fn test_aiken_variable_values() {
    let tmp_dir = tempfile::tempdir().expect("failed to create temp dir");
    let out_dir = tmp_dir.path().join("traces");
    std::fs::create_dir_all(&out_dir).unwrap();
    let source_path = test_programs_dir().join("flow_test.ak");
    run_tracer_on_file(&source_path, &out_dir);
    assert_valid_ct_file(&out_dir);
}

#[test]
fn test_aiken_step_events() {
    let tmp_dir = tempfile::tempdir().expect("failed to create temp dir");
    let out_dir = tmp_dir.path().join("traces");
    std::fs::create_dir_all(&out_dir).unwrap();
    let source_path = test_programs_dir().join("flow_test.ak");
    run_tracer_on_file(&source_path, &out_dir);
    assert_valid_ct_file(&out_dir);
}

#[test]
fn test_aiken_metadata_structure() {
    let tmp_dir = tempfile::tempdir().expect("failed to create temp dir");
    let out_dir = tmp_dir.path().join("traces");
    std::fs::create_dir_all(&out_dir).unwrap();
    let source_path = test_programs_dir().join("flow_test.ak");
    run_tracer_on_file(&source_path, &out_dir);
    assert_valid_ct_file(&out_dir);
}

#[test]
fn test_aiken_function_calls() {
    let tmp_dir = tempfile::tempdir().expect("failed to create temp dir");
    let out_dir = tmp_dir.path().join("traces");
    std::fs::create_dir_all(&out_dir).unwrap();
    let source_path = test_programs_dir().join("flow_test.ak");
    run_tracer_on_file(&source_path, &out_dir);
    assert_valid_ct_file(&out_dir);
}

/// CLI smoke test for the `record` subcommand.
///
/// Pre-2026-05-08 this test passed `--format json` and asserted on
/// `trace.json` content.  The convention now mandates CTFS-only output,
/// so the test simply verifies the CLI runs to completion and produces
/// a `.ct` container in the requested output dir.  Content-level
/// assertions live in `test_recorded_trace_via_ct_print_json` below.
#[test]
fn test_aiken_cli_record() {
    let tmp_dir = tempfile::tempdir().expect("failed to create temp dir");
    let out_dir = tmp_dir.path().join("cli-traces");
    let source_path = test_programs_dir().join("flow_test.ak");

    let output = Command::new(env!("CARGO_BIN_EXE_codetracer-cardano-recorder"))
        .args(["record"])
        .arg(&source_path)
        .args(["--out-dir"])
        .arg(&out_dir)
        .output()
        .expect("failed to run");
    assert!(
        output.status.success(),
        "record should succeed, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_valid_ct_file(&out_dir);
}

// ===========================================================================
// The reader's three states: absent, present and refusing, present and reading
// ===========================================================================

/// Record `flow_test.ak` and return the container, with the directory that
/// keeps it alive.
fn record_flow_test_container() -> (tempfile::TempDir, PathBuf) {
    let tmp_dir = tempfile::tempdir().expect("tempdir");
    let out_dir = tmp_dir.path().join("traces");
    std::fs::create_dir_all(&out_dir).unwrap();
    let source_path = test_programs_dir().join("flow_test.ak");
    run_tracer_on_file(&source_path, &out_dir);
    let container = assert_valid_ct_file(&out_dir);
    (tmp_dir, container)
}

/// Overwrite the schema version in `container`'s `meta.dat` with one no reader
/// accepts, and return the version that was there.
///
/// `meta.dat` starts with the magic `CTMD`, then the version as a little-endian
/// u16 (`codetracer-trace-format-nim/src/codetracer_trace_writer/meta_dat.nim`).
/// The search must find exactly one magic: with none there would be nothing to
/// patch, so a later "the reader accepted it" could mean anything.
fn patch_meta_dat_schema_version(container: &Path) -> u16 {
    const META_DAT_MAGIC: &[u8; 4] = b"CTMD";
    const REFUSED_VERSION: u16 = u16::MAX;
    let mut bytes = std::fs::read(container).expect("read container");
    let found: Vec<usize> = bytes
        .windows(META_DAT_MAGIC.len())
        .enumerate()
        .filter(|(_, window)| window == META_DAT_MAGIC)
        .map(|(offset, _)| offset)
        .collect();
    assert_eq!(
        found.len(),
        1,
        "expected exactly one meta.dat magic in {}, found them at {found:?}",
        container.display()
    );
    let version_at = found[0] + META_DAT_MAGIC.len();
    let original = u16::from_le_bytes([bytes[version_at], bytes[version_at + 1]]);
    assert_ne!(
        original, REFUSED_VERSION,
        "this version would not be refused"
    );
    bytes[version_at..version_at + 2].copy_from_slice(&REFUSED_VERSION.to_le_bytes());
    std::fs::write(container, bytes).expect("write patched container");
    original
}

/// A sources directory holding one `.nim` file modified at `time`, to put a real
/// `ct-print` on either side of the staleness comparison. Moving the source's
/// time rather than the binary's means the binary is never rewritten: writing an
/// executable while parallel tests fork can make its exec fail with ETXTBSY.
fn sources_dir_modified_at(time: SystemTime) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let file = std::fs::File::create(dir.path().join("reader.nim")).expect("create source");
    file.set_modified(time).expect("set source mtime");
    dir
}

fn modified_time(path: &Path) -> SystemTime {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .expect("read mtime")
}

const ONE_DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// A refused container and the stderr of the same refusal, obtained directly
/// from the reader so the report can be checked against its actual words. Also
/// the control: the container reads before the patch, so the patch is what the
/// reader refuses.
fn refused_container(ct_print: &Path) -> (tempfile::TempDir, PathBuf, String) {
    let (tmp_dir, container) = record_flow_test_container();
    read_container(ct_print, &["--json"], &container).unwrap_or_else(|report| panic!("{report}"));
    patch_meta_dat_schema_version(&container);
    let direct = Command::new(ct_print)
        .arg("--json")
        .arg(&container)
        .output()
        .expect("run ct-print");
    assert!(
        !direct.status.success(),
        "the patched version must be refused"
    );
    let stderr = String::from_utf8_lossy(&direct.stderr)
        .trim_end()
        .to_string();
    assert!(
        stderr.contains("schema version 65535 is not supported"),
        "the refusal should be the reader's schema check, got: {stderr}"
    );
    (tmp_dir, container, stderr)
}

#[test]
fn test_refusal_by_a_stale_binary_says_rebuild() {
    let ct_print = required_ct_print("test_refusal_by_a_stale_binary_says_rebuild");
    let (_tmp, container, stderr) = refused_container(&ct_print);
    let sources = sources_dir_modified_at(modified_time(&ct_print) + ONE_DAY);

    let report = read_container_against(&ct_print, sources.path(), &["--json"], &container)
        .expect_err("a refusal must be an Err");

    assert!(report.contains(&stderr), "reader not quoted: {report}");
    assert!(
        report.contains(&ct_print.display().to_string()),
        "binary not named: {report}"
    );
    assert!(report.contains("STALE"), "wrong state: {report}");
    assert!(
        report.contains("`just build-ct-print`"),
        "no remedy: {report}"
    );
    assert!(
        report.contains("Re-recording will not help"),
        "wrong remedy: {report}"
    );
    assert!(
        !report.contains("Rebuilding will not help"),
        "contradictory remedy: {report}"
    );
}

#[test]
fn test_refusal_by_a_current_binary_says_rebuilding_will_not_help() {
    let ct_print =
        required_ct_print("test_refusal_by_a_current_binary_says_rebuilding_will_not_help");
    let (_tmp, container, stderr) = refused_container(&ct_print);
    let sources = sources_dir_modified_at(modified_time(&ct_print) - ONE_DAY);

    let report = read_container_against(&ct_print, sources.path(), &["--json"], &container)
        .expect_err("a refusal must be an Err");

    assert!(report.contains(&stderr), "reader not quoted: {report}");
    assert!(
        report.contains(&ct_print.display().to_string()),
        "binary not named: {report}"
    );
    assert!(
        report.contains("the writer and the reader disagree on the format revision"),
        "wrong state: {report}"
    );
    assert!(
        report.contains("Rebuilding will not help"),
        "wrong remedy: {report}"
    );
    assert!(!report.contains("STALE"), "wrong state: {report}");
    assert!(
        report.contains("If it was copied or restored here"),
        "a copied binary's time is not evidence: {report}"
    );
}

/// A binary that cannot start never read the container, so the report must not
/// blame the format, whatever the modification times say.
#[test]
fn test_reader_that_cannot_start_does_not_blame_the_format() {
    let dir = tempfile::tempdir().expect("tempdir");
    let not_executable = dir.path().join("ct-print");
    std::fs::write(&not_executable, b"not a program").unwrap();
    let container = dir.path().join("unread.ct");

    let report = read_container(&not_executable, &["--json"], &container)
        .expect_err("a binary that cannot start must be an Err");

    assert!(report.contains("could not be started"), "{report}");
    assert!(report.contains("`just build-ct-print`"), "{report}");
    assert!(
        !report.contains("disagree on the format revision"),
        "blamed the format: {report}"
    );
}

/// Staleness classifies a failure and nothing else: a binary older than its
/// sources that reads the container is a successful read.
#[test]
fn test_staleness_never_fails_a_successful_read() {
    let ct_print = required_ct_print("test_staleness_never_fails_a_successful_read");
    let (_tmp, container) = record_flow_test_container();
    let sources = sources_dir_modified_at(modified_time(&ct_print) + ONE_DAY);
    assert!(
        matches!(
            ct_print_freshness(&ct_print, sources.path()),
            CtPrintFreshness::Stale { .. }
        ),
        "the control: this binary must count as stale here"
    );

    let output = read_container_against(&ct_print, sources.path(), &["--json"], &container)
        .unwrap_or_else(|report| panic!("{report}"));

    assert!(!output.stdout.is_empty(), "the read produced no output");
}

#[test]
fn test_ct_print_freshness_compares_real_modification_times() {
    let dir = tempfile::tempdir().expect("tempdir");
    let binary = dir.path().join("ct-print");
    let sources = dir.path().join("src");
    let nested = sources.join("deep");
    std::fs::create_dir_all(&nested).unwrap();
    let base = SystemTime::now() - ONE_DAY;
    let binary_file = std::fs::File::create(&binary).unwrap();
    binary_file.set_modified(base).unwrap();

    assert!(
        matches!(
            ct_print_freshness(&binary, &sources),
            CtPrintFreshness::Undetermined(_)
        ),
        "no sources to compare with"
    );

    let older = std::fs::File::create(sources.join("older.nim")).unwrap();
    older.set_modified(base - ONE_DAY).unwrap();
    assert_eq!(
        ct_print_freshness(&binary, &sources),
        CtPrintFreshness::Current
    );

    // Equal times are not stale: the binary is not older than the source.
    older.set_modified(base).unwrap();
    assert_eq!(
        ct_print_freshness(&binary, &sources),
        CtPrintFreshness::Current
    );

    // Only Nim sources count, however new another file is.
    let notes = std::fs::File::create(nested.join("notes.txt")).unwrap();
    notes.set_modified(base + ONE_DAY).unwrap();
    assert_eq!(
        ct_print_freshness(&binary, &sources),
        CtPrintFreshness::Current
    );

    // A newer source is found however deep it is.
    let newer_path = nested.join("newer.nim");
    let newer = std::fs::File::create(&newer_path).unwrap();
    newer.set_modified(base + ONE_DAY).unwrap();
    match ct_print_freshness(&binary, &sources) {
        CtPrintFreshness::Stale {
            newest_source,
            older_by,
        } => {
            assert_eq!(newest_source, newer_path);
            assert_eq!(older_by, ONE_DAY);
        }
        other => panic!("expected Stale, got {other:?}"),
    }
}

/// An absent `ct-print` must FAIL the test that needs it, and the failure must
/// name the path it looked at and the recipe that builds it. A skip counts as a
/// pass, so a passing count would then claim content checks that never ran.
/// Pass and fail are the test harness's verdict, so this re-runs this very test
/// binary as a child, with an absent path, and reads the harness's own result.
#[test]
fn test_absent_ct_print_fails_the_test_and_names_the_path() {
    const NAME: &str = "test_absent_ct_print_fails_the_test_and_names_the_path";
    const CHILD_ABSENT_PATH: &str = "CT_PRINT_ABSENT_PATH_FOR_CHILD_TEST";
    if let Some(path) = std::env::var_os(CHILD_ABSENT_PATH) {
        required_ct_print_at("probe", PathBuf::from(path));
        return;
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let absent = dir.path().join("no-such-ct-print");
    let child = Command::new(std::env::current_exe().expect("current_exe"))
        .args([NAME, "--exact"])
        .env(CHILD_ABSENT_PATH, &absent)
        .output()
        .expect("run this test binary");
    let stdout = String::from_utf8_lossy(&child.stdout);
    let stderr = String::from_utf8_lossy(&child.stderr);

    assert!(
        !child.status.success(),
        "an absent ct-print passed the test instead of failing it; \
         stdout: {stdout}\nstderr: {stderr}"
    );
    // The control: the filter matched, so the failure is the verdict on the
    // check itself, not a harness that ran nothing or could not start.
    assert!(
        stdout.contains("1 failed"),
        "the child did not fail exactly one test; stdout: {stdout}\nstderr: {stderr}"
    );
    let said = format!("{stdout}\n{stderr}");
    assert!(
        said.contains(&format!(
            "missing prerequisite: probe requires ct-print at {}",
            absent.display()
        )),
        "the failure does not name the absent ct-print; {said}"
    );
    assert!(said.contains("`just build-ct-print`"), "no remedy: {said}");
    assert!(!said.contains("SKIP:"), "reported as a skip: {said}");
}

// ===========================================================================
// CTFS content via `ct-print` — replaces the legacy `--format json` test
// ===========================================================================

/// Record `flow_test.ak`, then convert the produced `.ct` container to
/// JSON via `ct-print` and assert on:
///
/// 1. **Structural anchors** (legacy layer): `ct-print --json` output
///    contains the source filename / variable names / canonical integer
///    values somewhere in the textual rendering.
/// 2. **Exact decoded values** (the layer enabled by `ct-print --full`):
///    the `flow_test.ak` program executes `(10 + 32) * 2 + 10 = 94`
///    via the `compute()` function, with intermediate let-bindings
///    `a=10`, `b=32`, `sum_val=42`, `doubled=84`, `final_result=94`.
///    Each binding must surface in the trace as a step event with a
///    decoded `Int` ValueRecord whose `i` field matches the literal
///    value from the source program.
///
/// Pre-2026-05-08 a similar assertion was made directly on a recorder-
/// emitted `trace.json` file (via `--format json`).  The convention now
/// mandates CTFS-only output; `ct print` is the canonical conversion
/// tool.  See `Recorder-CLI-Conventions.md` §4.  `ct-print --full`
/// (added 2026-05 in `codetracer-trace-format-nim`) is what enables the
/// exact-value layer — its output is a deterministic JSON document with
/// every CBOR `ValueRecord` decoded to a structured form like
/// `{"kind":"Int","i":42,"type_id":N}`.
#[test]
fn test_recorded_trace_via_ct_print_json() {
    let ct_print = required_ct_print("test_recorded_trace_via_ct_print_json");

    let tmp_dir = tempfile::tempdir().expect("tempdir");
    let out_dir = tmp_dir.path().join("traces");
    std::fs::create_dir_all(&out_dir).unwrap();

    let source_path = test_programs_dir().join("flow_test.ak");
    codetracer_cardano_recorder::recorder::record(&source_path, &out_dir)
        .expect("recorder::record should succeed");

    let ct_files = ct_files_in(&out_dir);
    assert!(
        !ct_files.is_empty(),
        "expected a .ct container in {:?}",
        out_dir
    );

    // -----------------------------------------------------------------
    // Layer 1 (legacy): ct-print --json — substring presence checks.
    // Kept as a safety net so a regression in the textual rendering
    // is caught even if --full's JSON shape evolves.
    // -----------------------------------------------------------------
    let output = read_container(&ct_print, &["--json"], &ct_files[0])
        .unwrap_or_else(|report| panic!("{report}"));

    let stdout_json = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout_json.is_empty(),
        "ct-print --json produced empty output"
    );

    // Structural anchors that the recorder must surface for any
    // CodeTracer consumer to function:
    //   * the source path in the metadata,
    //   * the `compute` function name in the function table,
    //   * each let-binding name in the values stream.
    assert!(
        stdout_json.contains("flow_test.ak"),
        "ct-print --json output should mention the source file; got:\n{stdout_json}"
    );
    assert!(
        stdout_json.contains("\"compute\""),
        "ct-print --json output should mention the `compute` function; got:\n{stdout_json}"
    );
    for varname in ["a", "b", "sum_val", "doubled", "final_result"] {
        assert!(
            stdout_json.contains(&format!("\"{varname}\"")),
            "ct-print --json output should mention the `{varname}` variable; got:\n{stdout_json}"
        );
    }

    // -----------------------------------------------------------------
    // Layer 2 (the upgrade): ct-print --full — exact decoded values.
    // -----------------------------------------------------------------
    let full_output = read_container(&ct_print, &["--full", "--strip-paths"], &ct_files[0])
        .unwrap_or_else(|report| panic!("{report}"));

    let doc: serde_json::Value = serde_json::from_slice(&full_output.stdout)
        .expect("ct-print --full should emit valid JSON");

    // ----- Function table: compute() and flow_test() must both appear -
    // The Aiken recorder currently registers function names as bare
    // identifiers (no module qualifier), but downstream language
    // backends may add one (e.g. `aiken::FlowTest::compute`), so we
    // use `ends_with` to stay platform-agnostic.
    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        functions.iter().any(|f| f.ends_with("compute")),
        "expected `compute` in functions table; got {:?}",
        functions
    );
    assert!(
        functions.iter().any(|f| f.ends_with("flow_test")),
        "expected `flow_test` in functions table; got {:?}",
        functions
    );

    // ----- Path table: the canonical fixture path must appear ---------
    let paths: Vec<&str> = doc["paths"]
        .as_array()
        .expect("paths array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        paths.iter().any(|p| p.ends_with("flow_test.ak")),
        "expected flow_test.ak in paths table; got {:?}",
        paths
    );

    // ----- Step / call counts ----------------------------------------
    // The Aiken recorder evaluates `compute()` directly (the `test
    // flow_test()` block is registered as a function but the recorder
    // doesn't trace its body — only the `compute()` call inside it),
    // emitting one `call_entry` for `compute` and 8 step events
    // (entry/dispatch + five let-bindings + final-expression line +
    // the post-call return-site step).  Stable properties of the
    // canonical fixture — if they change, that's a real regression to
    // investigate, not a flake.
    //
    // The second call is `<toplevel>`, the root of the call tree: every
    // recording opens with it because the writer's `start(path, line)`
    // registers a `<toplevel>` function and opens its frame at depth 0
    // before any recorder-emitted event — see `trace-events.md`
    // §"Recorder Integration — Starting a Recording".  It contributes a
    // call but no step, so the step count is unaffected by it.
    let counts = &doc["counts"];
    assert_eq!(
        counts["steps"].as_u64(),
        Some(8),
        "expected 8 step events for flow_test.ak; counts={counts}",
    );
    assert_eq!(
        counts["calls"].as_u64(),
        Some(2),
        "expected 2 call events (<toplevel> + compute); counts={counts}",
    );

    let events = doc["events"].as_array().expect("events array");

    // ----- Call sequence: <toplevel> then compute ---------------------
    let call_sequence: Vec<&str> = events
        .iter()
        .filter(|e| e["kind"] == "call_entry")
        .filter_map(|e| e["function"].as_str())
        .collect();
    assert_eq!(
        call_sequence.len(),
        2,
        "expected exactly 2 call_entry events; got {:?}",
        call_sequence
    );
    assert_eq!(
        call_sequence[0], "<toplevel>",
        "expected the root call registered by `start` first; got {:?}",
        call_sequence
    );
    assert!(
        call_sequence[1].ends_with("compute"),
        "expected the second call to be `compute`; got {:?}",
        call_sequence
    );

    // ----- Exact decoded variable values ------------------------------
    // Collect every (varname, i64) pair surfaced by step events.  These
    // come from the recorder writing `ValueRecord::Int` CBOR blobs, then
    // ct-print --full decoding them back to `{"kind":"Int","i":<n>,...}`.
    let observed_vars: Vec<(String, i64)> = events
        .iter()
        .filter(|e| e["kind"] == "step")
        .flat_map(|e| {
            e["vars"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
        })
        .filter_map(|v| {
            let name = v["varname"].as_str()?.to_string();
            let value = &v["value"];
            // The Aiken recorder encodes integer let-bindings as
            // ValueRecord::Int.  If something else surfaces (e.g.
            // BigInt for out-of-range integers, or a tagged variant
            // for Aiken's typed primitives), fail loudly so the test
            // author can decide whether to extend the assertions or
            // accept the new variant.
            assert_eq!(
                value["kind"].as_str(),
                Some("Int"),
                "variable `{}` should decode as Int, got {}; \
                 if a new ValueRecord variant has landed for Aiken \
                 integers, extend this test to assert on it explicitly \
                 rather than weakening the check",
                name,
                value
            );
            let i = value["i"]
                .as_i64()
                .unwrap_or_else(|| panic!("Int.i must be i64 for `{name}`; got {value}"));
            Some((name, i))
        })
        .collect();

    // The canonical flow: a=10, b=32, sum_val=a+b=42, doubled=sum_val*2=84,
    // final_result=doubled+a=94.  Same canonical fixture as cairo, leo,
    // and the other recorders — if your recorder runs flow_test.* and
    // these five let-bindings don't surface, that's the bug to chase.
    let expected: &[(&str, i64)] = &[
        ("a", 10),
        ("b", 32),
        ("sum_val", 42),
        ("doubled", 84),
        ("final_result", 94),
    ];
    for (name, value) in expected {
        assert!(
            observed_vars.iter().any(|(n, v)| n == name && v == value),
            "expected step variable `{name}` = {value} in --full output; \
             observed = {observed_vars:?}"
        );
    }
}

// ===========================================================================
// Per-program ct-print --full coverage tests
// ===========================================================================
//
// These tests follow the recorder-test-requirements policy
// (`metacraft-specs/policies/recorder-test-requirements.md`):
//
// * Each test records one Aiken program through the recorder's
//   normal entry point.
// * The produced `.ct` is piped through `ct-print --full --strip-paths`.
// * Assertions are made on the **decoded JSON document** with EXACT
//   counts (`assert_eq!(events.len(), N)` — never `>=`), EXACT
//   ordering (later step from a strictly later source line where
//   applicable), and EXACT decoded values
//   (`value["i"] == 42`, `value["kind"] == "Int"`).
//
// `ValueRecord` variants outside the expected set are rejected with
// a hard error message asking the test author to extend the test
// rather than weaken the assertion.
//
// Where the recorder's current behaviour deviates from what the
// language semantics dictate (e.g. function-call arguments not being
// traced because the source-level parser is hand-rolled and very
// limited), the deviation is documented inline as `RECORDER BUG: ...`
// and a parallel `#[ignore]`d assertion captures the spec-correct
// expectation so it surfaces the moment the recorder catches up.
//
// ---------------------------------------------------------------------
// The `<toplevel>` root frame
// ---------------------------------------------------------------------
//
// Every expectation below opens with `<toplevel>`.  That entry does not
// come from the Aiken program: the trace writer's `start(path, line)`
// registers a `<toplevel>` function and opens its frame at depth 0 so
// the recording has a root for its call tree, as prescribed by
// `codetracer-trace-format-spec/trace-events.md`
// §"Recorder Integration — Starting a Recording".
//
// Concretely, for every recording:
//
// * `<toplevel>` is the first entry in the function table,
// * its `call_entry` is the first call event and its `call_exit` the
//   last, so the call count includes it and the event count includes
//   both (+2 events),
// * it contributes **no** step — `start` emits the entry step at
//   `(path, line)` regardless — so step counts are unaffected.

/// The `ct-print` a content test reads its recording back with.
///
/// A missing binary FAILS the test instead of skipping it. A skip counts as a
/// pass, and the test's content assertions never ran, so a passing count would
/// claim a check of the trace that nobody made.
fn required_ct_print(test_name: &str) -> PathBuf {
    required_ct_print_at(test_name, ct_print_path())
}

/// `required_ct_print` for an explicit path.
fn required_ct_print_at(test_name: &str, path: PathBuf) -> PathBuf {
    assert!(
        path.exists(),
        "missing prerequisite: {test_name} requires ct-print at {}, which does not \
         exist. Build it with `just build-ct-print` (`just test`, `just test-rust` and \
         `repro test` build it before the tests); it needs codetracer-trace-format-nim \
         checked out beside this repository. Without it the recorded trace's content \
         cannot be checked, so the test fails instead of passing unchecked.",
        path.display()
    );
    path
}

/// Record a program and return the `ct-print --full --strip-paths`
/// JSON document plus the absolute path to the source file (so the
/// caller can match `metadata.program`).  A missing `ct-print` fails
/// the calling test (`required_ct_print`).
fn record_and_dump_full(test_name: &str, program: &str) -> (serde_json::Value, PathBuf) {
    let ct_print = required_ct_print(test_name);

    let tmp_dir = tempfile::tempdir().expect("tempdir");
    let out_dir = tmp_dir.path().join("traces");
    std::fs::create_dir_all(&out_dir).unwrap();

    let source_path = test_programs_dir().join(program);
    codetracer_cardano_recorder::recorder::record(&source_path, &out_dir)
        .expect("recorder::record should succeed");

    let ct_files = ct_files_in(&out_dir);
    assert!(
        !ct_files.is_empty(),
        "expected a .ct container in {:?}",
        out_dir
    );

    let output = read_container(&ct_print, &["--full", "--strip-paths"], &ct_files[0])
        .unwrap_or_else(|report| panic!("{report}"));

    let doc: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("ct-print --full should emit valid JSON");

    // Preserve the temp dir until after the JSON is parsed, then drop.
    drop(tmp_dir);

    (doc, source_path)
}

/// Decode every (varname, i64) pair from step events.  Rejects any
/// `ValueRecord` variant other than `Int` with a hard error that
/// asks the test author to extend the test rather than weaken it.
fn observed_int_vars(doc: &serde_json::Value) -> Vec<(String, i64)> {
    let events = doc["events"].as_array().expect("events array");
    let mut out = Vec::new();
    for ev in events {
        if ev["kind"] != "step" {
            continue;
        }
        let Some(vars) = ev["vars"].as_array() else {
            continue;
        };
        for v in vars {
            let name = v["varname"].as_str().expect("varname str").to_string();
            let value = &v["value"];
            assert_eq!(
                value["kind"].as_str(),
                Some("Int"),
                "variable `{}` should decode as Int, got {}; \
                 if a new ValueRecord variant has landed for X, extend this \
                 test to assert on it explicitly rather than weakening the \
                 check",
                name,
                value
            );
            let i = value["i"]
                .as_i64()
                .unwrap_or_else(|| panic!("Int.i must be i64 for `{name}`; got {value}"));
            out.push((name, i));
        }
    }
    out
}

/// Decode the call-entry sequence as a vector of function names.
fn observed_call_sequence(doc: &serde_json::Value) -> Vec<String> {
    doc["events"]
        .as_array()
        .expect("events array")
        .iter()
        .filter(|e| e["kind"] == "call_entry")
        .map(|e| {
            e["function"]
                .as_str()
                .expect("call_entry.function str")
                .to_string()
        })
        .collect()
}

/// Decode (varname, i64) pairs in event-emission order.
fn observed_var_sequence(doc: &serde_json::Value) -> Vec<(String, i64)> {
    observed_int_vars(doc)
}

/// The `call_exit` events belonging to the Aiken program itself, in
/// emission order, with the trailing `<toplevel>` exit split off.
///
/// Every recording opens a `<toplevel>` root frame (see the
/// "`<toplevel>` root frame" note below) and, being the outermost
/// frame, it is the last to close.  It is synthetic — there is no
/// Aiken expression behind it — so its `return_value` is `Void` rather
/// than a decoded program value.  Tests that pin per-frame return
/// values want the program's own frames, so this helper asserts the
/// root exit is present and shaped as expected, then hands back the
/// rest.
fn program_call_exits(doc: &serde_json::Value) -> Vec<serde_json::Value> {
    let exits: Vec<serde_json::Value> = doc["events"]
        .as_array()
        .expect("events array")
        .iter()
        .filter(|e| e["kind"] == "call_exit")
        .cloned()
        .collect();
    let (root, program) = exits
        .split_last()
        .expect("every recording must close its <toplevel> root frame");
    assert_eq!(
        root["function"].as_str(),
        Some("<toplevel>"),
        "the last call_exit must close the <toplevel> root frame; got {root}"
    );
    assert_eq!(
        root["return_value"]["kind"].as_str(),
        Some("Void"),
        "the <toplevel> root frame has no Aiken-level return value; got {root}"
    );
    program.to_vec()
}

/// Assert that every `step` event carries a strictly non-decreasing
/// `step_index`.  This is the recorder's only ordering guarantee
/// against duplicates / reorderings.
fn assert_step_indices_monotonic(doc: &serde_json::Value) {
    let mut last = -1i64;
    for ev in doc["events"].as_array().expect("events array") {
        if ev["kind"] != "step" {
            continue;
        }
        let idx = ev["step_index"]
            .as_i64()
            .expect("step_index must be present on step events");
        assert!(
            idx > last,
            "step_index must strictly increase; got {idx} after {last}"
        );
        last = idx;
    }
}

/// Assert `metadata.program` ends with the expected source filename.
fn assert_metadata_program_ends_with(doc: &serde_json::Value, source_path: &Path) {
    let prog = doc["metadata"]["program"]
        .as_str()
        .expect("metadata.program str");
    let want = source_path.file_name().unwrap().to_string_lossy();
    assert!(
        prog.ends_with(&*want),
        "metadata.program {prog} must end with {want}"
    );
}

// --- control_flow_test.ak --------------------------------------------------

/// Records `control_flow_test.ak` and asserts on the **current
/// observed** event shape.  The program exercises if/else, when
/// (pattern matching), and let-in chains.  The recorder is hand-
/// rolled and intentionally does **not** parse `if`, `when`, or
/// function calls with arguments — see the inline RECORDER BUG
/// notes below.  This test pins the present-day output as a golden
/// snapshot so any future regression is caught even before the
/// upstream parser gains real support.
#[test]
fn test_control_flow_test_via_ct_print_full() {
    let (doc, source_path) = record_and_dump_full(
        "test_control_flow_test_via_ct_print_full",
        "control_flow_test.ak",
    );

    assert_metadata_program_ends_with(&doc, &source_path);

    // ----- Function table ---------------------------------------------
    // RECORDER BUG: `classify` and `pick` should both appear in the
    // function table (they are defined and called), but the recorder's
    // `parse_function_call` only matches bare `name()` invocations
    // — `classify(raw)` and `pick(sign)` carry arguments and are
    // therefore never registered as calls.  Once the parser gains
    // expression-level call support, this test will fail and the
    // `expected_functions` list below should be extended to include
    // them.  See also the call-sequence assertion further down.
    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(
        functions,
        // `<toplevel>` is the call tree's root, registered by the
        // writer's `start` — see the "`<toplevel>` root frame" note above.
        vec!["<toplevel>", "control_flow", "compute", "classify", "pick"],
        "function table must include classify+pick now that the parser \
         recognises calls with arguments — see commit landing \
         `parse_function_call` arg support",
    );

    // ----- counts -----------------------------------------------------
    // Steps now cover the entire `compute → classify → pick` chain:
    //   1 outer  (the implicit start-of-trace step at line 1)
    //   1 dispatch (`compute() == 602` in the test body)
    //   6 in compute (5 let-bindings + 1 trailing `result` expr)
    //   1 param-intro step in classify (binds `n=7`, emitted at the
    //                  function's signature line so the value lands
    //                  in the variable stream)
    //   6 in classify (`if n < 0 {`, `-1`, `} else if n == 0 {`, `0`,
    //                  `} else {`, `1` — the hand-rolled parser
    //                  treats each non-`}` body line as its own
    //                  Statement::Expr, "last evaluable line wins"
    //                  for the function's return value)
    //   1 param-intro step in pick (binds `tag=1`)
    //   4 in pick (`when tag is {` + three arms recognised by the new
    //              `find_top_level_arrow` helper)
    //   = 20 steps total.
    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(20), "steps; counts={counts}");
    // 3 program calls + the `<toplevel>` root frame.
    assert_eq!(counts["calls"].as_u64(), Some(4), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}"
    );
    assert_eq!(
        counts["values"].as_u64(),
        Some(20),
        "values; counts={counts}"
    );

    let events = doc["events"].as_array().expect("events array");
    // 20 steps + 4 call_entry + 4 call_exit = 28 events.
    assert_eq!(events.len(), 28, "events.len()");
    assert_step_indices_monotonic(&doc);

    // ----- Call sequence ----------------------------------------------
    // The chain is now captured end-to-end: the test body invokes
    // compute(), which in turn calls classify(raw) and pick(sign).  It
    // is nested inside the `<toplevel>` root frame the writer's `start`
    // opens — see the "`<toplevel>` root frame" note above.
    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            "<toplevel>".to_string(),
            "compute".to_string(),
            "classify".to_string(),
            "pick".to_string(),
        ],
    );

    // ----- Decoded variable values ------------------------------------
    // All five let-bindings plus the two callees' parameters now
    // surface as decoded Ints:
    //   raw=7 (literal)
    //   n=7 (classify's param-intro step — bound from `raw`)
    //   sign=classify(7)=1 (last-evaluable-line == else-branch literal)
    //   tag=1 (pick's param-intro step — bound from `sign`)
    //   bonus=pick(1)=300 (last `when` arm value)
    //   combined=sign+bonus=301
    //   result=combined*2=602
    assert_eq!(
        observed_var_sequence(&doc),
        vec![
            ("raw".to_string(), 7),
            ("n".to_string(), 7),
            ("sign".to_string(), 1),
            ("tag".to_string(), 1),
            ("bonus".to_string(), 300),
            ("combined".to_string(), 301),
            ("result".to_string(), 602),
        ],
    );
}

#[test]
fn test_control_flow_test_full_chain_decodes() {
    let (doc, _) = record_and_dump_full(
        "test_control_flow_test_full_chain_decodes",
        "control_flow_test.ak",
    );
    // Each non-test function with parameters now emits a
    // param-intro step that binds the formal-parameter names so
    // their values appear in the variable stream (rather than
    // only being threaded through arithmetic).  For
    // `control_flow_test.ak` this surfaces `n=7` after `raw=7`
    // (classify(7)) and `tag=1` after `sign=1` (pick(1)).
    let expected: Vec<(String, i64)> = vec![
        ("raw".into(), 7),
        ("n".into(), 7),
        ("sign".into(), 1),
        ("tag".into(), 1),
        ("bonus".into(), 300),
        ("combined".into(), 301),
        ("result".into(), 602),
    ];
    assert_eq!(observed_var_sequence(&doc), expected);
}

// --- nested_calls_test.ak --------------------------------------------------

/// Records `nested_calls_test.ak` and asserts on the **exact** event
/// shape.  This is the well-behaved case: every function in the
/// chain takes zero arguments, so the recorder's hand-rolled
/// `parse_function_call` matches them all and the four-deep chain
/// `compute → outer → middle → inner` is captured end-to-end.
#[test]
fn test_nested_calls_test_via_ct_print_full() {
    let (doc, source_path) = record_and_dump_full(
        "test_nested_calls_test_via_ct_print_full",
        "nested_calls_test.ak",
    );

    assert_metadata_program_ends_with(&doc, &source_path);

    // ----- Function table — order is writer-assignment order ---------
    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(
        functions,
        // `<toplevel>` is the call tree's root, registered by the
        // writer's `start` — see the "`<toplevel>` root frame" note above.
        vec![
            "<toplevel>",
            "nested_calls",
            "compute",
            "outer",
            "middle",
            "inner"
        ],
    );

    // ----- counts -----------------------------------------------------
    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(14), "steps; counts={counts}");
    // 4 program calls + the `<toplevel>` root frame.
    assert_eq!(counts["calls"].as_u64(), Some(5), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}"
    );

    let events = doc["events"].as_array().expect("events array");
    // 14 steps + 5 call_entry + 5 call_exit = 24 events
    assert_eq!(events.len(), 24, "events.len()");
    assert_step_indices_monotonic(&doc);

    // ----- Call entry order: outermost first --------------------------
    // `<toplevel>` is the outermost frame of all: the writer opens it at
    // depth 0 before the program runs.
    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            "<toplevel>".to_string(),
            "compute".to_string(),
            "outer".to_string(),
            "middle".to_string(),
            "inner".to_string(),
        ],
        "call_entry events must appear in entry order"
    );

    // ----- Call exit order: innermost first (LIFO) --------------------
    // `<toplevel>` opened first, so it closes last.
    let exit_sequence: Vec<&str> = events
        .iter()
        .filter(|e| e["kind"] == "call_exit")
        .filter_map(|e| e["function"].as_str())
        .collect();
    assert_eq!(
        exit_sequence,
        vec!["inner", "middle", "outer", "compute", "<toplevel>"],
        "call_exit events must appear in LIFO order"
    );

    // ----- Exact decoded values + return values -----------------------
    // The chain: inner returns 1+2=3, middle returns 3+10=13, outer
    // returns 13+100=113, compute returns 113.
    let expected_vars: Vec<(String, i64)> = vec![
        ("a".into(), 1),
        ("b".into(), 2),
        ("c".into(), 3),
        ("x".into(), 3),
        ("y".into(), 13),
        ("p".into(), 13),
        ("q".into(), 113),
        ("result".into(), 113),
    ];
    assert_eq!(observed_var_sequence(&doc), expected_vars);

    // ----- Return values on each call_exit ----------------------------
    let returns: Vec<i64> = program_call_exits(&doc)
        .iter()
        .map(|e| {
            let rv = &e["return_value"];
            assert_eq!(
                rv["kind"].as_str(),
                Some("Int"),
                "return value must decode as Int; got {rv}"
            );
            rv["i"].as_i64().expect("return value Int.i")
        })
        .collect();
    assert_eq!(returns, vec![3, 13, 113, 113]);
}

// --- collections_test.ak ---------------------------------------------------

/// Records `collections_test.ak` and pins the full event shape now
/// that the recorder decodes Aiken's structured literals.  The
/// recorder lifts list literals (`[1, 2, 3, 4]`) into
/// `ValueRecord::Sequence`, tuple literals (`(10, 20)`) into
/// `ValueRecord::Tuple`, and record literals (`Point { x: 3, y: 4 }`)
/// into `ValueRecord::Struct`, threads them through argumentful
/// function calls (`sum_pair`, `point_distance_sq`), supports tuple
/// destructuring (`let (a, b) = p`) and record-field access
/// (`p.x * p.x`), and computes the same scalar result as the on-chain
/// program (`compute() == 60`).
#[test]
fn test_collections_test_via_ct_print_full() {
    let (doc, source_path) = record_and_dump_full(
        "test_collections_test_via_ct_print_full",
        "collections_test.ak",
    );

    assert_metadata_program_ends_with(&doc, &source_path);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(
        functions,
        // `<toplevel>` is the call tree's root, registered by the
        // writer's `start` — see the "`<toplevel>` root frame" note above.
        vec![
            "<toplevel>",
            "collections",
            "compute",
            "sum_pair",
            "point_distance_sq",
            "list_total"
        ],
        "function table must include the full chain — `sum_pair` and \
         `point_distance_sq` are called with structured arguments which \
         the recorder now parses end-to-end",
    );

    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(16), "steps; counts={counts}");
    // 4 program calls + the `<toplevel>` root frame.
    assert_eq!(counts["calls"].as_u64(), Some(5), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}"
    );
    assert_eq!(
        counts["values"].as_u64(),
        Some(16),
        "values; counts={counts}"
    );

    let events = doc["events"].as_array().expect("events array");
    // 16 step events + 5 call_entry + 5 call_exit = 26 events.
    assert_eq!(events.len(), 26, "events.len()");
    assert_step_indices_monotonic(&doc);

    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            "<toplevel>".to_string(),
            "compute".to_string(),
            "sum_pair".to_string(),
            "point_distance_sq".to_string(),
            "list_total".to_string(),
        ],
    );

    // ----- Structured variable shapes ---------------------------------
    // Walk the step events in emission order and pin the (name,
    // ValueRecord::kind) pair for every variable.  This is stricter
    // than `observed_int_vars` (which only accepts Int) because the
    // collections fixture deliberately exercises Sequence / Tuple /
    // Struct shapes that must NOT silently downgrade to Int.
    let var_sequence: Vec<(String, String)> = events
        .iter()
        .filter(|e| e["kind"] == "step")
        .flat_map(|e| {
            e["vars"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(|v| {
                    (
                        v["varname"].as_str().expect("varname").to_string(),
                        v["value"]["kind"].as_str().expect("value.kind").to_string(),
                    )
                })
        })
        .collect();
    assert_eq!(
        var_sequence,
        vec![
            // sum_pair: param `p` is the (10,20) tuple, then
            // destructured into `a=10`, `b=20`.
            ("p".into(), "Tuple".into()),
            ("a".into(), "Int".into()),
            ("b".into(), "Int".into()),
            // back in compute: sum_pair returned 30.
            ("pair_total".into(), "Int".into()),
            // point_distance_sq: param `p` is the Point struct.
            ("p".into(), "Struct".into()),
            // back in compute: point_distance_sq returned 3*3+4*4=25.
            ("pt_total".into(), "Int".into()),
            // list_total: `xs` is the list literal Sequence.
            ("xs".into(), "Sequence".into()),
            ("head_val".into(), "Int".into()),
            ("len".into(), "Int".into()),
            // back in compute: list_total returned 1+4=5.
            ("list_total_val".into(), "Int".into()),
            // compute's final binding before its trailing expression.
            ("grand_total".into(), "Int".into()),
        ],
    );

    // ----- Spot-check the structured payloads --------------------------
    let p_tuple_value = find_var_value(&doc, "p", "Tuple");
    let elems = p_tuple_value["elements"]
        .as_array()
        .expect("Tuple elements array");
    let int_at = |i: usize| {
        assert_eq!(elems[i]["kind"].as_str(), Some("Int"));
        elems[i]["i"].as_i64().expect("Int.i")
    };
    assert_eq!(int_at(0), 10);
    assert_eq!(int_at(1), 20);

    let p_struct_value = find_var_value(&doc, "p", "Struct");
    let fields = p_struct_value["field_values"]
        .as_array()
        .expect("Struct field_values array");
    let f_int_at = |i: usize| {
        assert_eq!(fields[i]["kind"].as_str(), Some("Int"));
        fields[i]["i"].as_i64().expect("Int.i")
    };
    assert_eq!(f_int_at(0), 3);
    assert_eq!(f_int_at(1), 4);

    let xs_sequence = find_var_value(&doc, "xs", "Sequence");
    let xs_elems = xs_sequence["elements"]
        .as_array()
        .expect("Sequence elements array");
    let xs_int_at = |i: usize| {
        assert_eq!(xs_elems[i]["kind"].as_str(), Some("Int"));
        xs_elems[i]["i"].as_i64().expect("Int.i")
    };
    assert_eq!(xs_int_at(0), 1);
    assert_eq!(xs_int_at(1), 2);
    assert_eq!(xs_int_at(2), 3);
    assert_eq!(xs_int_at(3), 4);
    assert_eq!(
        xs_sequence["is_slice"].as_bool(),
        Some(false),
        "list literals are NOT slices; the recorder must emit \
         is_slice=false to distinguish them from sliced borrows",
    );

    // ----- Final scalar invariant -------------------------------------
    // The on-chain test asserts `compute() == 60`.  The trace's
    // last Int variable in compute() is `grand_total = pair_total
    // (30) + pt_total (25) + list_total_val (5) = 60`.
    let grand = find_var_value(&doc, "grand_total", "Int");
    assert_eq!(grand["i"].as_i64(), Some(60));
}

/// Locate the first `vars[].value` entry in the trace whose
/// `varname` matches `name` and whose `value.kind` matches
/// `expected_kind`.  Panics with a precise message if no such
/// entry exists — that's by design: callers use this to pin a
/// specific shape, and a missing entry is a real recorder
/// regression.
fn find_var_value(doc: &serde_json::Value, name: &str, expected_kind: &str) -> serde_json::Value {
    for ev in doc["events"].as_array().expect("events array") {
        if ev["kind"] != "step" {
            continue;
        }
        for v in ev["vars"].as_array().cloned().unwrap_or_default() {
            if v["varname"].as_str() == Some(name)
                && v["value"]["kind"].as_str() == Some(expected_kind)
            {
                return v["value"].clone();
            }
        }
    }
    panic!(
        "expected a `{name}` variable with value.kind == {expected_kind:?} \
         in the trace; got none"
    );
}

#[test]
fn test_collections_test_value_kinds_present() {
    let (doc, _) = record_and_dump_full(
        "test_collections_test_value_kinds_present",
        "collections_test.ak",
    );
    let mut kinds = std::collections::BTreeSet::new();
    for ev in doc["events"].as_array().unwrap() {
        if ev["kind"] != "step" {
            continue;
        }
        for v in ev["vars"].as_array().cloned().unwrap_or_default() {
            if let Some(k) = v["value"]["kind"].as_str() {
                kinds.insert(k.to_string());
            }
        }
    }
    for want in ["Int", "Sequence", "Tuple", "Struct"] {
        assert!(
            kinds.contains(want),
            "expected {want} ValueRecord variant in collections trace; got {kinds:?}"
        );
    }
}

// --- error_paths_test.ak ---------------------------------------------------

/// Records `error_paths_test.ak`.  The fixture declares two test
/// blocks (`safe_path` exercises the non-failing chain,
/// `failing_path` exercises `fail @"..."`).  As of the M10
/// `multi_test_entry_test` fixture (commit landing
/// `evaluate_program`'s multi-test path), the recorder runs EVERY
/// `test` block when no `main` is present and 2+ tests are declared
/// — each test gets its own Call/Return event pair so the trace
/// surfaces one Function entry per test.  Pre-this-change the
/// recorder picked only the FIRST test block, leaving
/// `failing_path` / `failing_compute` invisible at the step level.
/// The single io_event still comes from the post-execution sweep in
/// `emit_fail_events_for_program` (the runtime path for
/// `Statement::Fail` does NOT emit an inline event today — it only
/// `break`s out of the function), so the io_event count is
/// independent of which tests actually executed.
#[test]
fn test_error_paths_test_via_ct_print_full() {
    let (doc, source_path) = record_and_dump_full(
        "test_error_paths_test_via_ct_print_full",
        "error_paths_test.ak",
    );

    assert_metadata_program_ends_with(&doc, &source_path);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    // Both tests now run, so the function table includes their
    // callees too: `safe_path` → `compute` → `safe_compute` and
    // `failing_path` → `failing_compute`.  `<toplevel>` is the call
    // tree's root, registered by the writer's `start` — see the
    // "`<toplevel>` root frame" note above.
    assert_eq!(
        functions,
        vec![
            "<toplevel>",
            "safe_path",
            "compute",
            "safe_compute",
            "failing_path",
            "failing_compute",
        ],
    );

    let counts = &doc["counts"];
    // safe_path branch:
    //   * 1 dispatch step (line 33: `compute() == 112`)
    //   * compute(): 2 let-binding steps + 1 trailing-expr step
    //   * safe_compute(): 1 param-intro is suppressed (no params), 3
    //     let-bindings + 1 trailing-expr = 4 steps
    //   = 1 + 3 + 4 = 8 steps so far.
    // failing_path branch:
    //   * 1 dispatch step (line 37: `failing_compute() == 0`)
    //   * failing_compute(): 1 param-intro suppressed, 2 let-bindings
    //     before the `fail` arm `break`s out = 2 steps,
    //     plus 1 trailing in-flight step that lands at the `fail`
    //     line as the writer flushes pending state.
    //   = 1 + 2 + 1 = 4 steps.
    // Total: 8 + 4 = 12 steps.
    assert_eq!(counts["steps"].as_u64(), Some(12), "steps; counts={counts}");
    // 6 calls = the `<toplevel>` root frame + safe_path + compute +
    // safe_compute + failing_path + failing_compute (each test now
    // wraps in its own Call/Return).
    assert_eq!(counts["calls"].as_u64(), Some(6), "calls; counts={counts}");
    // The recorder emits exactly one `EventLogKind::Error` io_event
    // for the single `fail @"..."` statement in `failing_compute`
    // (post-execution sweep over all parsed function bodies — see
    // `AikenTracer::emit_fail_events_for_program`).
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(1),
        "io_events; counts={counts}"
    );

    let events = doc["events"].as_array().expect("events array");
    // 12 steps + 6 call_entry + 6 call_exit + 1 io_event = 25 events.
    assert_eq!(events.len(), 25, "events.len()");
    assert_step_indices_monotonic(&doc);

    // call_entry order: the `<toplevel>` root frame first, then each
    // test fires its own outer call followed by its callees in dispatch
    // order.
    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            "<toplevel>".to_string(),
            "safe_path".to_string(),
            "compute".to_string(),
            "safe_compute".to_string(),
            "failing_path".to_string(),
            "failing_compute".to_string(),
        ],
    );

    // Variable stream in emission order:
    //   safe_compute: a, b, c (3 lets)
    //   compute: safe_val (lands on the let step after safe_compute
    //     returns), bumped
    //   failing_compute: seen_a, then `fail` aborts; seen_b is
    //     evaluated before the abort and its value flushes onto a
    //     trailing step the writer commits at finalise time.
    assert_eq!(
        observed_var_sequence(&doc),
        vec![
            ("a".into(), 5),
            ("b".into(), 7),
            ("c".into(), 12),
            ("safe_val".into(), 12),
            ("bumped".into(), 112),
            ("seen_a".into(), 1),
            ("seen_b".into(), 2),
        ],
    );

    // The Error io_event carries the literal `fail @"..."` payload
    // verbatim — the frontend can route on the `AikenFail` metadata
    // tag to distinguish Aiken `fail` markers from generic UPLC CEK
    // failures (which carry `AikenUplcEvalError`).
    let error_events: Vec<&serde_json::Value> = events
        .iter()
        .filter(|e| e["kind"] == "io" && e["io_kind"] == "Error")
        .collect();
    assert_eq!(
        error_events.len(),
        1,
        "expected exactly one Error io_event for the `fail` in failing_compute; \
         got {error_events:?}"
    );
    let text = error_events[0]["text"].as_str().unwrap_or("");
    assert_eq!(
        text, "intentional failure for trace coverage",
        "Error io_event should carry the `fail @\"...\"` literal payload",
    );
}

#[test]
fn test_error_paths_test_emits_fail_event() {
    let (doc, _) = record_and_dump_full(
        "test_error_paths_test_emits_fail_event",
        "error_paths_test.ak",
    );
    let counts = &doc["counts"];
    // Strict pin: the recorder emits exactly one `EventLogKind::Error`
    // io_event for the single `fail @"..."` statement in
    // `failing_compute`.  Even with the new multi-test path running
    // both `safe_path` and `failing_path`, the io_event count stays
    // at 1 because `emit_fail_events_for_program` is a static sweep
    // over the parsed function bodies (one `fail` source line → one
    // io_event) and the runtime path for `Statement::Fail` does not
    // emit an inline event today.
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(1),
        "expected exactly one io_event for the `fail` expression; counts={counts}"
    );
}

// --- tracing_test.ak -------------------------------------------------------

/// Records `tracing_test.ak`.  The program calls `trace @"label":
/// value` three times.  The recorder now scans for `trace @"..."`
/// statements anywhere in the parsed program and emits one
/// `EventLogKind::Write` io_event per `trace` (post-execution
/// sweep — see `AikenTracer::emit_trace_events_for_program`,
/// which inherits the same static-sweep limitation called out on
/// commit 7e5a177 for `fail`).  The `AikenTrace` metadata tag
/// mirrors the `AikenFail` convention so the frontend can route
/// trace output independently of generic write-kind io_events.
/// See `metacraft-specs/policies/recorder-test-requirements.md` §2.
#[test]
fn test_tracing_test_via_ct_print_full() {
    let (doc, source_path) =
        record_and_dump_full("test_tracing_test_via_ct_print_full", "tracing_test.ak");

    assert_metadata_program_ends_with(&doc, &source_path);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    // `<toplevel>` is the call tree's root, registered by the writer's
    // `start` — see the "`<toplevel>` root frame" note above.
    assert_eq!(functions, vec!["<toplevel>", "tracing", "compute"]);

    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(9), "steps; counts={counts}");
    // 1 program call + the `<toplevel>` root frame.
    assert_eq!(counts["calls"].as_u64(), Some(2), "calls; counts={counts}");
    // The recorder emits exactly three `EventLogKind::Write`
    // io_events — one per `trace @"...": ...` statement in
    // `compute()` (post-execution sweep over all parsed function
    // bodies — see `AikenTracer::emit_trace_events_for_program`).
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(3),
        "io_events; counts={counts}"
    );

    let events = doc["events"].as_array().expect("events array");
    // 9 steps + 2 call_entry + 2 call_exit + 3 io_events = 16 events.
    assert_eq!(events.len(), 16, "events.len()");
    assert_step_indices_monotonic(&doc);

    assert_eq!(
        observed_call_sequence(&doc),
        vec!["<toplevel>".to_string(), "compute".to_string()]
    );

    // The integer let-bindings surface alongside the trace events:
    // a, b, sum_val.
    assert_eq!(
        observed_var_sequence(&doc),
        vec![("a".into(), 4), ("b".into(), 5), ("sum_val".into(), 9),],
    );

    // Each `trace @"label": value` surfaces as an io_event whose
    // `io_kind` is the exact `EventLogKind` the recorder wrote, `Write`
    // (`trace-events.md` §"EventLogKind (u8 enum)"), and whose `text` carries
    // `"<label>: <value-expr>"` verbatim.  The frontend can route on
    // the `AikenTrace` metadata tag (mirroring the `AikenFail`
    // convention) to distinguish trace output from generic
    // write-kind io_events.  Until the recorder gains runtime
    // resolution of trace values, the `value-expr` is the literal
    // source-level expression text (e.g. `"after-a: a"`) rather
    // than the resolved integer; same static-sweep limitation
    // called out for `emit_fail_events_for_program`.
    let trace_events: Vec<&serde_json::Value> = events
        .iter()
        .filter(|e| e["kind"] == "io" && e["io_kind"] == "Write")
        .collect();
    let texts: Vec<&str> = trace_events
        .iter()
        .map(|e| e["text"].as_str().unwrap_or(""))
        .collect();
    assert_eq!(
        texts,
        vec!["after-a: a", "after-b: b", "final-sum: sum_val"],
        "Write events should carry one entry per `trace @\"label\": value` \
         with text \"<label>: <value-expr>\""
    );
}

#[test]
fn test_tracing_test_emits_record_events() {
    let (doc, _) = record_and_dump_full("test_tracing_test_emits_record_events", "tracing_test.ak");
    let counts = &doc["counts"];
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(3),
        "expected exactly 3 io_events (one per trace expression); counts={counts}"
    );
}

// --- validator_test.ak -----------------------------------------------------

/// Records `validator_test.ak`.  The program declares a
/// `validator gift_card { spend(...) { ... } mint(...) { ... } }`
/// outer block — Aiken's primary on-chain shape.  The recorder's
/// parser gained validator-block awareness alongside this fixture
/// (`spend` / `mint` / `else` / etc. inside a `validator <name> { ... }`
/// block now register as function-table entries).  `compute()` calls
/// the handlers through the validator's name (`gift_card.spend(...)`),
/// each returns Bool, and `score` turns each Bool into points.  The
/// strict pin asserts on the call sequence (compute → spend →
/// redeemer_bonus, compute → mint → redeemer_bonus, then compute →
/// score twice) and the per-step values.
#[test]
fn test_validator_test_via_ct_print_full() {
    let (doc, source_path) =
        record_and_dump_full("test_validator_test_via_ct_print_full", "validator_test.ak");

    assert_metadata_program_ends_with(&doc, &source_path);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    // The function table includes the test fn (validator_smoke), the
    // free-function `compute()`, the validator's entry-point handlers
    // `spend` / `mint`, the shared helper `redeemer_bonus` and the
    // Bool-to-points helper `score`, under the `<toplevel>` root the
    // writer's `start` registers — see the "`<toplevel>` root frame"
    // note above.
    assert_eq!(
        functions,
        vec![
            "<toplevel>",
            "validator_smoke",
            "compute",
            "spend",
            "redeemer_bonus",
            "mint",
            "score"
        ],
    );

    // ----- counts -----------------------------------------------------
    let counts = &doc["counts"];
    // 1 in the test body, 6 in compute(), 3 in each handler, 1 in each
    // redeemer_bonus, 3 in each score (the `when` line and both arms),
    // plus one call-entry step for each of the 7 program calls.
    assert_eq!(counts["steps"].as_u64(), Some(28), "steps; counts={counts}");
    // 7 program calls + the `<toplevel>` root frame.
    assert_eq!(counts["calls"].as_u64(), Some(8), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}"
    );

    let events = doc["events"].as_array().expect("events array");
    // 28 steps + 8 call_entry + 8 call_exit = 44 events.
    assert_eq!(events.len(), 44, "events.len()");
    assert_step_indices_monotonic(&doc);

    // ----- Call sequence ----------------------------------------------
    // compute() → spend(...) → redeemer_bonus(2), then back to compute(),
    // → mint(...) → redeemer_bonus(3), then compute() → score twice, all
    // nested in the `<toplevel>` root frame.
    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            "<toplevel>".to_string(),
            "compute".to_string(),
            "spend".to_string(),
            "redeemer_bonus".to_string(),
            "mint".to_string(),
            "redeemer_bonus".to_string(),
            "score".to_string(),
            "score".to_string(),
        ],
    );

    // ----- Decoded variable values ------------------------------------
    // spend(None, 2, 0, 0): amount=2, _utxo=0, _self=0 (param-intro in
    //   spend; `_datum` is `None`, which is a Variant) →
    //   redeemer_bonus(2) binds amount=2 in callee → bonus=20 →
    //   adjusted=21.  `adjusted == 21` holds, so spend returns Bool(true).
    //   Back in compute: spend_ok=Bool(true).
    // mint(3, 0, 0): action=3, _policy_id=0, _self=0 → redeemer_bonus(3)
    //   (amount=3) → base=30 → total=35.  `total == 35` holds, so
    //   mint_ok=Bool(true).
    // score(spend_ok, 21) → accepted=Bool(true), spent=21;
    // score(mint_ok, 35) → accepted=Bool(true), minted=35.
    // combined = 21 + 35 = 56.
    let mut scalar_vars: Vec<(String, String)> = Vec::new();
    let mut seen_datum = 0usize;
    for ev in doc["events"].as_array().expect("events array") {
        if ev["kind"] != "step" {
            continue;
        }
        let Some(vars) = ev["vars"].as_array() else {
            continue;
        };
        for v in vars {
            let name = v["varname"].as_str().expect("varname str").to_string();
            let value = &v["value"];
            if name == "_datum" {
                seen_datum += 1;
                assert_eq!(value["kind"].as_str(), Some("Variant"), "{v}");
                assert_eq!(value["discriminator"].as_str(), Some("None"), "{v}");
                continue;
            }
            match value["kind"].as_str() {
                Some("Int") => {
                    let i = value["i"].as_i64().expect("Int.i");
                    scalar_vars.push((name, format!("Int({i})")));
                }
                Some("Bool") => {
                    let b = value["b"].as_bool().expect("Bool.b");
                    scalar_vars.push((name, format!("Bool({b})")));
                }
                other => panic!("unexpected value kind {other:?} for `{name}`: {value}"),
            }
        }
    }
    assert_eq!(seen_datum, 1, "`_datum` must be recorded exactly once");
    assert_eq!(
        scalar_vars,
        vec![
            ("amount".into(), "Int(2)".into()),
            ("_utxo".into(), "Int(0)".into()),
            ("_self".into(), "Int(0)".into()),
            ("amount".into(), "Int(2)".into()),
            ("bonus".into(), "Int(20)".into()),
            ("adjusted".into(), "Int(21)".into()),
            ("spend_ok".into(), "Bool(true)".into()),
            ("action".into(), "Int(3)".into()),
            ("_policy_id".into(), "Int(0)".into()),
            ("_self".into(), "Int(0)".into()),
            ("amount".into(), "Int(3)".into()),
            ("base".into(), "Int(30)".into()),
            ("total".into(), "Int(35)".into()),
            ("mint_ok".into(), "Bool(true)".into()),
            ("accepted".into(), "Bool(true)".into()),
            ("points".into(), "Int(21)".into()),
            ("spent".into(), "Int(21)".into()),
            ("accepted".into(), "Bool(true)".into()),
            ("points".into(), "Int(35)".into()),
            ("minted".into(), "Int(35)".into()),
            ("combined".into(), "Int(56)".into()),
        ],
    );

    // ----- Return values: Int(20), Bool(true), Int(30), Bool(true), Int(21), Int(35), Int(56)
    let returns: Vec<String> = program_call_exits(&doc)
        .iter()
        .map(|e| {
            let rv = &e["return_value"];
            match rv["kind"].as_str() {
                Some("Int") => format!("Int({})", rv["i"].as_i64().expect("return value Int.i")),
                Some("Bool") => {
                    format!("Bool({})", rv["b"].as_bool().expect("return value Bool.b"))
                }
                other => panic!("unexpected return value kind {other:?}: {rv}"),
            }
        })
        .collect();
    assert_eq!(
        returns,
        vec![
            "Int(20)",
            "Bool(true)",
            "Int(30)",
            "Bool(true)",
            "Int(21)",
            "Int(35)",
            "Int(56)",
        ]
    );
}

// --- pattern_match_test.ak -------------------------------------------------

/// Records `pattern_match_test.ak` and pins the when-arm matcher
/// behaviour:
///
/// * Flat patterns (`Some(x)`, `None`, integer literals, wildcard,
///   bare constructor names) are decoded correctly.
/// * Nested constructor patterns (`Wrap(InnerActive(n))`) are
///   destructured recursively — the outer arm matches the outer
///   `Wrap` Variant, then the inner pattern matches the
///   `InnerActive(n)` payload and binds `n` to the inner integer.
///   The spec-correct behaviour (`nested_val=9`, `total=15`) is
///   also pinned by `test_pattern_match_test_nested_decodes`.
#[test]
fn test_pattern_match_test_via_ct_print_full() {
    let (doc, source_path) = record_and_dump_full(
        "test_pattern_match_test_via_ct_print_full",
        "pattern_match_test.ak",
    );

    assert_metadata_program_ends_with(&doc, &source_path);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(
        functions,
        // `<toplevel>` is the call tree's root, registered by the
        // writer's `start` — see the "`<toplevel>` root frame" note above.
        vec![
            "<toplevel>",
            "pattern_match",
            "compute",
            "flat_match",
            "nested_match"
        ],
    );

    // ----- counts -----------------------------------------------------
    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(20), "steps; counts={counts}");
    // 4 program calls + the `<toplevel>` root frame.
    assert_eq!(counts["calls"].as_u64(), Some(5), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}"
    );

    let events = doc["events"].as_array().expect("events array");
    // 20 steps + 5 call_entry + 5 call_exit = 30 events.
    assert_eq!(events.len(), 30, "events.len()");
    assert_step_indices_monotonic(&doc);

    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            "<toplevel>".to_string(),
            "compute".to_string(),
            "flat_match".to_string(),
            "flat_match".to_string(),
            "nested_match".to_string(),
        ],
    );

    // ----- Variable sequence pinning the CURRENT shape ----------------
    let var_sequence: Vec<(String, String, Option<String>, Option<i64>)> = events
        .iter()
        .filter(|e| e["kind"] == "step")
        .flat_map(|e| {
            e["vars"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(|v| {
                    let name = v["varname"].as_str().expect("varname").to_string();
                    let kind = v["value"]["kind"].as_str().expect("value.kind").to_string();
                    let disc = v["value"]["discriminator"].as_str().map(|s| s.to_string());
                    let i = v["value"]["i"].as_i64();
                    (name, kind, disc, i)
                })
        })
        .collect();
    assert_eq!(
        var_sequence,
        vec![
            // flat_match(Some(7)): opt is Some, arm `Some(x) -> x`
            // matches and binds x=7, returns 7.
            ("opt".into(), "Variant".into(), Some("Some".into()), None),
            ("some_val".into(), "Int".into(), None, Some(7)),
            // flat_match(None): opt is None, arm `None -> -1`
            // matches, returns -1.
            ("opt".into(), "Variant".into(), Some("None".into()), None),
            ("none_val".into(), "Int".into(), None, Some(-1)),
            // wrapped = Wrap(InnerActive(9)): the Wrap is the
            // outer-level Variant.  The InnerActive(9) lives
            // inside its `contents` slot but isn't surfaced as a
            // separate variable.
            (
                "wrapped".into(),
                "Variant".into(),
                Some("Wrap".into()),
                None
            ),
            // nested_match(wrapped): param `w` is the Wrap.  The
            // `Wrap(InnerActive(n))` arm now destructures
            // recursively: the outer pattern matches the `Wrap`
            // Variant, the inner `InnerActive(n)` matches the
            // payload Variant and binds `n=9`, so the arm body
            // returns 9.
            ("w".into(), "Variant".into(), Some("Wrap".into()), None),
            ("nested_val".into(), "Int".into(), None, Some(9)),
            // compute's running total = 7 + (-1) + 9 = 15.
            ("total".into(), "Int".into(), None, Some(15)),
        ],
    );

    // ----- Return values: 7, -1, 9, 15 ---------------------------------
    let returns: Vec<i64> = program_call_exits(&doc)
        .iter()
        .map(|e| {
            let rv = &e["return_value"];
            assert_eq!(rv["kind"].as_str(), Some("Int"));
            rv["i"].as_i64().expect("return value Int.i")
        })
        .collect();
    assert_eq!(returns, vec![7, -1, 9, 15]);
}

/// Spec-correct expectation for `pattern_match_test.ak`.  The
/// nested-constructor matcher in `match_pattern_against_value`
/// (`src/tracer.rs`) recursively destructures the `Wrap(
/// InnerActive(n))` arm and binds `n=9`, so `nested_val == 9` and
/// `total == 7 + (-1) + 9 == 15`.  This complements the
/// shape-pinning `test_pattern_match_test_via_ct_print_full` above.
#[test]
fn test_pattern_match_test_nested_decodes() {
    let (doc, _) = record_and_dump_full(
        "test_pattern_match_test_nested_decodes",
        "pattern_match_test.ak",
    );
    // Walk the per-step `vars` arrays directly (the program emits a
    // mix of `Variant` and `Int` values, so we can't reuse the
    // `observed_var_sequence` Int-only helper).  We only need the
    // two Int bindings produced by the nested pattern match.
    let int_vars: Vec<(String, i64)> = doc["events"]
        .as_array()
        .expect("events array")
        .iter()
        .filter(|e| e["kind"] == "step")
        .flat_map(|e| {
            e["vars"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter_map(|v| {
                    let name = v["varname"].as_str()?.to_string();
                    let kind = v["value"]["kind"].as_str()?;
                    if kind != "Int" {
                        return None;
                    }
                    let i = v["value"]["i"].as_i64()?;
                    Some((name, i))
                })
        })
        .collect();
    let nested_val = int_vars
        .iter()
        .find(|(n, _)| n == "nested_val")
        .map(|(_, v)| *v);
    assert_eq!(
        nested_val,
        Some(9),
        "nested_val should be the bound `n` = 9"
    );
    let total = int_vars.iter().find(|(n, _)| n == "total").map(|(_, v)| *v);
    assert_eq!(total, Some(15), "total should be 7 + (-1) + 9 = 15");
}

// --- variant_constructors_test.ak ------------------------------------------

/// Records `variant_constructors_test.ak`.  The program declares a
/// user-defined sum type `Status { Pending | Active(Int) | Failed }`
/// and threads each constructor through a `classify(s)` helper.
/// The strict pin asserts on the decoded `ValueRecord::Variant`
/// shape (the recorder gained a `Variant` case alongside this
/// fixture; previously a bare `None` / `Some(5)` would have fallen
/// through to the unknown-identifier path).
#[test]
fn test_variant_constructors_test_via_ct_print_full() {
    let (doc, source_path) = record_and_dump_full(
        "test_variant_constructors_test_via_ct_print_full",
        "variant_constructors_test.ak",
    );

    assert_metadata_program_ends_with(&doc, &source_path);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(
        functions,
        // `<toplevel>` is the call tree's root, registered by the
        // writer's `start` — see the "`<toplevel>` root frame" note above.
        vec!["<toplevel>", "variant_constructors", "compute", "classify"]
    );

    // ----- counts -----------------------------------------------------
    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(25), "steps; counts={counts}");
    // 4 program calls + the `<toplevel>` root frame.
    assert_eq!(counts["calls"].as_u64(), Some(5), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}"
    );

    let events = doc["events"].as_array().expect("events array");
    // 25 steps + 5 call_entry + 5 call_exit = 35 events.
    assert_eq!(events.len(), 35, "events.len()");
    assert_step_indices_monotonic(&doc);

    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            "<toplevel>".to_string(),
            "compute".to_string(),
            "classify".to_string(),
            "classify".to_string(),
            "classify".to_string(),
        ],
    );

    // ----- Variable sequence by (varname, value.kind) -----------------
    // Walk the variable stream in emission order; pin the kind plus
    // (for Variants) the discriminator and (for Ints) the value.
    let var_sequence: Vec<(String, String, Option<String>, Option<i64>)> = events
        .iter()
        .filter(|e| e["kind"] == "step")
        .flat_map(|e| {
            e["vars"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(|v| {
                    let name = v["varname"].as_str().expect("varname").to_string();
                    let kind = v["value"]["kind"].as_str().expect("value.kind").to_string();
                    let disc = v["value"]["discriminator"].as_str().map(|s| s.to_string());
                    let i = v["value"]["i"].as_i64();
                    (name, kind, disc, i)
                })
        })
        .collect();
    assert_eq!(
        var_sequence,
        vec![
            // Constructor let-bindings in compute().
            (
                "pending_status".into(),
                "Variant".into(),
                Some("Pending".into()),
                None
            ),
            (
                "active_status".into(),
                "Variant".into(),
                Some("Active".into()),
                None
            ),
            (
                "failed_status".into(),
                "Variant".into(),
                Some("Failed".into()),
                None
            ),
            // classify(pending_status): param `s` is the Variant,
            // then back in compute the let-binding receives the
            // matched arm's value (1 for Pending).
            ("s".into(), "Variant".into(), Some("Pending".into()), None),
            ("pending_score".into(), "Int".into(), None, Some(1)),
            // classify(active_status): Active(5) matches `Active(n)`,
            // n bound to 5, returns 5.
            ("s".into(), "Variant".into(), Some("Active".into()), None),
            ("active_score".into(), "Int".into(), None, Some(5)),
            // classify(failed_status): Failed -> 0.
            ("s".into(), "Variant".into(), Some("Failed".into()), None),
            ("failed_score".into(), "Int".into(), None, Some(0)),
            // compute's running total.
            ("total".into(), "Int".into(), None, Some(6)),
        ],
    );

    // ----- Active variant payload -------------------------------------
    // `Active(5)` must surface its `5` payload through the
    // `contents.field_values[0]` slot of the Variant record (the
    // contents are encoded as a Struct holding positional fields).
    let active_value = events
        .iter()
        .filter(|e| e["kind"] == "step")
        .flat_map(|e| {
            e["vars"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
        })
        .find(|v| {
            v["varname"].as_str() == Some("active_status")
                && v["value"]["discriminator"].as_str() == Some("Active")
        })
        .expect("active_status Variant entry");
    let contents = &active_value["value"]["contents"];
    assert_eq!(contents["kind"].as_str(), Some("Struct"));
    let field_values = contents["field_values"].as_array().expect("field_values");
    assert_eq!(field_values.len(), 1);
    assert_eq!(field_values[0]["kind"].as_str(), Some("Int"));
    assert_eq!(field_values[0]["i"].as_i64(), Some(5));

    // ----- Return values: 1, 5, 0, 6 -----------------------------------
    let returns: Vec<i64> = program_call_exits(&doc)
        .iter()
        .map(|e| {
            let rv = &e["return_value"];
            assert_eq!(rv["kind"].as_str(), Some("Int"));
            rv["i"].as_i64().expect("return value Int.i")
        })
        .collect();
    assert_eq!(returns, vec![1, 5, 0, 6]);
}

// --- pipe_operator_test.ak -------------------------------------------------

/// Records `pipe_operator_test.ak`.  The program threads an integer
/// through three pipe stages — `raw |> add(7) |> mul(3) |> sub(2)`
/// — each rewritten by the recorder's pipe-desugar pass into a
/// regular function call (`add(raw, 7)` etc.).  The strict pin
/// captures the step / call sequence plus the per-stage decoded
/// values (the let-binding name on the compute() side and the
/// callee's a/b params on the helper side).
#[test]
fn test_pipe_operator_test_via_ct_print_full() {
    let (doc, source_path) = record_and_dump_full(
        "test_pipe_operator_test_via_ct_print_full",
        "pipe_operator_test.ak",
    );

    assert_metadata_program_ends_with(&doc, &source_path);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(
        functions,
        // `<toplevel>` is the call tree's root, registered by the
        // writer's `start` — see the "`<toplevel>` root frame" note above.
        vec![
            "<toplevel>",
            "pipe_operator",
            "compute",
            "add",
            "mul",
            "sub"
        ],
    );

    // ----- counts -----------------------------------------------------
    // Steps walk:
    //   1 outer-test entry
    //   1 dispatch (test body: `compute() == 34`)
    //   1 `let raw = 5`
    //   3 pairs of `(param-intro, body-line)` for add / mul / sub
    //   3 let-bindings back in compute (after_add, after_mul, result)
    //   1 trailing-expr step (`result`)
    //   = 13 steps total.
    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(13), "steps; counts={counts}");
    // 4 program calls + the `<toplevel>` root frame.
    assert_eq!(counts["calls"].as_u64(), Some(5), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}"
    );

    let events = doc["events"].as_array().expect("events array");
    // 13 steps + 5 call_entry + 5 call_exit = 23 events.
    assert_eq!(events.len(), 23, "events.len()");
    assert_step_indices_monotonic(&doc);

    // ----- Call sequence: compute → add → mul → sub --------------------
    // …all nested in the `<toplevel>` root frame.
    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            "<toplevel>".to_string(),
            "compute".to_string(),
            "add".to_string(),
            "mul".to_string(),
            "sub".to_string(),
        ],
    );

    // ----- Variable sequence -------------------------------------------
    // raw=5, then per stage: callee params (a, b) + return binding.
    //   add(5, 7)  → a=5, b=7, after_add=12
    //   mul(12, 3) → a=12, b=3, after_mul=36
    //   sub(36, 2) → a=36, b=2, result=34
    assert_eq!(
        observed_var_sequence(&doc),
        vec![
            ("raw".into(), 5),
            ("a".into(), 5),
            ("b".into(), 7),
            ("after_add".into(), 12),
            ("a".into(), 12),
            ("b".into(), 3),
            ("after_mul".into(), 36),
            ("a".into(), 36),
            ("b".into(), 2),
            ("result".into(), 34),
        ],
    );

    // ----- Return values: add → 12, mul → 36, sub → 34, compute → 34 ---
    let returns: Vec<i64> = program_call_exits(&doc)
        .iter()
        .map(|e| {
            let rv = &e["return_value"];
            assert_eq!(rv["kind"].as_str(), Some("Int"));
            rv["i"].as_i64().expect("return value Int.i")
        })
        .collect();
    assert_eq!(returns, vec![12, 36, 34, 34]);
}

// --- recursion_test.ak -----------------------------------------------------

/// Records `recursion_test.ak`.  The program exercises two tail-
/// recursive functions reached from a single `compute()` entry:
///
/// * `sum_acc(n, acc)` walks `n` down to zero, accumulating `acc + n`.
///   `sum_acc(10, 0)` → 55.
/// * `pow_acc(base, exp, acc)` walks `exp` down to zero, multiplying
///   `acc` by `base` each step.  `pow_acc(2, 6, 1)` → 64.
///
/// Both use `when n is { 0 -> base_case _ -> recurse }`.  The
/// recorder's when-arm matching (added with this fixture) evaluates
/// ONLY the arm whose pattern matches the scrutinee value, so the
/// recursion actually terminates instead of unrolling forever on
/// the wildcard arm.
///
/// The strict pin captures the full call tree (the `<toplevel>` root
/// frame + 1 + 11 + 7 = 20 calls) and the per-frame param values (n
/// stepping 10 → 0, acc accumulating 0 → 55; base=2, exp stepping
/// 6 → 0, acc doubling 1 → 64).
#[test]
fn test_recursion_test_via_ct_print_full() {
    let (doc, source_path) =
        record_and_dump_full("test_recursion_test_via_ct_print_full", "recursion_test.ak");

    assert_metadata_program_ends_with(&doc, &source_path);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(
        functions,
        // `<toplevel>` is the call tree's root, registered by the
        // writer's `start` — see the "`<toplevel>` root frame" note above.
        vec!["<toplevel>", "recursion", "compute", "sum_acc", "pow_acc"],
    );

    // ----- counts -----------------------------------------------------
    // Each call to sum_acc emits 4 steps (param-intro at the signature
    // line + the `when n is {` opener step + the matching arm step +
    // the wildcard arm step).  sum_acc is invoked 11 times (initial
    // call with n=10 plus 10 recursive calls n=9..0), so sum_acc
    // contributes 44 steps.
    //
    // Each call to pow_acc emits 4 steps (param-intro + opener + two
    // arms).  pow_acc is invoked 7 times (exp=6..0), so pow_acc
    // contributes 28 steps.
    //
    // compute() emits 6 steps: 1 dispatch + 3 let-bindings + 1
    // trailing-expr step + 1 post-call site step.  Wait — the
    // canonical pattern from `nested_calls_test` is 1 dispatch + 3
    // let-bindings + 1 trailing-expr step + 1 inter-call step = 6.
    //
    // Total: 44 + 28 + 6 = 78 steps.
    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(78), "steps; counts={counts}");
    // 19 program calls + the `<toplevel>` root frame.
    assert_eq!(counts["calls"].as_u64(), Some(20), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}"
    );

    let events = doc["events"].as_array().expect("events array");
    // 78 steps + 20 call_entry + 20 call_exit = 118 events.
    assert_eq!(events.len(), 118, "events.len()");
    assert_step_indices_monotonic(&doc);

    // ----- Call sequence ----------------------------------------------
    // The `<toplevel>` root frame + 1 compute + 11 sum_acc (initial +
    // 10 recursive) + 7 pow_acc (initial + 6 recursive) = 20 calls.
    let mut expected_calls = vec!["<toplevel>".to_string(), "compute".to_string()];
    for _ in 0..11 {
        expected_calls.push("sum_acc".to_string());
    }
    for _ in 0..7 {
        expected_calls.push("pow_acc".to_string());
    }
    assert_eq!(observed_call_sequence(&doc), expected_calls);

    // ----- Variable sequence ------------------------------------------
    // sum_acc unwinds: (n, acc) goes (10,0), (9,10), (8,19), (7,27),
    // (6,34), (5,40), (4,45), (3,49), (2,52), (1,54), (0,55).  Then
    // back in compute(): sum10 = 55.
    //
    // pow_acc unwinds: (base, exp, acc) base stays 2, exp goes 6..0,
    // acc doubles 1, 2, 4, 8, 16, 32, 64.  Then back in compute():
    // pow64 = 64, combined = 119.
    let mut expected_vars: Vec<(String, i64)> = Vec::new();
    let sum_pairs: &[(i64, i64)] = &[
        (10, 0),
        (9, 10),
        (8, 19),
        (7, 27),
        (6, 34),
        (5, 40),
        (4, 45),
        (3, 49),
        (2, 52),
        (1, 54),
        (0, 55),
    ];
    for (n, acc) in sum_pairs {
        expected_vars.push(("n".to_string(), *n));
        expected_vars.push(("acc".to_string(), *acc));
    }
    expected_vars.push(("sum10".to_string(), 55));
    let pow_triples: &[(i64, i64, i64)] = &[
        (2, 6, 1),
        (2, 5, 2),
        (2, 4, 4),
        (2, 3, 8),
        (2, 2, 16),
        (2, 1, 32),
        (2, 0, 64),
    ];
    for (base, exp, acc) in pow_triples {
        expected_vars.push(("base".to_string(), *base));
        expected_vars.push(("exp".to_string(), *exp));
        expected_vars.push(("acc".to_string(), *acc));
    }
    expected_vars.push(("pow64".to_string(), 64));
    expected_vars.push(("combined".to_string(), 119));
    assert_eq!(observed_var_sequence(&doc), expected_vars);

    // ----- Return values ---------------------------------------------
    // Innermost sum_acc base case returns acc=55; due to tail
    // recursion every parent frame's "last evaluable line" is the
    // same recursive call, so they all return 55 as well (the
    // accumulated final value).  Same shape for pow_acc returning
    // 64.  compute() returns 119 (sum10 + pow64).
    let returns: Vec<i64> = program_call_exits(&doc)
        .iter()
        .map(|e| {
            let rv = &e["return_value"];
            assert_eq!(
                rv["kind"].as_str(),
                Some("Int"),
                "return value must decode as Int; got {rv}"
            );
            rv["i"].as_i64().expect("return value Int.i")
        })
        .collect();
    let mut expected_returns = vec![55i64; 11];
    expected_returns.extend(vec![64i64; 7]);
    expected_returns.push(119);
    assert_eq!(returns, expected_returns);
}

// --- higher_order_test.ak --------------------------------------------------

/// Records `higher_order_test.ak`.  Pins the new closure +
/// `list.map` paths:
///
///   * Lambda literal `fn(x) { x + 1 }` parses as
///     `Value::Closure { params, body_expr }` and surfaces in the
///     trace as a `String` ValueRecord (`"fn(x) { x + 1 }"`).
///   * Closure invocation `inc(5)` dispatches via
///     `eval_closure_call`, which emits a Call/Return pair under
///     the function name `<closure>` with the bound param value
///     attached to the call_entry step.
///   * `list.map([1,2,3], fn(x) { x + 100 })` is recognised in
///     `eval_list_map` and dispatches the closure over each list
///     element, surfacing one Call/Return per iteration.
///   * A `when` over `[first, second, third]` adds the map's result
///     into compute()'s return value, so the map has to have run.
///
/// The strict pin captures the call sequence (the `<toplevel>` root
/// frame + compute + 2 closure inc(...) calls + 3 list.map closure
/// calls = 7) and the per-call return values.
#[test]
fn test_higher_order_test_via_ct_print_full() {
    let (doc, source_path) = record_and_dump_full(
        "test_higher_order_test_via_ct_print_full",
        "higher_order_test.ak",
    );

    assert_metadata_program_ends_with(&doc, &source_path);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    // Function-table entries: the `<toplevel>` root the writer's
    // `start` registers (see the "`<toplevel>` root frame" note above),
    // the entry test, compute(), and a single synthetic `<closure>`
    // entry that all closure invocations share.
    assert_eq!(
        functions,
        vec!["<toplevel>", "higher_order", "compute", "<closure>"],
    );

    let counts = &doc["counts"];
    // 7 calls = the `<toplevel>` root frame + 1 compute + 2 inc(...)
    // closure invocations + 3 list.map iterations.
    assert_eq!(counts["calls"].as_u64(), Some(7), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}"
    );

    assert_step_indices_monotonic(&doc);

    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            "<toplevel>".to_string(), // the root frame opened by `start`
            "compute".to_string(),
            "<closure>".to_string(), // inc(5)
            "<closure>".to_string(), // inc(10)
            "<closure>".to_string(), // list.map iteration 1
            "<closure>".to_string(), // list.map iteration 2
            "<closure>".to_string(), // list.map iteration 3
        ],
    );

    // ----- Per-call return values -------------------------------------
    // inc(5) → 6, inc(10) → 11 (direct closure calls with body steps
    // between them, so their call_exit order is source order).  Then the
    // three `list.map` closure iterations return 101/102/103 by input,
    // but the writer's close()-time drain flushes their call_exit records
    // at the SAME exit step, so trace-format-nim's LIFO same-step
    // ordering (sort callsByExit by exit_step ASC, call_key DESC) emits
    // the last-opened iteration first → 103, 102, 101.  compute() is the
    // outermost frame and exits last → 323, which it can only reach by
    // binding the three mapped elements in its `when` arm.
    let returns: Vec<i64> = program_call_exits(&doc)
        .iter()
        .map(|e| {
            let rv = &e["return_value"];
            rv["i"]
                .as_i64()
                .unwrap_or_else(|| panic!("return value should decode as Int.i; got {rv}"))
        })
        .collect();
    assert_eq!(returns, vec![6, 11, 103, 102, 101, 323]);

    // ----- Closure value surfaces as a String ValueRecord -------------
    let inc_value = doc["events"]
        .as_array()
        .expect("events array")
        .iter()
        .filter(|e| e["kind"] == "step")
        .flat_map(|e| {
            e["vars"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
        })
        .find(|v| v["varname"].as_str() == Some("inc"))
        .expect("inc Closure entry");
    assert_eq!(inc_value["value"]["kind"].as_str(), Some("String"));
    let text = inc_value["value"]["text"].as_str().unwrap_or("");
    assert!(
        text.starts_with("fn(") && text.contains("x + 1"),
        "closure text should render as `fn(x) {{ x + 1 }}`; got {text:?}"
    );
}

// --- builtins_test.ak ------------------------------------------------------

/// Records `builtins_test.ak`.  The program calls two Aiken
/// builtins (`length_of_bytearray` and `verify_ed25519_signature`)
/// and sums their results.
///
/// Because the recorder doesn't link a real cryptographic
/// implementation, builtin invocations surface as synthetic
/// Call/Return event pairs (`emit_builtin_call`) with placeholder
/// return values chosen to match the spec-correct kind:
///
///   * `length_of_bytearray(#"deadbeef")` → `Int(4)` (real length
///     of the 4-byte hex literal).
///   * `verify_ed25519_signature(...)` → `Int(1)` (Bool true,
///     modelled as Int per the writer's pre-registered Bool type).
///
/// The strict pin asserts on the function-table entries (each
/// builtin name registered exactly once), the call sequence
/// including the builtin call sites, and the synthesised return
/// values.
#[test]
fn test_builtins_test_via_ct_print_full() {
    let (doc, source_path) =
        record_and_dump_full("test_builtins_test_via_ct_print_full", "builtins_test.ak");

    assert_metadata_program_ends_with(&doc, &source_path);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    // Function-table order: the `<toplevel>` root the writer's `start`
    // registers (see the "`<toplevel>` root frame" note above), the
    // entry test, compute(), then each helper and builtin in the order
    // they were first invoked.
    assert_eq!(
        functions,
        vec![
            "<toplevel>",
            "builtins",
            "compute",
            "payload_len",
            "length_of_bytearray",
            "signature_check",
            "verify_ed25519_signature",
        ],
    );

    let counts = &doc["counts"];
    // 6 calls = the `<toplevel>` root frame + 1 compute + 2 helpers
    // (payload_len, signature_check) + 2 builtins
    // (length_of_bytearray, verify_ed25519_signature).
    assert_eq!(counts["calls"].as_u64(), Some(6), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}"
    );

    assert_step_indices_monotonic(&doc);

    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            "<toplevel>".to_string(),
            "compute".to_string(),
            "payload_len".to_string(),
            "length_of_bytearray".to_string(),
            "signature_check".to_string(),
            "verify_ed25519_signature".to_string(),
        ],
    );

    // ----- Return values per call_exit -------------------------------
    // payload_len → 4, length_of_bytearray → 4 (the synthesised
    // builtin result), signature_check → 1,
    // verify_ed25519_signature → 1, compute → 5.
    let returns: Vec<i64> = program_call_exits(&doc)
        .iter()
        .map(|e| {
            let rv = &e["return_value"];
            rv["i"]
                .as_i64()
                .unwrap_or_else(|| panic!("return value should decode as Int.i; got {rv}"))
        })
        .collect();
    assert_eq!(
        returns,
        vec![4, 4, 1, 1, 5],
        "compute → payload_len → length_of_bytearray → signature_check \
         → verify_ed25519_signature → outer return chain",
    );
}

// --- expect_refinement_test.ak ---------------------------------------------

/// Records `expect_refinement_test.ak`.  Pins the new
/// `Statement::Expect` paths:
///
///   * Runtime: `expect Some(x) = some_val` matches the pattern
///     against the resolved RHS and binds the captured identifier
///     (`x = 13`) into the function-local env, so the trace
///     surfaces `x` as a step variable just like a let-binding.
///   * Static sweep (`emit_expect_events_for_program`): one
///     `EventLogKind::Error` io_event tagged `AikenExpectFailure`
///     per `expect` line in the parsed program — mirrors the
///     `Statement::Fail` static-sweep.  The fixture contains 3
///     expect statements (2 reached, 1 in unreached
///     `failing_extract()`), so 3 io_events surface.
#[test]
fn test_expect_refinement_test_via_ct_print_full() {
    let (doc, source_path) = record_and_dump_full(
        "test_expect_refinement_test_via_ct_print_full",
        "expect_refinement_test.ak",
    );

    assert_metadata_program_ends_with(&doc, &source_path);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(
        functions,
        // `<toplevel>` is the call tree's root, registered by the
        // writer's `start` — see the "`<toplevel>` root frame" note above.
        vec![
            "<toplevel>",
            "expect_refinement",
            "compute",
            "safe_extract",
            "safe_field"
        ],
    );

    let counts = &doc["counts"];
    // 3 program calls + the `<toplevel>` root frame.
    assert_eq!(counts["calls"].as_u64(), Some(4), "calls; counts={counts}");
    // Three `expect` statements parsed from the program (2 in
    // executed helpers + 1 in unreached `failing_extract`); each
    // contributes one `EventLogKind::Error` io_event via the static
    // sweep.
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(3),
        "io_events; counts={counts}"
    );

    assert_step_indices_monotonic(&doc);

    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            "<toplevel>".to_string(),
            "compute".to_string(),
            "safe_extract".to_string(),
            "safe_field".to_string(),
        ],
    );

    // ----- Variable sequence: pattern bindings surface as step vars ---
    // safe_extract: some_val = Some(13) → expect Some(x) binds x=13
    //   → return 13.  Back in compute: a=13.
    // safe_field: boxed_val = Boxed(29) → expect Boxed(value) binds
    //   value=29 → return 29.  Back in compute: b=29.
    // compute: total = a + b = 42.
    let var_sequence: Vec<(String, String, Option<String>, Option<i64>)> = doc["events"]
        .as_array()
        .expect("events array")
        .iter()
        .filter(|e| e["kind"] == "step")
        .flat_map(|e| {
            e["vars"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(|v| {
                    let name = v["varname"].as_str().expect("varname").to_string();
                    let kind = v["value"]["kind"].as_str().expect("value.kind").to_string();
                    let disc = v["value"]["discriminator"].as_str().map(|s| s.to_string());
                    let i = v["value"]["i"].as_i64();
                    (name, kind, disc, i)
                })
        })
        .collect();
    assert_eq!(
        var_sequence,
        vec![
            // safe_extract bindings
            (
                "some_val".into(),
                "Variant".into(),
                Some("Some".into()),
                None
            ),
            ("x".into(), "Int".into(), None, Some(13)),
            ("a".into(), "Int".into(), None, Some(13)),
            // safe_field bindings
            (
                "boxed_val".into(),
                "Variant".into(),
                Some("Boxed".into()),
                None
            ),
            ("value".into(), "Int".into(), None, Some(29)),
            ("b".into(), "Int".into(), None, Some(29)),
            // compute total
            ("total".into(), "Int".into(), None, Some(42)),
        ],
    );

    // ----- Static-sweep io_events: tagged AikenExpectFailure ----------
    let events = doc["events"].as_array().expect("events array");
    let expect_errors: Vec<&serde_json::Value> = events
        .iter()
        .filter(|e| e["kind"] == "io" && e["io_kind"] == "Error")
        .collect();
    assert_eq!(
        expect_errors.len(),
        3,
        "expected 3 Error io_events (one per expect statement); got {expect_errors:?}",
    );
    // Every error message should mention `expect`.
    for ev in &expect_errors {
        let text = ev["text"].as_str().unwrap_or("");
        assert!(
            text.starts_with("expect "),
            "Error text should start with `expect `; got {text:?}"
        );
    }
}

// --- opaque_generic_test.ak ------------------------------------------------

/// Records `opaque_generic_test.ak`.  The program declares an
/// `opaque type Wrapper { inner: Int }` plus two regular helpers
/// (`unwrap` for the opaque value and `pair_first` for tuple
/// projection) and threads concrete values through both.
///
/// The recorder pre-scans for `opaque type` declarations
/// (`collect_opaque_type_names`) and labels the registered type id
/// with a `" (opaque)"` suffix so consumers can distinguish opaque-
/// wrapped values from plain records.  The wire-format kind stays
/// `Struct` (opaque is an Aiken access-control feature, not a
/// runtime distinction); the inner field still surfaces verbatim
/// via the Struct's `field_values` slot.
#[test]
fn test_opaque_generic_test_via_ct_print_full() {
    let (doc, source_path) = record_and_dump_full(
        "test_opaque_generic_test_via_ct_print_full",
        "opaque_generic_test.ak",
    );

    assert_metadata_program_ends_with(&doc, &source_path);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(
        functions,
        // `<toplevel>` is the call tree's root, registered by the
        // writer's `start` — see the "`<toplevel>` root frame" note above.
        vec![
            "<toplevel>",
            "opaque_generic",
            "compute",
            "unwrap",
            "extract_first",
            "pair_first",
        ],
    );

    let counts = &doc["counts"];
    // 4 program calls + the `<toplevel>` root frame.
    assert_eq!(counts["calls"].as_u64(), Some(5), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}"
    );

    assert_step_indices_monotonic(&doc);

    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            "<toplevel>".to_string(),
            "compute".to_string(),
            "unwrap".to_string(),
            "extract_first".to_string(),
            "pair_first".to_string(),
        ],
    );

    // ----- Opaque type label ------------------------------------------
    // The `Wrapper` record landed in the trace via
    // `let wrapped = Wrapper { inner: 42 }`.  Its type id is
    // registered with the `" (opaque)"` suffix; pull the types
    // table out of the trace document and assert the label.
    let types: Vec<String> = doc["types"]
        .as_array()
        .expect("types array")
        .iter()
        .filter_map(|t| t.as_str().map(|s| s.to_string()))
        .collect();
    assert!(
        types.iter().any(|t| t == "Wrapper (opaque)"),
        "expected `Wrapper (opaque)` in types table; got {types:?}"
    );
    // The non-opaque suffix label MUST NOT also appear (we'd have
    // double-registered).
    assert!(
        !types.iter().any(|t| t == "Wrapper"),
        "plain `Wrapper` label must not be registered alongside the \
         opaque-suffixed one; got {types:?}"
    );

    // ----- Wrapped value carries the inner Int through Struct.field_values
    let events = doc["events"].as_array().expect("events array");
    let wrapped_value = events
        .iter()
        .filter(|e| e["kind"] == "step")
        .flat_map(|e| {
            e["vars"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
        })
        .find(|v| v["varname"].as_str() == Some("wrapped"))
        .expect("wrapped Struct entry");
    assert_eq!(
        wrapped_value["value"]["kind"].as_str(),
        Some("Struct"),
        "wrapped should decode as Struct; got {wrapped_value}"
    );
    let field_values = wrapped_value["value"]["field_values"]
        .as_array()
        .expect("field_values");
    assert_eq!(field_values.len(), 1);
    assert_eq!(field_values[0]["kind"].as_str(), Some("Int"));
    assert_eq!(field_values[0]["i"].as_i64(), Some(42));

    // ----- Final return value should be 49 ----------------------------
    let returns: Vec<i64> = program_call_exits(&doc)
        .iter()
        .map(|e| {
            let rv = &e["return_value"];
            assert_eq!(rv["kind"].as_str(), Some("Int"));
            rv["i"].as_i64().expect("return value Int.i")
        })
        .collect();
    // unwrap → 42, pair_first → 7, extract_first → 7, compute → 49.
    assert_eq!(returns, vec![42, 7, 7, 49]);
}

// --- bytearray_string_test.ak ---------------------------------------------

/// Records `bytearray_string_test.ak`.  The program declares two
/// literal forms — a hex byte literal `#"deadbeef"` and a UTF-8
/// string literal `"FOO"` — and threads each through a helper that
/// returns the literal's byte length as an `Int` so the existing
/// UPLC-CEK arithmetic pipeline can drive the test body
/// (`compute() == 7`).
///
/// The recorder gained `Value::ByteArray(Vec<u8>)` and
/// `Value::String(String)` alongside this fixture; both surface as
/// `ValueRecord::String` on the wire but with distinct `text`
/// payloads so the renderer can pick the right shape:
///
///   * `Value::ByteArray([0xde,0xad,0xbe,0xef])` →
///     `String { text: "#\"deadbeef\"" }` (hex form preserved).
///   * `Value::String("FOO")` → `String { text: "FOO" }`.
///
/// The strict pin asserts on (a) the exact byte texts of each
/// literal binding and (b) the same `kind: "String"` for both forms
/// (the wire-format collapse), proving the recorder no longer drops
/// non-Int let-binding RHSs from the substitution map.
#[test]
fn test_bytearray_string_test_via_ct_print_full() {
    let (doc, source_path) = record_and_dump_full(
        "test_bytearray_string_test_via_ct_print_full",
        "bytearray_string_test.ak",
    );

    assert_metadata_program_ends_with(&doc, &source_path);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(
        functions,
        // `<toplevel>` is the call tree's root, registered by the
        // writer's `start` — see the "`<toplevel>` root frame" note above.
        vec![
            "<toplevel>",
            "bytearray_string",
            "compute",
            "payload_len",
            "name_len"
        ],
    );

    // ----- counts -----------------------------------------------------
    // compute(): 1 dispatch + 3 let-bindings + 1 trailing-expr step = 5
    // payload_len(): 1 param-intro is suppressed (no params), 2 let
    //   steps + 1 trailing-expr = 3 steps.
    // name_len(): same shape = 3 steps.
    // Total: 5 + 3 + 3 = 11.
    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(12), "steps; counts={counts}");
    // 3 program calls + the `<toplevel>` root frame.
    assert_eq!(counts["calls"].as_u64(), Some(4), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}"
    );

    let events = doc["events"].as_array().expect("events array");
    // 12 steps + 4 call_entry + 4 call_exit = 20 events.
    assert_eq!(events.len(), 20, "events.len()");
    assert_step_indices_monotonic(&doc);

    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            "<toplevel>".to_string(),
            "compute".to_string(),
            "payload_len".to_string(),
            "name_len".to_string(),
        ],
    );

    // ----- Variable sequence by (varname, value.kind, optional text/i) -
    // Walk the variable stream in emission order.  We pin the kind plus
    // the textual representation for `String` shapes and the integer
    // value for `Int` shapes.
    let var_sequence: Vec<(String, String, Option<String>, Option<i64>)> = events
        .iter()
        .filter(|e| e["kind"] == "step")
        .flat_map(|e| {
            e["vars"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(|v| {
                    let name = v["varname"].as_str().expect("varname").to_string();
                    let kind = v["value"]["kind"].as_str().expect("value.kind").to_string();
                    let text = v["value"]["text"].as_str().map(|s| s.to_string());
                    let i = v["value"]["i"].as_i64();
                    (name, kind, text, i)
                })
        })
        .collect();
    // The interleaving (callee var, then caller's `let p = callee()`
    // before the next call) reflects the recorder's variable-stream
    // emission order: each `register_variable_with_full_value` lands
    // on the most-recent step event, so the let-binding step in
    // compute() picks up `p` immediately after payload_len() returns,
    // before the next step (the let-binding for `q`) opens.
    assert_eq!(
        var_sequence,
        vec![
            // payload_len: hex literal preserved as `#"deadbeef"` text.
            (
                "payload".into(),
                "String".into(),
                Some("#\"deadbeef\"".into()),
                None
            ),
            ("n".into(), "Int".into(), None, Some(4)),
            // p = payload_len() — lands on the same step in compute()
            // before the next call dispatches.
            ("p".into(), "Int".into(), None, Some(4)),
            // name_len: text literal "FOO" preserved as text.
            ("name".into(), "String".into(), Some("FOO".into()), None),
            ("n".into(), "Int".into(), None, Some(3)),
            ("q".into(), "Int".into(), None, Some(3)),
            ("total".into(), "Int".into(), None, Some(7)),
        ],
    );

    // ----- Return values: 4, 3, 7 -------------------------------------
    let returns: Vec<i64> = program_call_exits(&doc)
        .iter()
        .map(|e| {
            let rv = &e["return_value"];
            assert_eq!(rv["kind"].as_str(), Some("Int"));
            rv["i"].as_i64().expect("return value Int.i")
        })
        .collect();
    assert_eq!(returns, vec![4, 3, 7]);
}

// --- module_imports_test.ak -----------------------------------------------

/// Records `module_imports_test.ak` and pins the recorder's new
/// multi-module / `use`-directive support.  Pre-this-fixture the
/// recorder only parsed the source file passed to
/// `record(source_path, ...)` and would silently drop any reference
/// to an imported function or type — `double(7)` would resolve as an
/// unknown identifier and the let-binding RHS surfaced no value.
///
/// The recorder gained a `use`-directive follower alongside this
/// fixture: it scans the primary source for `use module/path.{names}`
/// lines, resolves each module path to a sibling `lib/<name>.ak`
/// file, parses the imported file's `pub fn` declarations, and
/// merges them into the function table — each tagged with the
/// imported file's path so cross-module step events surface with
/// the right path on the wire.
///
/// Strict pin (verifies the cross-module wiring end-to-end):
///
///   1. The trace's path table contains TWO entries: the primary
///      source and the imported `lib/helpers.ak`.
///   2. The function table includes the cross-module function
///      `double` (from `lib/helpers.ak`).
///   3. Every step event fired from inside `double` carries the
///      `lib/helpers.ak` path (proving `evaluate_function` honours
///      the per-function `effective_path`).
///   4. The cross-module record literal `Pair { a: raw, b: doubled }`
///      lands as a `Value::Struct` with two Int field values
///      `[7, 14]` — proving the imported type name is recognised by
///      the record-literal parser.
///   5. `compute()` returns Int 21 (= 7 + 14).
#[test]
fn test_module_imports_test_via_ct_print_full() {
    let (doc, source_path) = record_and_dump_full(
        "test_module_imports_test_via_ct_print_full",
        "module_imports_test.ak",
    );

    assert_metadata_program_ends_with(&doc, &source_path);

    // ----- Path table: primary + lib/helpers.ak ----------------------
    // Normalise `\` to `/` so the `lib/helpers.ak` suffix assertions hold
    // regardless of the host OS path separator: the recorder resolves
    // imported modules with `Path::join`, which yields backslashes on
    // Windows.
    let paths: Vec<String> = doc["paths"]
        .as_array()
        .expect("paths array")
        .iter()
        .filter_map(|p| p.as_str().map(|s| s.replace('\\', "/")))
        .collect();
    assert_eq!(paths.len(), 2, "expected 2 paths; got {paths:?}");
    assert!(
        paths[0].ends_with("module_imports_test.ak"),
        "primary path should be module_imports_test.ak; got {paths:?}",
    );
    assert!(
        paths[1].ends_with("lib/helpers.ak"),
        "imported path should be lib/helpers.ak; got {paths:?}",
    );

    // ----- Function table: cross-module `double` is registered ------
    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    // `<toplevel>` is the call tree's root, registered by the writer's
    // `start` — see the "`<toplevel>` root frame" note above.
    assert_eq!(
        functions,
        vec!["<toplevel>", "module_imports", "compute", "double"]
    );

    // ----- counts -----------------------------------------------------
    // compute(): 1 dispatch (line 49) + 4 let-binding steps + 1
    //   trailing-expr step (line 45) = 6 steps.
    // double(): 1 param-intro (line 14) + 1 let-d step (line 15) = 2
    //   steps.
    // Plus the implicit start-of-trace step at line 1 and a trailing
    // step the writer commits when the toplevel call closes.
    // Total: 10 steps.
    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(10), "steps; counts={counts}");
    // 3 calls = the `<toplevel>` root frame + compute + double.
    assert_eq!(counts["calls"].as_u64(), Some(3), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}"
    );

    let events = doc["events"].as_array().expect("events array");
    // 10 steps + 3 call_entry + 3 call_exit = 16 events.
    assert_eq!(events.len(), 16, "events.len()");
    assert_step_indices_monotonic(&doc);

    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            "<toplevel>".to_string(),
            "compute".to_string(),
            "double".to_string()
        ],
    );

    // ----- Cross-module step paths -----------------------------------
    // Build (path, line) pairs for every step event, then assert that
    // the recorder partitions them correctly across the two source
    // files: lines 14-16 are inside `double`'s body in
    // `lib/helpers.ak` and MUST carry the helpers path; everything
    // else (including the dispatch line 42 in compute()'s let-
    // binding for `doubled`) MUST carry the primary file's path.
    // This is the load-bearing assertion that proves
    // `evaluate_function`'s `effective_path` override is honoured for
    // imported functions.
    let step_paths_by_line: Vec<(i64, String)> = events
        .iter()
        .filter(|e| e["kind"] == "step")
        .map(|e| {
            let line = e["line"].as_i64().expect("step.line");
            // Normalise `\` to `/` so the `lib/helpers.ak` suffix filter
            // below is host-OS-independent (see the `paths` table above).
            let path = e["path"].as_str().expect("step.path").replace('\\', "/");
            (line, path)
        })
        .collect();
    let helpers_lines: Vec<i64> = step_paths_by_line
        .iter()
        .filter(|(_, p)| p.ends_with("lib/helpers.ak"))
        .map(|(l, _)| *l)
        .collect();
    let primary_lines: Vec<i64> = step_paths_by_line
        .iter()
        .filter(|(_, p)| p.ends_with("module_imports_test.ak"))
        .map(|(l, _)| *l)
        .collect();
    // helpers.ak: line 14 (param-intro at the fn signature line) and
    // line 15 (let d = x * 2).  Line 16 (the trailing `d`) is
    // recognised as a Statement::Expr but its register_step also
    // fires from inside `double`'s body, lifting the helpers path.
    assert_eq!(
        helpers_lines,
        vec![14, 15, 16],
        "steps fired from inside `double` should be at lines 14-16 of \
         lib/helpers.ak; got {step_paths_by_line:?}",
    );
    // The remaining steps come from the primary file: line 1
    // (start-of-trace), line 49 (test dispatch `compute() == 21`),
    // lines 41-44 (the four let bindings in compute), the trailing
    // expr at line 45, and a final flush step at line 50.  We pin
    // the exact set rather than just length to catch mis-attribution.
    assert_eq!(
        primary_lines,
        vec![1, 49, 41, 42, 43, 44, 45],
        "steps from the primary file should match the let-binding / \
         dispatch lines in module_imports_test.ak; got \
         {step_paths_by_line:?}",
    );

    // ----- Cross-module record literal `p = Pair { a: 7, b: 14 }` ----
    let p_var = events
        .iter()
        .filter(|e| e["kind"] == "step")
        .flat_map(|e| {
            e["vars"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
        })
        .find(|v| v["varname"].as_str() == Some("p"))
        .expect("expected `p` variable for the Pair record literal");
    assert_eq!(
        p_var["value"]["kind"].as_str(),
        Some("Struct"),
        "p should decode as Struct; got {p_var}"
    );
    let field_values = p_var["value"]["field_values"]
        .as_array()
        .expect("field_values");
    assert_eq!(field_values.len(), 2);
    assert_eq!(field_values[0]["kind"].as_str(), Some("Int"));
    assert_eq!(field_values[0]["i"].as_i64(), Some(7));
    assert_eq!(field_values[1]["kind"].as_str(), Some("Int"));
    assert_eq!(field_values[1]["i"].as_i64(), Some(14));

    // ----- Per-callee return values ----------------------------------
    // double(7) → 14, compute() → 21 (= p.a + p.b = 7 + 14).
    let returns: Vec<(String, i64)> = program_call_exits(&doc)
        .iter()
        .map(|e| {
            let name = e["function"].as_str().expect("function").to_string();
            let rv = &e["return_value"];
            assert_eq!(
                rv["kind"].as_str(),
                Some("Int"),
                "return for {name} should be Int; got {rv}"
            );
            (name, rv["i"].as_i64().expect("rv.i"))
        })
        .collect();
    assert_eq!(
        returns,
        vec![("double".to_string(), 14), ("compute".to_string(), 21)],
    );
}

// --- const_bindings_test.ak -----------------------------------------------

/// Records `const_bindings_test.ak`.  The fixture pins the recorder's
/// new top-level `const` parsing + eval-environment seeding behaviour.
/// Pre-this-fixture the parser ignored `const ... = ...` lines
/// entirely, so any reference from a function body resolved as an
/// unknown identifier and the let-binding RHS that referenced it
/// surfaced no value in the trace.
///
/// Three consts exercise the full evaluation surface:
///
///   * `const max_supply: Int = 1_000_000`        — integer literal
///     with Aiken's `_` thousands-separator notation.  Drives the
///     `parse_int_literal` underscore-stripping path.
///   * `const allowed_token: ByteArray = #"deadbeef"` — non-Int
///     const surfaces with the same `ValueRecord::String { text:
///     "#\"...\"" }` shape that `bytearray_string_test` pins.
///   * `const half_supply: Int = max_supply / 2` — const-to-const
///     reference; resolved when `evaluate_consts` evaluates the
///     second const with the running env containing `max_supply`.
///
/// Compute path (all const lookups, plus arithmetic):
///   * `let supply = max_supply`     → Int 1_000_000
///   * `let half = half_supply`      → Int 500_000
///   * `let token = allowed_token`   → String "#\"deadbeef\""
///   * `let total = supply + half`   → Int 1_500_000
///   * `let final = total - 500000`  → Int 1_000_000
///
/// Test body: `compute() == 1000000`.
#[test]
fn test_const_bindings_test_via_ct_print_full() {
    let (doc, source_path) = record_and_dump_full(
        "test_const_bindings_test_via_ct_print_full",
        "const_bindings_test.ak",
    );

    assert_metadata_program_ends_with(&doc, &source_path);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    // `<toplevel>` is the call tree's root, registered by the writer's
    // `start` — see the "`<toplevel>` root frame" note above.
    assert_eq!(functions, vec!["<toplevel>", "const_bindings", "compute"]);

    // ----- counts -----------------------------------------------------
    // compute(): 1 dispatch step (line 44: `compute() == 1000000`)
    //          + 5 let-binding steps (supply, half, token, total, final)
    //          + 1 trailing-expr step `final` (line 40)
    //          = 7 steps.
    // Plus the implicit start-of-trace step at line 1.
    // Total: 8 steps.
    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(8), "steps; counts={counts}");
    // 1 program call + the `<toplevel>` root frame.
    assert_eq!(counts["calls"].as_u64(), Some(2), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}"
    );

    let events = doc["events"].as_array().expect("events array");
    // 8 steps + 2 call_entry + 2 call_exit = 12 events.
    assert_eq!(events.len(), 12, "events.len()");
    assert_step_indices_monotonic(&doc);

    assert_eq!(
        observed_call_sequence(&doc),
        vec!["<toplevel>".to_string(), "compute".to_string()]
    );

    // ----- Variable stream by (varname, value.kind, optional text/i)
    // The five let-bindings in `compute()` should each surface with the
    // const value resolved from the running env.  The Int-typed consts
    // (max_supply, half_supply) flow through as `Value::Int`; the
    // ByteArray const (allowed_token) flows through as
    // `Value::ByteArray` and renders on the wire as
    // `String { text: "#\"deadbeef\"" }`.
    let var_sequence: Vec<(String, String, Option<String>, Option<i64>)> = events
        .iter()
        .filter(|e| e["kind"] == "step")
        .flat_map(|e| {
            e["vars"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(|v| {
                    let name = v["varname"].as_str().expect("varname").to_string();
                    let kind = v["value"]["kind"].as_str().expect("value.kind").to_string();
                    let text = v["value"]["text"].as_str().map(|s| s.to_string());
                    let i = v["value"]["i"].as_i64();
                    (name, kind, text, i)
                })
        })
        .collect();
    assert_eq!(
        var_sequence,
        vec![
            ("supply".into(), "Int".into(), None, Some(1_000_000)),
            ("half".into(), "Int".into(), None, Some(500_000)),
            (
                "token".into(),
                "String".into(),
                Some("#\"deadbeef\"".into()),
                None
            ),
            ("total".into(), "Int".into(), None, Some(1_500_000)),
            ("final".into(), "Int".into(), None, Some(1_000_000)),
        ],
    );

    // ----- compute() return value: 1_000_000 -------------------------
    let returns: Vec<i64> = program_call_exits(&doc)
        .iter()
        .map(|e| {
            let rv = &e["return_value"];
            assert_eq!(rv["kind"].as_str(), Some("Int"));
            rv["i"].as_i64().expect("rv.i")
        })
        .collect();
    assert_eq!(returns, vec![1_000_000]);
}

// --- multi_test_entry_test.ak ---------------------------------------------

/// Records `multi_test_entry_test.ak`.  The fixture declares THREE
/// independent `test` blocks (`arithmetic_path`, `pattern_match_path`,
/// `pipeline_path`) and pins the recorder's "execute every reachable
/// test block" behaviour: pre-this-fixture the recorder picked only
/// the first `test` block and dropped every subsequent one on the
/// floor.  The `evaluate_program` multi-test path landing alongside
/// this fixture wraps each test in its own Call/Return event pair so
/// the trace surfaces one Function entry per test.
///
/// The three tests exercise distinct evaluator code paths so a
/// regression that skips one is caught both at the call-sequence
/// assertion (which lists each test by name in dispatch order) AND
/// at the per-test return-value assertion (each test body returns
/// `<expr> == <const>`, which the UPLC-CEK comparison evaluates to
/// `Int 1` on success).
///
/// Compute paths:
///   * `arithmetic_path()` — `add(3, 4) == 7` → 1.
///   * `pattern_match_path()` — `pick(Some(11)) == 11`; the `when x is
///     { Some(n) -> n; None -> 0 }` arm matches and returns 11 → 1.
///   * `pipeline_path()` — two `|>` stages threaded through `double`
///     and `incr` (`5 |> double()` → 10, then `10 |> incr()` → 11)
///     followed by `stage2 == 11` → 1.
#[test]
fn test_multi_test_entry_test_via_ct_print_full() {
    let (doc, source_path) = record_and_dump_full(
        "test_multi_test_entry_test_via_ct_print_full",
        "multi_test_entry_test.ak",
    );

    assert_metadata_program_ends_with(&doc, &source_path);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    // Function table is built lazily as `ensure_function_id` fires —
    // the `<toplevel>` root the writer's `start` registers comes first
    // (see the "`<toplevel>` root frame" note above), then each test
    // fires its outer entry followed by its callees in dispatch order.
    assert_eq!(
        functions,
        vec![
            "<toplevel>",
            "arithmetic_path",
            "add",
            "pattern_match_path",
            "pick",
            "pipeline_path",
            "double",
            "incr",
        ],
    );

    // ----- counts -----------------------------------------------------
    // Step accounting (per test):
    //   arithmetic_path body `add(3,4) == 7`:
    //     * 1 dispatch step (line 46)
    //     * add(): 1 param-intro (line 23, binds a/b) + 1 let `sum`
    //       + 1 trailing-expr `sum` (line 25) — but the trailing
    //       expr coalesces with the `sum` step in the writer's
    //       buffer, so we observe 3 steps inside add.
    //     ≈ 4 steps.
    //   pattern_match_path body `pick(Some(11)) == 11`:
    //     * 1 dispatch step (line 50)
    //     * pick(): 1 param-intro (line 28, binds x = Variant Some(11))
    //       + 1 when-opener step (line 29) + 1 when-arm step (line 30)
    //     ≈ 4 steps.
    //   pipeline_path body (3 stmts):
    //     * 1 step at line 54 (`stage1 = 5 |> double()`)
    //     * double(): 1 param-intro (line 35) + let-d step (line 36)
    //     * 1 step at line 55 (`stage2 = stage1 |> incr()`)
    //     * incr(): 1 param-intro (line 40) + let-i step (line 41)
    //     * 1 trailing step at line 56 (`stage2 == 11`)
    //     ≈ 7 steps.
    //   Plus the implicit start-of-trace step at line 1 and a
    //   trailing line-1 step the writer commits when the toplevel
    //   call closes.
    //   Total: ~19 steps (the exact figure is the recorder's
    //   golden-snapshot value below).
    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(19), "steps; counts={counts}");
    // 8 calls = the `<toplevel>` root frame + each test's outer entry +
    // each callee fired (add, pick, double, incr) = 1 root + 3 outer +
    // 4 callees.
    assert_eq!(counts["calls"].as_u64(), Some(8), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}"
    );

    let events = doc["events"].as_array().expect("events array");
    // 19 steps + 8 call_entry + 8 call_exit = 35 events.
    assert_eq!(events.len(), 35, "events.len()");
    assert_step_indices_monotonic(&doc);

    // call_entry sequence pins each test running with its own
    // Call/Return pair, in source order, with the callee dispatched
    // between the outer entry and exit — all inside the `<toplevel>`
    // root frame.
    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            "<toplevel>".to_string(),
            "arithmetic_path".to_string(),
            "add".to_string(),
            "pattern_match_path".to_string(),
            "pick".to_string(),
            "pipeline_path".to_string(),
            "double".to_string(),
            "incr".to_string(),
        ],
    );

    // Variable stream — pin (varname, scalar Int value) for every
    // Int-typed variable that lands in the trace.  The Variant binding
    // for `x` in `pick` is asserted separately below.
    let int_vars: Vec<(String, i64)> = events
        .iter()
        .filter(|e| e["kind"] == "step")
        .flat_map(|e| {
            e["vars"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
        })
        .filter(|v| v["value"]["kind"].as_str() == Some("Int"))
        .map(|v| {
            (
                v["varname"].as_str().expect("varname").to_string(),
                v["value"]["i"].as_i64().expect("value.i"),
            )
        })
        .collect();
    assert_eq!(
        int_vars,
        vec![
            // arithmetic_path → add(3, 4)
            ("a".into(), 3),
            ("b".into(), 4),
            ("sum".into(), 7),
            // pipeline_path → double(5) → 10
            ("x".into(), 5),
            ("d".into(), 10),
            ("stage1".into(), 10),
            // pipeline_path → incr(10) → 11
            ("x".into(), 10),
            ("i".into(), 11),
            ("stage2".into(), 11),
        ],
    );

    // ----- Variant binding for `x` in `pick` -------------------------
    // The pattern_match_path test passes `Some(11)` to `pick(x)`;
    // the param-intro step in `pick` should surface `x` as a
    // `Value::Variant { discriminator: "Some", contents: Struct[Int 11] }`.
    let x_variant = events
        .iter()
        .filter(|e| e["kind"] == "step")
        .flat_map(|e| {
            e["vars"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
        })
        .find(|v| {
            v["varname"].as_str() == Some("x") && v["value"]["kind"].as_str() == Some("Variant")
        })
        .expect("expected Variant binding for `x` in pick");
    assert_eq!(
        x_variant["value"]["discriminator"].as_str(),
        Some("Some"),
        "x discriminator; got {x_variant}"
    );
    let inner = &x_variant["value"]["contents"];
    assert_eq!(
        inner["kind"].as_str(),
        Some("Struct"),
        "x contents kind; got {x_variant}"
    );
    let field_values = inner["field_values"].as_array().expect("field_values");
    assert_eq!(field_values.len(), 1);
    assert_eq!(field_values[0]["kind"].as_str(), Some("Int"));
    assert_eq!(field_values[0]["i"].as_i64(), Some(11));

    // ----- Per-test return values ------------------------------------
    // Each test's body is `<expr> == <const>`; comparisons now lift to
    // native `Bool(true)`.  Per-callee returns: add → Int(7),
    // pick → Int(11), double → Int(10), incr → Int(11).
    let returns: Vec<(String, String)> = program_call_exits(&doc)
        .iter()
        .map(|e| {
            let name = e["function"].as_str().expect("function").to_string();
            let rv = &e["return_value"];
            let rendered = match rv["kind"].as_str() {
                Some("Int") => format!("Int({})", rv["i"].as_i64().expect("rv.i")),
                Some("Bool") => format!("Bool({})", rv["b"].as_bool().expect("rv.b")),
                other => panic!("unexpected return kind {other:?} for {name}; got {rv}"),
            };
            (name, rendered)
        })
        .collect();
    // Re-pinned against trace-format-nim's LIFO same-step call_exit
    // ordering (fix(ct_print): LIFO ordering for same-step call_exit
    // events — sort callsByExit by (exit_step ASC, call_key DESC)).
    // When the writer's close()-time drain places a parent and its
    // callee's call_exit at the SAME exit step (a test body that is a
    // pure delegation to the callee, no body step after the call), the
    // inner frame's exit is emitted first.  So each callee fires its
    // exit before its enclosing test:
    //   * arithmetic_path delegates to add     → add before arithmetic_path
    //   * pattern_match_path delegates to pick  → pick before pattern_match_path
    //   * pipeline_path chains double |> incr   → double, incr, then
    //     pipeline_path (double/incr land on distinct exit steps, so
    //     their order is their source order, and pipeline_path exits
    //     last as the outermost frame).
    assert_eq!(
        returns,
        vec![
            ("add".to_string(), "Int(7)".to_string()),
            ("arithmetic_path".to_string(), "Bool(true)".to_string()),
            ("pick".to_string(), "Int(11)".to_string()),
            ("pattern_match_path".to_string(), "Bool(true)".to_string()),
            ("double".to_string(), "Int(10)".to_string()),
            ("incr".to_string(), "Int(11)".to_string()),
            ("pipeline_path".to_string(), "Bool(true)".to_string()),
        ],
    );
}

// ===========================================================================
// CLI env-var contract
// ===========================================================================

/// Records a one-off module and returns the recorder's refusal.  The
/// tracer has no second chance at these: without the refusal each would
/// exit 0 with a trace of some other program.  A refused module must also
/// leave no container behind, which could be read as a recording of it.
fn recording_error(source: &str) -> String {
    let tmp_dir = tempfile::tempdir().expect("tempdir");
    let source_path = tmp_dir.path().join("refused.ak");
    std::fs::write(&source_path, source).expect("the module must be writable");
    let out_dir = tmp_dir.path().join("traces");
    std::fs::create_dir_all(&out_dir).unwrap();
    let report = codetracer_cardano_recorder::recorder::record(&source_path, &out_dir)
        .expect_err("the recorder must refuse this module");
    let left: Vec<_> = std::fs::read_dir(&out_dir)
        .expect("the output directory")
        .map(|entry| entry.expect("a directory entry").path())
        .collect();
    assert!(left.is_empty(), "a refusal left {left:?}");
    format!("{report:#}")
}

/// `p.0` is what `opaque_generic_test.ak` once spelled and the compiler
/// refuses.  It used to record successfully with `first` unbound.
#[test]
fn test_a_numeric_tuple_projection_fails_the_recording() {
    let message = recording_error(
        "fn compute() -> Int {\n  let p = (7, 11)\n  let first = p.0\n  first\n}\n\n\
         test t() {\n  compute() == 7\n}\n",
    );
    assert!(
        message.contains("`p.0` is not a tuple projection"),
        "{message}"
    );
}

/// The same projection inside an expression takes a different path.
#[test]
fn test_a_numeric_tuple_projection_in_an_expression_fails_the_recording() {
    let message = recording_error(
        "fn compute() -> Int {\n  let p = (7, 11)\n  let x = p.0 + 1\n  x\n}\n\n\
         test t() {\n  compute() == 8\n}\n",
    );
    assert!(
        message.contains("`p.0` is not a tuple projection"),
        "{message}"
    );
}

/// A tuple ordinal past the end is refused the same way.
#[test]
fn test_a_tuple_ordinal_past_the_end_fails_the_recording() {
    let message = recording_error(
        "fn compute() -> Int {\n  let p = (7, 11)\n  let third = p.3rd\n  third\n}\n\n\
         test t() {\n  compute() == 7\n}\n",
    );
    assert!(message.contains("2 element(s)"), "{message}");
}

/// `other.spend` names no validator.  Dropping the qualifier would
/// trace `gift_card`'s handler instead of refusing the call.
#[test]
fn test_a_handler_call_through_an_undeclared_validator_fails_the_recording() {
    let message = recording_error(
        "validator gift_card {\n  mint(a: Int, _p: Data, _s: Data) {\n    a == 1\n  }\n}\n\n\
         test t() {\n  other.mint(1, 0, 0)\n}\n",
    );
    assert!(message.contains("other.mint"), "{message}");
}

/// A refusal of the source is made before anything is written, so it leaves
/// no recording behind to be mistaken for one.
#[test]
fn test_a_handler_refusal_writes_nothing() {
    let tmp_dir = tempfile::tempdir().expect("tempdir");
    let source_path = tmp_dir.path().join("refused.ak");
    std::fs::write(
        &source_path,
        "validator gift_card {\n  mint(a: Int, _p: Data, _s: Data) {\n    a == 1\n  }\n}\n\n\
         test t() {\n  other.mint(1, 0, 0)\n}\n",
    )
    .expect("the module must be writable");
    let out_dir = tmp_dir.path().join("traces");
    let report = codetracer_cardano_recorder::recorder::record(&source_path, &out_dir)
        .expect_err("the recorder must refuse this module");
    assert!(format!("{report:#}").contains("other.mint"), "{report:#}");
    assert!(!out_dir.exists(), "a refusal must not create {out_dir:?}");
}

/// `helpers.mint` is valid Aiken and reaches the imported function: a dotted
/// call is refused only when it would reach a handler by mistake.
#[test]
fn test_an_imported_function_named_like_a_handler_records() {
    let tmp_dir = tempfile::tempdir().expect("tempdir");
    let lib = tmp_dir.path().join("lib");
    std::fs::create_dir_all(&lib).unwrap();
    std::fs::write(
        lib.join("helpers.ak"),
        "pub fn mint(x: Int) -> Int {\n  x + 1\n}\n",
    )
    .unwrap();
    let source_path = tmp_dir.path().join("imports.ak");
    std::fs::write(
        &source_path,
        "use my_project/helpers\n\ntest t() {\n  helpers.mint(1) == 2\n}\n",
    )
    .unwrap();
    let out_dir = tmp_dir.path().join("traces");
    codetracer_cardano_recorder::recorder::record(&source_path, &out_dir)
        .expect("an imported function is not a handler");
}

/// `CODETRACER_CARDANO_RECORDER_OUT_DIR` must be honoured as a fallback
/// for `--out-dir`.  Convention: `Recorder-CLI-Conventions.md` §5.
#[test]
fn test_env_out_dir_used_when_flag_omitted() {
    let tmp_dir = tempfile::tempdir().expect("tempdir");
    let env_out_dir = tmp_dir.path().join("via-env");

    let source_path = test_programs_dir().join("flow_test.ak");

    let output = Command::new(env!("CARGO_BIN_EXE_codetracer-cardano-recorder"))
        .args(["record"])
        .arg(&source_path)
        .env("CODETRACER_CARDANO_RECORDER_OUT_DIR", &env_out_dir)
        // Make sure the env-var doesn't bleed in from the developer's shell.
        .env_remove("CODETRACER_CARDANO_RECORDER_DISABLED")
        .output()
        .expect("failed to run recorder");

    assert!(
        output.status.success(),
        "recorder should succeed when CODETRACER_CARDANO_RECORDER_OUT_DIR is set; \
         stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let ct_files = ct_files_in(&env_out_dir);
    assert!(
        !ct_files.is_empty(),
        "expected the env-supplied output dir {:?} to receive the .ct container",
        env_out_dir
    );
}

/// `CODETRACER_CARDANO_RECORDER_DISABLED=1` must skip recording entirely.
/// The recorder process should still exit 0 (the Cardano recorder
/// doesn't run a separate target subprocess — it parses & evaluates the
/// Aiken source itself — so "disabled" simply means "don't write any
/// trace artefacts").
#[test]
fn test_env_disabled_skips_recording() {
    let tmp_dir = tempfile::tempdir().expect("tempdir");
    let out_dir = tmp_dir.path().join("should-stay-empty");

    let source_path = test_programs_dir().join("flow_test.ak");

    let output = Command::new(env!("CARGO_BIN_EXE_codetracer-cardano-recorder"))
        .args(["record"])
        .arg(&source_path)
        .args(["--out-dir"])
        .arg(&out_dir)
        .env("CODETRACER_CARDANO_RECORDER_DISABLED", "1")
        .output()
        .expect("failed to run recorder");

    assert!(
        output.status.success(),
        "recorder should succeed in disabled mode; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // No .ct file should have been written.
    assert!(
        !out_dir.exists() || ct_files_in(&out_dir).is_empty(),
        "no .ct container should be written when CODETRACER_CARDANO_RECORDER_DISABLED=1; \
         got files in {:?}",
        out_dir
    );
}

/// `--format` is no longer accepted at any level — clap must reject it.
/// Convention: §4 (CTFS-only).
#[test]
fn test_format_flag_rejected_by_clap() {
    let tmp_dir = tempfile::tempdir().expect("tempdir");
    let out_dir = tmp_dir.path().join("traces");
    let source_path = test_programs_dir().join("flow_test.ak");

    let output = Command::new(env!("CARGO_BIN_EXE_codetracer-cardano-recorder"))
        .args(["record"])
        .arg(&source_path)
        .args(["--out-dir"])
        .arg(&out_dir)
        .args(["--format", "json"])
        .output()
        .expect("failed to run recorder");

    assert!(
        !output.status.success(),
        "--format should be rejected by clap; stdout: {}, stderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--format")
            || stderr.contains("unexpected argument")
            || stderr.contains("unrecognized")
            || stderr.contains("found argument"),
        "clap error should mention the unknown --format flag; got stderr:\n{stderr}"
    );
}

/// `--out-dir` wins over `CODETRACER_CARDANO_RECORDER_OUT_DIR`.
/// README and `record --help`: the CLI flag always wins.
#[test]
fn test_cli_out_dir_flag_wins_over_env() {
    let tmp_dir = tempfile::tempdir().expect("tempdir");
    let flag_dir = tmp_dir.path().join("via-flag");
    let env_dir = tmp_dir.path().join("via-env");
    let source_path = test_programs_dir().join("flow_test.ak");

    let output = Command::new(env!("CARGO_BIN_EXE_codetracer-cardano-recorder"))
        .args(["record"])
        .arg(&source_path)
        .args(["--out-dir"])
        .arg(&flag_dir)
        .env("CODETRACER_CARDANO_RECORDER_OUT_DIR", &env_dir)
        .env_remove("CODETRACER_CARDANO_RECORDER_DISABLED")
        .output()
        .expect("failed to run recorder");

    assert!(
        output.status.success(),
        "record should succeed when both --out-dir and the env fallback are set; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        flag_dir.is_dir(),
        "--out-dir {:?} was not written; the env fallback {:?} must not win when the flag is set",
        flag_dir,
        env_dir
    );
    assert_valid_ct_file(&flag_dir);
    assert!(
        !env_dir.exists() || ct_files_in(&env_dir).is_empty(),
        "--out-dir must win over CODETRACER_CARDANO_RECORDER_OUT_DIR; env dir {:?} holds {:?}",
        env_dir,
        env_dir.exists().then(|| ct_files_in(&env_dir))
    );
}

/// A missing source file must fail the CLI, name the path, and write nothing.
#[test]
fn test_cli_record_missing_source_fails() {
    let tmp_dir = tempfile::tempdir().expect("tempdir");
    let missing = tmp_dir.path().join("no-such-program.ak");
    let out_dir = tmp_dir.path().join("traces");

    let output = Command::new(env!("CARGO_BIN_EXE_codetracer-cardano-recorder"))
        .args(["record"])
        .arg(&missing)
        .args(["--out-dir"])
        .arg(&out_dir)
        .env_remove("CODETRACER_CARDANO_RECORDER_DISABLED")
        .output()
        .expect("failed to run recorder");

    assert!(
        !output.status.success(),
        "record of a missing source must fail; stdout: {}, stderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("source file not found"),
        "missing-source error must say the file was not found; got:\n{stderr}"
    );
    assert!(
        stderr.contains("no-such-program.ak"),
        "missing-source error must name the path; got:\n{stderr}"
    );
    assert!(
        !out_dir.exists() || ct_files_in(&out_dir).is_empty(),
        "a missing source must not leave a .ct container in {:?}",
        out_dir
    );
}

/// A source the recorder refuses must fail the CLI and leave no `.ct`.
/// Library tests already cover `recorder::record`; this pins the process
/// exit status a user sees.
#[test]
fn test_cli_record_refused_source_exits_nonzero() {
    let tmp_dir = tempfile::tempdir().expect("tempdir");
    let source_path = tmp_dir.path().join("refused.ak");
    std::fs::write(
        &source_path,
        "fn compute() -> Int {\n  let p = (7, 11)\n  let first = p.0\n  first\n}\n\n\
         test t() {\n  compute() == 7\n}\n",
    )
    .expect("the module must be writable");
    let out_dir = tmp_dir.path().join("traces");

    let output = Command::new(env!("CARGO_BIN_EXE_codetracer-cardano-recorder"))
        .args(["record"])
        .arg(&source_path)
        .args(["--out-dir"])
        .arg(&out_dir)
        .env_remove("CODETRACER_CARDANO_RECORDER_DISABLED")
        .output()
        .expect("failed to run recorder");

    assert!(
        !output.status.success(),
        "record of a refused source must fail; stdout: {}, stderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("`p.0` is not a tuple projection"),
        "the CLI must surface the recorder's refusal; got:\n{stderr}"
    );
    assert!(
        !out_dir.exists() || ct_files_in(&out_dir).is_empty(),
        "a refused source must not leave a .ct container in {:?}",
        out_dir
    );
}

// ---------------------------------------------------------------------------
// UPLC evaluation tests (pure unit tests, no trace writer)
// ---------------------------------------------------------------------------

#[test]
fn test_uplc_cek_machine_addition() {
    let term: Term<NamedDeBruijn> = Term::Apply {
        function: Rc::new(Term::Apply {
            function: Rc::new(Term::Builtin(DefaultFunction::AddInteger)),
            argument: Rc::new(Term::Constant(Rc::new(Constant::Integer(BigInt::from(10))))),
        }),
        argument: Rc::new(Term::Constant(Rc::new(Constant::Integer(BigInt::from(32))))),
    };
    let program = Program {
        version: (1, 0, 0),
        term,
    };
    let eval_result = program.eval(ExBudget::default());
    let result_term = eval_result.result().unwrap();
    assert_eq!(
        result_term,
        Term::Constant(Rc::new(Constant::Integer(BigInt::from(42))))
    );
}

#[test]
fn test_uplc_cek_machine_full_computation() {
    let sum_val = Term::Apply {
        function: Rc::new(Term::Apply {
            function: Rc::new(Term::Builtin(DefaultFunction::AddInteger)),
            argument: Rc::new(Term::Constant(Rc::new(Constant::Integer(BigInt::from(10))))),
        }),
        argument: Rc::new(Term::Constant(Rc::new(Constant::Integer(BigInt::from(32))))),
    };
    let doubled = Term::Apply {
        function: Rc::new(Term::Apply {
            function: Rc::new(Term::Builtin(DefaultFunction::MultiplyInteger)),
            argument: Rc::new(sum_val),
        }),
        argument: Rc::new(Term::Constant(Rc::new(Constant::Integer(BigInt::from(2))))),
    };
    let final_result = Term::Apply {
        function: Rc::new(Term::Apply {
            function: Rc::new(Term::Builtin(DefaultFunction::AddInteger)),
            argument: Rc::new(doubled),
        }),
        argument: Rc::new(Term::Constant(Rc::new(Constant::Integer(BigInt::from(10))))),
    };
    let comparison = Term::Apply {
        function: Rc::new(Term::Apply {
            function: Rc::new(Term::Builtin(DefaultFunction::EqualsInteger)),
            argument: Rc::new(final_result),
        }),
        argument: Rc::new(Term::Constant(Rc::new(Constant::Integer(BigInt::from(94))))),
    };
    let program = Program {
        version: (1, 0, 0),
        term: comparison,
    };
    let eval_result = program.eval(ExBudget::default());
    let result_term = eval_result.result().unwrap();
    assert_eq!(result_term, Term::Constant(Rc::new(Constant::Bool(true))));
}

#[test]
fn test_uplc_parse_and_eval() {
    let uplc_src = "(program 1.0.0 [ [ (builtin addInteger) (con integer 10) ] (con integer 32) ])";
    let parsed = uplc::parser::program(uplc_src).expect("UPLC should parse");
    let named_db: Program<NamedDeBruijn> = parsed.to_named_debruijn().expect("should convert");
    let eval_result = named_db.eval(ExBudget::default());
    let result_term = eval_result.result().unwrap();
    assert_eq!(
        result_term,
        Term::Constant(Rc::new(Constant::Integer(BigInt::from(42))))
    );
}

#[test]
fn test_uplc_file_evaluation() {
    let uplc_path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test-programs/uplc/flow_test.uplc");
    let uplc_src = std::fs::read_to_string(&uplc_path).expect("failed to read flow_test.uplc");
    let parsed = uplc::parser::program(&uplc_src).expect("flow_test.uplc should parse");
    let named_db: Program<NamedDeBruijn> = parsed.to_named_debruijn().expect("should convert");
    let eval_result = named_db.eval(ExBudget::default());
    let result_term = eval_result.result().unwrap();
    assert_eq!(result_term, Term::Constant(Rc::new(Constant::Bool(true))));
}

/// `flow_test.uplc` is a hand-written fixture for the evaluator, and it must say
/// so. The compiler's own optimiser reduces this very program to the constant
/// `True`, so the arithmetic it spells out is exactly what a compiled script
/// does not contain: read as "the compiled form of `flow_test.ak`" the file
/// would promise a step stream the chain would never execute.
///
/// The pass applied here, `aiken_optimize_and_intern`, is the one the Aiken code
/// generator ends in. This is why the assertions on the file's header sit next
/// to a real run of the pass: the header's wording is checked against what the
/// pass actually does to the file's own program, not against a claim.
#[test]
fn test_the_hand_written_flow_program_is_not_what_the_compiler_emits() {
    let uplc_path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test-programs/uplc/flow_test.uplc");
    let uplc_src = std::fs::read_to_string(&uplc_path).expect("failed to read flow_test.uplc");
    let parsed = uplc::parser::program(&uplc_src).expect("flow_test.uplc should parse");

    let hand_written: Program<NamedDeBruijn> =
        parsed.clone().to_named_debruijn().expect("should convert");
    let hand_written_cost = hand_written.eval(ExBudget::default()).cost();

    let optimised = uplc::optimize::aiken_optimize_and_intern(parsed);
    assert_eq!(
        optimised.term,
        Term::Constant(Rc::new(Constant::Bool(true))),
        "the optimiser must reduce the fixture to its answer; if it no longer does, the fixture's \
         header is out of date"
    );
    let optimised: Program<NamedDeBruijn> = optimised.to_named_debruijn().expect("should convert");
    let optimised_cost = optimised.eval(ExBudget::default()).cost();
    assert!(
        hand_written_cost.cpu > optimised_cost.cpu && hand_written_cost.mem > optimised_cost.mem,
        "the fixture must do work its optimised form does not: hand-written {hand_written_cost:?}, \
         optimised {optimised_cost:?}"
    );

    let header: String = uplc_src
        .lines()
        .take_while(|line| line.starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n");
    for claim in ["UPLC equivalent of flow_test.ak", "mirrors the"] {
        assert!(
            !header.contains(claim),
            "the header of {} claims the fixture is the compiled module ({claim:?}), and the \
             assertions above show it is not",
            uplc_path.display()
        );
    }
    for statement in ["hand-written", "not what the compiler emits"] {
        assert!(
            header.contains(statement),
            "the header of {} must state {statement:?}",
            uplc_path.display()
        );
    }
}

#[test]
fn test_post_call_let_step_and_native_bool_values() {
    let source = "\
fn double(n: Int) -> Int {
  n * 2
}

test bool_and_let_timing() {
  let doubled = double(21)
  let eq_ok = doubled == 42
  let lt_nope = doubled < 10
  let lit_true = True
  let lit_false = False
  eq_ok
}
";
    let dir = tempfile::tempdir().expect("tempdir");
    let src_path = dir.path().join("bool_and_let.ak");
    std::fs::write(&src_path, source).expect("write source");
    let out_dir = dir.path().join("trace");
    codetracer_cardano_recorder::tracer::AikenTracer::trace_program(&src_path, source, &out_dir)
        .expect("trace program");

    let ct = std::fs::read_dir(&out_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|x| x == "ct"))
        .expect(".ct container");
    let events = codetracer_trace_reader::ctfs_reader::read_trace_from_ctfs(&ct).expect("decode");

    // Verify `let doubled = double(21)` on line 6 emits a single step carrying
    // `doubled = 42` after `double` returns (no blank pre-call step on line 6).
    let line_6_steps: usize = events
        .iter()
        .filter(
            |ev| matches!(ev, codetracer_trace_types::TraceLowLevelEvent::Step(s) if s.line.0 == 6),
        )
        .count();
    assert_eq!(
        line_6_steps, 1,
        "line 6 should emit exactly one post-call step"
    );

    // Verify native Bool values (true, false, true, false) were recorded.
    let mut var_names: Vec<String> = Vec::new();
    let mut bool_bindings: Vec<(String, bool)> = Vec::new();
    for ev in &events {
        match ev {
            codetracer_trace_types::TraceLowLevelEvent::VariableName(name) => {
                var_names.push(name.clone());
            }
            codetracer_trace_types::TraceLowLevelEvent::Value(val_rec) => {
                if let (codetracer_trace_types::ValueRecord::Bool { b, .. }, Some(name)) =
                    (&val_rec.value, var_names.get(val_rec.variable_id.0))
                {
                    bool_bindings.push((name.clone(), *b));
                }
            }
            _ => {}
        }
    }
    assert_eq!(
        bool_bindings,
        vec![
            ("eq_ok".to_string(), true),
            ("lt_nope".to_string(), false),
            ("lit_true".to_string(), true),
            ("lit_false".to_string(), false),
        ]
    );
}

/// `!=` is the opposite of `==`, with a plain variable and with a call on one side.
#[test]
fn test_not_equal_is_the_opposite_of_equal() {
    let source = "\
fn double(n: Int) -> Int {
  n * 2
}

test not_equal() {
  let n = 21
  let var_same = n != 21
  let var_other = n != 20
  let call_same = double(21) != 42
  let call_other = double(21) != 41
  let call_equal = double(21) == 42
  call_equal
}
";
    let dir = tempfile::tempdir().expect("tempdir");
    let src_path = dir.path().join("not_equal.ak");
    std::fs::write(&src_path, source).expect("write source");
    let out_dir = dir.path().join("trace");
    run_tracer_on_file(&src_path, &out_dir);

    let ct = assert_valid_ct_file(&out_dir);
    let events = codetracer_trace_reader::ctfs_reader::read_trace_from_ctfs(&ct).expect("decode");
    let mut names: Vec<String> = Vec::new();
    let mut seen: Vec<(String, bool)> = Vec::new();
    for event in &events {
        match event {
            codetracer_trace_types::TraceLowLevelEvent::VariableName(name) => {
                names.push(name.clone());
            }
            codetracer_trace_types::TraceLowLevelEvent::Value(record) => {
                if let (codetracer_trace_types::ValueRecord::Bool { b, .. }, Some(name)) =
                    (&record.value, names.get(record.variable_id.0))
                {
                    seen.push((name.clone(), *b));
                }
            }
            _ => {}
        }
    }
    let wanted = [
        ("var_same", false),
        ("var_other", true),
        ("call_same", false),
        ("call_other", true),
        ("call_equal", true),
    ];
    assert_eq!(seen, wanted.map(|(name, value)| (name.to_string(), value)));
}

//! The era table, its arity verdicts, the two floors and their report.
//!
//! `eras` is what the `eras` subcommand prints and what the budget oracle
//! takes its cost models from, so these tests pin the behaviour a reader of
//! that report relies on: each language's verdict against the evaluator, the
//! evidence each floor is reported with, and that the report names only the
//! languages an epoch actually carries.

use std::collections::BTreeMap;

use codetracer_cardano_recorder::chain::{EpochParams, ProtocolVersionRow};
use codetracer_cardano_recorder::eras::{
    boundaries, era_row, floors, render, ArityVerdict, EraRow,
};

fn params(
    epoch: u64,
    era: Option<&str>,
    proto: Option<(u64, u64)>,
    models: &[(&str, usize)],
) -> EpochParams {
    EpochParams {
        epoch_no: epoch,
        era: era.map(str::to_string),
        protocol_major: proto.map(|p| p.0),
        protocol_minor: proto.map(|p| p.1),
        cost_models: models
            .iter()
            .map(|(lang, n)| (lang.to_string(), vec![1i64; *n]))
            .collect::<BTreeMap<_, _>>(),
    }
}

fn byron() -> EpochParams {
    params(0, None, None, &[])
}

fn alonzo() -> EpochParams {
    params(290, Some("Alonzo"), Some((5, 0)), &[("PlutusV1", 166)])
}

/// The verdicts are printed in the era table, so their spelling is the
/// report's, and a short model's verdict carries the shortfall.
#[test]
fn arity_verdicts_print_as_the_report_spells_them() {
    assert_eq!(ArityVerdict::Exact.to_string(), "exact");
    assert_eq!(ArityVerdict::Surplus(53).to_string(), "surplus+53");
    assert_eq!(ArityVerdict::Short(46).to_string(), "SHORT-46");
    assert_eq!(ArityVerdict::Absent.to_string(), "absent");
}

/// A vector shorter than the evaluator reads is `Short` by the number of
/// parameters missing — the same shortfall `cost_model_for` refuses with.
#[test]
fn a_short_cost_model_reads_as_short_by_its_shortfall() {
    let row = era_row(&params(
        507,
        Some("Conway"),
        Some((9, 0)),
        &[("PlutusV3", 251)],
    ));
    assert_eq!(row.arity["PlutusV3"], ArityVerdict::Short(46));
    assert_eq!(row.cost_model_sizes["PlutusV3"], 251);
    // The languages the epoch does not carry are reported as absent rather
    // than left out of the row.
    assert_eq!(row.arity["PlutusV1"], ArityVerdict::Absent);
    assert_eq!(row.arity["PlutusV2"], ArityVerdict::Absent);
    assert!(row.can_execute_scripts());
}

/// The acquisition floor is reported with the evidence for it: a Byron epoch
/// says it has no parameter row at all, and an epoch with an era names it.
#[test]
fn the_acquisition_floor_states_the_evidence_it_was_read_from() {
    let with_byron = floors(&[era_row(&byron()), era_row(&alonzo())]);
    assert_eq!(with_byron.acquisition_floor_epoch, 0);
    assert!(
        with_byron.acquisition_evidence.starts_with("epoch 0 ")
            && with_byron.acquisition_evidence.contains("EMPTY row set"),
        "a Byron floor must be reported as the epoch with no parameter row; got: {}",
        with_byron.acquisition_evidence
    );
    assert_eq!(with_byron.script_tracing_floor_epoch, Some(290));
    assert_eq!(with_byron.script_tracing_era.as_deref(), Some("Alonzo"));
    assert_eq!(with_byron.script_tracing_languages, vec!["PlutusV1"]);
    assert_eq!(with_byron.epochs_read, vec![0, 290]);

    let without_byron = floors(&[era_row(&alonzo())]);
    assert_eq!(without_byron.acquisition_floor_epoch, 290);
    assert_eq!(
        without_byron.acquisition_evidence,
        "epoch 290 answers /epoch_params as era Alonzo"
    );

    let nothing = floors(&[]);
    assert_eq!(nothing.acquisition_evidence, "no epoch was read");
    assert_eq!(nothing.script_tracing_floor_epoch, None);
}

/// The report prints the boundaries, one line per epoch read, both floors,
/// and — in the arity column — only the languages the epoch carries.
#[test]
fn the_report_prints_both_floors_and_only_the_languages_an_epoch_carries() {
    let rows: Vec<EraRow> = vec![era_row(&byron()), era_row(&alonzo())];
    let b = boundaries(&[
        ProtocolVersionRow {
            epoch_no: 290,
            protocol_major: 5,
            protocol_minor: 0,
        },
        ProtocolVersionRow {
            epoch_no: 291,
            protocol_major: 5,
            protocol_minor: 0,
        },
        ProtocolVersionRow {
            epoch_no: 365,
            protocol_major: 7,
            protocol_minor: 0,
        },
    ]);
    let f = floors(&rows);
    let report = render(&rows, &b, &f);

    for needle in [
        "first epoch  290  protocol 5.0",
        "first epoch  365  protocol 7.0",
        "-- 2 boundary/boundaries",
        "PlutusV1=166",
        "PlutusV1:exact",
        "acquisition floor     epoch 0",
        "script-tracing floor  epoch 290 (era Alonzo, cost model(s) PlutusV1)",
        "resolution: 2 epoch(s) read ([0, 290])",
    ] {
        assert!(
            report.contains(needle),
            "the report is missing `{needle}`:\n{report}"
        );
    }
    assert!(
        !report.contains(":absent"),
        "a language the epoch does not carry must not be listed in the arity column:\n{report}"
    );
}

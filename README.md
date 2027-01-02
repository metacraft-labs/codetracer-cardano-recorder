## codetracer-cardano-recorder

A recorder for Cardano/Aiken smart contracts that produces [CodeTracer](https://github.com/metacraft-labs/CodeTracer) traces.

> **Note:** This project is in early development. APIs and trace formats may change.
> We welcome contributions and discussion!

### Overview

`codetracer-cardano-recorder` reads an Aiken source file, simulates it
statement by statement, and writes the steps as a trace in the canonical
CodeTracer CTFS multi-stream format. The trace shows what the source says, not
what the chain executes: `record` does not call the Aiken compiler and does not
run compiled UPLC (Untyped Plutus Lambda Calculus). It can also re-run the scripts of an on-chain
Cardano mainnet transaction and check them against the transaction; that
check does not write a trace yet.

### Building

```bash
cargo build
```

Or enter the Nix dev shell first:

```bash
nix develop
cargo build
```

### Usage

#### Record an Aiken program

```bash
codetracer-cardano-recorder record <file.ak> --out-dir <dir>
```

Parses the `.ak` source file, simulates it from `main` or, without a `main`,
from its `test` blocks, and writes a CTFS trace bundle to `--out-dir`. A file
with neither, such as one that holds only a validator, ends with an error.
Integer arithmetic and integer comparisons are evaluated by the UPLC CEK
machine; everything else is evaluated by the recorder itself. Some results are
not real:

- `blake2b_256`, `blake2b_224`, `sha2_256` and `sha3_256` return only zero bytes.
- `verify_ed25519_signature` always returns true.
- `a != b` on integers gives the result of `a == b`, so the opposite of the right one.

Do not use such a trace to decide whether a validator accepts a transaction.

The recorder always writes traces in the canonical CodeTracer CTFS
multi-stream format (a single `.ct` container plus
`trace_metadata.json` / `trace_paths.json` sidecars). There is no
`--format` flag — see "Converting traces" below for human-readable
output.

#### Check an on-chain Cardano transaction

```bash
codetracer-cardano-recorder replay --tx-hash <tx-hash> [--live]
```

Runs each Plutus script of the transaction through the UPLC CEK machine with
its datum, redeemer and script context, and compares the cost with what the
transaction declares. The result is printed; no trace is written. By default
only the transactions captured in this repository are available; `--live` reads
others from the public Koios service, without a key.

`--via-blockfrost` uses the Blockfrost API instead, with `--blockfrost-key` or
`BLOCKFROST_API_KEY`. It prints a summary of the scripts and runs nothing.

#### Converting traces to JSON / text

The recorder is CTFS-only. To convert a recorded `.ct` bundle to a
human-readable form, use `ct print` from
[`codetracer-trace-format-nim`](https://github.com/metacraft-labs/codetracer-trace-format-nim):

```bash
ct-print --json <recording-dir>/<program>.ct
```

`ct-print` accepts `--json`, `--json-events`, `--summary`, and
`--follow` modes; see its `--help` for details. This conversion path
is the canonical way to produce textual oracles for golden-snapshot
tests, debugging, and interop with non-CodeTracer tools.

### Architecture

The recorder is structured around the following modules in `src/`:

| Module           | Purpose                                                   |
| ---------------- | --------------------------------------------------------- |
| `main.rs`        | CLI entry point (clap)                                    |
| `recorder.rs`    | Top-level recording orchestration                         |
| `tracer.rs`      | Simulation of the Aiken source and its step-level trace   |
| `source_map.rs`  | Byte offset to line number in a source file; not used yet |
| `blockfrost.rs`  | Blockfrost API client for fetching on-chain transactions  |
| `transaction.rs` | Transaction reconstruction and script argument extraction |
| `lib.rs`         | Public library API                                        |

### Testing

```bash
just build-ct-print
cargo test
```

The tests read their recordings back with `ct-print`, built from the sibling
`../codetracer-trace-format-nim` checkout, and fail when it is missing.
`just test` builds it first and runs the whole suite.

Test programs live in:

- `test-programs/aiken/` -- Aiken smart contract examples. Every module must be
  accepted by the real Aiken compiler, and its tests must pass when the compiler
  runs them. `tests/test_corpus_is_valid_aiken.rs` checks this, using the
  `aiken-lang/stdlib` checkout at `../stdlib` for the modules that import it.
- `test-programs/uplc/` -- Raw UPLC programs

### Environment variables

The recorder respects the standard CodeTracer recorder env-var contract
defined in `Recorder-CLI-Conventions.md` §5:

| Variable                                | CLI equivalent     | Description                                                                                       |
| --------------------------------------- | ------------------ | ------------------------------------------------------------------------------------------------- |
| `CODETRACER_CARDANO_RECORDER_OUT_DIR`   | `--out-dir`        | Fallback output directory when `--out-dir` is omitted. The CLI flag always wins.                  |
| `CODETRACER_CARDANO_RECORDER_DISABLED`  | —                  | Set to `1` or `true` to run the recorder in pass-through mode (no trace artefacts written).       |
| `CODETRACER_CARDANO_RECORDER_LOG_LEVEL` | —                  | Recorder log verbosity (advisory; the Cardano recorder currently logs to stderr unconditionally). |
| `BLOCKFROST_API_KEY`                    | `--blockfrost-key` | Blockfrost API key, needed only for `replay --via-blockfrost`.                                    |

### Contributing

We'd be very happy if the community finds this useful, and if anyone wants to:

- Use and test the Cardano/Aiken support or CodeTracer.
- Provide feedback and discuss alternative implementation ideas: in the issue tracker, or in our [discord](https://discord.gg/qSDCAFMP).
- Contribute code to enhance the Cardano support of CodeTracer.
- Provide [sponsorship](https://opencollective.com/codetracer), so we can hire dedicated full-time maintainers for this project.

### Legal info

LICENSE: MIT

Copyright (c) 2025 Metacraft Labs Ltd

#!/usr/bin/env bash
# Regression check for `tests/verify-cli-convention-no-silent-skip.sh`: the
# CLI-convention verifier must run the recorder that `cargo build` actually
# produced, wherever Cargo's target directory is, and must not reach for a
# hard-coded `<checkout>/target/debug/` path.
#
# Cargo places its output in whatever target directory its configuration
# selects — `CARGO_TARGET_DIR`, `build.target-dir` in a `.cargo/config.toml`,
# or `--target-dir` (https://doc.rust-lang.org/cargo/reference/build-cache.html).
# CI runners commonly export `CARGO_TARGET_DIR` outside the checkout. A
# verifier that hard-codes `target/debug/` then either stops with "recorder
# binary not found", or, in a checkout that still holds an older default
# build, verifies that stale binary instead of the code just compiled.
#
# What this script asserts, running the verifier with `CARGO_TARGET_DIR`
# pointed outside the checkout:
#
#   * the verifier exits 0;
#   * the recorder binary was built in that target directory, i.e. the
#     verifier's build went where Cargo was told to put it;
#   * when the checkout had no `target/` directory beforehand, it still has
#     none afterwards — nothing was built into, or read from, the default
#     location.
#
# The target directory is the caller's `CARGO_TARGET_DIR` when it is set and
# lies outside `<checkout>/target` (so a CI runner that already exports one
# pays no second build); otherwise a fresh scratch directory, removed on exit.
#
# When the checkout already has a `target/` directory the third assertion
# cannot be measured — a stale binary there is indistinguishable from a fresh
# one by its mere presence — and the script says `NOT MEASURED` for it
# instead of passing it silently.
#
# Exit codes:
#   0  all measured assertions held
#   1  an assertion failed (the reason is printed to stderr)

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
VERIFIER="${SCRIPT_DIR}/verify-cli-convention-no-silent-skip.sh"
DEFAULT_TARGET="${REPO_ROOT}/target"

SCRATCH=""
cleanup() {
  if [[ -n "${SCRATCH}" ]]; then
    rm -rf -- "${SCRATCH}"
  fi
}
trap cleanup EXIT

TARGET_DIR=""
if [[ -n "${CARGO_TARGET_DIR:-}" ]]; then
  mkdir -p -- "${CARGO_TARGET_DIR}"
  CANDIDATE="$(cd "${CARGO_TARGET_DIR}" && pwd -P)"
  DEFAULT_RESOLVED="${DEFAULT_TARGET}"
  if [[ -d "${DEFAULT_TARGET}" ]]; then
    DEFAULT_RESOLVED="$(cd "${DEFAULT_TARGET}" && pwd -P)"
  fi
  case "${CANDIDATE}/" in
    "${DEFAULT_RESOLVED}/"*) ;;
    *) TARGET_DIR="${CANDIDATE}" ;;
  esac
fi
if [[ -z "${TARGET_DIR}" ]]; then
  SCRATCH="$(mktemp -d "${TMPDIR:-/tmp}/cardano-cli-target-dir.XXXXXX")"
  TARGET_DIR="${SCRATCH}"
fi
echo "target directory under test: ${TARGET_DIR}"

HAD_DEFAULT_TARGET=0
if [[ -e "${DEFAULT_TARGET}" ]]; then
  HAD_DEFAULT_TARGET=1
fi

LOG="$(mktemp "${TMPDIR:-/tmp}/cardano-cli-target-dir-log.XXXXXX")"
STATUS=0
CARGO_TARGET_DIR="${TARGET_DIR}" bash "${VERIFIER}" > "${LOG}" 2>&1 || STATUS=$?
if [[ "${STATUS}" -ne 0 ]]; then
  echo "FAIL: the CLI-convention verifier exited ${STATUS} with CARGO_TARGET_DIR=${TARGET_DIR};" \
       "it must run the binary Cargo built there, not one under ${DEFAULT_TARGET}/debug" >&2
  echo "----- verifier output -----" >&2
  cat "${LOG}" >&2
  echo "---------------------------" >&2
  rm -f -- "${LOG}"
  exit 1
fi
rm -f -- "${LOG}"
echo "ok: verifier exits 0 with CARGO_TARGET_DIR outside the checkout"

BUILT="${TARGET_DIR}/debug/codetracer-cardano-recorder"
if [[ ! -x "${BUILT}" ]]; then
  echo "FAIL: no recorder binary at ${BUILT}; the verifier's build did not go to" \
       "the target directory Cargo was given" >&2
  exit 1
fi
echo "ok: recorder binary built in the given target directory"

if [[ "${HAD_DEFAULT_TARGET}" -eq 1 ]]; then
  echo "NOT MEASURED: ${DEFAULT_TARGET} existed before the run, so whether the verifier" \
       "read a stale binary from it cannot be told apart here; run this check in a" \
       "checkout without target/ to measure it"
elif [[ -e "${DEFAULT_TARGET}" ]]; then
  echo "FAIL: ${DEFAULT_TARGET} appeared during the run although CARGO_TARGET_DIR" \
       "pointed elsewhere" >&2
  exit 1
else
  echo "ok: no target/ directory created in the checkout"
fi

echo "verify-cli-convention-honours-target-dir: all checks passed"

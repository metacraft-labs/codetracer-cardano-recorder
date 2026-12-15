## Reprobuild dev env + build recipe for codetracer-cardano-recorder.
##
## Mirrors the dev shell declared in ``flake.nix`` (Linux/macOS) and
## the Windows DIY env declared in ``env.ps1``. ``repro build`` /
## ``repro test`` reproduce the same artefacts and the same test set
## that ``just build`` / ``just test`` produce today.
##
## Per ``codetracer-specs/Repo-Requirements.md`` §2.8 the recipe
## expresses build and test execution NATIVELY through typed-tool
## edges (`cargo.build`, `cargo.test`). It does NOT delegate to
## `shell(command = "bash scripts/...")` wrappers for the Rust build /
## test — delegation defeats the engine's incremental-build,
## action-cache, per-test invalidation, and the CI sharding the engine
## grows into per ``reprobuild-specs/CI-Sharding.md``. The one
## ``ct-print`` prerequisite ``just test`` builds is a typed ``nim c`` edge
## too, constructed by the sibling that owns it. The THREE
## ``sh.shell`` edges below wrap the repo's shell verification scripts
## — the CLI-convention check, its target-directory regression test and
## the Cargo.lock-matches-trace-format check. None is a cargo target;
## all are POSIX-shell assertion harnesses that ``just test`` runs (see
## ``Justfile`` ``test:``), so each is modelled as its own execute edge
## rather than dropped.
##
## On Windows the recipe drives real reprobuild tool provisioning via
## the tarball entries the ``uses:`` packages declare (cargo, rustc,
## nim, nimble, capnp). On Linux/macOS the Nix flake continues to
## supply the same toolchain. Either path produces byte-equivalent
## build outputs and the same test pass/fail set — CI cross-checks this
## through the side-by-side `ci.yml` (nix) + `ci-reprobuild.yml`
## (reprobuild) flow per Repo-Requirements §2.9.
##
## **This repo is a Rust CONSUMER of two sibling crates, which cargo,
## not reprobuild, wires in.** The recorder's
## ``Cargo.toml`` pulls in two crates from the sibling
## ``codetracer-trace-format`` repo via cargo ``path`` dependencies:
## ``codetracer_trace_types`` (``path =
## "../codetracer-trace-format/codetracer_trace_types"``) and
## ``codetracer_trace_writer_nim`` (``path =
## "../codetracer-trace-format/codetracer_trace_writer_nim"``). Both are
## resolved and compiled INSIDE cargo — out of reprobuild's reach — so
## they are NOT reprobuild library-threaded ``uses:`` consumptions (the
## SC-11 develop-mode src-threading applies only to reprobuild's own
## ``nim c`` edges, and ``codetracer-trace-format`` is a Rust workspace,
## not a Nim-library sibling in the AVAILABLE set). This matches how the
## sibling recorders (circom, evm, cairo, …) model the identical
## dependency: the toolchain floor for the Nim FFI that
## ``codetracer_trace_writer_nim``'s ``build.rs`` compiles at cargo
## build time (``nim`` + ``nimble`` + ``capnp`` + ``zstd``) is declared
## in ``uses:``, and cargo does the cross-crate wiring itself. The
## siblings are still named in ``uses:``, so ``repro.lock`` pins the
## revisions CI clones (see the comment there). The
## recorder's own tests dump recorded ``.ct`` bundles through the
## ``ct-print`` binary at the sibling
## ``../codetracer-trace-format-nim/ct-print``, invoked by relative path.
## It is NOT a prebuilt tool: ``just test`` builds it first
## (``just build-ct-print``), and here it is an edge of the test graph,
## from the sibling's own ``buildCtPrint`` constructor (imported below).
##
## **Per-test platform gating.** ``just test`` is ``cargo test
## --locked``, after the ``ct-print`` build, bracketed by the shell
## verification scripts (Cargo.lock against trace-format first, the CLI
## convention and its target-directory regression test last)
## — no test FILE in this repo carries a per-host gate. ``tests/test_tracer.rs``
## and ``tests/test_ctfs_audit.rs`` contain no ``#[cfg(target_os =
## …)]`` / ``#[ignore]`` selection (they record the ``.ak`` / ``.uplc``
## fixtures under ``test-programs/`` through the recorder's in-process
## Aiken → UPLC → CTFS pipeline and assert on the produced CTFS bundle
## on every host), so the single whole-workspace ``cargo.test`` execute
## edge below matches the repo's own ``just test`` one-for-one — there
## is no per-OS partition to model. The shell verify edges are
## POSIX-portable (``bash``) and are likewise unconditional.
##
## **Tool provisioning.** ``defaultToolProvisioning "path"`` matches the
## canonical Rust-recorder recipes: the nix dev shell puts ``cargo`` /
## ``rustc`` / ``nim`` / ``nimble`` / ``capnp`` / ``zstd`` on ``PATH``
## (and ``PKG_CONFIG_PATH`` for libzstd + openssl), so the weak-local
## PATH resolver is the right default. Without it ``repro build``
## refuses to run with "typed tool provisioning is required for uses
## declarations".

import std/os
import repro_project_dsl
import repro_dsl_stdlib/foreign_env
import repro_dsl_stdlib/packages/sh
# The package definition of `tar`, a tool `uses:` names that the modules
# above do not define. Nix-mode tool provisioning (forced on NixOS CI runners)
# resolves a tool only from a definition in scope when the recipe compiles,
# and without this import it refuses with "carries no realization of any
# kind" (observed on a NixOS CI runner).
import repro_dsl_stdlib/packages/tar

# The owning constructor of ``ct-print``. It lives in the sibling checkout this
# repository's tests and cargo ``path`` dependencies already resolve.
import "../codetracer-trace-format-nim/build_writer_artifacts"

const traceFormatNimRoot = "../codetracer-trace-format-nim"

package codetracer_cardano_recorder:
  defaultToolProvisioning "path"

  # CI clones these siblings beside the checkout (.github/sibling-repos and
  # the `siblings:` lists in cross-repo-tests.yml and windows-build.yml), and
  # the clone actions resolve each one from the committed lock, so the lock
  # must pin them. They are pinned, not used: no reprobuild edge compiles from
  # them. `codetracer`, `codetracer-vscode-extension` and
  # `nix-blockchain-development` are read only by the cross-repo tests.
  # `aiken` is the metacraft-labs/aiken fork, whose crates cargo compiles
  # through `path` dependencies, and `stdlib` is aiken-lang/stdlib, which the
  # corpus test reads at `../stdlib`. The siblings this recipe imports or
  # compiles from are named in `uses:` below.
  pinned:
    "aiken"
    "codetracer"
    "codetracer-vscode-extension"
    "nix-blockchain-development"
    "stdlib"

  uses:
    # Rust toolchain — declared by version so the tarball-direct
    # provisioning entries in repro_dsl_stdlib/packages/cargo.nim /
    # rustc.nim resolve on Windows. On Linux/macOS the nix flake
    # supplies the same versions.
    "rustc >=1.85"
    "cargo >=1.85"
    # C compiler driver — rustc links through `cc`, and build scripts
    # (cc-rs, the Nim FFI) compile C. Declaring it puts its directory on
    # every cargo edge's PATH. Windows Cargo links with MSVC instead; the
    # owning ct-print constructor (``build_writer_artifacts.buildCtPrint``)
    # separately compiles with GCC on Windows, so ``gcc`` is declared there
    # for that edge only (the Windows cargo edges do not register it).
    when defined(linux) or defined(windows):
      "gcc"
    elif defined(macosx):
      "clang"

    # Nim toolchain — the sibling ``codetracer_trace_writer_nim`` crate's
    # build.rs compiles a Nim FFI static library at cargo build time via
    # ``nim c``; ``nimble`` resolves that FFI's nimble requirements.
    "nim >=2.2 <3.0"
    "nimble"

    # Cap'n Proto schema compiler used by the trace-format crates'
    # build.rs (``capnpc`` over the trace schema).
    "capnp"

    # libzstd headers + library, needed when linking the Nim FFI
    # static library into the cargo build (the FFI's C output
    # ``#include``s ``zstd.h`` and the CBOR+Zstd writer links libzstd).
    "zstd"
    # zstd.h + libzstd for the sibling ct-print edge
    # (``build_writer_artifacts.buildCtPrint`` compiles and links against
    # them; ``zstd`` is the CLI only). The ct-print edge needs both on every
    # host, so this is declared on Windows too: there reprobuild provisions
    # ``zstd-dev`` from a tarball whose prefix holds ``zstd.h`` and a static
    # ``libzstd.a``, which ct-print links with ``-lzstd``. The constructor
    # cannot provision a tool from inside ``build:`` and refuses a recipe
    # that omits any of ``CtPrintToolSelectors`` (the C compiler plus
    # ``zstd-dev``), on Windows as on POSIX.
    "zstd-dev"

    # Workspace siblings the build reads by path: the cargo build compiles
    # codetracer-trace-format's crates (``codetracer_trace_writer_nim``'s
    # ``build.rs`` builds codetracer-trace-format-nim's Nim library); this
    # recipe imports that repo's ``build_writer_artifacts``; and the ct-print
    # edge below compiles from nim-stew and nim-results (the trace-format-nim
    # package's nimble ``requires``). Naming them here is what pins them in
    # ``repro.lock``, so CI clones the revisions the build was tested against.
    "codetracer-trace-format"
    "codetracer-trace-format-nim"
    "nim-stew"
    "nim-results"

    # pkg-config + OpenSSL — openssl-sys consults pkg-config to find
    # OpenSSL on Linux/macOS. The Windows build uses the rustls-tls
    # feature instead so neither is on the windows toolchain floor.
    when not defined(windows):
      "pkg-config"
      "openssl"

    # POSIX shell — drives the shell verification edges below, the
    # same ``bash tests/verify-cli-convention-no-silent-skip.sh``,
    # ``bash tests/verify-cli-convention-honours-target-dir.sh`` and
    # ``bash tests/verify-cargo-lock-matches-trace-format.sh`` steps
    # ``just test`` runs.
    "sh"
    "bash"
    "dirname"
    "grep"
    # ``nimble install --depsOnly`` in ``codetracer_trace_writer_nim``'s
    # build.rs fetches the FFI's requirements with git, and the Cargo.lock
    # check archives the pinned trace-format revision with it.
    "git"
    # The rest of what ``verify-cargo-lock-matches-trace-format.sh`` runs:
    # it unpacks a ``git archive`` of the pinned trace-format revision
    # (``tar``), builds a scratch shadow workspace (``mktemp``, ``mkdir``,
    # ``cp``, ``ln``, ``basename``, ``rm``) and compares the re-resolved
    # lock with the committed one (``cmp``, ``diff``, ``head``, ``cat``).
    # Its edge's PATH is built from these declarations.
    "tar"
    "mktemp"
    "mkdir"
    "cp"
    "ln"
    "basename"
    "rm"
    "cmp"
    "diff"
    "head"
    "cat"
    # ``verify-cli-convention-honours-target-dir.sh`` also marks its
    # planted stale binary executable and finds the stub's build by name.
    "chmod"
    "find"
    # `choco pack` / `choco push` in .github/workflows/publish-chocolatey.yml.
    # Windows-guarded because Chocolatey is a Windows package manager with no
    # POSIX build, so an unguarded entry would fail to resolve on Linux/macOS.
    when defined(windows):
      "chocolatey"

  # The primary shipping binary. ``executable`` declarations register
  # the on-disk artefact name with the implicit-name resolver so
  # ``repro build codetracer-cardano-recorder`` selects this edge
  # directly.
  executable codetracerCardanoRecorder:
    name: "codetracer-cardano-recorder"

  devEnv:
    when not defined(windows):
      useFlakeDevShell()

    activity "default"

  build:
    # ---- Primary build edge (the `default` collection) ----------------
    #
    # Native cargo build for the recorder binary. Enrolled into the
    # conventional ``default`` collection per
    # reprobuild-specs/Build-Graph-Collections.md §"`default`"; this
    # makes ``repro build`` (no positional target) materialise this
    # edge's closure.
    #
    # ``locked = true`` because this repo DOES check in ``Cargo.lock``:
    # the build must fail rather than silently regenerate the lock if a
    # member's ``Cargo.toml`` or a sibling path-dep's resolution drifts
    # from the pinned lock.
    #
    # The recorder has no ``build.rs`` of its own; the only inputs are
    # the manifest, the lock, and the ``src`` tree. The sibling
    # trace-format crates cargo pulls in via ``path`` deps are tracked
    # per-crate at action-end by cargo's own ``.d`` depfiles under
    # ``target/*/deps`` (the makeDepfile dependency policy the cargo
    # package declares).
    const binarySuffix = (when defined(windows): ".exe" else: "")
    const recorderBinary =
      "target/release/codetracer-cardano-recorder" & binarySuffix

    let recorderBuild = cargo.build(
      locked = true,
      release = true,
      actionId = "codetracer-cardano-recorder.cargo-build",
      extraInputs = @[
        "Cargo.toml", "Cargo.lock",
        "src"
      ],
      extraOutputs = @[recorderBinary])
    discard collect("default", @[recorderBuild])

    # ---- Test-binary build + run edges (the `test` collection) -------
    #
    # Two-stage shape per Repo-Requirements.md §2.8: `cargo.test(noRun =
    # true)` builds every cargo test binary into
    # `target/debug/deps/<crate>-<hash>` (the engine tracks the deps
    # directory as the build edge's effect set because the hashed
    # filename floats with input content); `cargo.test(noRun = false)`
    # then runs the binaries in one cargo invocation. The execute edge
    # depends on the build edge so the engine only re-runs tests when
    # an input changed since the last successful execution.
    #
    # ``test-programs`` (the ``.ak`` Aiken + ``.uplc`` fixtures the
    # integration tests record against) is an input to both the
    # test-build and test-run edges: the run reads those fixtures at
    # execution time, so a fixture edit must re-invalidate the run.
    #
    # Per-test execute edges fall out automatically once the
    # ct-test-runner cargo adapter lands per
    # reprobuild-specs/Test-Edges-And-Parallel-Runner.milestones.org
    # §M4 — the whole-binary edge becomes a fan-out point without
    # changing this recipe.

    let testsBuild = cargo.test(
      locked = true,
      noRun = true,
      actionId = "codetracer-cardano-recorder.cargo-test-build",
      extraInputs = @[
        "Cargo.toml", "Cargo.lock",
        "src", "tests", "test-programs"
      ],
      extraOutputs = @["target/debug/deps"])

    # ---- ``ct-print`` prerequisite ------------------------------------
    #
    # The tests read their recordings back with ``ct-print`` at the fixed
    # sibling path. ``just test`` builds it first (``just build-ct-print``);
    # here it is an edge, constructed by the sibling's own ``buildCtPrint``
    # so the compile flags stay in the repository that owns them. The
    # test-run edge orders after it and names the binary as an input, so a
    # missing or rebuilt ``ct-print`` re-runs the tests.
    #
    # ct-print imports the trace-format-nim package's nimble ``requires``
    # (``stew``, ``results``). They are compiled from the pinned nim-stew and
    # nim-results checkouts named in ``uses:`` and from nowhere else:
    # ``buildCtPrint`` passes ``--noNimblePath`` with these directories, and
    # Reprobuild compiles Nim on a scratch HOME, so the ``~/.nimble`` the cargo
    # build's ``build.rs`` populates is never visible to this edge. That is
    # also why the edge is not ordered after the cargo test build.
    const nimDependencyRoots = ["../nim-stew", "../nim-results"]
    var nimDependencyDirs: seq[string] = @[]
    # Reprobuild also runs this `build:` body while the provider starts, with
    # no request and so no project root (`activeProviderProjectRoot()` is
    # empty). The directories would then be relative, and `buildCtPrint`
    # refuses anything but an existing absolute directory, so the provider
    # would abort before it registered a single action. That pass's
    # registrations are reset before a real invocation, so it gets no
    # directories; codetracer-evm-recorder guards the same edge the same way.
    if not providerStartupBodyActive():
      for dependencyRoot in nimDependencyRoots:
        nimDependencyDirs.add(normalizedPath(activeProviderProjectRoot() / dependencyRoot))
    let ctPrintBuild = buildCtPrint(traceFormatNimRoot,
                                    nimDependencyDirs = nimDependencyDirs)

    # ``tests/test_corpus_is_valid_aiken.rs`` compiles ``test-programs/aiken/``
    # against the ``stdlib`` sibling at the fixed path ``../stdlib``, so moving
    # that checkout re-runs the tests.
    let testsRun = cargo.test(
      locked = true,
      actionId = "codetracer-cardano-recorder.cargo-test-run",
      after = @[testsBuild.action, ctPrintBuild],
      extraInputs = @[
        "Cargo.toml", "Cargo.lock",
        "src", "tests", "test-programs",
        "target/debug/deps",
        ctPrintPath(traceFormatNimRoot),
        "../stdlib/aiken.toml", "../stdlib/lib"
      ])

    # ---- CLI-convention verification edge -----------------------------
    #
    # ``just test`` runs ``bash
    # tests/verify-cli-convention-no-silent-skip.sh`` after ``cargo
    # test``. The script asserts the recorder's ``--help`` / ``--version``
    # surface complies with ``Recorder-CLI-Conventions.md`` (no
    # ``--format`` leak, ``--out-dir`` / ``ct print`` present, the two
    # env-var fallbacks referenced in source). It is not a cargo target,
    # so it is modelled as its own ``sh.shell`` execute edge rather than
    # dropped — reproducing the repo's full ``just test`` set. The script
    # itself does ``cargo build --locked --quiet`` (a no-op once the
    # recorder is built), then runs the freshly-built debug binary
    # through ``cargo run --locked --quiet --bin
    # codetracer-cardano-recorder``, so it finds it in whatever target
    # directory Cargo used (CARGO_TARGET_DIR included); ``after`` the
    # cargo test-build edge guarantees that binary exists before the
    # script runs. Non-cacheable: the script inspects a runtime binary
    # via automatic monitoring and asserts on ``--help`` text, so it is
    # re-run every ``repro test`` pass (matching ``just test``).
    let cliVerify = shell(
      command = "bash tests/verify-cli-convention-no-silent-skip.sh",
      actionId = "codetracer-cardano-recorder.verify-cli-convention",
      after = @[testsRun.action],
      extraInputs = @[
        "tests/verify-cli-convention-no-silent-skip.sh",
        "Cargo.toml", "Cargo.lock", "src"
      ],
      cacheable = false)

    # ---- CLI-verifier target-directory regression edge -----------------
    #
    # ``just test`` runs ``bash
    # tests/verify-cli-convention-honours-target-dir.sh`` right after the
    # CLI-convention script. It copies that script, unchanged, into
    # scratch checkouts of a stub crate (no ``target/`` by construction)
    # and requires it to follow ``CARGO_TARGET_DIR`` and
    # ``build.target-dir``, to ignore a stale ``target/debug`` binary,
    # and to fail when the crate does not build. It builds only the stub,
    # never the recorder, so it has no ``after``. Non-cacheable, like
    # the script it checks (matching ``just test``).
    let cliTargetDirVerify = shell(
      command = "bash tests/verify-cli-convention-honours-target-dir.sh",
      actionId = "codetracer-cardano-recorder.verify-cli-target-dir",
      extraInputs = @[
        "tests/verify-cli-convention-honours-target-dir.sh",
        "tests/verify-cli-convention-no-silent-skip.sh"
      ],
      cacheable = false)

    # ---- Cargo.lock vs trace-format verification edge ------------------
    #
    # ``just test`` runs ``bash
    # tests/verify-cargo-lock-matches-trace-format.sh`` FIRST, before
    # ``cargo test --locked``, so that a stale lock is reported with this
    # diagnosis rather than only cargo's "needs to be updated but
    # --locked was passed". ``Cargo.toml`` reaches three
    # ``codetracer-trace-format`` crates by sibling path, and cargo
    # writes those crates' own dependency edges into ``Cargo.lock``, so
    # the lock is valid for exactly one trace-format tree. The script re-resolves a scratch copy of the lock with
    # ``cargo update --workspace --offline`` against a ``git archive``
    # of the trace-format revision ``repro.lock`` pins and against the
    # sibling checkout on disk, and requires both results to be
    # byte-identical to the committed lock (it never writes the
    # committed lock). Like the CLI-convention script it is not a cargo
    # target, so it is its own ``sh.shell`` execute edge. It needs no
    # built binary, so it has no ``after``. Non-cacheable: its verdict
    # depends on the sibling checkout and on the cargo registry index
    # cache, both outside this repo, so it is re-run every ``repro
    # test`` pass (matching ``just test``).
    let cargoLockVerify = shell(
      command = "bash tests/verify-cargo-lock-matches-trace-format.sh",
      actionId = "codetracer-cardano-recorder.verify-cargo-lock",
      extraInputs = @[
        "tests/verify-cargo-lock-matches-trace-format.sh",
        "Cargo.toml", "Cargo.lock", "repro.lock"
      ],
      cacheable = false)

    # ---- Tool identities each edge runs --------------------------------
    #
    # A ``uses:`` declaration alone does not reach an edge: under typed
    # provisioning an action's PATH (and pkg-config search path) is built
    # from the tool identities registered on it. Without these the cargo
    # edges ran with no ``nim`` / ``nimble`` on PATH, and
    # ``codetracer_trace_writer_nim``'s build.rs failed at ``nimble install
    # --depsOnly``. Every cargo edge builds that crate, so each gets what its
    # build scripts run: ``nimble`` (which fetches with ``git``) and ``nim``
    # for the Nim FFI, ``capnp`` for ``codetracer_trace_format_capnp``, the C
    # compiler for cc-rs builds (zstd-sys, libgit2-sys, blst, ring, ...) and
    # rustc's link step, and ``pkg-config``, which libgit2-sys / libz-sys
    # consult before building their vendored copies. The CLI check runs
    # ``cargo build`` itself, so it takes the same set plus its script's
    # own tools. The ``ct-print`` edge's tools are its constructor's
    # (``buildCtPrint``), not declared here.
    for action in [recorderBuild, testsBuild.action, testsRun.action, cliVerify]:
      appendRegisteredActionToolIdentityRefs(action.id,
        ["cargo", "rustc", "nim", "nimble", "git", "capnp", "zstd"])
      when defined(linux):
        appendRegisteredActionToolIdentityRefs(action.id, ["gcc", "pkg-config"])
      elif defined(macosx):
        appendRegisteredActionToolIdentityRefs(action.id, ["clang", "pkg-config"])
    appendRegisteredActionToolIdentityRefs(cliVerify.id, ["sh", "bash", "dirname", "grep"])
    # The target-dir regression test builds only a dependency-free stub
    # crate: ``cargo`` and ``rustc``, the C compiler as rustc's linker,
    # and its script's own tools.
    appendRegisteredActionToolIdentityRefs(cliTargetDirVerify.id,
      ["cargo", "rustc", "sh", "bash", "dirname", "grep", "mktemp", "mkdir",
        "cp", "chmod", "find", "rm"])
    when defined(linux):
      appendRegisteredActionToolIdentityRefs(cliTargetDirVerify.id, ["gcc"])
    elif defined(macosx):
      appendRegisteredActionToolIdentityRefs(cliTargetDirVerify.id, ["clang"])
    appendRegisteredActionToolIdentityRefs(cargoLockVerify.id,
      ["sh", "bash", "dirname", "grep", "git", "cargo", "tar", "mktemp",
        "mkdir", "cp", "ln", "basename", "rm", "cmp", "diff", "head", "cat"])

    discard collect("test",
      @[testsRun.action, cliVerify, cliTargetDirVerify, cargoLockVerify])

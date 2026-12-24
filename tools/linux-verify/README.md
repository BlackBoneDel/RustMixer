# Linux verification harness

The production tree targets Windows (WASAPI, named pipes, Slint desktop UI) and
normally builds with `cargo` against crates.io. This directory contains a
self-contained, offline harness that builds and tests the **real** sources of
every platform-independent module on a Linux host, so that unit tests and
mutation checks can run in CI sandboxes that only have GitHub/PyPI egress.

It is *not* a member of the main workspace and nothing here is compiled into
the shipped product.

## Layout

| Path | What it is |
| --- | --- |
| `Cargo.toml` | Harness workspace. Members live in `checks/`; `[patch.crates-io]` maps every third-party crate to the vendor directory. |
| `checks/<crate>/Cargo.toml` | One thin wrapper per product crate whose `[lib] path` / `[[bin]] path` points at `../../../../crates/...` or `../../../../rm-ui/src/main.rs`. No code lives here. |
| `stubs/` | Hand-written API stubs for dependencies that cannot be fetched or built on Linux: `windows` (Win32/WASAPI surface), `slint` (UI runtime surface), `global_hotkey`, `tracing_subscriber`, `ringbuf`, `parking_lot`, `once_cell`, `atomic_float`. |
| `fetch-crates.sh` | Downloads the needed crates.io sources from GitHub codeload into the vendor directory and rewrites their manifests to path dependencies. Includes the real `rubato` 0.16.2 (+ `num-integer`, `num-traits`, `autocfg`) for the Stream Bus drift-correction tests; its optional FFT backend is disabled. |
| `bootstrap.sh` | Installs a Rust toolchain from PyPI (`rustc-bin==1.100.1`) and runs `fetch-crates.sh`. |
| `run-tests.sh` | Runs every crate's tests and prints one summary line per crate. |
| `mutate.py` | Mutation runner: applies one source edit at a time, runs the owning crate's tests, reverts, and reports `KILLED` / `SURVIVED`. |

## Usage

```bash
tools/linux-verify/bootstrap.sh          # toolchain -> /tmp/rustenv2, vendor -> /tmp/verify-vendor
tools/linux-verify/run-tests.sh          # build + run all unit tests
python3 tools/linux-verify/mutate.py     # mutation testing (358 mutants)
```

All three take an optional toolchain/vendor directory argument, and
`mutate.py` accepts `--only <substring>` to run a subset and `--report <path>`.
The vendor directory defaults to `/tmp/verify-vendor`, which is what the
harness `Cargo.toml` references; `run-tests.sh` symlinks it when another
location is passed. Both `/tmp` locations are recreated by `bootstrap.sh`, so a
fresh sandbox only needs `bootstrap.sh` followed by `run-tests.sh`.

`mutate.py` writes its JSON report to `mutants-report.json` (git-ignored) and
exits non-zero if any mutant survives or fails to apply.

## What is actually exercised

Because `checks/*` compile the product files in place, the tests here are the
same `#[cfg(test)]` modules that ship in the source tree:

| Package | Source | Tests |
| --- | --- | --- |
| `rm-dsp` | `crates/rm-dsp/src` | 63 |
| `rm-audio` | `crates/rm-audio/src` | 158 (173 with `clap-plugins`, 158 with `diagnostics`) |
| `rm-config` | `crates/rm-config/src` | 55 |
| `rm-ipc` | `crates/rm-ipc/src` | 33 |
| `rm-chat` | `crates/rm-chat/src` | 2 (36 with `--features chat`) |
| `rm-watchdog` | `crates/rm-watchdog/src/main.rs` | 3 |
| `rm-ui` | `rm-ui/src/main.rs` (+ `app`, `audio_bridge`, `cli`, `config_bridge`, `i18n`, `settings`, `theme`, `hotkeys`, Product 3 modules) | 123 base, 123-151 per feature combination |

2024 test cases in total on the last run (19 `cargo test` runs). 430 mutants,
430 killed.

## Limits and caveats

- **Windows-only code is compiled out, not tested.** Everything inside
  `#[cfg(windows)]` (WASAPI render/capture, COM plumbing, named pipes) is
  gated off on Linux. The `windows` stub only keeps the signatures referenced
  outside those blocks type-checking.
- **`rubato` is the real crate.** `fetch-crates.sh` vendors `rubato` 0.16.2 (sinc resamplers only; the optional FFT backend needs `realfft`/`num-complex`, which are not vendored) so the §0.5 thread #4 drift-correction path runs against the real resampler on Linux.
- **The stubs define the API surface used by the product, not its behaviour.**
  `slint` in particular is a handful of no-op types; no layout, rendering,
  binding or event semantics are verified. UI behaviour is covered through
  `app.rs` state helpers and `hotkeys.rs` parsing instead.
- **Non-Windows code paths can differ.** `rm-audio` has explicit
  `#[cfg(not(windows))]` fallbacks (empty executable paths, no pipe server);
  these compile and some are unit-tested, but they are not the shipped
  behaviour.
- **The toolchain is not the pinned one.** `rustc-bin==1.100.1` is used because
  it is installable from PyPI in the sandbox; `rust-toolchain.toml`, rustfmt
  and clippy are not present, so lint-level policy is not checked here.
- **The vendor set is pinned by `fetch-crates.sh`**, and several upstream
  manifests are patched in place (workspace inheritance, dropped optional
  `log`/`once_cell` deps, `std::sync::LazyLock` in `tracing-core`). If an
  upstream tag moves, re-run `fetch-crates.sh` and expect to touch those
  rewrites.
- **Mutation testing measures the harness, not coverage.** A `KILLED` mutant
  proves an assertion notices that change; it says nothing about Windows-only
  paths or about code with no mutant in `mutate.py`. The mutant list covers
  the DSP stages (constants and processing), the mixer/ring, the monitor and
  stream master passes and meters, the capture controller's pid gating, the
  `rm-config` profile and backup rules, the IPC protocol limits, the watchdog
  marker and budget, and the UI state helpers; the m400-m430 wave adds the
  render-client retry policy, the live drift switch, the Stream Bus device,
  `ChannelProfile::visible`, profile export, `crash.log` rotation, the Settings
  panel caps and the new IPC validators. It does not cover the Slint UI itself,
  the Windows-only render/capture paths or `rm-chat` beyond its feature flag.

  Two kinds of code deliberately have **no** mutant, and `mutate.py` says so in
  a comment where they would go: behaviour the stubs cannot express, and
  redundant annotations such as `#[serde(default)]` on an `Option<String>` field
  (serde already deserialises an absent key as `None`), where every mutant is
  equivalent and would always survive.
- **A `MISS` line means the harness drifted from the source.** `mutate.py`
  requires each `old` snippet to occur exactly once; if a refactor changes the
  code, update the mutant rather than silencing it.

# RustMixer

Native Windows audio session mixer (WASAPI session control + per-process
loopback, software-rendered Slint GUI). See
[`docs/pre-code-package-v2.0.md`](docs/pre-code-package-v2.0.md) — the
canonical specification and the single source of truth for the project.

> **Status:** Products 1, 2 and 3 are implemented (all §10 steps and all five
> Product 3 milestones). The workspace compiles, tests and builds a release
> binary on a real Windows host (GitHub Actions `windows-latest`, see
> [`.github/workflows/windows.yml`](.github/workflows/windows.yml)) with the
> real `windows` 0.62.2 and Slint 1.19.1 crates. The offline verification
> harness lives in [`tools/linux-verify/`](tools/linux-verify):
> `run-tests.sh` runs every crate and feature combination and `mutate.py` runs
> the mutation suite. See [`docs/implementation-notes.md`](docs/implementation-notes.md)
> for the resolution of the §11 open points, every documented deviation and the
> current test/mutation counts.

## Workspace layout

| Crate | Role |
| :--- | :--- |
| `crates/rm-audio` | WASAPI engine, session model, mixer, capture, soundboard, exclusive mode, plugin host boundary |
| `crates/rm-dsp` | Pure-Rust DSP chain (gain, gate, de-esser, EQ, compressor, limiter, ducking) |
| `crates/rm-config` | Profile schema, TOML persistence, backup pruning |
| `crates/rm-ipc` | Named pipe `\\.\pipe\RustMixerControl` (protocol types + server + client) |
| `crates/rm-watchdog` | Crash watchdog binary |
| `crates/rm-chat` | Feature-gated Twitch chat (never in default features) |
| `rm-ui` | Slint desktop application (`rustmixer.exe`) |

## Requirements

- **Rust ≥ 1.95** (MSRV, §0.2) — the workspace does not compile on older toolchains.
- **Target:** `x86_64-pc-windows-msvc`, Windows 10 build 20348+ / Windows 11.

## Build and verify

```powershell
cargo check --workspace --all-features
cargo test --workspace --all-features
cargo clippy --workspace --all-features -- -D warnings
cargo fmt --all --check
cargo build --release --workspace --all-features
```

The same five commands run on every push in
[`.github/workflows/windows.yml`](.github/workflows/windows.yml)
(`windows-latest`, `x86_64-pc-windows-msvc`). All five gate the build —
`cargo clippy -- -D warnings` included, so the §6.2 lint policy cannot regress
unnoticed — and a failing step publishes its compiler diagnostics as an issue.
The job uploads
`rustmixer.exe` and `rm-watchdog.exe`, and a tag `v*` (or the
`workflow_dispatch` `release_tag` input) publishes them as a GitHub release
together with the portable zip (`--portable` disables the Stream Bus, §0.7)
and the WiX `.msi` built from `packaging/wix/RustMixer.wxs`.

Cargo aliases are defined in `.cargo/config.toml`: `cargo check-all`,
`cargo test-all`, `cargo clippy-all`, `cargo fmt-check`, `cargo bench-hot`,
`cargo doc-open`.

### Beta Test report

On Windows, **Settings → Beta Test** — or `rustmixer.exe --beta-report[=PATH]`
from a terminal — writes a Markdown self-diagnosis report to
`<logs>/beta-report-<timestamp>.md`: default render endpoint probe, Windows
build / process-loopback support, selected Monitor/Stream devices,
`DefaultDeviceChanged` handler registration, known sessions, a synthetic
ducking-ramp self-test, theoretical block latency, process CPU since start,
active-profile loadability, `crash.log` rotation state and watchdog presence.
Every line is tagged `[OK]`/`[AVISO]`/`[FALLO]`/`[INFO]` with a counted
summary at the end, so a beta tester only has to send that one file back
(deviation 52 in `docs/implementation-notes.md`).

### Updates, uninstall and startup troubleshooting

- **Updates:** at startup RustMixer checks GitHub Releases for a newer
  version in the background (and on demand via **Settings → Update**). When
  one exists, the notice banner says so and the Update button opens the
  release page; the `.msi` there upgrades the installation in place
  (Windows `MajorUpgrade`). There is no silent self-install: the UAC prompt
  of the installer is never bypassed.
- **Install:** use `RustMixer-Setup-<version>-x64.exe` (recommended): it
  closes any running instance first, so upgrading always replaces the
  binaries, and it needs no prerequisites (static CRT). The `.msi` does
  the same job for managed deployments but cannot replace an exe that is
  currently running.
- **Uninstall:** *Settings → Apps → RustMixer → Uninstall* (either
  installer; the Setup also leaves its `unins000.exe` in the install
  folder). The CI release job installs and uninstalls both installers
  on a clean runner to prove they work. If you enabled autostart with
  `rustmixer.exe --enable-autostart`, run
  `rustmixer.exe --disable-autostart` first so the `Run` entry is removed
  too (the per-machine installers cannot delete values from your `HKCU`).
- **Startup problems:** the window is shown before anything else can
  block; a visibility watchdog (started *before* the window is created)
  forces it back to the centre of the screen if it ever ends up hidden
  or off-screen, and relaunches once with software rendering
  (`SLINT_BACKEND=winit-software`) if window creation itself wedges on
  a graphics driver. Every launch appends breadcrumbs to
  `<logs>/startup.log` (a fatal error also raises a message box). The Beta Test report embeds
  the tail of that log — send the report file when asking for help. If
  you upgrade from 0.3.0/0.3.1 with the app stuck, end its task in Task
  Manager once (`RustMixer Native Windows Au…`); the new Setup handles
  leftovers automatically from then on. Launching the app while it
  already runs minimized in the tray brings the existing window to the
  front instead of starting a second copy.

### Offline verification harness (Linux)

```bash
bash tools/linux-verify/bootstrap.sh   # fetch + patch the vendored crates
bash tools/linux-verify/run-tests.sh   # 19 test runs / 1653 tests
python3 tools/linux-verify/mutate.py   # mutation suite (399 mutants)
```

The harness compiles the real sources of every crate against API-exact stubs
for the Windows/GUI dependencies (`windows`, `slint`, `global-hotkey`, ...)
and needs no network access after bootstrap.

### Feature flags (Product 3 — none in `default`)

| Feature | Crate | Contents |
| :--- | :--- | :--- |
| `ipc-api` | `rm-ui` | Named-pipe control server + `IpcCommand` dispatch |
| `soundboard` | `rm-ui` | WAV clip soundboard bar (`rm-audio::soundboard`) |
| `exclusive-mode` | `rm-ui` | Exclusive output for one channel |
| `chat` | `rm-ui` + `rm-chat` | Twitch chat over IRC (isolated Tokio thread, never touches audio) |
| `clap-plugins` | `rm-ui` + `rm-audio` | Per-channel plugin slot (`PluginHost`/`PluginInstance` boundary, built-in native effects) |
| `diagnostics` | `rm-ui` + `rm-audio` | Structured JSON logs + WAV recorder |

> `Cargo.lock` is generated and committed by the Windows workflow
> (`.github/workflows/windows.yml`, step *Generate Cargo.lock* / *Commit
> Cargo.lock*); see `docs/implementation-notes.md` (deviation 6).

## Runtime data

`%LOCALAPPDATA%\RustMixer\` — `profiles\`, `backups\sessions\`, `backups\crash\`,
`logs\` (§0.8).

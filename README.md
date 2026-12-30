# Downshift

Adaptive Windows GPU and workload tuner written in pure Rust with a native Slint UI (`winit` + Windows 11 Acrylic/Mica backdrops, zero WebView2/browser engine), universal display refresh-rate detection, ETW DXGI frame pacing telemetry, Dynamic Island status pill, crash-safe journaled NVML control, and signed-hash GitHub Releases OTA updates.

## Highlights

- **Pure native Rust + Slint UI:** Compiles modular `.slint` surfaces straight into the executable with declarative animations, in-memory telemetry sync (no JSON/JS bridge or browser runtime), Windows 11 Acrylic/Mica/Solid glass, 5 Arke accents, light/dark themes, and a dedicated Win32 shell thread for non-blocking tray, desktop dot, 2.8s preview pill, and global hotkeys.
- **Universal hardware & display scaling:** Dynamically discovers each connected display's active resolution and refresh rate plus your NVIDIA GPU's native NVML power/clock bounds — no hardcoded GPU or monitor limits.
- **Six normalized performance rungs (`R0`–`R5`):**
  - `R0` Idle quiet (releases clock locks for P8 deep idle)
  - `R1` Cool (desktop & media playback)
  - `R2` Balanced, `R3` Efficiency, `R4` High (smart refresh-rate-targeted transmission across all displays with visible `Calibrating` / `Cruising` states, inverse-redline downshifting with bounce-back protection, and per-game learned gears)
  - `R5` Unlocked (full default envelope; optional per-game **Competitive** rule locks `R5` hands-off mid-match while respecting the thermal ceiling)
- **Resilient ETW DXGI FPS tracking:** Uses dedicated real-time buffers (`128 KB × 32..128`), kernel Event ID filtering (`Present_Start` `42` & `PresentMPO_Start` `55`), delta-based loss recovery (`Lost → Warming → Qualified` after Alt+Tab bursts), a 16k-event ring buffer, and active swap-chain selection.
- **Safety-first live NVML control:**
  - Runs strictly read-only when unelevated, under `--read-only`, or in `--smoke`.
  - Elevated runs unlock live control with a user-toggleable **Dry run** switch and a hard thermal ceiling (`Cool 72°C`, `Balanced 76°C`, `High 80°C`) that wins even over Manual mode.
  - Crash recovery journal (`%LocalAppData%\Downshift\v3-journal.json`) verifies boot stamp, GPU UUID/PCI identity, and external-tuner ownership before restoring stock baselines.
- **Scrubbed flight recorder & GitHub issue reports (`Settings → About`):** Keeps a rolling 15-minute in-memory trace with usernames, folder paths, and GPU UUIDs automatically stripped; **Report issue** copies a compact Markdown summary, saves a local JSON trace, and opens a pre-filled GitHub bug report.
- **Built-in OTA updates (`Settings → About`):** Checks GitHub Releases (`zacariec/downshift`) over HTTPS via WinHTTP with strict host-allowlisted redirects, mandatory `SHA256SUMS.txt` + PE header verification, automatic GPU stock restoration before binary swap, rollback on error, and zero-prompt restart.

## Quick start

1. Download **`Downshift-win64.exe`** (and optionally `SHA256SUMS.txt`) from the [latest GitHub Release](https://github.com/zacariec/downshift/releases/latest).
2. Run `Downshift-win64.exe` (rename to `Downshift.exe` if preferred).
   - Standard user launch starts in safe **Read-only** mode so you can inspect telemetry and settings first.
   - Use **Settings → Safety → Restart as admin** (or the tray menu) to enable live NVML control and ETW FPS monitoring.
3. Open **Settings → About** at any time to check your version and install new releases with one click.

## CLI flags

| Flag | Behavior |
| --- | --- |
| `--dashboard` | Open directly to the Dashboard window |
| `--read-only` | Start in strict read-only observe mode (zero NVML writes) |
| `--smoke` | Run automated headless Win32 tray / Slint UI / bitmap / sensor smoke check and exit |

## Building from source (Windows)

Requires Rust stable (`edition = "2024"`, MSVC toolchain) on Windows 10/11 (no WebView2 or browser runtime required).

```powershell
# Build release binary, run workspace tests, and execute read-only smoke test
.\Build-v2.ps1 -Test

# Or with Cargo directly
cargo test --workspace
cargo build --release --bin Downshift
```

Release binaries are written to `target\release\Downshift.exe`.

## Automated releases

Pushing a SemVer tag (`vX.Y.Z`) runs `.github/workflows/release.yml` on `windows-latest`, executes `cargo test --workspace`, compiles `Downshift.exe`, generates `Downshift-win64.exe` and `SHA256SUMS.txt`, and publishes the GitHub Release so existing installations receive the OTA update automatically.

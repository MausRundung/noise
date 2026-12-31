<p align="center"><img src="apps/noise/assets/noisejd.png" width="96" alt="Noise JD"></p>

<h1 align="center">Noise JD</h1>

<p align="center">Real-time microphone noise suppression for Windows.</p>

Noise JD captures your microphone, runs it through a neural speech-enhancement
model and plays the cleaned audio into the VB-CABLE virtual microphone. Discord,
OBS, Teams, games and every other app simply pick **CABLE Output (VB-Audio
Virtual Cable)** and get a quiet microphone. Everything runs locally on your PC.

## Screenshots

| Suppression | Audio | Calibration lab |
| --- | --- | --- |
| ![Main tab](screenshots/main.png) | ![Audio tab](screenshots/audio.png) | ![Lab tab](screenshots/lab.png) |

## Download

Requires 64-bit Windows 10 or 11 and an x86-64-v3 (AVX2) CPU.

**[Download the latest installer](https://github.com/MausRundung/noise/releases/latest)** —
`NoiseJD-0.2.0-setup.exe`

1. Run the installer. It installs Noise JD for the current user in
   `%LOCALAPPDATA%\Programs\Noise JD` and asks for administrator rights once,
   because it installs the VB-CABLE virtual audio driver machine-wide if it is
   missing (skipped when VB-CABLE is already present).
2. Restart Windows after a fresh VB-CABLE installation.
3. In Discord, OBS, Zoom, etc. select **CABLE Output (VB-Audio Virtual Cable)**
   as the microphone.
4. Open Noise JD, choose your real microphone under **Audio → Input device**,
   and leave suppression switched on.

The installer is not code-signed, so Windows SmartScreen may ask you to confirm
before running it.

## Features

- **Three built-in models** — Small (UL-UNAS, lowest CPU), Medium (DPDFNet 2 at
  48 kHz, balanced) and Large (DPDFNet 8 at 48 kHz, best quality).
- **Cleanup depth** — Light, Standard and Strong set how deep the residual gate
  between words goes (−6 dB, −16 dB, −28 dB), so pauses can be natural or truly
  silent.
- **Latency control** — 5 ms, 10 ms or 20 ms buffers, a rescan button for newly
  plugged devices, and a 1 kHz test tone through the virtual cable.
- **Native Windows app** — Win32 and GDI+ only: no Electron, no WebView, no GPU
  context. One dedicated WASAPI audio thread handles capture, suppression and
  output at 48 kHz mono in 10 ms frames.
- **Tray utility** — closing hides to the notification area; the tray menu has
  Show, Bypass suppression, Start with Windows and Quit. Single instance. Start
  with Windows is on by default for new installations and can be switched off
  under Audio.
- **Calibration lab (beta)** — record short 48 kHz mono clips of your
  background noise, unwanted noises and your voice, then replay or delete them
  from the Lab tab.
- **Offline and local** — no cloud service, no account, no telemetry.

## Models

| Preset | Model | Rate | Notes |
| --- | --- | --- | --- |
| Small | UL-UNAS | 16 kHz | Built in, lowest CPU |
| Medium | DPDFNet 2 (48 kHz HR) | 48 kHz | Bundled, balanced CPU |
| Large | DPDFNet 8 (48 kHz HR) | 48 kHz | Bundled, best quality |

All three run in-process through the pure-Rust `tract` inference engine.
Additional streaming ONNX exports with the same signature (spectrum in,
enhanced spectrum and cache updates out) can be dropped into
`%APPDATA%\NoiseJD\models` and selected by file stem in `settings.json`; an
optional `<file>.json` sidecar provides display name, note, quality and STFT
settings. See [`crates/model/src/lib.rs`](crates/model/src/lib.rs).

## Data and settings

| Path | Contents |
| --- | --- |
| `%APPDATA%\NoiseJD\settings.json` | Input device, cleanup, model, buffer, bypass, window position |
| `%APPDATA%\NoiseJD\datasets\` | Lab calibration clips (48 kHz mono WAV) and `index.json` |
| `%APPDATA%\NoiseJD\models\` | Optional extra ONNX models |

Set the `NOISEJD_DATA_DIR` environment variable to use a different data folder.
Uninstalling keeps your settings, clips and models; VB-CABLE stays installed
because other applications may use it too.

## Build from source

Requirements: Windows 10/11 x64, Rust 1.85 or newer with the MSVC toolchain,
and NSIS 3.13 for the installer.

```powershell
cargo build --release -p noisejd
cargo test --workspace

cd apps\noise\installer
makensis installer.nsi
```

Outputs:

- `target\release\NoiseJD.exe`
- `dist\NoiseJD-0.2.0-setup.exe`

`.cargo/config.toml` compiles for `x86-64-v3` (AVX2), so the release binary
needs an AVX2-capable CPU. The installer script embeds the release executable
and the vendored VB-CABLE driver under `apps/noise/installer/vendor`.

Developer flags:

| Flag | Effect |
| --- | --- |
| `--minimized`, `--tray` | Start hidden in the tray |
| `--no-audio` | Open the UI without audio devices |
| `--lab`, `--audio` | Start on the Lab or Audio tab |
| `--list-devices` | Print input/output endpoints and exit |

## Project layout

| Path | Role |
| --- | --- |
| [`apps/noise`](apps/noise) | Win32/GDI+ app, tray icon, shell integration, NSIS installer |
| [`crates/audio`](crates/audio) | WASAPI engine, denoiser, resampler, ring buffer, level meters, recorder, benchmark |
| [`crates/model`](crates/model) | Bundled ONNX models, registry validation and runtime loader |
| [`crates/core`](crates/core) | Settings schema and data locations |
| [`crates/brand`](crates/brand) | Logo rasteriser and Windows icon resource |

## License

Noise JD is proprietary software © 2026 Jansky Design. All rights reserved.
See [LICENSE](LICENSE) for the full terms.

Third-party components keep their own licenses — see
[THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md). In particular, the bundled
VB-CABLE virtual audio driver is donationware by VB-Audio Software and is
distributed unmodified under VB-Audio's licensing policy; the bundled
speech-enhancement models are UL-UNAS (MIT) and DPDFNet (Apache-2.0).

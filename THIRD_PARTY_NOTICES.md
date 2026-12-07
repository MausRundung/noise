# Third-party notices

## Virtual audio driver

Noise JD's virtual microphone is the **VB-CABLE** audio driver by
**VB-Audio Software**, distributed with the installer **as is**.

- Origin: https://www.vb-cable.com (https://vb-audio.com/Cable/)
- VB-CABLE is **donationware** — all participations are welcome.
- The driver package is unmodified; its readme and license ship in the
  installation folder as `VB-CABLE-readme.txt`.
- Distribution follows VB-Audio's licensing policy
  (https://vb-audio.com/Services/licensing.htm). Deploying Noise JD in a
  company or institution requires the appropriate VB-CABLE licenses from
  VB-Audio.

## Speech enhancement

Noise JD embeds the DeepFilterNet3 speech-enhancement model through the
`deep-filter-rt` crate and runs it with the `tract` inference engine.

- **DeepFilterNet / DeepFilterNet3** — © 2021 Rikorose and contributors.
  Licensed under MIT OR Apache-2.0.
  https://github.com/Rikorose/DeepFilterNet
- **deep-filter-rt** — MIT OR Apache-2.0.
  https://crates.io/crates/deep-filter-rt
- **tract** — © Sonos, Inc. MIT OR Apache-2.0.
  https://github.com/sonos/tract

Other Rust dependencies (cpal, egui/eframe, tray-icon, resvg, ndarray, realfft,
and their transitive crates) are used under the licenses recorded in
`Cargo.lock`; their license texts ship with the crates.

The Phosphor icon font is © Phosphor Icons, MIT licensed; its license is
included next to the font asset in the source tree.
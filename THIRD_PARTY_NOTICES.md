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

Noise JD embeds three speech-enhancement models (Small: UL-UNAS; Medium and
Large: DPDFNet 2 and DPDFNet 8 at 48 kHz) and runs them through the pure-Rust
`tract` inference engine.

- **UL-UNAS** — © 2026 Xiaobin Rong, Leyan Yang, Dahan Wang, Yuxiang Hu,
  Changbao Zhu, Kai Chen, Jing Lu (Nanjing University / Horizon Robotics).
  IEEE TASLP 2026. MIT licence. https://github.com/Xiaobin-Rong/ul-unas
  The baked-in model file is `ulunas_stream_simple.onnx` from that repository
  (trained on DNS3), used unmodified; its licence text ships next to the model
  in the source tree.
- **DPDFNet** (DPDFNet 2 48 kHz HR and DPDFNet 8 48 kHz HR) — © Ceva-IP.
  Apache-2.0 licence. https://github.com/ceva-ip/DPDFNet and
  https://huggingface.co/Ceva-IP/DPDFNet
  The baked-in model files are `dpdfnet2_48khz_hr.onnx` and
  `dpdfnet8_48khz_hr.onnx` from that project, used unmodified; the Apache-2.0
  licence text ships next to them in the source tree.
- **tract** — © Sonos, Inc. and contributors. Apache-2.0 / MIT.
  https://github.com/sonos/tract

Other Rust dependencies (tract, realfft, windows, tray-icon and their
transitive crates) are used under the licenses recorded in `Cargo.lock`; their
license texts ship with the crates.

The Phosphor icon font is © Phosphor Icons, MIT licensed; its license is
included next to the font asset in the source tree.
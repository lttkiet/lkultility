# Color Matcher

Cross-platform (Windows & Linux) multi-monitor color matching tool written in Rust. It displays fullscreen test patterns with fiducial markers on all connected monitors, streams a live view of all monitors from your phone's web browser over HTTPS/WebSocket, and iteratively calibrates brightness, white point (via DDC/CI), and grayscale gamma (via 1D VCGT LUT + `.icc` profile) until all monitors match.

## Features

- **Cross-platform:** Windows (`mscms.dll` + `SetDeviceGammaRamp` + `dxva2.dll` DDC/CI) and Linux (`colord` / `kscreen-doctor` / `xrandr` + `/dev/i2c-*` DDC/CI).
- **Phone Web App (no app install required):** Embedded HTTPS + WebSocket server with auto-generated self-signed TLS cert and QR code. Locks exposure & white balance where supported by the mobile browser.
- **Automatic Monitor Detection:** Pure-Rust 6×6 binary fiducial corner markers identify each monitor in the camera frame and sample its center patch, avoiding subpixel moiré.
- **Closed-Loop Calibration:**
  1. **Phase 1 (White Point & Brightness):** Adjusts DDC/CI Brightness (`0x10`) and RGB Gain (`0x16`, `0x18`, `0x1A`) on non-reference monitors until they match the selected reference monitor.
  2. **Phase 2 (Grayscale & Gamma):** Cycles through gray steps (`15%`–`100%`) and fits a 256-entry per-channel `vcgt` 1D LUT, then writes and activates an `.icc` profile per monitor.

## Prerequisites

### Windows
- Rust toolchain (`cargo`)
- Monitors with DDC/CI enabled in their OSD (optional; falls back to LUT-only if DDC/CI is unavailable)

### Linux (Ubuntu / openSUSE)
- **Ubuntu:** `sudo apt install colord ddcutil i2c-tools` (plus `libxdo-dev` / `libgtk-3-dev` / `libxcb-*` if needed by `eframe`/`winit`)
- **openSUSE:** `sudo zypper install colord ddcutil i2c-tools`
- Ensure your user has permission to access `/dev/i2c-*` (usually `sudo usermod -aG i2c $USER`) for DDC/CI hardware control.

## Running

```bash
cd tools/color-matcher
cargo run --release
```

1. Select your **Reference Monitor** in the dashboard.
2. Scan the **QR code** (or open the `https://<ip>:8443` URL) on your phone and accept the self-signed certificate prompt.
3. Frame **all monitors** in your phone's rear camera and tap **Start Streaming**.
4. Click **Show Test Patterns** to verify all monitors are detected (cyan/green boxes in the live preview), then click **Start Auto-Calibration**.

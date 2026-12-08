# OpenAIO

**OpenAIO** is a high-performance, native open-source peripheral and audio control center for Windows 11 written in Rust (`eframe` / `egui` + `glow`). It replaces bloated background vendor suites with a single lightweight native executable (`open-aio.exe`), a diagnostic CLI (`open-aio-cli.exe`), live system & I/O performance metrics, a Driver & Firmware Update Center, and an extensible C-ABI DLL plugin system.

Dual-licensed under **MIT OR Apache-2.0**.

---

## Supported Hardware & Advanced Capabilities

| Hardware | Driver / Transport | Supported Configuration & Advanced Options |
|---|---|---|
| **NuPhy Field75 HE V2 75%** (`19F5:FE70`, plus Air60 HE / Air75 HE / Halo65 HE) | `nuphy_he` — Persistent 64-byte Hall-Effect Raw HID handle (`if=1, usage_page=0x0001:0x0000`) | Live firmware/build & active hardware mode (`M1`/`M2`/`M3`) readout, magnetic switch identification, Quick HE profiles (Competitive FPS, WASD Hybrid, Balanced Gaming, Precision Typing), Global & **Per-Key Hall-Effect Inspector** (Normal / Rapid Trigger / Continuous RT, `0.10–3.30 mm` actuation, **4.0 mm stem travel diagram**, `0.05–2.00 mm` sensitivity, top & bottom deadzones, one-click **Group Macros**: `WASD`, `FPS Cluster`, `1-6`, `Modifiers`, `Arrows`, `All Keys`), 4-layer keymap remapping (`MO(0)..MO(3)`, `F13-F24`, Numpad, Media), automatic travel + keymap JSON backups (`%APPDATA%\OpenAIO\backups\`) with read-back verification |
| **Razer DeathAdder V3 Pro** (`1532:00B7`, plus Viper V3 Pro, Basilisk V3 Pro & generic Razer mice) | `razer` — Persistent Win32 zero-access HID (`hid_win`) + `650 µs` spin-wait feature transaction | Locked or independent X/Y DPI (`100–30,000`) with quick DPI pills + `-50/+50` steppers + 8-game **eDPI & Target cm/360° Solver**, onboard DPI stage count (`1–5`), active stage selector, Cycle Next Stage & per-stage DPI (`Stage 1–5`), polling rate (`125–8000 Hz` v1 & v2), wireless sleep timeout (`1–15 min`), low-battery warning (`5–30%`), **Windows OS Input** (Enhance Pointer Precision, `1–20` pointer speed, `6/11 + Raw 1:1`, wheel scroll lines `1–20`, double-click speed `200–900 ms`), battery %, charging status, serial & firmware readout |
| **Sennheiser HD 58X Jubilee** (150 Ohm Open-Back Headphones) | `hd58x_eq` — Windows Core Audio (WASAPI) + Equalizer APO DSP | Output endpoint selector, volume + **Safe Hearing Volume Cap** (`20–100%`), mute, stereo L/R balance (`-100..+100%`), stream format readout, color-graded live peak meter, built-in **Oratory1990 Harman Target** 10-band Parametric EQ + **Quick Bass/Treble Shelves**, **Acoustic Crossfeed** & **Reverse Stereo (Swap L/R)**, **Auto Preamp Headroom** anti-clipping, interactive Biquad EQ editor (`PK`, `LSC`, `HSC`, `HPQ`, `LPQ`, `NO`), AutoEQ `.txt` import/export |
| **The Blue Yeti Nano** (`046D:0AB1`) | `yeti_nano` — Logitech HID++ 2.0 (`0xFF43:0x0702`) + Dual WASAPI + Equalizer APO | Hardware firmware readout via HID++ 2.0 (`DeviceFwVersion`), Microphone input gain, mute, L/R balance, hardware dB range, live mic meter, 3.5mm Headphone monitoring output volume/mute/balance/meter, selectable **High-Pass Rumble Filter** (`off / 60 / 80 / 100 / 120 Hz`), **6.5 kHz De-Esser**, **HF Air Sheen / USB Hiss Roll-Off**, **Mic Preamp** (`-12..=+12 dB`), voice presets (**Broadcast Radio**, **Crisp Voice**, **Desk Boom Cut**, **Custom**), full **Custom Parametric Mic EQ** (`ControlKind::Eq` + `.txt` import/export), and `mmsys.cpl` launcher |
| **Logitech G29 Driving Force Steering Wheel** (`046D:C24F` Native / `046D:C260` PS4 / `046D:C294` Boot) | `logitech_g29` + `oaio_g29_ffb.dll` + `forza_telemetry` — COM `IDirectInputEffectDriver` + `hid-lg4ff` + UDP | Native DirectInput Force Feedback (`oaio_g29_ffb.dll`) with live **Overall Gain** (`10–150%`), **Minimum Force Deadzone Boost** (`0–20%`), **Spring/Damper Scales** & **Force Inversion**; **Forza Horizon 5 Live UDP RPM Tachometer Sync** (`127.0.0.1:5300`) with toggleable Auto-Redline Calibration, selectable redline flash rate (`5/10/15 Hz`), speed units (`MPH`/`km/h`), Sim-Rig Dash, live steering/pedal/button telemetry, quick locks (`270°–900°`), Sim presets & **Standby** auto-apply |
| **VIA / QMK Keyboards** | `via_keyboard` — Persistent 32-byte VIA Raw HID (`0xFF60:0x0061`) | Protocol & firmware info, uptime, RGB Matrix / RGBLight brightness, effect, speed, HSV color + EEPROM save, multi-layer keymap matrix editor (`MO(0..3)`, `F13–F24`, Numpad, Media) |
| **Precision AutoClicker** (Inspired by BlurAutoClicker, simplified) | `autoclicker` — Clean-room Win32 `SendInput` + 1 ms high-resolution timer & cumulative deadline pacing | Accurate `1–500 CPS` speed with presets, Left / Right / Middle / Double-Left / Keyboard Key actions, Toggle or Hold activation, global keyboard + Mouse 4/5 hotkey binding (default `F6`), adjustable `+/- 5–40%` timing jitter, **Hold Duration**, **Start Delay Countdown**, **Max Clicks & Max Duration limits**, **Fixed Screen Coordinates** (+ 3s Cursor Capture), Screen Corner Safe-Stop, and Click Speed Test Pad |
| **System Tray, Auto-Profiles, Themes & Eco Mode** | Win32 System Tray (`tray_win`), Foreground Watcher, USB Scanner & TOML Profiles | **Native Windows System Tray** (Quick profile switch, AutoClicker toggle, Eco Mode, Minimize/Close-to-Tray, `--minimized` boot arg), **Automatic Game/App Profile Switching** (focus detection -> profile auto-load & desktop fallback), **6 UI Themes + 85–140% Zoom + Compact Mode**, configurable hardware poll rate & **Meter FPS (10–60 Hz)**, visual **USB Topology Diagram**, **Activity Log** + 1-click Diagnostic Copy, and Eco RAM trimming |
| **External Plugins** | Dynamic C-ABI Plugin DLLs (`OAIO_PLUGIN_ABI_VERSION = 1`) | Drop compiled `.dll` plugins into `<exe>\plugins\` or `%APPDATA%\OpenAIO\plugins\` |

---

## Building on Windows 11

OpenAIO is **100% pure Rust** (no C/C++ build scripts), compiling cleanly with either GNU/MinGW or MSVC:

### Option A: No-Admin GNU Toolchain
1. Install Rustup and WinLibs MinGW-w64 (user scope, no UAC prompt):
   ```powershell
   winget install --id Rustlang.Rustup -e
   rustup toolchain install stable-x86_64-pc-windows-gnu
   rustup default stable-x86_64-pc-windows-gnu
   winget install --id BrechtSanders.WinLibs.POSIX.MSVCRT -e --scope user
   ```
2. Build release binaries:
   ```powershell
   powershell -ExecutionPolicy Bypass -File .\scripts\build.ps1
   ```

### Option B: MSVC Toolchain
If Visual Studio 2022 C++ Build Tools (`Microsoft.VisualStudio.Workload.VCTools`) are installed:
```powershell
rustup default stable-x86_64-pc-windows-msvc
cargo build --release --workspace
```

### Build Outputs
- `target\release\open-aio.exe` — Native Windows GUI Command Center
- `target\release\open-aio-cli.exe` — Command-line inspection & control utility
- `target\release\example_plugin.dll` — Sample C-ABI plugin (`copy` into `target\release\plugins\` to load)

---

## CLI Usage (`open-aio-cli.exe`)

```powershell
# Show system platform metrics, active profile & online/standby devices (--json supported)
.\target\release\open-aio-cli.exe status
.\target\release\open-aio-cli.exe status --json

# List all raw HID interfaces and recognized Online/Standby devices & controls
.\target\release\open-aio-cli.exe list

# List, apply, or save named hardware profiles from CLI
.\target\release\open-aio-cli.exe profile list
.\target\release\open-aio-cli.exe profile apply Saved
.\target\release\open-aio-cli.exe profile save MyGame

# Display the live USB hub/port hardware topology and port optimization tips
.\target\release\open-aio-cli.exe usb

# Read live hardware values (matches device ID or name substring)
.\target\release\open-aio-cli.exe get nuphy firmware_detail
.\target\release\open-aio-cli.exe get nuphy global_actuation
.\target\release\open-aio-cli.exe get razer dpi
.\target\release\open-aio-cli.exe get yeti studio_status
.\target\release\open-aio-cli.exe get yeti highpass_cutoff
.\target\release\open-aio-cli.exe get hd58x eq_preset
.\target\release\open-aio-cli.exe get hd58x crossfeed
.\target\release\open-aio-cli.exe get razer os_pointer_speed
.\target\release\open-aio-cli.exe get g29 fh5_status
.\target\release\open-aio-cli.exe get g29 active_buttons

# Set a control value (accepts JSON literals or tagged Value JSON)
.\target\release\open-aio-cli.exe set razer dpi 1600
.\target\release\open-aio-cli.exe set g29 sim_preset '"gt_900"'

# Inspect plugin search paths and loaded DLL plugins
.\target\release\open-aio-cli.exe plugins

# Measure real hardware round-trip latency for every connected device (default 20 samples)
.\target\release\open-aio-cli.exe latency 50
```

---

## Setup & Usage Notes

- **Sennheiser HD 58X Jubilee & Blue Yeti Nano System-Wide EQ:**
  1. Volume, mute, stereo balance, format readout, and 20 Hz live peak meters work immediately out of the box via Windows Core Audio (WASAPI).
  2. To activate system-wide Parametric EQ (including the built-in **Oratory1990 Harman Target** preset for the HD 58X Jubilee and the **80 Hz Rumble Filter** for the Blue Yeti Nano), install [Equalizer APO](https://sourceforge.net/projects/equalizerapo/) and enable your playback/capture endpoints in its Configurator.
  3. OpenAIO safely backs up `config.txt` to `config.txt.open-aio.bak` and writes separate non-destructive include files (`open-aio-hd58x.txt` and `open-aio-yeti-mic.txt`).
- **NuPhy Field75 HE V2 Safety & Backups:**
  - OpenAIO enforces a strict command whitelist (`[3, 4, 7, 8, 9, 160, 161]`) so factory-reset, calibration, and bootloader commands can never be sent accidentally.
  - Before the first write in a session, OpenAIO automatically saves a full onboard JSON snapshot in `%APPDATA%\OpenAIO\backups\` and verifies every written chunk via read-back.
- **Logitech G29 PS3 vs. PS4 Switch & Standby Mode:**
  - Without Logitech G HUB running, setting the top wheel switch to **PS4** enumerates the G29 as `046D:C260` (DualShock-4 HID compatibility mode), while setting the switch to **PS3** exposes the direct `hid-lg4ff` interface (`046D:C24F` / `046D:C294`) required for vendor-free 900° rotation range locking, autocenter spring, and RPM LEDs.
  - OpenAIO detects all three USB modes (`046D:C24F`, `046D:C260`, `046D:C294`) plus `[Standby]` when unplugged under a single unified profile (`g29:logitech-g29`) and automatically applies your saved rotation range and autocenter spring whenever `046D:C24F` becomes active.
- **Logitech G29 Native DirectInput Force Feedback (`oaio_g29_ffb.dll`):**
  - OpenAIO includes a standalone 64-bit Windows COM `IDirectInputEffectDriver` implementation (`CLSID {1ED6DDBB-0401-4498-A093-7D249203200C}`) installed automatically to `%APPDATA%\OpenAIO\drivers\oaio_g29_ffb.dll` and registered under `HKCU` — restoring Constant, Ramp, Periodic (`Sine`/`Square`/`Triangle`/`Sawtooth`), Spring, Damper, Inertia, and Friction effects in DirectInput games (including **Forza Horizon 5**) without needing Logitech G HUB.
  - Use **Release Desktop Centering Spring** before launching games if desktop autocentering was left enabled. Restart any already-open game once after first installing the FFB driver.
- **Forza Horizon 5 RPM Tachometer Sync:**
  - In Forza Horizon 5, open **Settings -> HUD & Gameplay -> Data Out** and set **Data Out = On**, **Data Out IP Address = `127.0.0.1`**, **Data Out IP Port = `5300`**, and **Data Out Packet Format = `Dash`** (note that FH5 pauses UDP output while in menus or Alt-Tabbed).
  - OpenAIO uses write-shared HID access (`GENERIC_WRITE`) so shift LED updates keep working even while a game holds DirectInput exclusive access, and automatically learns each car's true rev-limit redline (`Auto-Redline Calibration`). Use **Simulate RPM Sweep** on the Sim-Rig Dash card to verify your LEDs anytime.
- **Multi-Profiles, Confirmations, Eco Mode & Windows OS Input Controls:**
  - Switch, save, or delete named profiles directly from the sidebar or export/import full configurations as `.toml` files in **Settings & Plugins**.
  - **Low Background Footprint (Eco Mode)** is enabled by default: when unfocused or minimized, OpenAIO pauses background polling and trims unused resident pages (`K32EmptyWorkingSet`), while re-using wireless battery polls for latency updates instead of waking 2.4 GHz mice twice.
  - **Setting Confirmations & Current Readouts:** Every device page shows a **Current Active Settings** summary, inline `[Current: ...]` tags, and an optional pre-apply confirmation dialog (`Current -> New`) followed by a hardware-verified `[Confirmed: ...]` badge.
  - **Mouse Input Poll vs. Command RTT:** Mouse motion uses a 1-way USB Interrupt IN stream (`1.00 ms` at `1000 Hz`, `0.125 ms` at `8000 Hz`), whereas the latency column measures 2-way HID/RF config round-trip time (`battery` queries over the 2.4 GHz dongle).
  - Windows OS Competitive Input controls (`os_mouse_accel`, `os_pointer_speed`, `os_apply_raw_1to1`) apply immediately via Win32 `SystemParametersInfoW` and are intentionally excluded from persisted hardware profiles.
- **Settings Storage:** Saved per-device configs and named profiles live in `%APPDATA%\OpenAIO\settings.toml`.

---

## Documentation

- [docs/PLUGINS.md](docs/PLUGINS.md) — Writing Rust or C dynamic plugins (`OAIO_PLUGIN_ABI_VERSION = 1`)
- [docs/PROTOCOLS.md](docs/PROTOCOLS.md) — Hardware HID packet layouts, DSP biquads, and open-source protocol credits

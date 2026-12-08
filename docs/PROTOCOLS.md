# Hardware Protocols, DSP & Credits

OpenAIO builds on clean-room protocol documentation, open-source community research, and public acoustic measurements:

- **NuPhy Hall-Effect USB Protocol:** Inspired by and verified against [yoshintame/nuphyctl](https://github.com/yoshintame/nuphyctl) (MIT License) for NuPhy HE 64-byte packet framing, XOR reply obfuscation, and 8-byte magnetic travel record bitfields.
- **Razer USB HID Protocol:** [openrazer](https://github.com/openrazer/openrazer) reference documentation of Razer 90-byte feature reports (OpenAIO's Rust implementation is written from scratch).
- **Logitech G29 Wheel Commands:** Linux kernel `hid-lg4ff` driver (`drivers/hid/hid-lg4ff.c`).
- **Logitech / Blue HID++ 2.0:** Community HID++ 2.0 specification (`IRoot` `0x0000`, `IFeatureSet` `0x0001`, `DeviceFwVersion` `0x0003`) as documented by [pwr-Solaar/Solaar](https://github.com/pwr-Solaar/Solaar).
- **Sennheiser HD 58X Jubilee Acoustic Target:** Public Harman Over-Ear 2018 Parametric EQ measurements by **oratory1990** / [jaakkopasanen/AutoEq](https://github.com/jaakkopasanen/AutoEq).
- **VIA Keyboard Protocol:** [VIA Specification](https://www.caniusevia.com/docs/specification) and QMK `via.c` raw HID (`0xFF60:0x0061`).
- **Audio & Parametric EQ:** Microsoft Windows Core Audio (`IMMDeviceEnumerator`, `IAudioEndpointVolume`, `IAudioMeterInformation`) and [Equalizer APO](https://sourceforge.net/projects/equalizerapo/).

---

## 1. NuPhy Hall-Effect 64-Byte Protocol (`crates/oaio-drivers/src/nuphy_he.rs`)

NuPhy HE keyboards (such as the **Field75 HE V2**, `19F5:FE70`) expose a vendor control collection on `interface = 1, usage_page = 0x0001, usage = 0x0000`.

### Persistent Raw HID Session
`NuPhyHeDevice` caches its `hidapi::HidApi` instance and opened `HidDevice` handle inside `with_dev()` across calls, automatically reopening the handle only on I/O errors so Global & Per-Key Hall-Effect reads/writes avoid repeated HID enumeration overhead.

### Framing & Checksum
- **Host Request (64 bytes, prefixed with report ID `0x00` for `hidapi::write`):**
  - `pkt[0] = 0x55` (`FLAG_HOST`)
  - `pkt[1] = cmd`
  - `pkt[2] = 0x00`
  - `pkt[3] = wrapping_sum(pkt[4..64])`
  - `pkt[4] = len` (up to `56` payload bytes per chunk)
  - `pkt[5..=6] = addr` (`u16` little-endian byte offset into region)
  - `pkt[7] = 0x00`
  - `pkt[8..8 + data.len()] = data`
- **Device Reply (64 bytes):**
  - `reply[0] == 0xAA` (`FLAG_REPLY`), `reply[1] == cmd`
  - `reply[3] == wrapping_sum(reply[4..64])`
  - Payload bytes `reply[8..8 + n]` are XOR-masked with `key = reply[2]`.

### Strict Safety Whitelist
OpenAIO refuses to construct or transmit any command outside `[3, 4, 7, 8, 9, 160, 161]`:
- `3` (`CMD_GET_INFO`): BCD firmware version (`u16` LE) + ASCII build timestamp.
- `4` (`CMD_GET_BASE`): Active hardware mode (`0..=2` -> `M1..M3`) and layer count.
- `7` (`CMD_GET_DEFAULT_MATRIX`): Factory key matrix (`128 × 3` bytes on Layer 0 used to label physical keys).
- `8` / `9` (`CMD_GET_MATRIX` / `CMD_SET_MATRIX`): User keymap (`3 modes × 4 layers × 512 bytes`, writable key actions in `0..384` of each layer).
- `160` / `161` (`CMD_GET_TRAVEL` / `CMD_SET_TRAVEL`): Magnetic switch travel table (`3 modes × 128 slots × 8 bytes = 3072 bytes`).

### 8-Byte `TravelRecord` Bit Layout
- `word(0)` (`bytes 0..=1` LE):
  - `bits 0..=3`: Switch type ID (`0` Jade, `1` Jade Pro, `2` Low-Profile Jade, `3` Low-Profile Jade Pro)
  - `bits 4..=7`: Trigger mode (`0` Normal, `1` Rapid Trigger, `2` Continuous Rapid Trigger)
  - `bits 8..=14`: Top deadzone (`0..=127`, `10 µm` steps; `0x7F` flag in byte 1 bit 7 = zero deadzone)
- `word(2)` (`bytes 2..=3` LE):
  - `bits 0..=8`: Actuation point (`(raw + 1) × 10 µm`)
  - `bits 9..=15`: Bottom deadzone (`0..=127`, `10 µm` steps; bit 15 = zero deadzone)
- `word(4)` (`bytes 4..=5` LE): `bits 0..=8` = Rapid Trigger press sensitivity (`(raw + 1) × 10 µm`)
- `word(6)` (`bytes 6..=7` LE): `bits 0..=8` = Rapid Trigger release sensitivity (`(raw + 1) × 10 µm`)

---

## 2. Razer 90-Byte Feature Report (`crates/oaio-drivers/src/razer.rs`)

Opened via Win32 `CreateFileW` (`dwDesiredAccess = 0`) + `HidD_SetFeature` / `HidD_GetFeature` (91-byte buffer = report ID `0x00` + 90-byte payload, `crc = XOR(bytes[2..=87])`, `transaction_id = 0x1F` on DeathAdder V3 Pro `1532:00B7`). `RazerDevice` keeps its `WinHidDevice` handle persistent across calls (reopening automatically on I/O failure), uses a `650 µs` CPU spin-wait (`spin_loop`) before the initial `HidD_GetFeature` poll, and uses `thread::yield_now()` + `450 µs` micro-waits for the first ~3.3 ms on `STATUS_BUSY` (avoiding Windows' ~15.6 ms `thread::sleep` scheduler quantum on 2.4 GHz wireless RF replies). Note that 2-way HID/RF feature transactions measure config RTT, whereas pointer movement uses 1-way USB Interrupt IN endpoints (`1.00 ms` at `1000 Hz`):

- **Firmware (`0x00`, `0x81`, size `0x02`):** `args[0..=1]` = `major, minor`.
- **Serial (`0x00`, `0x82`, size `0x16`):** 22-byte ASCII serial.
- **Active DPI X/Y (`0x04`, `0x85` / `0x05`, size `0x07`):** `[varstore, x_hi, x_lo, y_hi, y_lo, 0, 0]`.
- **Onboard DPI Stages (`0x04`, `0x86` / `0x06`, size `0x26`):** `[varstore=0x01, active_stage (1-based), count (1..=5), (stage_id, x_be16, y_be16, 0x0000) × count]`.
- **Polling Rate v1 (`0x00`, `0x85` / `0x05`) & v2 (`0x00`, `0xC0` / `0x40`):** Supports standard (`125/500/1000 Hz`) and HyperPolling (`2000/4000/8000 Hz` codes `0x04`/`0x02`/`0x01` on `0x40`).
- **Battery (`0x07`, `0x80`) & Charging (`0x07`, `0x84`):** `args[1]` (`0..=255` scaled to `0..=100%`).
- **Wireless Idle Timeout (`0x07`, `0x83` / `0x03`, size `0x02`):** `u16` big-endian seconds (`60..=900 s`).
- **Low-Battery Threshold (`0x07`, `0x81` / `0x01`, size `0x01`):** `0..=255` scaled percentage (`5..=30%`).
- **Windows OS Competitive Input (`os_*`):** Directly queries/sets Win32 `SystemParametersInfoW` (`SPI_GETMOUSE` / `SPI_SETMOUSE` Enhance Pointer Precision and `SPI_GETMOUSESPEED` / `SPI_SETMOUSESPEED` `1..=20`); excluded from hardware profile persistence so user Windows pointer settings are never unexpectedly overwritten on startup.

---

## 3. Blue Yeti Nano HID++ 2.0 & Core Audio (`crates/oaio-drivers/src/yeti_nano.rs`)

The **Blue Yeti Nano (`046D:0AB1`)** exposes Logitech HID++ 2.0 long reports (`20` bytes, report ID `0x11`, device index `0xFF`) on `usage_page = 0xFF43, usage = 0x0702`:
- `IRoot::GetFeature(0x0003)` resolves the feature index for `DeviceFwVersion`, which returns the hardware MCU firmware version (e.g. `v4.10`).
- Audio capture (`Microphone (Yeti Nano)`) and zero-latency 3.5mm monitoring playback (`Speakers (Yeti Nano)`) are controlled via Windows Core Audio (`IAudioEndpointVolume` per-channel L/R dB & scalar controls + `IAudioMeterInformation` 20 Hz peak meters) alongside Equalizer APO capture-chain filters (`open-aio-yeti-mic.txt`): selectable high-pass rumble cutoff (`off`, `60`, `80`, `100`, `120 Hz`), optional `6500 Hz` De-Esser notch, and mic preamp gain (`-12..=+12 dB`).

---

## 4. Sennheiser HD 58X Jubilee & Equalizer APO (`crates/oaio-drivers/src/eq_apo.rs`)

- Combines WASAPI output control (endpoint selection, volume, mute, stereo L/R balance, format inspection, 20 Hz output meter) with Equalizer APO configuration generation (`open-aio-hd58x.txt`), including optional acoustic **Crossfeed** (`Copy:` rules for `subtle`, `studio`, and `mono`) and automatic anti-clipping **Auto Preamp Headroom** compensation.
- Renders exact Robert Bristow-Johnson (RBJ) Audio EQ Cookbook biquad magnitude curves at 48 kHz in the GUI (`crates/oaio-app/src/eq_plot.rs`) for Peaking (`PK`), Low-Shelf (`LSC`), High-Shelf (`HSC`), and High-Pass (`HPQ`) filters.

---

## 5. Logitech G29 (`046D:C24F` / `046D:C260` / `046D:C294`, `crates/oaio-drivers/src/logitech_g29.rs`)

Supports Native FFB mode (`046D:C24F`), PS4 DualShock-4 HID mode (`046D:C260`, firmware read via `bcdDevice` e.g. `0x8900` -> `v89.00`), and DF-EX compatibility boot mode (`046D:C294`).

7-byte `hid-lg4ff` output reports (prefixed with report ID `0x00` on `046D:C24F` / `046D:C294`):
- **Mode Switch (`EXT_CMD9` -> Native G29 `046D:C24F`):** `[0xF8, 0x0A, 0, 0, 0, 0, 0]` followed by `[0xF8, 0x09, 0x05, 0x01, 0x01, 0, 0]`
- **Set Rotation Range (`40–900°`):** `[0xF8, 0x81, range & 0xFF, range >> 8, 0x00, 0x00, 0x00]`
- **Disable Autocenter:** `[0xF5, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]`
- **Enable & Set Autocenter:** `[0xFE, 0x0D, k1, k2, clip, 0x00, 0x00]` followed by `[0x14, 0x00, ...]`
- **Stop All Active Forces:** `[0xF3, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]`
- **Set Rev Indicator LEDs (`mask` in `0x00..=0x1F`):** `[0xF8, 0x12, mask & 0x1F, 0x00, 0x00, 0x00, 0x01]`
- **Live Telemetry:** Non-blocking reads parse 16-bit steering (`bytes 4..=5`), buttons/paddles/D-pad (`bytes 1..=3`), and inverted 8-bit pedals (`bytes 6..=8`) in `046D:C24F`, and Report ID `0x01` steering (`byte 1`) + L2/R2 pedals (`bytes 8..=9`) in `046D:C260`.
- **DirectInput COM Force Feedback Driver (`crates/oaio-g29-ffb/src/lib.rs`):** Implements `IDirectInputEffectDriver` (`CLSID {1ED6DDBB-0401-4498-A093-7D249203200C}`) in pure Rust (`oaio_g29_ffb.dll`), translating DirectInput Constant/Ramp/Periodic effects onto slot 0 (`0x11`/`0x1C`) and Spring/Damper/Inertia/Friction conditional effects onto slots 1–3 (`0x0B`/`0x0C`/`0x0E`) via `WriteFile` (`GENERIC_WRITE`, `FILE_SHARE_READ | FILE_SHARE_WRITE`) so FFB and OpenAIO's shift LED sync coexist concurrently under `DISCL_EXCLUSIVE`.

---

## 6. Forza Horizon 5 UDP Telemetry Sync (`crates/oaio-drivers/src/forza_telemetry.rs`)

- **Listener:** Background UDP thread bound to `0.0.0.0:<port>` (default `5300`) when sync is enabled, supporting Forza **Horizon Dash (`324` bytes)**, **Motorsport 7 Dash (`311` bytes)**, and **Sled (`232` bytes)** formats.
- **FH5 Dash Offsets (little-endian):** `IsRaceOn` (`0`, `i32`), `EngineMaxRpm` (`8`, `f32`), `EngineIdleRpm` (`12`, `f32`), `CurrentEngineRpm` (`16`, `f32`), `Speed` (`244`, `f32` m/s), `Power` (`248`, `f32` watts), `Accel` (`315`, `u8`), `Brake` (`316`, `u8`), `Clutch` (`317`, `u8`), `Gear` (`319`, `u8`).
- **RPM-to-LED Mapping:** Normalized RPM percentage within configurable `[fh5_start_pct .. fh5_redline_pct]` illuminates `0..=5` LEDs (`0x00..=0x1F`) on `046D:C24F MI_00`, with optional 10 Hz shift-point blink at redline and built-in non-blocking Simulated Rev Sweep testing.

---

## 7. VIA Raw HID (`0xFF60:0x0061`, `crates/oaio-drivers/src/via_keyboard.rs`)

32-byte raw HID packets (`0x01` protocol version, `0x02` uptime/firmware, `0x11` layer count, `0x04`/`0x05` get/set big-endian `u16` keycode, `0x07`/`0x08`/`0x09` RGB Matrix / RGBLight controls).

---

## 8. USB Registry Topology & Eco Power Management (`system_info.rs`, `manager.rs`)

- **USB Topology (`collect_usb_topology`):** Reads active PnP instance lists under `HKLM\SYSTEM\CurrentControlSet\Services\{USBHUB3, usbccgp, HidUsb, BTHUSB, USBSTOR, WinUsb, usbaudio}\Enum` and correlates parent `LocationInformation` (`Port_#XXXX.Hub_#YYYY`) with composite interface locations (`0010.0000.0000.PPP...`) in `< 1 ms` with zero admin elevation.
- **Eco Footprint:** `DeviceManager` adapts rescan (`6 s / 10 s / 20 s`), device poll (`30 s / 60 s`), meter watch (`50 ms / 200 ms`), and latency probing to viewport visibility & focus, while `trim_process_working_set()` (`K32EmptyWorkingSet`) trims startup/minimized working-set pages.

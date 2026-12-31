# Clipash — Architecture Specification v3.1 (Frozen)

Ultra-lightweight, zero-bloat Windows replay-buffer clip recorder written in Rust.

## 0. Frozen Scope & Engineering Expectations

- **Color / HDR:** SDR-only (8-bit `NV12`, BT.709) in Phases 1–3.
  - **V2 Decision — Option (b):** If the target monitor runs in HDR (`R16G16B16A16_FLOAT` / `DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020`), Clipash rejects/pauses capture on that monitor and displays an explicit tray warning rather than passing an incompatible format to `ID3D11VideoProcessor`. GPU HDR→SDR tonemapping / 10-bit `P010` HEVC is deferred to Phase 4.
- **Codecs:** **H.264** (universal compatibility) and **HEVC / H.265** (recommended for 1440p/4K). **AV1** is deferred (experimental future flag only).
- **UI & Binary Size:** Pure Win32 native (`Shell_NotifyIconW`, context menu, native toast notifications) + `config.toml` hot-reload + minimal Win32 settings dialog in Phase 4. **No** Electron, Chromium, `egui`, `wgpu`, or `winit`. Release target: **≤ 5 MB** binary.
- **Anti-Cheat Posture (Honest Statement):** Clipash never injects DLLs or reads game process memory, avoiding the primary detection vector used against hooks/overlays. This is **not** a "0% ban risk" guarantee — future anti-cheat policies could flag any screen-capture API.
- **DRM / HDCP Limitation (M6):** Protected content (DRM/HDCP) renders black by OS design and cannot be bypassed.
- **Realistic Memory Expectations:**
  - **Idle** (no active game, D3D11/MF torn down): ~15–25 MB RAM, 0% GPU.
  - **Active recording:** ~45–75 MB base RAM + ring buffer payload (e.g., +95–115 MB for 30 s 1080p60 @ 25 Mbps; +150–185 MB for 30 s 1440p60 @ 45 Mbps; up to +300 MB for 30 s 4K60 @ 80 Mbps).
- **Audio/Video Sync SLO:** Target **< 15 ms** error across video ↔ game audio ↔ microphone, validated with the automated flash + 1 kHz impulse harness in Section 7.

---

## 1. Master Clock & Time Types (`src/clock.rs`) — [B1, B4]

`QueryPerformanceFrequency` is queried once at startup in `main()`. Clipash never assumes QPF equals 10 MHz.

Distinct newtypes prevent unit confusion at compile time:

| Windows API | Unit per Microsoft Learn | Clipash Type | Conversion |
|---|---|---|---|
| `QueryPerformanceCounter()` | Raw QPC ticks | `QpcTicks(i64)` | `qpc_to_hns(ticks, qpf)` |
| `DXGI_OUTDUPL_FRAME_INFO::LastPresentTime` | Raw QPC ticks | `QpcTicks(i64)` | `qpc_to_hns(ticks, qpf)` |
| `IAudioCaptureClient::GetBuffer` (`pu64QPCPosition`) | 100 ns units (MS Learn) | `HnsTimestamp(i64)` | Already HNS |
| `WGC::Direct3D11CaptureFrame::SystemRelativeTime` | 100 ns (`TimeSpan`) | `HnsTimestamp(i64)` | Already HNS |

Conversion uses `i128` intermediate math when `qpf != 10_000_000`:

```text
if qpf == 10_000_000 { ticks } else { (ticks as i128 * 10_000_000 / qpf as i128) as i64 }
```

Unit tests cover `qpf = 10_000_000`, `3_579_545`, `14_318_180`, and `24_000_000`, multi-year uptime overflow safety, delta calculation, and live clock monotonicity.

---

## 2. OS-Gated Video Capture & Recovery — [I1, M4, M6]

Backend selection uses OS build (`RtlGetVersion`) and DXGI adapter topology:

| Environment | Primary Backend | Notes |
|---|---|---|
| **Windows 11 22H2+ (build ≥ 22621)** | **WGC Display** | Supports `IsBorderRequired = false` (no yellow border) and `MinUpdateInterval`; works on Optimus laptops |
| **Windows 10 (< 22000) & Win11 21H2 (22000–22620)** | **DXGI Desktop Duplication** | Pull-based at the 60 Hz pacer tick (no wasted frames, no yellow border) |
| **Win10 Optimus fallback (`DXGI_ERROR_UNSUPPORTED`)** | **WGC Display** | Emits tray notice that Win10 enforces the yellow capture border |

### WGC Guards (Win11 22H2+)
- **Yellow Border:** Check `ApiInformation::IsPropertyPresent(..., "IsBorderRequired")` → `SetIsBorderRequired(false)`.
- **`MinUpdateInterval = 0.85 × target_period` (I1):** At 60 fps (`14.1 ms` ≈ 70.9 Hz), WGC fires slightly faster than the 60 Hz CFR pacer so the pacer always finds a fresh frame (zero accidental duplicates, capture latency bounded to 0–14 ms). `MinUpdateInterval` is a **compositor hint**; if DWM ignores it, the pacer cleanly drops excess frames.
- **Initial Stall Guard (100–500 ms):** Record `session_start_hns` right before `StartCapture()`. Discard frames where `SystemRelativeTime <= session_start_hns` or `ContentSize == (0, 0)`. Arm the pacer and ring buffer only after the first valid frame.

### Encoding Pipeline
- `ID3D11VideoProcessor` converts `BGRA8` → `NV12` (BT.709) on the GPU (zero-copy).
- **CFR 60 fps pacer** via high-resolution waitable timer + master clock (reuses last GPU texture if game drops below 60 fps).
- **0 B-frames** (`PTS == DTS`), **GOP = 1 s** (IDR every 1 s).
- **Lazy Encoder Probe & Cache (B3):** Do not instantiate D3D11/MFT at app startup. Probe on the capture thread upon first detected game and cache results in `%LOCALAPPDATA%\Clipash\encoder_profile.json` keyed by `(AdapterLuid, DriverVersion, OsBuild, VideoCodec)`.

### Recovery (M4)
- Unified state machine handles `DXGI_ERROR_ACCESS_LOST`, `DXGI_ERROR_DEVICE_REMOVED`, and `DXGI_ERROR_DEVICE_RESET` by tearing down and rebuilding D3D11/capture/encoder cleanly and notifying the tray if the buffer was reset.

---

## 3. Game Detector, Multi-Monitor & Ring Freeze — [B2, I6, I8, I9, M2, M5, A1, A5, A6]

- **Event-Driven Detection (I9):** `SetWinEventHook(EVENT_SYSTEM_FOREGROUND)` triggers immediate re-evaluation on focus changes. Full `EnumWindows` sweep runs only on foreground change or a 5 s fallback timer.
- **Modes:** `auto` (default) | `always_on` | `paused`; `monitor = "auto" | index`.
- **Blacklist (M2):** `chrome.exe`, `msedge.exe`, `firefox.exe`, `brave.exe`, `opera.exe`, `vlc.exe`, `mpv.exe`, `PotPlayer*`, `explorer.exe`, `ApplicationFrameHost.exe`, `Discord.exe`, `obs64.exe`, `SearchApp.exe`, `ShellExperienceHost.exe`, `StartMenuExperienceHost.exe`, `LockApp.exe`, `TextInputHost.exe`, `steamwebhelper.exe`, `GameBar.exe`, `GameBarFTServer.exe`.
- **PDH GPU Heuristic (I6):** Expand wildcards via `PdhExpandWildCardPathW`, summing `engtype_3D` + `engtype_Compute` **across all adapters** for Optimus laptops. `gpu_3d_threshold` (default `8.0`) is configurable. If PDH fails, fall back to `fullscreen/borderless ≥ 95% && !blacklisted`.
- **Launcher vs Game Resolution (I8):** Use `CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS)` when the fullscreen PID belongs to a known launcher/wrapper to inspect child processes for `FileDescription`.
- **`FileDescription` & NTFS Sanitization (A5, A6):**
  - Decode UTF-16 via `String::from_utf16_lossy(...)`, replacing `U+FFFD` with `'_'`.
  - Replace `<>:"/\|?*` and `0x00..=0x1F` with `'_'`.
  - Strip trailing dots and spaces.
  - Prefix reserved Windows names (`CON`, `PRN`, `AUX`, `NUL`, `COM1`–`COM9`, `LPT1`–`LPT9`, with or without extension) with `'_'`.
  - Truncate slug to 64 chars; empty fallback = `"Game"`.
- **Occlusion Freeze Criterion (B2, M5, A1):**
  - Freeze `active_ring` immediately (stop capture and `push_back` → 0% GPU) on game exit, minimize, **or occlusion** (foreground window is on the same `HMONITOR` as the game window and is not the game).
  - Retain the frozen ring in RAM for `clip_duration` seconds before transitioning to full Idle. Clipping 25 s after closing/alt-tabbing returns pure gameplay, not desktop filler.

---

## 4. Generational Ring Buffer & Resolution Change — [I3, I4, I7, I14]

- **Single Lock (I14):** `Mutex<RingManager>` holds `{ active_ring, previous_ring, frozen_until }`. Normal pushes take < 500 ns. Snapshots clone only `Arc<[u8]>` packet handles (< 1.5 ms) into an immutable `ClipSnapshot` sent to the `MuxerWorker` thread.
- **Keyframe Selection (I4):** Select the latest IDR keyframe with `qpc <= T_now - clip_duration` (fallback to oldest IDR if buffer < `clip_duration`), ensuring clips are never shorter than requested (~0–1 s margin).
- **Resolution Change Policy (I3, I7):**
  - Freeze old `active_ring` as `previous_ring` (capped at `min(clip_duration, 60 s)`).
  - On hotkey: if `active_ring >= 10 s`, save `active_ring` (tray notice: reduced duration). If `active_ring < 10 s` and `previous_ring` is valid, save `previous_ring` (tray notice: previous resolution).
  - **Early Drop (I7):** Once `active_ring` reaches **10 s**, drop `previous_ring` immediately (10 s max double-RAM window). Concatenating old+new resolutions is out of scope for V1.

---

## 5. Multi-Track Audio & Cached Priming — [B3, I5, A3, A4]

- **WASAPI Loopback (Track 1) + Optional Mic (Track 2):**
  - Loopback flags: `AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY`, requesting `48_000 Hz, 2ch Stereo, IEEE Float32` (A3), with an ITU-R BS.775 software downmix fallback if a driver rejects `AUTOCONVERTPCM`.
  - Silence Filler inserts exact PCM silence across gaps in `pu64QPCPosition` (which is already `HnsTimestamp`).
- **Device Recovery (I5):** `IMMNotificationClient` handles all three events: `AUDCLNT_E_DEVICE_INVALIDATED`, `OnDefaultDeviceChanged`, and `OnDeviceStateChanged`. Recreates the WASAPI client cleanly while preserving prior ring packets.
- **Cached AAC Priming (B3):** Measure per-track AAC priming (~2112 samples @ 48 kHz) once and cache in `encoder_profile.json` keyed by `(OsBuild, AudioCodec, SampleRate, Channels)`.
- **Per-Track Sync:** Start each audio track from the last packet with `qpc <= T_0` (MDCT warm-up) and write per-track `elst` (`media_time = priming_samples_k + sub_frame_offset_k`, or empty edit `-1` if track started late) plus `sgpd`/`sbgp` (`roll`, `distance = -1`).

---

## 6. Hand-Rolled ISO-BMFF Muxer, Hotkeys, Config & Disk — [I2, I10, I11, I13, M1, M3, M8, A2, A4]

- **ISO-BMFF Writer (`src/muxer.rs`):** Hand-rolled (~700–900 LOC), no incomplete third-party MP4 crates.
  - 2-pass in-memory faststart (`ftyp` + `moov` + `mdat`), single sequential write to disk.
  - ~500 ms interleaved chunks across video and audio tracks.
  - **Offset Table (M1):** `stco` (32-bit) when `mdat_data_start + mdat_size < 4 GiB`; auto-promote to `co64` when `>= 4 GiB`.
  - Boxes: `colr` (`nclx` BT.709), `stss` (1-based IDR indices), `elst` per track, `roll` for AAC, no `ctts` (0 B-frames ⇒ `PTS == DTS`).
- **Hotkeys (I2):**
  - Primary: `RegisterHotKey`, explicitly handling `ERROR_HOTKEY_ALREADY_REGISTERED` (tray warning + alternative list).
  - Fallback for aggressive games (`WH_KEYBOARD_LL` / exclusive fullscreen + raw input): optional Raw Input (`WM_INPUT` + `RIDEV_INPUTSINK`) and optional elevated launch via Task Scheduler.
  - "Test Hotkey" action in tray/settings.
- **Config (`config.toml`) (I10, I13, M8, A2, A4):**
  - `hotkey = "Ctrl+Shift+F9"` parsed to `HotkeySpec { modifiers, vk }`.
  - `clip_duration = 30` (range `5..=120` s; technical floor ≥ 2 s for GOP = 1 s).
  - `audio_bitrate_kbps = 192` (range `128..=320`).
  - `video_codec = "auto"` (`"auto" | "h264" | "hevc"`; `"auto"` selects HEVC when `height >= 1440 && probe.hevc_supported`, else H.264).
  - Safe hot-reload (200 ms debounce) retains `last_good_config` on parse/validation errors.
- **Disk Safety & Long Paths (I11, M3):**
  - Pre-flight check: `free_bytes >= snapshot.total_payload_bytes() + 512 MiB`.
  - Atomic write: `.mp4.tmp` → `rename`.
  - `app.manifest` declares `<longPathAware>true</longPathAware>` + `\\?\` path prefixing.

---

## 7. Empirical Verification Gates (V1–V4) & Sync Harness (I12)

- **V1 (Phase 1–2):** Verify boot-relative origin alignment between `WGC::SystemRelativeTime`, `WASAPI::pu64QPCPosition`, and `qpc_to_hns(QPC)` (< 50 ms delta).
- **V2 (Closed):** Option (b) — reject/pause capture on HDR monitors with tray notice.
- **V3 (Phase 1):** Measure actual WGC `FrameArrived` rate at >120 fps to verify DWM honors `MinUpdateInterval` and record CPU/GPU overhead.
- **V4 (Before Phase 4):** Test `RegisterHotKey` vs Raw Input on real elevated / exclusive-fullscreen games per launcher.
- **Sync Harness (I12 — Phase 2 exit gate):** Fullscreen 1-frame white flash + 1 kHz impulse at identical QPC every 1.0 s for 10 s → capture & clip → `ffmpeg` decode to raw RGB + 48 kHz WAV → locate max luminance delta (`t_flash_mid`) and max PCM amplitude (`t_impulse`) → assert `|t_impulse - t_flash_mid| < 15.0 ms` on both game and mic tracks, plus `ffmpeg -v error -i clip.mp4 -f null -` exit code 0.

---

## Phase 1A Implementation Sequence (4 Green Pushes)

1. **Push 1:** `ARCHITECTURE.md`, `.gitignore`, `Cargo.toml` (only `windows` feature used by `clock.rs`), `build.rs`, `app.manifest`, `.github/workflows/ci.yml`, `src/main.rs` stub, `src/clock.rs` + unit tests.
2. **Push 2:** `src/config.rs` (TOML schema, hotkey parser, validation, NTFS sanitization, hot-reload state).
3. **Push 3:** `src/buffer.rs` (`RingState` only — packet storage, keyframe lookup, window trim).
4. **Push 4:** `src/muxer.rs` (hand-rolled ISO-BMFF 2-pass writer + `stco`/`co64` + `elst` + `ffprobe`/`ffmpeg` CI validation).

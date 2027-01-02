<div align="center">

<img src="assets/banner.jpg" alt="ClipAsh Banner" width="760" />

### *El instante antes de que se te escape — sin bloat, sin overlays, sin lag.*

<p>
  <img alt="Rust" src="https://img.shields.io/badge/Rust-Nativo-8E1638?style=for-the-badge&logo=rust&logoColor=F8EEF1&labelColor=240F17" />
  <img alt="Windows 10/11" src="https://img.shields.io/badge/Windows-10%20%2F%2011-8E1638?style=for-the-badge&logo=windows11&logoColor=F8EEF1&labelColor=240F17" />
  <img alt="Zero Electron" src="https://img.shields.io/badge/UI-Win32%20Puro%20(0%20Electron)-8E1638?style=for-the-badge&labelColor=240F17" />
  <img alt="BT.709" src="https://img.shields.io/badge/Color-NV12%20BT.709-8E1638?style=for-the-badge&labelColor=240F17" />
  <img alt="Audio Sync" src="https://img.shields.io/badge/Sync-QPC%20Master%20Clock-D63E66?style=for-the-badge&labelColor=240F17" />
</p>

<p>
  <a href="#-el-manifiesto">Manifiesto</a> ·
  <a href="#-anatomía-de-un-disparo-sincronizado">Arquitectura</a> ·
  <a href="#-perfiles-y-calidad">Perfiles</a> ·
  <a href="#-interfaz-dark-wine">Interfaz</a> ·
  <a href="#-compilación-y-modos-cli">Compilar</a>
</p>

</div>

---

## 🍷 El Manifiesto

Hiciste la jugada de la noche. Pulsas el botón para clipear y… **o el grabador se comió tu RAM, o tu SSD lleva horas reescribiendo video basura, o los disparos salen medio segundo desfasados.**

**ClipAsh** nace para ti y tu escuadrón con una sola obsesión: **ser invisible mientras juegas y quirúrgico cuando pulsas la tecla.**

> **No reescala.** Si juegas en `1080p`, graba `1080p`. Si juegas en `1440p` o `4K`, graba `1:1` nativo.
> **No desgasta tu SSD.** El replay buffer vive en **RAM** (solo paquetes *ya comprimidos*) hasta que decides guardar.
> **No mete bloat.** Cero Chromium, cero `egui`/`wgpu`/`winit`, cero cuentas, cero nube, cero telemetría.

<br />

| | Grabadores clásicos *(Electron + Overlays)* | **ClipAsh** |
| :--- | :--- | :--- |
| **Motor e interfaz** | WebView / Chromium + telemetría + galería | **Rust + Win32 / GDI nativo** *(~0% CPU al cerrar el panel)* |
| **Mientras juegas** | Procesos pesados siempre abiertos | **Búfer circular en RAM** (`RingManager` con `Arc<[u8]>`) |
| **Al hacer Alt+Tab** | Graba el escritorio encima de tu jugada | **Congela el búfer** por oclusión (`0% GPU` al instante) |
| **Contenedor MP4** | Librerías genéricas o faststart inconsistente | **Muxer ISO-BMFF propio** *(2 pasadas, `stco`/`co64`, `elst`, `roll`)* |
| **Sincronía A/V/Mic** | Propensa a deriva o speed-up por VFR | **Reloj maestro QPC + `Silence Filler` + `stts` real** |
| **Inyección en juegos** | Hooks DLL en el proceso del juego | **Sin inyección** *(WGC / DXGI desde fuera del proceso)* |

---

## ⚡ Anatomía de un disparo sincronizado

Los clips se desincronizan cuando video, audio del juego y micrófono corren con relojes distintos, cuando WASAPI deja de emitir paquetes en silencio o cuando el MP4 miente sobre los timestamps. ClipAsh ataca **todas** esas capas a la vez:

```mermaid
flowchart LR
    QPC["Reloj Maestro Único (QPC)"]

    subgraph CAP["Captura Zero-Copy (VRAM)"]
        V["WGC (Win11 22H2+) / DXGI"]
        VP["D3D11 VideoProcessor (BGRA8 → NV12 BT.709)"]
        V --> VP
    end

    subgraph AUD["Audio 48 kHz Estéreo"]
        G["WASAPI Loopback (Juego)"]
        M["WASAPI Capture (Mic opc.)"]
    end

    subgraph ENC["Hardware & Media Foundation"]
        EV["MF H.264 / HEVC (0 B-frames, IDR 1s)"]
        EA["MF AAC-LC (priming cacheado)"]
    end

    RING["RingManager en RAM (active + previous)"]
    MUX["Muxer ISO-BMFF propio (faststart 2 pasadas)"]
    OUT["Clip numero N.mp4"]

    QPC -. "QpcTicks / HnsTimestamp" .-> V
    QPC -. "HnsTimestamp + Silence Filler" .-> G
    QPC -. "HnsTimestamp + Silence Filler" .-> M

    VP --> EV --> RING
    G --> EA --> RING
    M --> EA
    RING -- "Hotkey global (Arc::clone)" --> MUX --> OUT
```

<details>
<summary><b>🔎 Lo que ocurre bajo el capó (sin trucos)</b></summary>

- **Tipos a prueba de errores de unidad (`src/clock.rs`):** `QpcTicks` (`QueryPerformanceCounter`, `DXGI::LastPresentTime`) y `HnsTimestamp` (`WASAPI::pu64QPCPosition`, `WGC::SystemRelativeTime`) son tipos distintos en compilación. Nunca se asume `QPF == 10 MHz` (conversión `i128`).
- **WGC moderno sin borde amarillo (`src/capture/wgc.rs`):** Activa `IsBorderRequired = false` en Win11 22H2+, aplica `MinUpdateInterval = 0.85×` y descarta frames basura durante el stall inicial. En Win10/fallback usa **DXGI Desktop Duplication**.
- **Detección real de juegos (`src/detector.rs`):** `SetWinEventHook(EVENT_SYSTEM_FOREGROUND)` + contadores PDH GPU `3D + Compute` por PID + resolución launcher/proceso hijo. Al minimizar o tapar el juego en el mismo monitor, **congela el ring** para no llenarlo con el escritorio.
- **Audio blindado (`src/audio/wasapi.rs`):** `AUTOCONVERTPCM` a 48 kHz estéreo Float32 (con downmix software ITU-R BS.775 de respaldo), **`Silence Filler`** para huecos en pantalla de carga y reconexión automática con `IMMNotificationClient` ante cambio o desconexión de audífonos.
- **Priming AAC cacheado (`src/encode/`):** Mide y guarda la latencia de priming en `encoder_profile.json` para compensarla por pista en `elst` junto a `sgpd`/`sbgp` (`roll`, `-1`) — *cero chasquido al inicio del clip*.
- **MP4 real y rápido (`src/muxer.rs`):** Escritor ISO-BMFF hecho a mano con `stts` anclado a timestamps reales de QPC (evita aceleraciones `2×`/`3×` y congelamientos), `colr` **BT.709**, `pasp` **1:1**, `stco`/`co64` automático a los 4 GiB, chequeo de disco (`payload + 512 MiB`), rutas largas `\\?\` y escritura atómica `.tmp` → `rename`.

</details>

---

## 🎛️ Perfiles y calidad

ClipAsh adapta el bitrate automáticamente según tu resolución (`1080p` / `1440p` / `4K`) y tasa de cuadros (**`30`, `60`, `120`, `144` o `240 FPS`**):

| Perfil | Enfoque | Bitrate base @ 60 FPS *(1080p / 1440p / 4K)* | Audio AAC-LC |
| :--- | :--- | :--- | :--- |
| **`DaVinci Resolve`** | Color grading, slow-mo y máxima latitud *(H.264 High, 0 B-frames, BT.709 + pasp 1:1)* | `65 / 100 / 150 Mbps` *(escala hasta 240 FPS)* | `320 kbps` |
| **`TikTok HD`** | Subida directa con máxima nitidez *(H.264 High, faststart, BT.709)* | `45 / 75 / 110 Mbps` | `256 kbps` |
| **`Ultra`** *(default)* | Máxima fidelidad NVENC / hardware | `50 / 80 / 120 Mbps` | `256 kbps` |
| **`Equilibrado`** | Calidad sólida con mínimo uso de RAM | `25 / 45 / 75 Mbps` | `192 kbps` |

> **Extra para el escuadrón:** Botón y acción de bandeja **Comprimir último (`<10 MB Discord`)** (`src/compress.rs`) — calcula automáticamente el bitrate exacto según duración usando `ffmpeg`/`ffprobe` para mandar la jugada sin Nitro.

---

## 🎨 Interfaz Dark Wine

Nada de frameworks gigantes para mostrar 6 botones. ClipAsh dibuja un panel **nativo Win32 (`#160A0F` / `#240F17` / `#8E1638` / `#D63E66`)** con barra de título oscura vía DWM, escalado **Per-Monitor DPI v2** y controles *owner-drawn* redondeados:

- **Captura interactiva de hotkey:** pulsa **Cambiar tecla** y presiona tu atajo (default `Ctrl+Shift+F9`; con fallback Raw Input cuando un juego bloquea `WM_HOTKEY`).
- **Presets instantáneos:** `15s`, `30s` o `60s` (rango válido `5–120 s`), persistencia atómica y recarga en caliente en `config.toml`.
- **Botón pulsante `Requisitos`:** ejecuta un escaneo en vivo de tu PC (`src/diagnostics.rs`) — sistema operativo, GPU/D3D11, estado SDR/HDR, encoders H.264/HEVC/AAC, WASAPI/mic, FFmpeg, disco libre y contadores PDH — mostrando únicamente **`OK`** o **`FALTA`** con la solución en una línea.
- **Vive en la bandeja del sistema:** al cerrar la ventana se destruyen los `HWND`s y ClipAsh queda en segundo plano con el icono de la mascota (`assets/clipash.ico`).

---

## 🚀 Compilación y modos CLI

### Requisitos para compilar
- **Windows 10 (build 19041+) / Windows 11** *(recomendado Win11 22H2+ para WGC sin borde amarillo)*
- **Rust stable** (MSVC toolchain)
- **Opcional:** `ffmpeg` + `ffprobe` en `PATH` *(para el compresor Discord `<10 MB`, tests E2E del muxer y el harness de sincronía)*

```powershell
git clone https://github.com/jose-seminario/ClipAsh.git
cd ClipAsh
cargo build --release
```

El binario queda en `target\release\clipash.exe` (`opt-level = 3`, `lto = "thin"`, `codegen-units = 1`, `strip = true`, icono y manifest `<longPathAware>true</longPathAware>` embebidos).

### Flags de línea de comandos (`src/main.rs`)

```powershell
# Abrir directamente el Panel de Control Dark Wine
.\clipash.exe --ui

# Grabar un clip diagnóstico directo
.\clipash.exe --diag-record 5 diag_clip.mp4 auto auto mic 60

# Medir el priming real de AAC-LC MFT en este Windows
.\clipash.exe --probe-priming

# Ejecutar el harness empírico de sincronía (flash 1 frame + impulso 1 kHz)
.\clipash.exe --sync-test 7 sync_test.mp4 auto
```

---

## 🗺️ Mapa del proyecto

```text
ClipAsh/
├── assets/
│   ├── banner.jpg              # Encabezado oficial del README
│   ├── clipash.ico             # Icono embebido en clipash.exe, tray y ventanas
│   └── clipash.png             # Mascota en alta resolución
├── src/
│   ├── main.rs                 # Instancia única, CLI, orquestador y rotación de logs
│   ├── clock.rs                # Reloj maestro QPC y tipos QpcTicks / HnsTimestamp
│   ├── config.rs               # Esquema TOML estricto, presets, hotkeys y sanitización NTFS
│   ├── buffer.rs               # RingState + RingManager generacional (resize + freeze)
│   ├── muxer.rs                # Escritor ISO-BMFF (MP4) propio con faststart y stts QPC
│   ├── detector.rs             # Detección de juegos (WinEventHook + PDH + launcher/hijo)
│   ├── diagnostics.rs          # Escaneo de requisitos del PC (OK / FALTA)
│   ├── compress.rs             # Compresor opcional Discord <10 MB vía ffmpeg
│   ├── hotkey.rs               # RegisterHotKey + fallback Raw Input
│   ├── sync_harness.rs         # Test empírico flash + 1 kHz y medición de priming AAC
│   ├── capture/                # WGC (Win11 22H2+), DXGI fallback y D3D11 VideoProcessor
│   ├── encode/                 # Media Foundation H.264/HEVC + AAC-LC + caché de perfil
│   ├── audio/                  # WASAPI Loopback/Mic, Silence Filler y downmix BS.775
│   └── ui/                     # Bandeja Win32 y Panel Dark Wine (cero crates GUI externos)
├── ARCHITECTURE.md             # Especificación técnica detallada v3.1
├── app.manifest                # PerMonitorV2 DPI, UTF-8, longPathAware, asInvoker
└── build.rs                    # Embebe icono (.ico) y manifest en MSVC
```

---

## 🛡️ Alcance honesto

- **SDR en V1:** El pipeline captura y etiqueta en **8-bit `NV12` BT.709**. Si el monitor tiene HDR activo, ClipAsh avisa en vez de grabar colores quemados.
- **Contenido DRM / HDCP:** Se captura en negro por diseño del sistema operativo.
- **Anti-cheat:** ClipAsh no inyecta DLLs ni lee memoria de procesos de juegos, evitando el vector más habitual de detección, pero no promete "0% riesgo" frente a posibles políticas futuras de un anti-cheat.

---

<div align="center">

<sub>Hecho en Rust puro para jugar sin perder FPS — ni una buena jugada.</sub>

</div>

# RustMixer — Especificación Formal Pre-Código (v2 · Edición Canónica)

> **Fecha de emisión:** 2026-12-17  
> **Estado:** CANÓNICO — reemplaza todo borrador anterior (borrador resumido v1 con Slint 1.18.1 / ringbuf 0.4 / MSRV 1.78 y análisis preliminar de brechas eliminados)  
> **Destinatario directo:** Coding Agent / Desarrollador implementador  
> **Idioma del documento:** Español (documentación)  
> **Idioma del código fuente:** Inglés (ver §6.4)  
> **MSRV:** `1.95` | **Target:** `x86_64-pc-windows-msvc` | **OS mínimo:** Windows 10 build 20348+ / Windows 11

---

## Preámbulo — Cómo usar este documento

Este documento es la **única fuente de verdad** antes de escribir una línea de código. Consolida de forma formal y autocontenida todas las especificaciones necesarias para que un agente de codificación ejecute el proyecto sin ambigüedades:

| Sección | Contenido |
| :--- | :--- |
| **§0** | Decisiones arquitectónicas cerradas — no se improvisa nada |
| **§1** | `Cargo.toml` del workspace completo con versiones exactas verificadas |
| **§2** | `Cargo.toml` de cada crate miembro |
| **§3** | Todos los tipos públicos que cruzan fronteras entre crates |
| **§4** | Política de errores completa |
| **§5** | `build.rs`, `.cargo/config.toml`, manifiesto Windows, `.rc` y notas de assets |
| **§6** | Convenciones: `rustfmt.toml`, Clippy, `unsafe`, idioma, módulos, doc comments y naming |
| **§7** | Árbol completo del repositorio (primer commit) y `.gitignore` |
| **§8** | Stop-List — lo que el agente nunca debe hacer |
| **§9** | Checklist de verificación pre-PR, versiones, métricas de CI/QA y auditoría de seguridad |
| **§10** | Orden de implementación recomendado (Pasos 1 a 9) |
| **§11** | Auditoría técnica de consistencia y correcciones de digitalización/OCR |

> **Regla obligatoria para el agente:** Si algo no está especificado en este documento —o si choca con alguno de los puntos abiertos documentados en **§11**—, **detenerse y preguntar antes de implementar. No inventar ni improvisar.**

---

## §0 — Decisiones arquitectónicas cerradas

Estas decisiones están cerradas. No se reconsideran durante los Products 1 y 2.

### §0.1 — Versiones exactas de dependencias clave

| Crate | Versión fijada | Origen / Fecha | Notas técnicas |
| :--- | :--- | :--- | :--- |
| `windows` | `=0.62.2` | crates.io (2025-10-06) | Umbrella crate. `windows-core` 0.100 existe, pero no hay umbrella $\ge 0.100$ verificada en este baseline. Revisar en Product 3 (ver §11.7). |
| `slint` | `=1.19.1` | crates.io (2026-12-17) | Última estable. MSRV: `1.95`. |
| `slint-build` | `=1.19.1` | crates.io (2026-12-17) | Idéntica versión que `slint`. |
| `ringbuf` | `=0.6.0` | crates.io (~Oct 2026) | Última estable. API: `HeapRb::new(cap)` $\to$ `.split()`. Uso SPSC estricto. |
| `rubato` | `0.16` | crates.io | `SlipResampler` para drift correction. |
| `crossbeam-channel` | `0.5` | crates.io | `bounded(64)` + `try_send`. |
| `parking_lot` | `0.12` | crates.io | `Mutex` / `RwLock` sin poisoning. |
| `once_cell` | `1` | crates.io | Backport de `OnceLock` / `LazyLock`. |
| `serde` | `1` | crates.io | Feature `derive`. |
| `toml` | `0.8` | crates.io | Feature `preserve_order`. |
| `serde_json` | `1` | crates.io | Exportación de perfiles y mensajes IPC JSON. |
| `thiserror` | `2` | crates.io | Crates de librería. |
| `anyhow` | `1` | crates.io | Binarios (feature `backtrace`). |
| `tracing` | `0.1` | crates.io | Macros de log (feature `log`). |
| `tracing-subscriber` | `0.3` | crates.io | Inicialización del subscriber (`env-filter`, `fmt`, `json`). |
| `fnv` | `1` | crates.io | Hash FNV-1a en hot path. |
| `atomic_float` | `0.1` | crates.io | `AtomicF32`. |
| `global-hotkey` | `0.6` | crates.io | `RegisterHotKey` Win32 (sin hooks globales). |
| `embed-resource` | `2` | crates.io | `rc.exe` / `windres` en `build.rs`. |
| `criterion` | `0.5` | crates.io | Benchmarks (solo `[dev-dependencies]`). |
| `tokio` | `1` | crates.io | Solo feature `chat` (no default). |

### §0.2 — MSRV del workspace

```text
rust-version = "1.95"
```

Obligatorio por Slint 1.19. El workspace completo compila con Rust $\ge 1.95$.

### §0.3 — Plataforma objetivo

* **Target primario:** `x86_64-pc-windows-msvc`
* **OS mínimo:** Windows 10 build `20348` (detectado en runtime con `RtlGetVersion` en `OnceLock<WindowsCapabilities>`)
* **OS declarado:** Windows 10 + Windows 11 (GUIDs en manifest)
* **Sin soporte:** ARM64, Linux, macOS (futura consideración, no para Products 1–3)

### §0.4 — Formato de audio interno

| Parámetro | Valor fijado |
| :--- | :--- |
| Sample rate | $48\,000\text{ Hz}$ |
| Canales | 2 (stereo interleaved) |
| Formato de sample | `f32` IEEE 754 |
| Tamaño de buffer | 480 frames ($10\text{ ms}$) |
| Formato WASAPI capture | 32-bit float IEEE (mix format del endpoint) |

### §0.5 — Modelo de hilos (7 hilos fijos)

| # | Hilo | Responsabilidad | Modelo COM / Reglas críticas |
| :---: | :--- | :--- | :--- |
| **1** | **UI Thread** | Event loop de Slint, lee `Arc<AtomicF32>`, recibe eventos por `crossbeam_channel`, escribe `AtomicBool` (ver §11.10) para hotkeys y atómicos de control. | **STA** — nunca llama COM de audio. |
| **2** | **COM/MTA Thread** | Todos los objetos COM: `IMMDeviceEnumerator`, `IAudioSessionManager2`, `RegisterSessionNotification`, `ISimpleAudioVolume`, `IAudioMeterInformation`. | **MTA** (`COINIT_MULTITHREADED`). `RegisterSessionNotification` se llama aquí. Llamar `GetCount()` inmediatamente después de `RegisterSessionNotification`. El callback de `IAudioSessionNotification` no hace trabajo de GUI, no bloquea y no llama WASAPI. |
| **3** | **Audio Engine Thread** | Monitor Bus render loop, consume ring buffers, ejecuta cadena DSP master. | **MMCSS `"Audio"`** (nunca `"Pro Audio"`). No es STA ni MTA — sin COM. |
| **4** | **Stream Bus Thread** | Stream Bus render loop, `rubato` si monitor $\ne$ stream device. | **MMCSS `"Audio"`**. Activo solo con feature `process-loopback`. |
| **5** | **Capture Thread(s)** | 1 hilo por proceso capturado. `ActivateAudioInterfaceAsync`, `IAgileObject`, `IAudioCaptureClient` hacia `HeapRb::Producer`. | El completion handler implementa **`IAgileObject`** (obligatorio). Un hilo por sesión capturada. |
| **6** | **IPC Thread** | Named pipe server `\\.\pipe\RustMixerControl`. | Sin COM. Degradable: si el pipe falla, continúa sin IPC. |
| **7** | **Tokio Runtime (Chat)** | Solo feature `chat` — nunca toca el audio engine. | Feature-gated. Completamente aislado. |

### §0.6 — Decisiones de UI

| Aspecto | Decisión cerrada |
| :--- | :--- |
| Framework | Slint `1.19.1` con `renderer-software` (sin GPU) |
| RAM objetivo | $< 80\text{ MB}$ Private Bytes en Process Hacker (8 sesiones) |
| Faders | Lineales $0.0\text{–}1.0$ (mostrado como $0\text{–}100\%$ al usuario) |
| VU meters | Internamente en dBFS: $20.0 \times \log_{10}(\text{val})$. Mostrar en dBFS (manejar $\text{val} = 0.0 \to -\infty\text{ dB}$). |
| Vistas | `Full Column`, `Compact`, `Mini` |
| Temas | `Dark` (default), `Light`, `System`, `Custom` (`palette.toml`) |
| i18n | `en` / `es` (BCP-47, archivos `i18n/*.toml`) — ver **§11.4** sobre conflicto de idioma por defecto |
| App nueva detectada | Estado `"pending"` + notificación no intrusiva (Option C) |
| App conocida | Auto-aplica perfil por `SessionInstanceIdentifier` GUID |

### §0.7 — Distribución

| Formato | Rol | Detalle |
| :--- | :--- | :--- |
| **`.msi` (WiX v4)** | Primario | Instala el virtual device, registra startup, clean uninstall. |
| **`.zip` portable** | Alternativo | Stream Bus desactivado en portable mode. |
| **EV Code signing certificate** | Obligatorio | Requerido para distribución pública. |

### §0.8 — Rutas del sistema de archivos

```text
%LOCALAPPDATA%\RustMixer\
├── profiles\          <- perfiles .toml (un archivo por perfil)
├── backups\
│   ├── sessions\      <- backup automático al cerrar
│   └── crash\         <- volcados de crash
└── logs\              <- crash.log (JSON estructurado, tracing-subscriber)
```

**Auto-delete de backups:** eliminar si tienen $> 30$ días **O** si hay $> 50$ archivos. Se evalúa en el startup. Umbral configurable en Settings UI.

### §0.9 — Comportamientos en cierre y crash

| Escenario | Comportamiento obligatorio |
| :--- | :--- |
| **Cierre normal** | Mantener volúmenes tal como están (comportamiento Windows nativo). |
| **Crash** | Watchdog (`rm-watchdog.exe`) restaura todos los volúmenes a `1.0` en $< 2\text{ s}$. |
| **Crash recovery** | Escribir entrada en `logs/crash.log` y mostrar `SessionEvent::CrashRecovered` en UI. |

### §0.10 — Integración OBS (Product 2)

* OBS recibe audio mediante **1 único dispositivo virtual**: `"RustMixer Stream"` (el único virtual device permitido en todo el proyecto).
* Configuración en OBS: `Sources` $\to$ `Audio Output Capture` $\to$ `RustMixer Stream`.
* `obs64.exe` es auto-detectado y excluido del Stream Bus (anti-loop). Badge `LOOP` en UI.
* **EAC / Fortnite:** `ActivateAudioInterfaceAsync` es API oficial de Microsoft — sin inyección, sin lectura/escritura de memoria ajena y sin kernel driver. Testear en cada release.

### §0.11 — Startup con Windows

```text
HKCU\Software\Microsoft\Windows\CurrentVersion\Run
Valor: "RustMixer" = "C:\...\rustmixer.exe" --minimized
```

**UAC:** `asInvoker` siempre. Privilegios de administrador únicamente durante la instalación del `.msi`.

---

## §1 — Workspace `Cargo.toml` completo

> **Nota técnica (§11.6):** En Cargo, la tabla `[alias]` **no es válida** dentro del `Cargo.toml` raíz; debe residir exclusivamente en `.cargo/config.toml` (ver **§5.1**). Se ha retirado de este bloque para garantizar un `Cargo.toml` sintácticamente válido.

```toml
# ==============================================================================
# RustMixer Workspace Cargo.toml
# Versión del documento: 2.0 (canónico) | Fecha: 2026-12-17
# ==============================================================================
# REGLAS:
# 1. Este archivo es la ÚNICA fuente de verdad para versiones de dependencias.
# 2. Los crates miembro NO especifican versiones propias de deps compartidas.
#    Solo usan `dep.workspace = true`.
# 3. Cargo.lock SIEMPRE se versiona en VCS (es binario, no librería).
# 4. Prohibido "*" como versión.
# 5. Prohibido target-cpu=native en builds de distribución.
# ==============================================================================

[workspace]
resolver = "2"
members = [
    "crates/rm-audio",
    "crates/rm-dsp",
    "crates/rm-config",
    "crates/rm-ipc",
    "crates/rm-watchdog",
    "crates/rm-chat",
    "rm-ui",
]
default-members = ["rm-ui"]

# ==============================================================================
# METADATOS COMPARTIDOS
# Todos los crates miembro heredan con:
#   version.workspace      = true
#   edition.workspace      = true
#   authors.workspace      = true
#   rust-version.workspace = true
# ==============================================================================
[workspace.package]
version      = "0.1.0"
edition      = "2021"
authors      = ["RustMixer Contributors"]
license      = "LicenseRef-Proprietary"
rust-version = "1.95"

# ==============================================================================
# DEPENDENCIAS COMPARTIDAS
# ==============================================================================
[workspace.dependencies]

# ------------------------------------------------------------------------------
# WINDOWS API
# ------------------------------------------------------------------------------
# Versión 0.62.2 umbrella crate fijada (ver §11.7).
# IMPORTANTE: NO declarar windows-core por separado — se resuelve como
# dependencia transitiva de windows 0.62.2 (windows-core ^0.62.2).
# Declararlo por separado crearía duplicados en el dependency graph.
# Evaluar migración a >=0.100 umbrella al iniciar Product 3.
windows = { version = "=0.62.2", features = [
    "Win32_Foundation",
    "Win32_System_Com",
    "Win32_System_Com_StructuredStorage",
    "Win32_System_Threading",
    "Win32_System_LibraryLoader",
    "Win32_System_SystemInformation",
    "Win32_Media_Audio",
    "Win32_Media_Audio_Endpoints",
    "Win32_Storage_FileSystem",
    "Win32_UI_Shell",
    "Win32_UI_WindowsAndMessaging",
    "Win32_UI_HiDpi",
    "Win32_Graphics_Gdi",
    "Win32_System_Registry",
    "Win32_System_ProcessStatus",
    "Win32_Security",
] }

# ------------------------------------------------------------------------------
# GUI — Slint 1.19.1 con software renderer
# renderer-software: sin GPU, objetivo RAM < 80 MB
# MSRV de Slint 1.19: 1.95 (ya fijado en workspace.package)
# NOTA: #[edition = "1.19"] debe añadirse en archivos .slint o slint! macro
# (sin esto, Slint 1.19 emite deprecation warning que -D warnings convierte en error).
# ------------------------------------------------------------------------------
slint = { version = "=1.19.1", default-features = false, features = [
    "std",
    "renderer-software",
    "backend-winit",
    "accessibility",
    "system-tray",
    "compat-1-2",
] }
slint-build = { version = "=1.19.1" }

# ------------------------------------------------------------------------------
# CONCURRENCIA
# crossbeam-channel: bounded(64) + try_send SIEMPRE.
# NUNCA SyncSender(0) / bounded(0) — bloquea el hilo que envía.
# parking_lot: Mutex/RwLock sin poisoning, más rápidos que std.
# once_cell: OnceLock/LazyLock backport.
# ------------------------------------------------------------------------------
crossbeam-channel = "0.5"
parking_lot       = "0.12"
once_cell         = "1"

# ------------------------------------------------------------------------------
# PCM RING BUFFER
# ringbuf 0.6.0 (API correcta en 0.6.x):
#   let rb = HeapRb::<f32>::new(capacity);
#   let (mut prod, mut cons) = rb.split();
# REGLA DE SOUNDNESS SPSC ESTRICTO:
#   prod: solo en el capture thread (escritura)
#   cons: solo en el audio engine thread (lectura)
#   NUNCA compartir referencias al backing buffer entre hilos.
#   NUNCA usar rb() / rb_ref() compartido (viola el modelo SPSC).
# ------------------------------------------------------------------------------
ringbuf = "=0.6.0"

# ------------------------------------------------------------------------------
# RESAMPLING — drift correction entre Monitor Bus y Stream Bus
# SlipResampler: ratio ~1.0 cuando monitor y stream van al mismo device;
# activado solo cuando apuntan a diferentes dispositivos físicos.
# ------------------------------------------------------------------------------
rubato = "0.16"

# ------------------------------------------------------------------------------
# SERIALIZACIÓN
# ------------------------------------------------------------------------------
serde      = { version = "1", features = ["derive"] }
toml       = { version = "0.8", features = ["preserve_order"] }
serde_json = "1"

# ------------------------------------------------------------------------------
# MANEJO DE ERRORES
# thiserror: en crates de LIBRERÍA (rm-audio, rm-dsp, rm-config, rm-ipc)
# anyhow:    en BINARIOS (rm-ui main.rs, rm-watchdog)
# ------------------------------------------------------------------------------
thiserror = "2"
anyhow    = { version = "1", features = ["backtrace"] }

# ------------------------------------------------------------------------------
# LOGGING / TRAZAS
# tracing:            solo macros en librerías
# tracing-subscriber: solo en binarios (init del subscriber global)
# ------------------------------------------------------------------------------
tracing            = { version = "0.1", features = ["log"] }
tracing-subscriber = { version = "0.3", features = [
    "env-filter",
    "fmt",
    "json",
] }

# ------------------------------------------------------------------------------
# HASH — FNV-1a para SessionId en hot path
# REGLA: SessionInstanceIdentifier GUID string -> u64 FNV-1a UNA VEZ al detectar
# la sesión. Después: solo SessionId (u64) en hot path. NUNCA String.
# ------------------------------------------------------------------------------
fnv = "1"

# ------------------------------------------------------------------------------
# AtomicF32 — VU meters y faders
# REGLA DE ORDERING (no negociable):
#   Escritura cross-thread: Ordering::Release
#   Lectura cross-thread:   Ordering::Acquire
#   NUNCA Ordering::Relaxed (incorrecto bajo el modelo de memoria de Rust).
# ------------------------------------------------------------------------------
atomic_float = "0.1"

# ------------------------------------------------------------------------------
# HOTKEYS GLOBALES — basado en RegisterHotKey Win32 (compatible EAC/Fortnite)
# inputbot descartado: requiere SetWindowsHookEx global.
# ------------------------------------------------------------------------------
global-hotkey = "0.6"

# ------------------------------------------------------------------------------
# BUILD RESOURCES (en [build-dependencies] de rm-ui; aquí como referencia)
# ------------------------------------------------------------------------------
embed-resource = "2"

# ------------------------------------------------------------------------------
# BENCHMARKS (solo en [dev-dependencies])
# ------------------------------------------------------------------------------
criterion = { version = "0.5", features = ["html_reports"] }

# ------------------------------------------------------------------------------
# TOKIO — SOLO feature "chat". NUNCA toca el audio engine. No en default.
# ------------------------------------------------------------------------------
tokio = { version = "1", features = [
    "rt-multi-thread",
    "sync",
    "io-util",
    "fs",
    "time",
] }

# ==============================================================================
# PERFILES DE COMPILACIÓN
# ==============================================================================
[profile.dev]
opt-level       = 1
debug           = true
overflow-checks = true

[profile.dev.package."*"]
opt-level = 3

[profile.test]
opt-level = 1
debug     = true

[profile.release]
opt-level     = 3
lto           = "thin"
codegen-units = 1
panic         = "abort"
strip         = "none" # Conservar símbolos para crash.log; strip manual tras archivar PDB.

[profile.bench]
inherits = "release"
debug    = true
```

---

## §2 — `Cargo.toml` de cada crate miembro

### §2.1 — `crates/rm-audio/Cargo.toml`

```toml
[package]
name                   = "rm-audio"
version.workspace      = true
edition.workspace      = true
authors.workspace      = true
rust-version.workspace = true
description            = "RustMixer WASAPI audio engine — zero UI dependencies"

[features]
default          = ["audio-core"]
audio-core       = []
process-loopback = [] # ActivateAudioInterfaceAsync + IAgileObject (Product 2)
diagnostics      = [] # WAV recorder, stats extendidas

[dependencies]
windows           = { workspace = true }
crossbeam-channel = { workspace = true }
parking_lot       = { workspace = true }
once_cell         = { workspace = true }
ringbuf           = { workspace = true }
rubato            = { workspace = true }
thiserror         = { workspace = true }
tracing           = { workspace = true }
fnv               = { workspace = true }
atomic_float      = { workspace = true }
serde             = { workspace = true }

[dev-dependencies]
criterion = { workspace = true }

[[bench]]
name    = "audio_hot_path"
harness = false
```

### §2.2 — `crates/rm-dsp/Cargo.toml`

```toml
[package]
name                   = "rm-dsp"
version.workspace      = true
edition.workspace      = true
authors.workspace      = true
rust-version.workspace = true
description            = "RustMixer DSP chain — zero OS dependencies, pure Rust"

[features]
default = []

[dependencies]
thiserror    = { workspace = true }
tracing      = { workspace = true }
serde        = { workspace = true }
atomic_float = { workspace = true }

[dev-dependencies]
criterion = { workspace = true }

[[bench]]
name    = "dsp_chain"
harness = false
```

### §2.3 — `crates/rm-config/Cargo.toml`

> **Punto de bloqueo (§11.2):** `crates/rm-config/src/types.rs` (§3.3) importa `rm_dsp::types::DspConfig` y `rm_audio::types::{BusKind, SessionGuid}`, pero esas path dependencies no constaban en el borrador original. El agente debe confirmar antes de descomentarlas o reubicar los tipos compartidos.

```toml
[package]
name                   = "rm-config"
version.workspace      = true
edition.workspace      = true
authors.workspace      = true
rust-version.workspace = true
description            = "RustMixer profile and config persistence"

[dependencies]
serde      = { workspace = true }
toml       = { workspace = true }
serde_json = { workspace = true }
thiserror  = { workspace = true }
tracing    = { workspace = true }
# Confirmar antes de habilitar (ver §11.2):
# rm-audio = { path = "../rm-audio" }
# rm-dsp   = { path = "../rm-dsp" }

[dev-dependencies]
criterion = { workspace = true }
```

### §2.4 — `crates/rm-ipc/Cargo.toml`

```toml
[package]
name                   = "rm-ipc"
version.workspace      = true
edition.workspace      = true
authors.workspace      = true
rust-version.workspace = true
description            = "RustMixer named pipe IPC server \\\\.\\pipe\\RustMixerControl"

[features]
default = []
ipc-api = []

[dependencies]
windows           = { workspace = true }
serde             = { workspace = true }
serde_json        = { workspace = true }
thiserror         = { workspace = true }
tracing           = { workspace = true }
crossbeam-channel = { workspace = true }
```

### §2.5 — `crates/rm-watchdog/Cargo.toml`

> **Punto de bloqueo (§11.3):** §3.5 establece que `rm-watchdog` consume `rm-ipc`, pero no aparece listado aquí. Confirmar si debe añadirse `rm-ipc = { path = "../rm-ipc" }` o si opera exclusivamente con Win32 directo.

```toml
[package]
name                   = "rm-watchdog"
version.workspace      = true
edition.workspace      = true
authors.workspace      = true
rust-version.workspace = true
description            = "RustMixer crash watchdog — restores volumes to 1.0 on crash"

[[bin]]
name = "rm-watchdog"
path = "src/main.rs"

[dependencies]
windows            = { workspace = true }
anyhow             = { workspace = true }
tracing            = { workspace = true }
tracing-subscriber = { workspace = true }
serde              = { workspace = true }
serde_json         = { workspace = true }
# Confirmar antes de habilitar (ver §11.3):
# rm-ipc = { path = "../rm-ipc" }
```

### §2.6 — `crates/rm-chat/Cargo.toml`

```toml
[package]
name                   = "rm-chat"
version.workspace      = true
edition.workspace      = true
authors.workspace      = true
rust-version.workspace = true
description            = "RustMixer Twitch chat integration — feature-gated, never affects audio"

[features]
default = []
chat    = ["tokio"] # NUNCA en default del workspace

[dependencies]
tokio      = { workspace = true, optional = true }
thiserror  = { workspace = true }
tracing    = { workspace = true }
serde      = { workspace = true }
serde_json = { workspace = true }
```

### §2.7 — `rm-ui/Cargo.toml`

> **Nota (§11.11):** Confirmar si `process-loopback` permanece en `default` de `rm-ui` con runtime gating mediante `WindowsCapabilities` o si se excluye durante Product 1.

```toml
[package]
name                   = "rm-ui"
version.workspace      = true
edition.workspace      = true
authors.workspace      = true
rust-version.workspace = true
description            = "RustMixer desktop application — Slint GUI"

[[bin]]
name = "rustmixer"
path = "src/main.rs"

[features]
default          = ["audio-core", "ui", "process-loopback"]
audio-core       = ["rm-audio/audio-core"]
ui               = []
process-loopback = ["rm-audio/process-loopback"]
ipc-api          = ["rm-ipc/ipc-api"]
chat             = ["rm-chat/chat"]
clap-plugins     = [] # Product 3
soundboard       = [] # Product 3
exclusive-mode   = [] # Product 3
diagnostics      = ["rm-audio/diagnostics"]

[dependencies]
slint              = { workspace = true }
rm-audio           = { path = "../crates/rm-audio" }
rm-dsp             = { path = "../crates/rm-dsp" }
rm-config          = { path = "../crates/rm-config" }
rm-ipc             = { path = "../crates/rm-ipc", optional = true }
rm-chat            = { path = "../crates/rm-chat", optional = true }
crossbeam-channel  = { workspace = true }
parking_lot        = { workspace = true }
once_cell          = { workspace = true }
atomic_float       = { workspace = true }
global-hotkey      = { workspace = true }
anyhow             = { workspace = true }
tracing            = { workspace = true }
tracing-subscriber = { workspace = true }
serde              = { workspace = true }
serde_json         = { workspace = true }
toml               = { workspace = true }
windows            = { workspace = true }

[build-dependencies]
slint-build    = { workspace = true }
embed-resource = { workspace = true }

[dev-dependencies]
criterion = { workspace = true }
```

---

## §3 — Tipos de interfaz inter-crate (API interna completa)

> **Regla:** Todo tipo que cruce la frontera entre dos crates se define aquí y en los archivos `types.rs` correspondientes. El agente no inventa campos ni tipos adicionales.

### §3.1 — `crates/rm-audio/src/types.rs`

```rust
// crates/rm-audio/src/types.rs
//
// Public types that cross the rm-audio <-> rm-ui and rm-audio <-> rm-config
// boundaries. These are the ONLY types shared between crates. No other
// rm-audio internals are exported.

use atomic_float::AtomicF32;
use fnv::FnvHasher;
use std::{
    hash::{Hash, Hasher},
    sync::{
        atomic::{AtomicU32, Ordering},
        Arc,
    },
};

// ==============================================================================
// SESSION IDENTIFIERS
// ==============================================================================

/// FNV-1a hash of IAudioSessionControl2::GetSessionInstanceIdentifier().
///
/// Used in ALL hot paths. Never String in a hot path.
/// The String -> SessionId conversion happens ONCE when a session is first
/// detected, in the COM/MTA thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SessionId(pub u64);

impl SessionId {
    /// Builds a SessionId from the GUID string returned by
    /// GetSessionInstanceIdentifier(). Called once per session, COM/MTA thread only.
    pub fn from_guid_str(guid: &str) -> Self {
        let mut hasher = FnvHasher::default();
        guid.hash(&mut hasher);
        Self(hasher.finish())
    }
}

/// The original GUID string from GetSessionInstanceIdentifier().
/// Used ONLY for profile persistence (rm-config). Never in audio hot path.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct SessionGuid(pub String);

// ==============================================================================
// CHANNEL REAL-TIME STATE
// Shared between rm-audio and rm-ui.
// ==============================================================================

/// Real-time state of one audio channel.
///
/// Atomic fields follow a strict ordering discipline:
///   - Cross-thread WRITES use `Ordering::Release`
///   - Cross-thread READS use `Ordering::Acquire`
///
/// Never use `Ordering::Relaxed` for cross-thread atomics. It is technically
/// incorrect per the Rust memory model, even though x86 TSO makes it work
/// in practice on x86 hardware.
#[derive(Debug)]
pub struct ChannelState {
    /// Session identifier hot-path key.
    pub session_id: SessionId,

    /// Original GUID for profile persistence only. Do not use in audio path.
    pub session_guid: SessionGuid,

    /// Fader volume: 0.0..=1.0 linear.
    /// Written by UI thread (user moves fader), read by audio thread.
    /// UI writes: Ordering::Release. Audio reads: Ordering::Acquire.
    pub fader_volume: Arc<AtomicF32>,

    /// Mute state: 0 = unmuted, 1 = muted.
    /// AtomicU32 (not AtomicBool) for guaranteed alignment on ARM/x86.
    pub muted: Arc<AtomicU32>,

    /// Left peak VU: linear 0.0..=1.0, updated by audio thread.
    /// Convert to dBFS in UI: 20.0 * val.log10() (handle val == 0.0 -> -inf dB).
    pub vu_peak_l: Arc<AtomicF32>,

    /// Right peak VU: linear 0.0..=1.0, updated by audio thread.
    pub vu_peak_r: Arc<AtomicF32>,

    /// Left RMS VU: 50 ms window, linear 0.0..=1.0, updated by audio thread.
    pub vu_rms_l: Arc<AtomicF32>,

    /// Right RMS VU: 50 ms window, linear 0.0..=1.0, updated by audio thread.
    pub vu_rms_r: Arc<AtomicF32>,

    /// Clip flag: 1 if peak >= -0.1 dBFS in the last 500 ms, 0 otherwise.
    pub clip_flag: Arc<AtomicU32>,

    /// Display name of the process (e.g. "Spotify", "Discord").
    /// Immutable after creation — no atomic needed.
    pub display_name: Arc<str>,

    /// PID of the process owning the session. Immutable after creation.
    pub pid: u32,

    /// Full path to the process executable, for icon extraction.
    /// Immutable after creation.
    pub exe_path: Arc<str>,

    /// Bus assignment.
    pub bus: BusKind,

    /// Visibility: 1 = visible in UI, 0 = hidden.
    /// Written only by UI thread via event. Read by UI thread.
    pub visible: Arc<AtomicU32>,
}

impl ChannelState {
    /// Returns the current fader volume with Acquire ordering.
    /// Call from audio thread when reading the user-set volume.
    #[inline]
    pub fn read_fader(&self) -> f32 {
        self.fader_volume.load(Ordering::Acquire)
    }

    /// Sets the fader volume with Release ordering.
    /// Call from UI thread when the user moves the fader.
    #[inline]
    pub fn write_fader(&self, v: f32) {
        self.fader_volume.store(v.clamp(0.0, 1.0), Ordering::Release);
    }

    /// Returns true if this channel is muted. Acquire ordering.
    #[inline]
    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Acquire) != 0
    }
}

// ==============================================================================
// BUS KIND
// ==============================================================================

/// Identifies which output bus a channel belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum BusKind {
    /// Monitor Bus: output to the user's headphones/speakers.
    Monitor,
    /// Stream Bus: output to the virtual device "RustMixer Stream" (Product 2).
    /// Only active with feature "process-loopback".
    Stream,
}

// ==============================================================================
// SESSION EVENTS
// Sent COM/MTA thread -> UI thread via crossbeam_channel::bounded(64) + try_send.
// If the channel is full: drop the event and log a warning.
// NEVER block the sending thread.
// ==============================================================================

/// Lifecycle event for an audio session.
/// Sent from the COM/MTA thread to the UI thread.
/// The audio thread NEVER sends events — it only updates AtomicF32 fields.
#[derive(Debug, Clone)]
pub enum SessionEvent {
    /// A new audio session was detected.
    /// UI shows the channel in "pending" state with a non-intrusive notification.
    Appeared {
        id: SessionId,
        guid: SessionGuid,
        pid: u32,
        display_name: String,
        exe_path: String,
    },

    /// A session ended (process closed or session went inactive).
    Disappeared { id: SessionId },

    /// A previously pending session was auto-configured from a saved profile.
    AutoConfigured {
        id: SessionId,
        // FIXME (ver §11.1): Resolver dependencia circular / módulo inexistente
        // antes de implementar. El borrador original referencia `crate::super_types::ChannelProfile`.
        profile: crate::super_types::ChannelProfile,
    },

    /// obs64.exe was detected on a bus — show "! LOOP" badge in UI.
    ObsLoopWarning { id: SessionId },

    /// A non-fatal per-session error occurred (e.g. ISimpleAudioVolume failed).
    /// Channel stays visible but marked with error state.
    SessionError { id: SessionId, message: String },

    /// The watchdog detected a crash and restored all volumes to 1.0.
    CrashRecovered,

    /// The system default audio output device changed.
    DefaultDeviceChanged { new_device_id: String },
}

// ==============================================================================
// AUDIO ENGINE CONFIGURATION
// Immutable after the engine starts. For hot changes (e.g. device change),
// send SessionEvent::DefaultDeviceChanged and the engine restarts the render client.
// ==============================================================================

/// Initial configuration passed to AudioEngine::new().
/// All fields are immutable for the lifetime of the engine.
#[derive(Debug, Clone)]
pub struct AudioEngineConfig {
    /// Frames per WASAPI buffer. 480 = 10 ms at 48000 Hz. Must not be 0.
    pub buffer_frames: u32,

    /// Internal sample rate. Fixed at 48000 for all Products 1-3.
    pub sample_rate: u32,

    /// Internal channel count. Fixed at 2 (stereo interleaved).
    pub channels: u16,

    /// IMMDevice ID for the Monitor Bus output endpoint.
    /// Empty string = use the system default device.
    pub monitor_device_id: String,

    /// IMMDevice ID for the Stream Bus output endpoint.
    /// None = "RustMixer Stream" virtual device.
    /// Only used with feature "process-loopback".
    pub stream_device_id: Option<String>,

    /// Size of the per-capture-session ring buffer in frames.
    /// Must be >> buffer_frames to absorb jitter.
    /// Recommended: 48000 (1 second of audio at 48000 Hz).
    pub capture_ring_frames: usize,

    /// Enable diagnostic WAV recording.
    /// false by default — user enables in Settings UI.
    /// Only active with feature "diagnostics".
    pub diagnostic_wav: bool,

    /// Base path for diagnostic WAV files.
    /// None unless diagnostic_wav = true.
    pub diagnostic_path: Option<std::path::PathBuf>,
}

// ==============================================================================
// WINDOWS CAPABILITIES
// Detected once at startup via RtlGetVersion. Stored in OnceLock<WindowsCapabilities>
// in main.rs. Never re-detected after startup.
// ==============================================================================

/// Windows OS capabilities detected at runtime.
///
/// # Example
///
/// ```rust
/// use std::sync::OnceLock;
/// static WIN_CAPS: OnceLock<WindowsCapabilities> = OnceLock::new();
/// ```
#[derive(Debug, Clone)]
pub struct WindowsCapabilities {
    /// OS build number (e.g. 22621 for 22H2, 20348 for the minimum supported build).
    pub build_number: u32,

    /// true if build_number >= MIN_BUILD_PROCESS_LOOPBACK.
    pub process_loopback_available: bool,

    /// OS major version number (10 for Windows 10/11).
    pub major: u32,

    /// OS minor version number.
    pub minor: u32,
}

impl WindowsCapabilities {
    /// Minimum Windows build required for ActivateAudioInterfaceAsync process loopback.
    /// Windows 10 build 20348 — Windows Server 2022 / Windows 11 RTM base.
    pub const MIN_BUILD_PROCESS_LOOPBACK: u32 = 20348;

    /// Returns true if process loopback capture is available on this system.
    pub fn supports_process_loopback(&self) -> bool {
        self.build_number >= Self::MIN_BUILD_PROCESS_LOOPBACK
    }
}
```

### §3.2 — `crates/rm-dsp/src/types.rs`

```rust
// crates/rm-dsp/src/types.rs
//
// DSP configuration types. These are serializable for profile persistence.
// rm-dsp has ZERO OS dependencies — no windows crate, no WASAPI, no std::thread.

// ==============================================================================
// DSP CONFIGURATION PER CHANNEL
// Product 1: only Gain is active. Product 2: full chain.
// ==============================================================================

/// Complete DSP chain configuration for one channel.
/// Serializable for profile storage. All fields are f32 or bool (Copy-able).
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct DspConfig {
    // --- Gain (Product 1) ---
    /// Additional gain in dB. 0.0 = unity gain. Range: -inf..=+12.0 dB.
    pub gain_db: f32,

    // --- Brick Wall Limiter (Product 2) ---
    pub limiter_enabled: bool,
    /// Limiter ceiling in dBFS. Default: -0.1
    pub limiter_ceiling_db: f32,

    // --- Noise Gate (Product 2) ---
    pub gate_enabled: bool,
    /// Gate open threshold in dBFS. Default: -60.0
    pub gate_threshold_db: f32,
    /// Gate attack time in ms. Default: 5.0
    pub gate_attack_ms: f32,
    /// Gate hold time in ms. Default: 50.0
    pub gate_hold_ms: f32,
    /// Gate release time in ms. Default: 100.0
    pub gate_release_ms: f32,

    // --- Compressor (Product 2) ---
    pub comp_enabled: bool,
    /// Compressor threshold in dBFS. Default: -18.0
    pub comp_threshold_db: f32,
    /// Compression ratio (N:1). Default: 4.0
    pub comp_ratio: f32,
    /// Compressor attack time in ms. Default: 10.0
    pub comp_attack_ms: f32,
    /// Compressor hold time in ms. Default: 100.0
    pub comp_hold_ms: f32,
    /// Compressor release time in ms. Default: 200.0
    pub comp_release_ms: f32,
    /// Soft knee width in dB. Default: 3.0
    pub comp_knee_db: f32,

    // --- 4-band parametric EQ, biquad IIR (Product 2) ---
    pub eq_enabled: bool,
    /// Four EQ bands: [LowCut, LowShelf, Peak, HighShelf] by default.
    pub eq_bands: [EqBand; 4],

    // --- De-esser (Product 2) ---
    pub deesser_enabled: bool,
    /// Center frequency of the de-esser in Hz. Default: 7000.0
    pub deesser_freq_hz: f32,
    /// De-esser activation threshold in dBFS. Default: -12.0
    pub deesser_threshold_db: f32,

    // --- Audio Ducking — this channel as TRIGGER ---
    /// If true, this channel's audio triggers ducking on target channels.
    pub ducking_trigger: bool,

    // --- Audio Ducking — this channel as TARGET ---
    /// If true, this channel is attenuated when a trigger channel is active.
    pub ducking_target: bool,
    /// RMS trigger threshold in dBFS. Default: -30.0
    pub ducking_threshold_db: f32,
    /// Ducking attack ramp in ms. Default: 100.0
    pub ducking_attack_ms: f32,
    /// Hold time before ducking activates in ms (must be >= 200 ms). Default: 200.0
    pub ducking_hold_ms: f32,
    /// Ducking release ramp in ms. Default: 500.0
    pub ducking_release_ms: f32,
    /// Attenuation amount in dB (negative). Default: -12.0 (ver §11.5)
    pub ducking_reduction_db: f32,
    /// Hysteresis in dB (entry threshold - exit threshold). Default: 3.0
    pub ducking_hysteresis_db: f32,
}

impl Default for DspConfig {
    fn default() -> Self {
        Self {
            gain_db: 0.0,
            limiter_enabled: false,
            limiter_ceiling_db: -0.1,
            gate_enabled: false,
            gate_threshold_db: -60.0,
            gate_attack_ms: 5.0,
            gate_hold_ms: 50.0,
            gate_release_ms: 100.0,
            comp_enabled: false,
            comp_threshold_db: -18.0,
            comp_ratio: 4.0,
            comp_attack_ms: 10.0,
            comp_hold_ms: 100.0,
            comp_release_ms: 200.0,
            comp_knee_db: 3.0,
            eq_enabled: false,
            eq_bands: [
                EqBand {
                    filter_type: EqFilterType::LowCut,
                    freq_hz: 80.0,
                    gain_db: 0.0,
                    q: 0.707,
                    enabled: false,
                },
                EqBand {
                    filter_type: EqFilterType::LowShelf,
                    freq_hz: 200.0,
                    gain_db: 0.0,
                    q: 0.707,
                    enabled: false,
                },
                EqBand {
                    filter_type: EqFilterType::Peak,
                    freq_hz: 1000.0,
                    gain_db: 0.0,
                    q: 1.0,
                    enabled: false,
                },
                EqBand {
                    filter_type: EqFilterType::HighShelf,
                    freq_hz: 8000.0,
                    gain_db: 0.0,
                    q: 0.707,
                    enabled: false,
                },
            ],
            deesser_enabled: false,
            deesser_freq_hz: 7000.0,
            deesser_threshold_db: -12.0,
            ducking_trigger: false,
            ducking_target: false,
            ducking_threshold_db: -30.0,
            ducking_attack_ms: 100.0,
            ducking_hold_ms: 200.0,
            ducking_release_ms: 500.0,
            ducking_reduction_db: -12.0, // Corregido desde errata OCR "12.0" (ver §11.5)
            ducking_hysteresis_db: 3.0,
        }
    }
}

/// One parametric EQ band.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct EqBand {
    pub filter_type: EqFilterType,
    /// Center/corner frequency in Hz.
    pub freq_hz: f32,
    /// Band gain in dB (only for Peak and Shelf types). Unused for LowCut/HighCut.
    pub gain_db: f32,
    /// Q factor (only for Peak and LowCut/HighCut). Unused for Shelf types.
    pub q: f32,
    pub enabled: bool,
}

/// EQ filter shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum EqFilterType {
    /// High-pass filter (rolls off below freq_hz).
    LowCut,
    /// Low-shelf boost/cut.
    LowShelf,
    /// Parametric bell boost/cut.
    Peak,
    /// High-shelf boost/cut.
    HighShelf,
    /// Low-pass filter (rolls off above freq_hz).
    HighCut,
}
```

### §3.3 — `crates/rm-config/src/types.rs`

```rust
// crates/rm-config/src/types.rs
//
// Profile and configuration types for persistence.
// All types are serializable. No audio-thread or OS dependencies here.

use rm_dsp::types::DspConfig;

// Note: SessionGuid and BusKind come from rm-audio::types, re-exported
// from rm-config for convenience (requiere confirmar path deps en §11.2).
pub use rm_audio::types::{BusKind, SessionGuid};

// ==============================================================================
// CHANNEL PROFILE
// ==============================================================================

/// Persisted configuration for one known audio channel.
///
/// # Key design decisions
///   - Primary key: `session_guid` (SessionInstanceIdentifier GUID string).
///   - NOT PID (changes every launch), NOT exe name alone
///     (can't distinguish multiple instances of the same executable).
///   - Stored in AppProfile::channels as HashMap<String, ChannelProfile>
///     where the key is session_guid.0.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ChannelProfile {
    /// Original GUID — primary key for this profile entry.
    pub session_guid: SessionGuid,

    /// User-defined display name. None = use the process's display_name.
    pub custom_name: Option<String>,

    /// Fader volume at save time: 0.0..=1.0 linear.
    pub fader_volume: f32,

    /// Mute state at save time.
    pub muted: bool,

    /// Bus assignment.
    pub bus: BusKind,

    /// Position order in the UI (0 = leftmost). User can drag to reorder.
    pub order: u32,

    /// Whether this channel is visible in the UI.
    pub visible: bool,

    /// DSP configuration. Default: DspConfig::default() (all processors off).
    pub dsp: DspConfig,
}

// ==============================================================================
// FULL APPLICATION PROFILE
// ==============================================================================

/// Complete application profile.
/// Stored at: %LOCALAPPDATA%\RustMixer\profiles\<name>.toml
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct AppProfile {
    /// Profile name shown in the UI (e.g. "Streaming", "Gaming", "Default").
    pub name: String,

    /// Profile file format version — for future migration.
    /// Current version: 1. Increment when the schema changes.
    pub format_version: u32,

    /// Known channels, keyed by SessionGuid string.
    pub channels: std::collections::HashMap<String, ChannelProfile>,

    /// Master volume for the Monitor Bus: 0.0..=1.0.
    pub master_monitor_vol: f32,

    /// Master volume for the Stream Bus: 0.0..=1.0.
    pub master_stream_vol: f32,

    /// IMMDevice ID for the Monitor Bus output.
    /// None = use the system default device.
    pub monitor_device_id: Option<String>,

    /// IMMDevice ID for the Stream Bus output.
    /// None = "RustMixer Stream" virtual device.
    pub stream_device_id: Option<String>,

    /// Global hotkey assignments.
    pub hotkeys: HotkeyMap,

    /// UI theme.
    pub ui_theme: UiTheme,

    /// UI language (BCP-47 tag, e.g. "en", "es"). Ver §11.4 sobre idioma default.
    pub ui_language: String,

    /// UI view mode at last save.
    pub ui_view_mode: UiViewMode,

    /// Automatic backup configuration.
    pub backup: BackupConfig,
}

impl Default for AppProfile {
    fn default() -> Self {
        Self {
            name: String::from("Default"),
            format_version: 1,
            channels: std::collections::HashMap::new(),
            master_monitor_vol: 1.0,
            master_stream_vol: 1.0,
            monitor_device_id: None,
            stream_device_id: None,
            hotkeys: HotkeyMap::default(),
            ui_theme: UiTheme::Dark,
            ui_language: String::from("en"),
            ui_view_mode: UiViewMode::FullColumn,
            backup: BackupConfig::default(),
        }
    }
}

// ==============================================================================
// HOTKEY MAP
// ==============================================================================

/// Global hotkey assignments.
/// Each Option<String> holds a hotkey string like "Ctrl+Shift+M".
/// None = no hotkey assigned.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct HotkeyMap {
    pub mute_monitor: Option<String>,
    pub mute_stream: Option<String>,
    pub toggle_mini_mode: Option<String>,
    pub volume_up_monitor: Option<String>,
    pub volume_down_monitor: Option<String>,
}

// ==============================================================================
// UI THEME
// ==============================================================================

/// Visual theme for the UI.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum UiTheme {
    /// Dark theme (default).
    Dark,
    /// Light theme.
    Light,
    /// Follow the Windows system theme.
    System,
    /// Custom theme loaded from a TOML palette file.
    Custom { palette_toml_path: String },
}

// ==============================================================================
// UI VIEW MODE
// ==============================================================================

/// UI layout mode.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum UiViewMode {
    /// Full column layout: each channel is a vertical strip.
    FullColumn,
    /// Compact layout: channels are smaller, more fit horizontally.
    Compact,
    /// Mini mode: only master VU meters and bus volumes visible.
    Mini,
}

// ==============================================================================
// BACKUP CONFIGURATION
// ==============================================================================

/// Configuration for the automatic backup system.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BackupConfig {
    /// Auto-backup session on clean close. Default: true.
    pub auto_backup_on_close: bool,

    /// Delete backups older than this many days. Default: 30.
    /// User can change in Settings UI.
    pub max_age_days: u32,

    /// Delete oldest backups if total count exceeds this. Default: 50.
    /// User can change in Settings UI.
    pub max_files: u32,
}

impl Default for BackupConfig {
    fn default() -> Self {
        Self {
            auto_backup_on_close: true,
            max_age_days: 30,
            max_files: 50,
        }
    }
}

// ==============================================================================
// FILE SYSTEM PATHS
// ==============================================================================

/// Canonical file system paths for RustMixer.
/// Built once at startup from %LOCALAPPDATA%. Stored in a OnceLock or passed
/// as a shared reference.
#[derive(Debug, Clone)]
pub struct RustMixerPaths {
    /// Root: %LOCALAPPDATA%\RustMixer\
    pub base: std::path::PathBuf,

    /// %LOCALAPPDATA%\RustMixer\profiles\
    pub profiles: std::path::PathBuf,

    /// %LOCALAPPDATA%\RustMixer\backups\sessions\
    pub backup_sessions: std::path::PathBuf,

    /// %LOCALAPPDATA%\RustMixer\backups\crash\
    pub backup_crash: std::path::PathBuf,

    /// %LOCALAPPDATA%\RustMixer\logs\
    pub logs: std::path::PathBuf,
}

impl RustMixerPaths {
    /// Builds all paths from %LOCALAPPDATA%.
    ///
    /// # Errors
    ///
    /// Returns `ConfigError::LocalAppDataNotSet` if the environment variable
    /// `LOCALAPPDATA` is not set (should never happen on Windows, but must be handled).
    pub fn from_env() -> Result<Self, crate::error::ConfigError> {
        let base = std::env::var("LOCALAPPDATA")
            .map(std::path::PathBuf::from)
            .map(|p| p.join("RustMixer"))
            .map_err(|_| crate::error::ConfigError::LocalAppDataNotSet)?;
        Ok(Self {
            profiles: base.join("profiles"),
            backup_sessions: base.join("backups").join("sessions"),
            backup_crash: base.join("backups").join("crash"),
            logs: base.join("logs"),
            base,
        })
    }
}
```

### §3.4 — `crates/rm-ipc/src/types.rs`

```rust
// crates/rm-ipc/src/types.rs
//
// IPC message types for the named pipe server \\.\pipe\RustMixerControl.
// Compatible with Stream Deck integration (Product 3) and external automation.
// Serialized as JSON (serde_json) over the pipe.

/// Command sent by an external client (e.g. future Stream Deck plugin)
/// to the RustMixerControl pipe.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum IpcCommand {
    /// Set the volume of a specific audio session.
    /// volume: 0.0..=1.0 linear.
    SetVolume { session_guid: String, volume: f32 },

    /// Mute or unmute a specific audio session.
    MuteSession { session_guid: String, muted: bool },

    /// Set the master volume of a bus.
    /// bus: "Monitor" or "Stream".
    SetMasterVol { bus: String, volume: f32 },

    /// Request a full state snapshot. Server responds with IpcResponse::StateSnapshot.
    GetState,

    /// Liveness check.
    Ping,
}

/// Response from the RustMixerControl pipe server.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum IpcResponse {
    /// Command was accepted and applied.
    Ok,

    /// Full state snapshot (JSON-encoded). Response to GetState.
    StateSnapshot { json: String },

    /// Liveness response.
    Pong,

    /// Command failed. Includes a human-readable error message.
    Error { message: String },
}
```

### §3.5 — Resumen de fronteras entre crates

| Crate | Relación | Interfaz / Restricción |
| :--- | :--- | :--- |
| **`rm-audio`** | Exporta | `SessionId`, `SessionGuid`, `ChannelState`, `SessionEvent`, `AudioEngineConfig`, `BusKind`, `WindowsCapabilities` |
| **`rm-dsp`** | Exporta | `DspConfig`, `EqBand`, `EqFilterType` (cero dependencias OS — tipos puramente matemáticos) |
| **`rm-config`** | Exporta | `ChannelProfile`, `AppProfile`, `HotkeyMap`, `UiTheme`, `UiViewMode`, `BackupConfig`, `RustMixerPaths` (re-exporta `BusKind` y `SessionGuid` desde `rm-audio`) |
| **`rm-ipc`** | Exporta | `IpcCommand`, `IpcResponse` |
| **`rm-ui`** | Consume | `rm_audio::types::*`, `rm_config::types::*`, `rm_ipc::types::*` (**NUNCA** accede a WASAPI directamente — siempre vía `rm-audio`) |
| **`rm-watchdog`** | Consume | `rm-ipc` (named pipe únicamente; no importa `rm-audio`, ver §11.3) |
| **`rm-chat`** | Consume | Nada de `rm-audio` ni `rm-config` (completamente aislado, feature-gated, nunca afecta audio) |

---

## §4 — Política de manejo de errores completa

### §4.1 — Regla global

| Crate | Estrategia | Alcance |
| :--- | :--- | :--- |
| `rm-audio` | `thiserror` | Tipos ricos y tipados, propagación limpia |
| `rm-dsp` | `thiserror` | Puro Rust, errores simples |
| `rm-config` | `thiserror` | Errores de IO / serde tipados |
| `rm-ipc` | `thiserror` | Errores de pipe tipados (ver **§11.8**: falta `error.rs`) |
| `rm-ui` (binario) | `anyhow` | Context chain + backtrace automático |
| `rm-watchdog` (binario) | `anyhow` | Binario pequeño, simplicidad |

> **Prohibición absoluta:** `.unwrap()` y `.expect()` están prohibidos en código de producción. Solo se permiten en:
> 1. Bloques de test marcados con `#[cfg(test)]`.
> 2. Inicialización de `OnceLock` en `main.rs` donde el fallo es físicamente imposible, con comentario `// SAFETY: ...` explicando por qué.

### §4.2 — `crates/rm-audio/src/error.rs`

```rust
// crates/rm-audio/src/error.rs
use thiserror::Error;
use crate::types::SessionId;

#[derive(Debug, Error)]
pub enum AudioError {
    // --- COM / Threading ---
    #[error("COM initialization failed: HRESULT {0:#010x}")]
    ComInit(u32),

    #[error("IMMDeviceEnumerator creation failed: HRESULT {0:#010x}")]
    EnumeratorCreate(u32),

    // --- Device ---
    #[error("Audio device not found: {device_id}")]
    DeviceNotFound { device_id: String },

    #[error("IAudioClient activation failed: HRESULT {0:#010x}")]
    AudioClientActivation(u32),

    #[error("Audio stream format not supported: {0}")]
    FormatNotSupported(String),

    // --- Process Loopback ---
    #[error("Process loopback activation failed for PID {pid}: HRESULT {hresult:#010x}")]
    LoopbackActivation { pid: u32, hresult: u32 },

    // --- Sessions ---
    #[error("Session enumeration failed: HRESULT {0:#010x}")]
    SessionEnumeration(u32),

    #[error("Volume control unavailable for session {0:?}")]
    VolumeControlUnavailable(SessionId),

    // --- Ring buffer ---
    #[error("PCM ring buffer producer dropped for session {0:?}")]
    RingBufferClosed(SessionId),

    // --- OS capabilities ---
    #[error("Windows build {actual} does not meet minimum {required} required for feature '{feature}'")]
    InsufficientWindowsBuild {
        actual: u32,
        required: u32,
        feature: &'static str,
    },

    // --- Render / Capture ---
    #[error("WASAPI render client error: HRESULT {0:#010x}")]
    RenderClient(u32),

    #[error("WASAPI capture client error: HRESULT {0:#010x}")]
    CaptureClient(u32),

    // --- Generic ---
    #[error("Unexpected audio error: {0}")]
    Unexpected(String),
}
```

### §4.3 — `crates/rm-dsp/src/error.rs`

```rust
// crates/rm-dsp/src/error.rs
use thiserror::Error;

#[derive(Debug, Error)]
pub enum DspError {
    #[error("Invalid DSP parameter: field '{field}' = {value} (must be {constraint})")]
    InvalidParameter {
        field: &'static str,
        value: f64,
        constraint: &'static str,
    },

    #[error("Resampler initialization failed: ratio {ratio:.6}, reason: {reason}")]
    ResamplerInit { ratio: f64, reason: String },

    #[error("Buffer size mismatch: expected {expected} frames, got {actual}")]
    BufferSizeMismatch { expected: usize, actual: usize },
}
```

### §4.4 — `crates/rm-config/src/error.rs`

```rust
// crates/rm-config/src/error.rs
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("Profile file not found: {path}")]
    ProfileNotFound { path: String },

    #[error("Profile parse error in '{path}': {source}")]
    ParseError {
        path: String,
        #[source]
        source: toml::de::Error,
    },

    #[error("Profile write error in '{path}': {source}")]
    WriteError {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("LOCALAPPDATA environment variable is not set")]
    LocalAppDataNotSet,

    #[error("Profile format version {actual} is not supported (max supported: {max})")]
    UnsupportedVersion { actual: u32, max: u32 },

    #[error("Profile directory creation failed for '{path}': {source}")]
    DirectoryCreate {
        path: String,
        #[source]
        source: std::io::Error,
    },
}
```

### §4.5 — Comportamiento ante errores fatales por hilo

| Hilo | Fallo fatal | Acción obligatoria |
| :--- | :--- | :--- |
| **UI Thread (STA)** | Falla de Slint / ventana no creada | `tracing::error!` $\to$ escribir `crash.log` $\to$ `std::process::exit(1)` |
| **COM/MTA Thread** | `CoInitializeEx` falla o no se puede crear `IMMDeviceEnumerator` | Enviar `SessionEvent::SessionError` al UI $\to$ mostrar diálogo $\to$ `std::process::exit(1)` |
| **Audio Engine Thread** | `IAudioRenderClient` falla permanentemente | Intentar restart 3 veces cada $1\text{ s}$. Si falla: notificar UI, entregar silencio, **NO crash**. |
| **Stream Bus Thread** | Virtual device desaparece | Intentar restart 3 veces cada $1\text{ s}$. Si falla: desactivar Stream Bus, notificar UI, **NO crash**. |
| **Capture Thread(s)** | Proceso termina / `IAudioCaptureClient` falla | Enviar `SessionEvent::Disappeared` $\to$ terminar hilo limpiamente. No es fatal para el motor. |
| **Watchdog / IPC Thread** | Pipe no se puede crear o abrir | `tracing::warn!` $\to$ continuar sin IPC (funcionalidad degradada, **NO fatal**). |
| **Tokio (Chat)** | Cualquier error | Confinado en feature `chat`. **NUNCA** propaga al motor de audio. |

### §4.6 — Reglas de propagación entre capas

* **Audio thread (hot path, 480 frames cada $10\text{ ms}$):**
  * *Error de procesamiento de un frame:* absorber silenciosamente (`tracing::warn!` + omitir frame corrupto). **NUNCA** `panic!`, **NUNCA** propagar hacia arriba.
  * *Error de infraestructura (`IAudioClient`, ring buffer cerrado):* enviar `EngineError` al supervisor mediante `crossbeam_channel::try_send`. Si el canal está lleno: `tracing::error!` y continuar.
* **COM/MTA thread:**
  * Todos los errores propagados como `AudioError` vía `Result<T, AudioError>`.
  * `ISimpleAudioVolume` falla: 1 reintento $\to$ `SessionEvent::SessionError`.
  * `RegisterSessionNotification` falla: es fatal $\to$ `AudioError::SessionEnumeration`.
* **`rm-ui` (`anyhow`):**
  * Context chain **OBLIGATORIO**: `.context("descripción de la operación")?`.
  * Errores en handlers de UI: `tracing::error!` + notificación no intrusiva en UI.
  * **NUNCA** `panic!` en callbacks de Slint.
  * **NUNCA** bloquear el UI thread en espera de un canal.

### §4.7 — Formato del `crash.log`

* **Ubicación:** `%LOCALAPPDATA%\RustMixer\logs\crash.log`
* **Formato:** JSON estructurado (`tracing-subscriber` con feature `"json"`)
* **Rotación:** nuevo archivo por sesión de ejecución; conservar últimos **10 archivos** (eliminar el más antiguo si $> 10$ archivos en `logs/`).
* **Campos obligatorios por entrada:**

| Campo | Formato / Detalle |
| :--- | :--- |
| `timestamp` | ISO-8601 con zona horaria |
| `level` | `ERROR` \| `WARN` \| `INFO` \| `DEBUG` |
| `thread_name` | Nombre del hilo que originó el evento |
| `module_path` | Ruta del módulo Rust |
| `message` | Mensaje humano legible |
| `fields` | Objeto JSON con contexto adicional |
| `backtrace` | Solo en nivel `ERROR`, si `RUST_BACKTRACE=1` o feature `"diagnostics"` |

---

## §5 — Build Windows: `build.rs`, Manifest y `.cargo/config.toml`

### §5.1 — `.cargo/config.toml` (raíz del workspace)

```toml
# .cargo/config.toml
# Configuración de linker, flags y aliases para el target Windows MSVC.
# Este archivo va en la raíz del workspace junto a Cargo.toml.

[build]
# Sin rustflags globales aquí — los flags van por target para evitar
# aplicarlos a compilaciones cruzadas accidentales.

[target.x86_64-pc-windows-msvc]
rustflags = [
    # Subsistema Windows: suprime la ventana de consola.
    # También se establece en build.rs con println!("cargo:rustc-link-arg=..."),
    # pero lo fijamos aquí como refuerzo.
    "-C", "link-arg=/SUBSYSTEM:WINDOWS",
    "-C", "link-arg=/ENTRY:mainCRTStartup",
]
# NO usar target-cpu=native: impide la distribución del binario.
# Para benchmarks locales con instrucciones nativas, usar:
#   RUSTFLAGS="-C target-cpu=native" cargo bench
linker = "link.exe"

[target.x86_64-pc-windows-gnu]
# GNU target no es el objetivo de distribución. No configurar.

# ==============================================================================
# ALIASES DE CARGO (disponibles con `cargo <alias>`)
# ==============================================================================
[alias]
check-all  = "check --workspace --all-features"
test-all   = "test --workspace --all-features"
clippy-all = "clippy --workspace --all-features -- -D warnings"
fmt-check  = "fmt --all --check"
bench-hot  = "bench --package rm-audio --package rm-dsp"
doc-open   = "doc --workspace --open"
```

### §5.2 — `rm-ui/build.rs`

```rust
// rm-ui/build.rs
//
// Este build script hace cuatro cosas en orden:
//   1. Compila los archivos .slint en rm-ui/ui/
//   2. Embebe el manifiesto de Windows (DPI, UAC, compatibility GUIDs)
//   3. Embebe el icono de la aplicación
//   4. Embebe los metadatos VERSIONINFO para el .exe
//
// Dependencias de build (en rm-ui/Cargo.toml [build-dependencies]):
//   slint-build    = { workspace = true }
//   embed-resource = { workspace = true }

fn main() {
    // 1. COMPILAR ARCHIVOS SLINT
    // Genera código Rust desde rm-ui/ui/main.slint.
    // Falla el build si hay errores de sintaxis en el .slint.
    slint_build::compile("ui/main.slint")
        .expect("Slint compilation failed — check ui/main.slint for syntax errors");

    // 2 + 3 + 4. RECURSOS WINDOWS (manifiesto + icono + VERSIONINFO)
    // embed_resource::compile() llama a rc.exe (MSVC) o windres (MinGW)
    // para compilar el archivo .rc en un .res que el linker embebe en el .exe.
    // En plataformas no-Windows esta llamada es un no-op.
    embed_resource::compile("assets/rustmixer.rc", embed_resource::NONE);

    // 5. INSTRUCCIONES AL LINKER (refuerzo — también están en .cargo/config.toml)
    println!("cargo:rustc-link-arg=/SUBSYSTEM:WINDOWS");
    println!("cargo:rustc-link-arg=/ENTRY:mainCRTStartup");

    // 6. INVALIDACIÓN DE CACHÉ
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=ui/main.slint");
    println!("cargo:rerun-if-changed=ui/components");
    println!("cargo:rerun-if-changed=ui/themes");
    println!("cargo:rerun-if-changed=assets/rustmixer.ico");
    println!("cargo:rerun-if-changed=assets/rustmixer.manifest");
    println!("cargo:rerun-if-changed=assets/rustmixer.rc");
}
```

### §5.3 — `rm-ui/assets/rustmixer.manifest`

```xml
<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<!--
  rustmixer.manifest
  Embebido en rustmixer.exe mediante rustmixer.rc (ID 1, RT_MANIFEST).
  Declarar aquí: UAC, DPI awareness, OS compatibility, long paths, segment heap.
-->
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity
    version="1.0.0.0"
    processorArchitecture="amd64"
    name="com.rustmixer.app"
    type="win32"
  />
  <description>RustMixer Native Windows Audio Session Mixer</description>

  <!-- Compatibilidad de sistema operativo -->
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <!-- Windows Vista -->
      <supportedOS Id="{e2011457-1546-43c5-a5fe-008deee3d3f0}"/>
      <!-- Windows 7 -->
      <supportedOS Id="{35138b9a-5d96-4fbd-8e2d-a2440225f93a}"/>
      <!-- Windows 8 -->
      <supportedOS Id="{4a2f28e3-53b9-4441-ba9c-d69d4a4a6e38}"/>
      <!-- Windows 8.1 -->
      <supportedOS Id="{1f676c76-80e1-4239-95bb-83d0f6d0da78}"/>
      <!-- Windows 10 y Windows 11 (mismo GUID; build diferenciado en runtime) -->
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
    </application>
  </compatibility>

  <!-- Nivel UAC: asInvoker (nunca pide elevación en uso normal; solo .msi) -->
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false" />
      </requestedPrivileges>
    </security>
  </trustInfo>

  <!-- DPI Awareness + rutas largas + Segment Heap -->
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <!-- Windows 10 Anniversary Update (1607) y posterior -->
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">
        PerMonitorV2
      </dpiAwareness>
      <!-- Fallback para versiones anteriores -->
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">
        True/PM
      </dpiAware>
      <!-- Habilitar rutas largas (> 260 caracteres) -->
      <longPathAware xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">
        true
      </longPathAware>
      <!-- Segment Heap: heap moderno de Windows 10+ -->
      <heapType xmlns="http://schemas.microsoft.com/SMI/2020/WindowsSettings">
        SegmentHeap
      </heapType>
    </windowsSettings>
  </application>

  <!-- Controles comunes de Windows v6 -->
  <dependency>
    <dependentAssembly>
      <assemblyIdentity
        type="win32"
        name="Microsoft.Windows.Common-Controls"
        version="6.0.0.0"
        processorArchitecture="*"
        publicKeyToken="6595b64144ccf1df"
        language="*"
      />
    </dependentAssembly>
  </dependency>
</assembly>
```

### §5.4 — `rm-ui/assets/rustmixer.rc`

```rc
// rustmixer.rc
// Compilado por embed-resource en build.rs con rc.exe (MSVC) o windres (MinGW).
// Embebe en rustmixer.exe: icono, manifiesto de aplicación y metadatos de versión.

// ICONO DE APLICACIÓN (ID 1)
1 ICON "rustmixer.ico"

// MANIFIESTO DE APLICACIÓN (Tipo RT_MANIFEST = 24, ID 1)
1 24 "rustmixer.manifest"

// METADATOS DE VERSIÓN (VERSIONINFO)
1 VERSIONINFO
FILEVERSION    0,1,0,0
PRODUCTVERSION 0,1,0,0
FILEFLAGSMASK  0x3fL
FILEFLAGS      0x0L
FILEOS         0x40004L
FILETYPE       0x1L
FILESUBTYPE    0x0L
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904b0"
        BEGIN
            VALUE "CompanyName",      "RustMixer Contributors\0"
            VALUE "FileDescription",  "RustMixer Native Windows Audio Session Mixer\0"
            VALUE "FileVersion",      "0.1.0.0\0"
            VALUE "InternalName",     "rustmixer\0"
            VALUE "LegalCopyright",   "Copyright 2026 RustMixer Contributors\0"
            VALUE "OriginalFilename", "rustmixer.exe\0"
            VALUE "ProductName",      "RustMixer\0"
            VALUE "ProductVersion",   "0.1.0\0"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x409, 1200
    END
END
```

### §5.5 — Notas de assets y directiva obligatoria en Slint 1.19

* `rm-ui/assets/rustmixer.ico`: multi-resolución ($16 \times 16$, $32 \times 32$, $48 \times 48$, $256 \times 256$ PNG embedded). Generar como tarea de CI pre-commit (no en `build.rs`):
  ```bash
  magick source.png -resize 256x256 -define icon:auto-resize="256,48,32,16" rustmixer.ico
  ```
* `rm-ui/ui/`: `main.slint`, `components/{channel_strip,vu_meter,fader,master_bus}.slint`, `themes/{dark,light,palette}.slint`.
* **Regla crítica de Slint 1.19:** Todo archivo `.slint` y toda invocación de la macro `slint::slint!` debe incluir `#[edition = "1.19"]` en la primera línea. Sin esto, Slint 1.19 emite una advertencia de deprecación que `-D warnings` convierte en error de compilación en CI.

```slint
// main.slint — primera línea obligatoria en Slint 1.19
#[edition = "1.19"]

import { } from "...";

export component MainWindow inherits Window { ... }
```

---

## §6 — Convenciones de código completas

### §6.1 — `rustfmt.toml` (raíz del workspace)

```toml
# rustfmt.toml
# Formato canónico para RustMixer.
# CI falla si `cargo fmt --all --check` devuelve código no-cero.
# Ejecutar antes de cada commit: cargo fmt --all

edition                    = "2021"
max_width                  = 100
hard_tabs                  = false
tab_spaces                 = 4
imports_granularity        = "Crate"
imports_layout             = "HorizontalVertical"
group_imports              = "StdExternalCrate"
fn_params_layout           = "Tall"
fn_single_line             = false
trailing_comma             = "Vertical"
trailing_semicolon         = true
match_block_trailing_comma = true
normalize_doc_attributes   = true
use_small_heuristics       = "Default"
reorder_imports            = true
reorder_modules            = true
remove_nested_parens       = true
merge_derives              = true
```

### §6.2 — Política Clippy

Pegar estos atributos al inicio del `src/lib.rs` o `src/main.rs` de cada crate miembro:

```rust
// ============================================================================
// CLIPPY POLICY — paste at the top of every lib.rs / main.rs
// ============================================================================
#![deny(
    // Prohibir unwrap() y expect() en producción
    clippy::unwrap_used,
    clippy::expect_used,
    // Prohibir panic! en producción
    clippy::panic,
    // Obligar a usar .get() en lugar de indexación directa
    clippy::indexing_slicing,
    // Casts peligrosos deben ser explícitos
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    // Desbordamiento aritmético debe ser explícito
    clippy::arithmetic_side_effects,
    // Documentación obligatoria en items
    clippy::missing_docs_in_private_items,
    // Resultados ignorados
    clippy::must_use_candidate,
    // Documentación de errores y panics en funciones públicas
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
)]
#![warn(
    // Warnings útiles (no fallan CI salvo -D warnings)
    clippy::todo,
    clippy::dbg_macro,
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::pedantic,
    clippy::nursery,
)]
#![allow(
    // Excepciones globales justificadas
    clippy::module_name_repetitions, // AudioError en módulo audio aceptable
)]
```

**Excepciones adicionales por crate** (añadir localmente con `#[allow(...)]`):

| Crate | Excepción permitida | Justificación |
| :--- | :--- | :--- |
| `rm-dsp` | `clippy::float_arithmetic` | DSP requiere aritmética `f32` intensiva |
| `rm-audio` | `clippy::too_many_arguments` | Firmas WASAPI tienen muchos parámetros |
| `rm-ui` | `clippy::too_many_lines` | Handlers Slint pueden ser largos |

**CI:** `cargo clippy --workspace --all-features -- -D warnings` debe producir salida vacía.

### §6.3 — Política `unsafe`

* **Principio:** `unsafe` está permitido únicamente en `rm-audio`, en los submódulos `wasapi/` y `com.rs` (y `session.rs` según la tabla de abajo — ver **§11.9**). Está prohibido en `rm-dsp`, `rm-config`, `rm-ipc`, `rm-watchdog`, `rm-ui` y `rm-chat`.
* **Regla del comentario `// SAFETY:`:** Todo bloque `unsafe { ... }` requiere un comentario `// SAFETY:` inmediatamente anterior con estos **tres componentes**:
  1. Qué invariante se está cumpliendo manualmente.
  2. Por qué el compilador no puede verificarlo.
  3. Qué rompería el invariante y cómo se previene.

```rust
// CORRECT:
//
// SAFETY: `raw_ptr` is non-null (checked with .is_null() two lines above),
// correctly aligned for IAudioClient (guaranteed by Win32 QueryInterface which
// only succeeds if the requested interface is supported), and lives as long as
// this scope (the COM reference is owned by `audio_client_guard` which calls
// Release on drop). No other thread holds a mutable reference to this object
// because COM objects are free-threaded only when IAgileObject is implemented,
// which IAudioClient is not — we enforce single-threaded access via our
// COM/MTA thread model.
let pcm_buffer = unsafe { (*raw_ptr).GetBuffer(frame_count)? };

// INCORRECT — missing SAFETY comment:
let pcm_buffer = unsafe { (*raw_ptr).GetBuffer(frame_count)? };
```

* **Wrappers RAII obligatorios:** Todo recurso COM o handle Win32 que requiera liberación explícita DEBE envolverse en un struct RAII antes de salir del bloque `unsafe`. Nunca almacenar raw pointers COM fuera de un wrapper.

```rust
/// RAII wrapper for a Windows COM object obtained via CoCreateInstance or
/// QueryInterface. Calls Release on drop (implicit in the windows crate's
/// Drop implementation for COM interface types).
///
/// Usage: wrap immediately after acquiring, before any `?` or `return`.
pub struct ComGuard<T>(pub T);

impl<T> std::ops::Deref for ComGuard<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}
```

**Dónde se permite `unsafe`:**

| Archivo | Uso autorizado |
| :--- | :--- |
| `rm-audio/src/wasapi/capture.rs` | Wrappers de `ActivateAudioInterfaceAsync`, `IAgileObject` |
| `rm-audio/src/wasapi/render.rs` | Wrappers de `IAudioRenderClient` |
| `rm-audio/src/wasapi/com.rs` | Guards RAII de `CoInitializeEx` |
| `rm-audio/src/session.rs` | Solo para unwrapping de COM pointers (ver **§11.9**) |
| Cualquier otro archivo | **Prohibido absolutamente** |

### §6.4 — Idioma del código

| Elemento | Idioma | Ejemplo |
| :--- | :--- | :--- |
| Identificadores (variables, funciones, structs, módulos, enums) | Inglés | `fader_volume`, `AudioEngine`, `BusKind::Monitor` |
| Comentarios internos (lógica) | Inglés | `// Apply gain ramp to avoid clicks` |
| Comentarios `// SAFETY:` | Inglés | Convención establecida en el ecosistema Rust |
| Doc comments (`///`, `//!`) | Inglés | `/// Returns the current fader volume.` |
| Commits de Git | Inglés | `feat(rm-audio): add WASAPI capture session detection` |
| Comentarios `TODO:` | Inglés + número de issue | `// TODO (#42): implement reverb tail` |
| Strings de UI (`.slint` i18n) | Español / Inglés (ver §11.4) | `i18n/es.toml`, `i18n/en.toml` |
| Archivos de traducción | Etiqueta BCP-47 | `i18n/es.toml`, `i18n/en.toml`, `i18n/fr.toml` |
| Documentos de arquitectura (como este) | Español | Solo documentación, nunca código |

> **Prohibición:** Ningún comentario en español dentro de archivos `.rs`.

### §6.5 — Estructura de módulos

**Regla:** No usar `mod.rs`. Usar *file-per-module* (estilo Rust 2018+).

```text
CORRECTO:
crates/rm-audio/src/
├── lib.rs             <- re-exportaciones públicas únicamente
├── types.rs           <- §3.1 tipos públicos
├── error.rs           <- §4.2 AudioError
├── engine.rs          <- AudioEngine struct + impl
├── session.rs         <- gestión de IAudioSessionControl2
├── watchdog.rs        <- coordinación con rm-watchdog
└── wasapi/
    ├── capture.rs     <- ActivateAudioInterfaceAsync + IAgileObject
    ├── render.rs      <- IAudioRenderClient
    └── com.rs         <- CoInitializeEx, RAII guards COM

INCORRECTO:
crates/rm-audio/src/
└── wasapi/
    └── mod.rs         <- NUNCA usar mod.rs
```

`lib.rs` solo contiene re-exportaciones públicas:

```rust
// crates/rm-audio/src/lib.rs
pub mod types;
pub mod error;

// Re-export the public API surface
pub use types::{
    SessionId, SessionGuid, ChannelState, SessionEvent,
    AudioEngineConfig, BusKind, WindowsCapabilities,
};
pub use error::AudioError;

mod engine;
mod session;
mod watchdog;
mod wasapi;

pub use engine::AudioEngine;
```

### §6.6 — Política de doc comments

```rust
/// Doc comment OBLIGATORIO en:
///   - Todos los items `pub` en todos los crates
///   - Todos los campos `pub` de structs públicos
///   - Todos los variants de enums públicos
///   - Todos los métodos `pub` con lógica no obvia
///
/// Formato estándar:
///
/// Primera línea: descripción concisa (máx 80 chars), terminada en punto.
///
/// Párrafo adicional si la función tiene comportamiento no obvio.
///
/// # Errors
/// Obligatorio si la función devuelve `Result` — describir cuándo falla.
///
/// # Panics
/// Solo si la función puede panic y solo si está justificado.
///
/// # Safety
/// Obligatorio en funciones `unsafe fn` — describir invariantes del caller.
///
/// # Examples
/// ```rust
/// // Ejemplo compilable si es posible
/// ```
```

### §6.7 — Convenciones de naming específicas del proyecto

| Concepto | Sufijo / Patrón | Ejemplo |
| :--- | :--- | :--- |
| `Arc<AtomicF32>` para VU/fader | (ninguno — el tipo ya describe) | `fader_volume: Arc<AtomicF32>` |
| Canales crossbeam sender | `_tx` | `session_event_tx` |
| Canales crossbeam receiver | `_rx` | `session_event_rx` |
| Guards RAII de WASAPI | `_guard` | `audio_client_guard` |
| Feature flags en código | `cfg!(feature = "...")` | `cfg!(feature = "process-loopback")` |
| Constantes de tiempo en ms | `_MS` | `const DUCKING_ATTACK_MS: f32 = 100.0;` |
| Constantes de tiempo en frames | `_FRAMES` | `const BUFFER_FRAMES: u32 = 480;` |
| Constantes dBFS | `_DBFS` | `const LIMITER_CEILING_DBFS: f32 = -0.1;` |
| Constantes de sample rate | `_HZ` | `const SAMPLE_RATE_HZ: u32 = 48_000;` |
| Statics de `OnceLock` | `ALL_CAPS` | `static WIN_CAPS: OnceLock<WindowsCapabilities>` |

### §6.8 — Checklist pre-commit

```bash
cargo fmt --all                                      # formatear
cargo fmt --all --check                              # verificar formato
cargo clippy --workspace --all-features -- -D warnings # lints
cargo test --workspace                               # tests unitarios
cargo check --workspace --all-features               # compilación limpia
```

---

## §7 — Árbol completo del repositorio (primer commit)

```text
rustmixer/
├── Cargo.toml                           <- §1 workspace raíz
├── Cargo.lock                           <- SIEMPRE versionado en VCS
├── .cargo/
│   └── config.toml                      <- §5.1 (incluye [alias])
├── rustfmt.toml                         <- §6.1
├── .gitignore
├── README.md
├── crates/
│   ├── rm-audio/
│   │   ├── Cargo.toml                   <- §2.1
│   │   ├── src/
│   │   │   ├── lib.rs                   <- re-exportaciones públicas
│   │   │   ├── types.rs                 <- §3.1
│   │   │   ├── error.rs                 <- §4.2
│   │   │   ├── engine.rs                <- AudioEngine (vacío en primer commit)
│   │   │   ├── session.rs               <- COM session manager (vacío)
│   │   │   ├── watchdog.rs              <- watchdog coordination (vacío)
│   │   │   └── wasapi/
│   │   │       ├── capture.rs           <- process loopback (vacío)
│   │   │       ├── render.rs            <- render client (vacío)
│   │   │       └── com.rs               <- COM init + RAII guards (vacío)
│   │   └── benches/
│   │       └── audio_hot_path.rs        <- benchmark placeholder
│   ├── rm-dsp/
│   │   ├── Cargo.toml                   <- §2.2
│   │   ├── src/
│   │   │   ├── lib.rs
│   │   │   ├── types.rs                 <- §3.2 (DspConfig, EqBand, EqFilterType)
│   │   │   ├── error.rs                 <- §4.3
│   │   │   ├── gain.rs                  <- Gain processor (vacío)
│   │   │   ├── limiter.rs               <- Brick wall limiter (vacío)
│   │   │   ├── gate.rs                  <- Noise gate (vacío)
│   │   │   ├── compressor.rs            <- Compressor (vacío)
│   │   │   ├── eq.rs                    <- 4-band biquad IIR EQ (vacío)
│   │   │   ├── deesser.rs               <- De-esser (vacío)
│   │   │   └── ducking.rs               <- Audio ducking (vacío)
│   │   └── benches/
│   │       └── dsp_chain.rs
│   ├── rm-config/
│   │   ├── Cargo.toml                   <- §2.3
│   │   └── src/
│   │       ├── lib.rs
│   │       ├── types.rs                 <- §3.3
│   │       ├── error.rs                 <- §4.4
│   │       ├── profile.rs               <- load/save AppProfile (vacío)
│   │       └── backup.rs                <- auto-backup logic (vacío)
│   ├── rm-ipc/
│   │   ├── Cargo.toml                   <- §2.4
│   │   └── src/
│   │       ├── lib.rs
│   │       ├── types.rs                 <- §3.4
│   │       └── server.rs                <- named pipe server (vacío; ver §11.8 para error.rs)
│   ├── rm-watchdog/
│   │   ├── Cargo.toml                   <- §2.5
│   │   └── src/
│   │       └── main.rs                  <- watchdog binary (vacío)
│   └── rm-chat/
│       ├── Cargo.toml                   <- §2.6
│       └── src/
│           └── lib.rs                   <- Twitch chat (vacío, feature-gated)
├── rm-ui/
│   ├── Cargo.toml                       <- §2.7
│   ├── build.rs                         <- §5.2
│   ├── assets/
│   │   ├── rustmixer.ico                <- multi-res: 16, 32, 48, 256 px
│   │   ├── rustmixer.manifest           <- §5.3
│   │   └── rustmixer.rc                 <- §5.4
│   ├── ui/
│   │   ├── main.slint                   <- ventana principal (#[edition = "1.19"])
│   │   ├── components/
│   │   │   ├── channel_strip.slint
│   │   │   ├── vu_meter.slint
│   │   │   ├── fader.slint
│   │   │   └── master_bus.slint
│   │   ├── themes/
│   │   │   ├── dark.slint               <- tema oscuro (default)
│   │   │   ├── light.slint              <- tema claro
│   │   │   └── palette.slint            <- definiciones de colores/tokens
│   │   └── i18n/
│   │       ├── en.toml                  <- Inglés (referencia; ver §11.4)
│   │       └── es.toml                  <- Español (default del usuario; ver §11.4)
│   └── src/
│       ├── main.rs                      <- bootstrap, OnceLock<WindowsCapabilities>
│       ├── app.rs                       <- AppState, event loop
│       ├── audio_bridge.rs              <- puente UI <-> rm-audio
│       └── config_bridge.rs             <- puente UI <-> rm-config
└── docs/
    ├── architecture-v3.0.md             <- Architecture document (referencia)
    └── pre-code-package-v2.0.md         <- ESTE DOCUMENTO
```

**`.gitignore` mínimo:**

```gitignore
/target/
*.pdb
*.pdb.tmp
# NO ignorar Cargo.lock — es binario y se versiona
```

---

## §8 — Stop-List: lo que el agente nunca debe hacer

Esta lista es absoluta y no negociable. Si una decisión de implementación choca con algún punto de aquí, **el agente debe parar y preguntar**.

### §8.1 — Dependencias prohibidas

| Dependencia prohibida | Motivo |
| :--- | :--- |
| `cpal` | Irrelevante para proyecto Windows-only. No soporta COM sessions ni process loopback. |
| `wasapi` (crate HEnquist) | No expone `ActivateAudioInterfaceAsync` ni estructuras de process loopback. |
| `baseplug` | Crea plugins, no hostea plugins. No es un host CLAP/VST3. |
| `vst3-sys` | Solo FFI bindings para VST3 SDK. Hosting de plugins es Product 3 vía `clack-host`. |
| `clack-host` sin feature-gate | Solo en Product 3, no en Products 1–2. |
| Cualquier crate de red en `default` | 100% offline. Red solo en feature `chat` (no default). |
| NDI / OSC / otro protocolo de red para OBS | OBS se integra por virtual device, no por red. |
| `obs-websocket` para inyección de audio | No es viable para audio; usar el único virtual device `"RustMixer Stream"`. |

### §8.2 — Patrones de código prohibidos

| Patrón prohibido | Motivo / Alternativa obligatoria |
| :--- | :--- |
| `.unwrap()` en producción | Prohibido. Usar `Result`, `match` o `if let`. |
| `.expect()` en producción | Prohibido. Mismo criterio que `.unwrap()`. |
| `panic!()` en producción | Prohibido. Retornar `Err(...)`. |
| `Ordering::Relaxed` en atómicos cross-thread | Incorrecto según el modelo de memoria de Rust (aunque funcione en x86). Usar `Release` / `Acquire`. |
| `crossbeam_channel::bounded(0)` / `SyncSender(0)` | Bloquea el hilo emisor. Usar `bounded(64)` + `try_send`. |
| `String` como clave en hot path de audio | Lento, alloca en hot path. Usar `SessionId` (`u64` FNV-1a) siempre. |
| `mod.rs` | Estilo antiguo y confuso. Usar file-per-module (Rust 2018+). |
| `target-cpu=native` en distribución | Binario no distribuible. Solo en benchmarks locales vía `RUSTFLAGS`. |
| Comentarios en español en archivos `.rs` | Inconsistente con §6.4. Inglés en todo el código. |
| `#[allow(clippy::unwrap_used)]` sin justificación | Evasión de la política. Si se necesita excepcionalmente, justificar en PR. |
| `unsafe` fuera de `rm-audio/src/wasapi/` o `rm-audio/src/wasapi/com.rs` (y `session.rs` según §11.9) | Prohibido. Usar abstracciones seguras. |
| Acceder a WASAPI desde `rm-ui` directamente | Viola separación de responsabilidades. Siempre vía `rm-audio::AudioEngine`. |
| Crear más de 1 dispositivo virtual | Contra arquitectura: 0 en Product 1, máximo 1 en Product 2 (`"RustMixer Stream"`). |
| `"Pro Audio"` como tarea MMCSS | Monopoliza un core. Usar siempre `"Audio"`. |
| `RegisterSessionNotification` desde el UI thread (STA) | Viola COM threading. Solo desde COM/MTA thread. |
| Callback de `IAudioSessionNotification` llamando GUI o bloqueando | Riesgo de deadlock COM. El callback solo envía por `crossbeam_channel::try_send`. |
| Omitir `GetCount()` tras `RegisterSessionNotification` | Las sesiones existentes no se notifican. Llamar `GetCount()` inmediatamente después. |
| `IActivateAudioInterfaceCompletionHandler` sin `IAgileObject` | Falla en Windows. Implementar ambas interfaces obligatoriamente. |
| Hooks globales de teclado (`SetWindowsHookEx`) | Riesgo EAC/anticheat. Usar `global-hotkey` (`RegisterHotKey` Win32). |
| Twitch chat / Tokio en features `default` | Viola 100% offline. Feature `chat` no default, Tokio aislado. |
| Poner `ISimpleAudioVolume` a `0.0` sin advertir al usuario | Rompe el control de volumen nativo. Documentar en onboarding UI. |

---

## §9 — Checklist de verificación Pre-PR

Antes de abrir cualquier Pull Request, verificar cada bloque:

### §9.1 — Compilación y formato

```bash
# Todo debe terminar con exit code 0
cargo fmt --all --check
cargo clippy --workspace --all-features -- -D warnings
cargo build --workspace --all-features
cargo test --workspace --all-features
cargo check --workspace --all-features
```

### §9.2 — Verificación de versiones (ejecutar una vez al iniciar el proyecto)

```bash
# Verificar que Rust >= 1.95 está instalado
rustc --version
# Debe mostrar: rustc 1.95.x o superior

# Verificar que el workspace resuelve sin duplicados de windows-core
cargo tree -d | grep windows
# No debe haber dos versiones diferentes de windows-core en el árbol
```

### §9.3 — Métricas de CI / QA (en cada release)

| Métrica | PASS (Objetivo) | FAIL (Bloqueante) |
| :--- | :--- | :--- |
| RAM idle (0 sesiones) | $< 50\text{ MB}$ Private Bytes | $> 55\text{ MB}$ |
| RAM normal (8 sesiones activas) | $< 80\text{ MB}$ Private Bytes | $> 90\text{ MB}$ |
| CPU idle (8 sesiones, sin audio activo) | $< 2\%$ | $> 3\%$ |
| CPU con audio + DSP activos | $< 10\%$ | $> 15\%$ |
| Latencia Monitor Bus end-to-end | $< 30\text{ ms}$ | $> 40\text{ ms}$ |
| Tiempo de arranque hasta primera ventana | $< 1.5\text{ s}$ | $> 2\text{ s}$ |
| Latencia de detección de sesión nueva | $< 500\text{ ms}$ | $> 1\text{ s}$ |
| Recuperación de crash por watchdog | $< 2\text{ s}$ | $> 3\text{ s}$ |
| Glitches en 1 hora de audio continuo | 0 glitches | $\ge 1$ glitch (análisis WAV) |
| Dispositivos virtuales instalados | $\le 1$ | $> 1$ (`Get-AudioDevice` en PowerShell) |
| Regresión en benchmarks hot path | $< 10\%$ vs baseline | $\ge 10\%$ (criterion) |

* **Hardware de referencia para QA:** Intel Core i7-10750H, 16 GB DDR4 2933 MHz, Windows 11 22H2 build 22621, Realtek HD Audio + USB DAC.
* **Medición de RAM:** **Process Hacker** $\to$ columna `Private Bytes` del proceso `rustmixer.exe`. No usar Task Manager (muestra *Working Set*, no *Private Bytes*).

### §9.4 — Verificación de seguridad de `unsafe` y dependencias

Antes de cada merge que toque `rm-audio/src/wasapi/`:

- [ ] Cada bloque `unsafe { ... }` tiene comentario `// SAFETY:` con los 3 componentes (§6.3).
- [ ] No hay raw COM pointers almacenados fuera de un struct RAII.
- [ ] `cargo audit` no reporta advisories para las dependencias del workspace.

```bash
# Instalar si no está disponible:
cargo install cargo-audit
# Ejecutar:
cargo audit
```

---

## §10 — Orden de implementación recomendado

El agente debe implementar en este **orden exacto**. Cada paso debe compilar y pasar tests antes de continuar al siguiente:

- [ ] **PASO 1: Estructura del repositorio**  
  Crear todo el árbol de §7 con archivos vacíos (`.rs` con `// TODO` placeholder).  
  *Verificar:* `cargo check --workspace` pasa.

- [ ] **PASO 2: `rm-dsp`** *(puro Rust, cero dependencias OS, testeable desde el inicio)*  
  `types.rs` (§3.2: `DspConfig`, `EqBand`, `EqFilterType`, `Default` impl), `error.rs` (§4.3), `gain.rs` (multiplicador `f32` con ramp anti-click) y tests unitarios para `gain.rs`.  
  *Verificar:* `cargo test -p rm-dsp` pasa.

- [ ] **PASO 3: `rm-config`** *(IO local, sin WASAPI, fácil de probar)*  
  `types.rs` (§3.3: todos los tipos), `error.rs` (§4.4), `profile.rs` (load/save con `serde` + `toml`), `backup.rs` (auto-delete $> 30$ días o $> 50$ archivos) y tests unitarios de round-trip serialización.  
  *Verificar:* `cargo test -p rm-config` pasa.

- [ ] **PASO 4: `rm-audio` — tipos y estructura** *(sin WASAPI todavía)*  
  `types.rs` (§3.1: todos los tipos) y `error.rs` (§4.2).  
  *Verificar:* `cargo check -p rm-audio` pasa.

- [ ] **PASO 5: `rm-audio` — COM/WASAPI wrappers**  
  `wasapi/com.rs` (`CoInitializeEx`, guards RAII), `session.rs` (`IMMDeviceEnumerator`, `IAudioSessionManager2`), `wasapi/render.rs` (`IAudioRenderClient`, Monitor Bus básico).  
  *Verificar:* `cargo build -p rm-audio` pasa en Windows.

- [ ] **PASO 6: `rm-ipc`** *(named pipe)*  
  `types.rs` (§3.4) y `server.rs` (`\\.\pipe\RustMixerControl` básico).  
  *Verificar:* `cargo build -p rm-ipc` pasa.

- [ ] **PASO 7: `rm-watchdog`** *(binario auxiliar)*  
  `main.rs` (conecta al pipe y restaura `ISimpleAudioVolume` a `1.0` en crash).  
  *Verificar:* `cargo build -p rm-watchdog` pasa.

- [ ] **PASO 8: `rm-ui` — bootstrap y UI básica**  
  `main.slint` (ventana básica con `#[edition = "1.19"]`), `main.rs` (`OnceLock<WindowsCapabilities>`, arranque de hilos, event loop Slint) y `audio_bridge.rs` (puente UI $\leftrightarrow$ `rm-audio`).  
  *Verificar:* `cargo build -p rm-ui` pasa y la ventana abre.

- [ ] **PASO 9: Integración canales, faders y VU meters (Product 1 completo)**  
  `channel_strip.slint` + `vu_meter.slint` + `fader.slint`, perfil básico (load/save `ChannelProfile`), hotkeys globales con `global-hotkey` e icono de bandeja del sistema (tray).  
  *Verificar:* métricas de QA de §9.3.

---

## §11 — Auditoría técnica de consistencia y correcciones OCR

> **Acción requerida antes de codificar:** Los puntos marcados como **ALTA** o **MEDIA** representan inconsistencias reales heredadas del borrador fuente. El agente **debe confirmar** su resolución con el usuario antes de escribir los archivos afectados.

| ID | Severidad | Hallazgo / Inconsistencia | Acción requerida / Corrección aplicada |
| :---: | :---: | :--- | :--- |
| **§11.1** | **ALTA** | `SessionEvent::AutoConfigured` en `rm-audio/src/types.rs` referencia `crate::super_types::ChannelProfile`, que no existe y generaría dependencia circular con `rm-config`. | **Detenerse y preguntar** si `ChannelProfile` se mueve a `rm-audio` o si `AutoConfigured` transporta datos desacoplados / un `Arc` o se mueve a un crate compartido. |
| **§11.2** | **ALTA** | `crates/rm-config/Cargo.toml` omite `rm-audio` y `rm-dsp` aunque `rm-config/src/types.rs` (§3.3) importa tipos de ambos. | Confirmar path dependencies antes de añadir `rm-audio = { path = "../rm-audio" }` y `rm-dsp = { path = "../rm-dsp" }`. |
| **§11.3** | **MEDIA** | `crates/rm-watchdog/Cargo.toml` omite `rm-ipc`, contradiciendo §3.5 (consume `rm-ipc`) mientras §0.9/Paso 7 mencionan restaurar `ISimpleAudioVolume` directo. | Confirmar si `rm-watchdog` importa `rm-ipc` o se comunica solo por named pipe Win32 directo. |
| **§11.4** | **MEDIA** | Idioma por defecto inconsistente: §0.6 y §3.3 fijan `"en"`, mientras §6.4 y §7 describen `i18n/es.toml` como default del usuario. | Confirmar si `AppProfile::default().ui_language` debe ser `"en"` o `"es"`. |
| **§11.5** | **ALTA** | En `DspConfig::default()`, el doc comment exige valor negativo (`-12.0`) para `ducking_reduction_db`, pero la extracción OCR perdió el signo (`12.0`). | Corregido a `-12.0` en §3.2; verificar también que `comp_threshold_db` quede en `-18.0`. |
| **§11.6** | **RESUELTO** | `[alias]` aparecía tanto en `Cargo.toml` (§1) como en `.cargo/config.toml` (§5.1). Cargo solo permite `[alias]` en `.cargo/config.toml`. | Consolidado exclusivamente en **§5.1** con sintaxis válida (`-- -D warnings`, `--all-features`, `--package rm-audio --package rm-dsp`). |
| **§11.7** | **MEDIA** | El comentario fuente mencionaba `windows 0.101.0` junto a "no hay umbrella $\ge 0.100$ en crates.io". | La versión canónica fijada es `=0.62.2`. Prohibido actualizar sin autorización explícita. |
| **§11.8** | **MEDIA** | §4.1 ordena `thiserror` en `rm-ipc`, pero no existe `crates/rm-ipc/src/error.rs` ni en §4 ni en el árbol §7. | Confirmar la definición de `IpcError` antes de iniciar el Paso 6. |
| **§11.9** | **MEDIA** | Alcance exacto de `unsafe`: §6.3 lista `wasapi/{capture,render,com}.rs` y `session.rs`; §8.2 solo cita `wasapi/` y `com.rs`. | Confirmar si `rm-audio/src/session.rs` queda explícitamente autorizado para unwrapping COM con `// SAFETY:`. |
| **§11.10** | **BAJA** | §0.5 menciona `AtomicBool` para hotkeys, mientras §3.1 impone `AtomicU32` para flags booleanos (`muted`, `clip_flag`, `visible`). | Confirmar si los flags de hotkeys deben unificarse a `AtomicU32`. |
| **§11.11** | **MEDIA** | `rm-ui/Cargo.toml` activa `process-loopback` dentro de `default`, aunque la feature se etiqueta para Product 2. | Confirmar si se mantiene compilada con runtime gating (`WindowsCapabilities`) en Product 1 o si se quita de `default`. |
| **§11.12** | **RESUELTO** | Erratas de digitalización/OCR depuradas automáticamente en todo el documento. | `ver §5.4` $\to$ `ver §6.4`; `fny` $\to$ `fnv`; `1to` $\to$ `lto`; `vu_peak_1`/`vu_rms_1` $\to$ `vu_peak_l`/`vu_rms_l`; `Structured Storage` $\to$ `StructuredStorage`; rutas `../crates/...` normalizadas; `cargo:rerun-if-changed=` con `=`; `XML`/`RC` limpiados; `>59` $\to$ `>50` archivos; `Slint rubato` $\to$ `rubato`. |

---

*Fin del documento — Versión 2.0 (Canónica) · 2026-12-17. Próxima acción: resolver confirmaciones de **§11** y ejecutar el **Paso 1** de **§10**.*
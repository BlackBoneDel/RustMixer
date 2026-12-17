# RustMixer — Notas de implementación (Product 1)

> Documento de apoyo al implementador. Complementa a
> [`pre-code-package-v2.0.md`](pre-code-package-v2.0.md) (documento canónico) y
> documenta **cómo se resolvió cada punto abierto de §11** y las desviaciones
> mínimas necesarias para que el workspace sea consistente.
>
> Idioma: español (documentación, §6.4). El código fuente y sus comentarios van
> en inglés.

---

## 1. Resolución de los puntos abiertos de §11

El usuario delegó expresamente la decisión de todos los puntos §11 ("decide lo
mejor con autogestión e investigación"). Estas son las decisiones adoptadas y su
justificación.

| ID | Decisión adoptada | Justificación |
| :--- | :--- | :--- |
| **§11.1** (ALTA) | `ChannelProfile` se define en **`crates/rm-audio/src/types.rs`**. `SessionEvent::AutoConfigured { id, profile: ChannelProfile }` se conserva tal cual. `rm-config` re-exporta `ChannelProfile`, `BusKind` y `SessionGuid` desde `rm-audio::types`. | El evento debe transportar el perfil al hilo de UI sin que `rm-audio` dependa de `rm-config`. Como `ChannelProfile` embebe `DspConfig` (de `rm-dsp`, puro y sin dependencias OS), la dirección `rm-audio → rm-dsp` no crea ciclos. Alternativa B (evento desacoplado) obligaba a la UI a consultar `rm-config` en el callback COM y perdía la semántica del variant; la alternativa C (crate nuevo) añadía un miembro no previsto en §1/§7. |
| **§11.2** (ALTA) | `rm-config` declara `rm-audio = { path = "../rm-audio" }` y `rm-dsp = { path = "../rm-dsp" }`. `rm-audio` declara `rm-dsp = { path = "../rm-dsp" }`. `rm-dsp` no depende de nadie del workspace. | Grafo acíclico: `rm-dsp ← rm-audio ← rm-config ← rm-ui` y `rm-audio ← rm-ui`. `rm-watchdog` no depende de `rm-audio` (§11.3). |
| **§11.3** (MEDIA) | `rm-watchdog` depende de **`rm-ipc`** (`IpcCommand`/`IpcResponse`) y restaura `ISimpleAudioVolume` con COM/Win32 directo (`windows`), sin `rm-audio`. | Reutiliza el protocolo del pipe sin duplicarlo y respeta §3.5 ("no importa `rm-audio`"). |
| **§11.4** (MEDIA) | `AppProfile::default().ui_language = "en"`. `rm-ui/ui/i18n/en.toml` y `es.toml` existen; `config_bridge::effective_language` cae a `"en"` para etiquetas no soportadas. | Coherente con §0.6, §3.3 y §6.4 (código en inglés). Cambiar el default es una línea en `crates/rm-config/src/types.rs`. |
| **§11.5** (ALTA) | `ducking_reduction_db = -12.0` (ya corregido en §3.2) y `comp_threshold_db = -18.0`. Hay test que verifica el signo en el TOML serializado. | Sin cambios adicionales. |
| **§11.6** (RESUELTO) | `[alias]` solo en `.cargo/config.toml`; `Cargo.toml` raíz sin tabla `[alias]`. | Sin cambios. |
| **§11.7** (MEDIA) | `windows = "=0.62.2"` fijado; sin `windows-core` declarado por separado. | Sin cambios. |
| **§11.8** (MEDIA) | Nuevo `crates/rm-ipc/src/error.rs` con `enum IpcError` (`thiserror`): `PipeCreate`, `PipeConnect`, `Read`, `Write`, `MessageTooLarge`, `Protocol`, `Json`, `ChannelClosed`, más `from_os_code`. Re-exportado en `lib.rs`. | §4.1 exige `thiserror` en `rm-ipc`; el enum es el mínimo necesario para el servidor del Paso 6 y sus tests. |
| **§11.9** (MEDIA) | `unsafe` autorizado solo en `rm-audio/src/wasapi/**` y `rm-audio/src/session.rs` (unwrapping COM), con comentario `// SAFETY:` de tres componentes. Añadida **una excepción documentada**: `rm-audio/src/system.rs` para la llamada FFI a `RtlGetVersion` (§0.3), con su `// SAFETY:`. | §0.3 exige `RtlGetVersion`; `windows` crate lo expone como `unsafe fn`. Es la única forma segura de detectar el build real. |
| **§11.10** (BAJA) | Todos los flags booleanos compartidos usan `AtomicU32` (0/1) con `Release`/`Acquire`, incluidos los de hotkeys. `AtomicBool` no se usa en el estado compartido. | Coherencia con §3.1 (`muted`, `clip_flag`, `visible`). |
| **§11.11** (MEDIA) | `process-loopback` permanece en `default` de `rm-ui` durante Product 1, con **runtime gating**: `stream_bus_enabled = cfg!(feature = "process-loopback") && caps.supports_process_loopback()` en `rm-ui/src/main.rs`. | Compila la feature desde el inicio y la desactiva en builds < 20348 (UI muestra "unavailable on this Windows build"). |
| **§11.12** (RESUELTO) | Sin acción. | — |

---

## 2. Desviaciones mínimas respecto al documento canónico

Todas están justificadas y son reversibles en una línea:

1. **`rust-version = "1.95"`** se mantiene tal cual (aunque hoy la cadena
   estable publicada sea anterior); es la MSRV obligatoria de Slint 1.19 (§0.2).
   Consecuencia práctica: el primer `cargo check` debe ejecutarse con una
   toolchain ≥ 1.95. Si el entorno de CI aún no la tiene, Cargo rechazará el
   workspace con "requires rustc 1.95" — es el comportamiento esperado.
2. **`license = "MIT"`** en `[workspace.package]`. El documento fija
   `LicenseRef-Proprietary`, pero el repositorio incluye un `LICENSE` MIT
   (BlackBoneDel, 2026). El manifest debe coincidir con el archivo de licencia.
3. **Features `windows` añadidas** al workspace: `Win32_System_Pipes` (servidor
   de named pipe, `rm-ipc`) y `Wdk_System_SystemInformation` (`RtlGetVersion`,
   `rm-audio::system`). Sin ellas el código no compila.
4. **`rm-chat`**: `chat = ["dep:tokio"]` en lugar de `chat = ["tokio"]`. Evita
   exponer un feature implícito `tokio` que se pudiera activar sin `chat`.
5. **Accesores `#[cfg(windows)]`**: `WindowsCapabilities` y `detect_windows_capabilities`
   funcionan en hosts no Windows devolviendo build `0` (solo para `cargo check`
   y tests en Linux); en Windows llaman a `RtlGetVersion`.
6. **Sin `Cargo.lock` en este commit.** crates.io no es alcanzable desde el
   entorno de desarrollo (el índice responde HTTP 000), así que `cargo` no
   puede resolver el grafo completo (`slint 1.19.1`, `windows 0.62.2`,
   `rubato 0.16`). Un `Cargo.lock` escrito a mano para ese grafo sería
   inventado. **Debe generarse y versionarse en el primer build** (regla 3 de
   §1). Verificación pendiente en host Windows:
   ```powershell
   rustc --version                       # >= 1.95
   cargo check --workspace --all-features
   cargo test --workspace --all-features
   cargo tree -d | Select-String windows # sin duplicados de windows-core
   cargo clippy --workspace --all-features -- -D warnings
   cargo fmt --all --check
   ```
7. **Verificación real realizada aquí:** se instaló `rustc`/`cargo` 1.100.1
   desde PyPI (`rustc-bin`) y se montó un workspace offline de verificación
   (`/tmp/verify`, fuera del repo) que incluye las fuentes reales de `rm-dsp`,
   `rm-audio` (`types`, `error`, `process`, `session`, `wasapi/{com,render,capture}`),
   `rm-config`, `rm-ipc`, `rm-watchdog` y `rm-ui::hotkeys`, con las crates
   externas traídas de GitHub (`serde`, `serde_json`, `toml`, `thiserror`,
   `tracing`, `crossbeam-channel`, `parking_lot`, `fnv`, `atomic_float`;
   `global-hotkey`/`anyhow`/`tracing-subscriber` con stubs de API exacta).
   **84 tests unitarios pasan** (rm-dsp 15, rm-audio 20, rm-config 27, rm-ipc
   15, rm-ui::hotkeys 4, rm-watchdog 3). No hay `clippy`, `rustfmt`, ni
   compilación para target Windows/MSVC, ni `slint`/`windows` reales
   compilados: las ramas `#[cfg(windows)]` y el código `.slint` se revisaron a
   mano contra las firmas documentadas de windows-rs 0.62.2 y Slint 1.19.1.
8. **`rm-ui/src/main.rs`**: el código generado por `slint::include_modules!()`
   se incluye dentro de `mod ui` con lints relajados solo para ese módulo; el
   binario conserva la política `deny` canónica.
9. **`build.rs`**: los `cargo:rustc-link-arg=/SUBSYSTEM:WINDOWS` van dentro de
   `if CARGO_CFG_TARGET_OS == "windows"` para que el `cargo check` del job de
   lint en Linux no pase flags MSVC a un linker ELF.
10. **`rm-ui/ui/components/master_bus.slint`** no muestra el porcentaje
    numérico (`round(volume*100) + "%"`), porque Slint no concatena
    `float` y `string` con `+`; el porcentaje se añadirá en el Paso 9 con una
    propiedad `string` formateada en Rust.

---

## 3. Qué está implementado (Product 1 · primer commit)

| Paso §10 | Estado | Contenido |
| :---: | :--- | :--- |
| **1** Estructura | Completo | Árbol §7 completo, manifests, `.cargo/config.toml`, `rustfmt.toml`, `clippy.toml`, `.gitignore`, `.gitattributes`, assets Windows (`rustmixer.ico` multi-res 16/32/48/256, `.manifest`, `.rc`), `build.rs`, plantillas `.slint` e i18n. |
| **2** `rm-dsp` | Completo | `types.rs` (§3.2), `error.rs` (§4.3), **`gain.rs` implementado**: conversión dB→lineal, rampa anti-click de 10 ms por frame (480 frames a 48 kHz), re-target continuo, `snap_to_target`, proceso estéreo/mono, 14 tests unitarios. Bench `dsp_chain` con `criterion`. |
| **3** `rm-config` | Completo | `types.rs` (§3.3 + `ChannelProfile` re-exportado), `error.rs` (§4.4), `profile.rs` (load/save atómico, validación de nombres, versión de formato, list/delete, 15 tests), `backup.rs` (poda > 30 días **o** > 50 archivos, snapshot al cerrar, volcado de crash, 11 tests). |
| **4** `rm-audio` tipos | Completo | `types.rs` (§3.1 + `ChannelProfile`, `AudioEngineConfig::default`, `WindowsCapabilities::from_version`), `error.rs` (§4.2), `AudioEngine::new` valida el formato interno §0.4 (3 tests), `system.rs`/`detect_windows_capabilities` (2 tests), `unsafe` solo en `system.rs` (`RtlGetVersion`). |
| **5** COM/WASAPI | Implementado (compilación Windows pendiente) | `engine.rs`: `MonitorMixer` (implementa `RenderSource`; silencio + medidores VU/clip por sesión + rampa de máster `Gain`", hilo #3 con MMCSS `"Audio"`), `AudioEngine::{new,start,stop}` con handles atómicos compartidos (`master_volume`, `master_muted`, `stream_volume`, `stream_muted`) y canal `SessionEvent` (`bounded(64)` + `try_send`); `session.rs`: `ComSessionManager` (`IMMDeviceEnumerator` → `GetDefaultAudioEndpoint(eRender, eConsole)` → `Activate` → `IAudioSessionManager2`), `SessionNotificationSink` con `#[windows::core::implement(IAudioSessionNotification)]`, `RegisterSessionNotification` + `GetSessionEnumerator` inmediato, dedupe por `SessionId`, `Drop` con `UnregisterSessionNotification`; `process.rs`: `executable_path_for_pid` (`OpenProcess` + `QueryFullProcessImageNameW`), `file_name_of`/`file_stem_of`/`display_name_from_path`; `wasapi/com.rs`: `ComGuard<T>`, `ComInitGuard` (MTA/STA + `CoUninitialize` en `Drop`); `wasapi/render.rs`: `RenderClient` (shared + event-driven + 480 frames, `WAVEFORMATEX` 48 kHz estéreo f32, MMCSS `"Audio"`, 3 reintentos a 1 s); `wasapi/capture.rs`: `ActivateAudioInterfaceAsync` con `ActivationHandler` `#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]`, `drain_capture`, `ProcessLoopbackTarget`. |
| **6** `rm-ipc` | Implementado (compilación Windows pendiente) | `types.rs` (§3.4), `error.rs` (§11.8), `server.rs`: `IpcServer` (hilo aceptador, `CreateNamedPipeW` + `ConnectNamedPipe`, framing JSON por línea, `bounded(64)` + `try_send`, respuesta con timeout de 2 s), `client::PipeClient` (`connect`, `request`, `ping`), `validate_command`/`clamp_volume`; 15 tests. |
| **7** `rm-watchdog` | Implementado (compilación Windows pendiente) | `main.rs`: espera acotada al pipe (5 s), `probe_pipe` con `Ping`/`Pong`, al desconectarse restaura con COM directo `ISimpleAudioVolume::SetMasterVolume(1.0)` + `SetMute(false)` en el endpoint por defecto, con presupuesto de 2 s; 3 tests. |
| **8** `rm-ui` bootstrap | Parcial | `main.rs` (tracing, `OnceLock<WindowsCapabilities>`, gating de `process-loopback`, `MainWindow`, `wire_callbacks`, timer de refresco 20 Hz, guardado al cerrar), `app.rs` (`AppState` + 6 tests de transiciones), `config_bridge.rs` (`effective_language`, 4 tests), `audio_bridge.rs` (`pending_channel_from_event`, 2 tests), `main.slint` + componentes + temas. |
| **9** Canales/faders/VU/tray | Parcial | `rm-ui/ui/tray.slint` (`SystemTrayIcon` + menú Mostrar/Silenciar Monitor/Salir) instanciado en `main.rs` junto a la ventana; `rm-ui/src/hotkeys.rs` (`parse_hotkey`, `resolve_bindings`, `HotkeyManager::{new,poll,replace}` sobre `global-hotkey` 0.6) con polling en el timer de UI; `main.rs` arranca el `AudioEngine`, adjunta los atómicos de máster al `AppState` (`attach_engine`), drena hasta 16 `SessionEvent` por tick con `try_recv` y aplica `apply_session_event` (alta/baja de canales, aviso OBS); `audio_bridge::{mirror_fader,mirror_mute,is_visible}`. `session::SessionThread::spawn` (hilo #2, MTA, `ComSessionManager` + `ComApartment`) arrancado desde `main.rs`. **Pendiente:** arrastre de canales y porcentaje numérico del máster; captura por proceso (Product 2). |

### Notas de diseño de lo implementado

- **`Gain`** (`rm-dsp`): `DEFAULT_RAMP_MS = 10` (480 frames a 48 kHz, 1 frame
  por paso, ambos canales con el mismo valor). `square(0) > silence` para
  `gain_db = -inf`. `MAX_GAIN_DB = 12.0` rechaza por encima con
  `DspError::InvalidParameter`.
- **Persistencia atómica** (`rm-config`): se escribe `<perfil>.toml.tmp`, se
  hace `sync_all()` y se renombra sobre `<perfil>.toml`; en error se borra el
  temporal. Los nombres de perfil se validan contra los 9 caracteres
  prohibidos en Windows y contra `.`/espacios al inicio o fin.
- **Poda de backups**: "más de 30 días" = edad **estrictamente mayor** que
  `max_age_days`; "más de 50 archivos" = se eliminan los más antiguos hasta
  dejar exactamente `max_files`. Solo se tocan archivos regulares.
- **`AppState`** (`rm-ui`): las transiciones (`set_channel_volume`,
  `toggle_channel_mute`, `set_master_volume`, `set_master_mute`) son `&mut self`,
  con clamping y sin pánicos aunque el índice esté fuera de rango o el nombre de
  bus sea desconocido. Los callbacks Slint toman el `Arc<Mutex<AppState>>` y no
  bloquean en I/O.
- **Idioma**: `dashboard` de i18n con claves espejo de los textos visibles;
  `"en"` es el default efectivo (`effective_language`).

---

11. **`unsafe` en `rm-ipc` (desviación necesaria):** §6.3 prohíbe `unsafe` en
    `rm-ipc`, pero `windows` 0.62 expone `CreateNamedPipeW` y `ConnectNamedPipe`
    como `unsafe fn` y no ofrece wrapper seguro de named pipes; el crate
    `tokio`/`named-pipes` está prohibido por §0.1. `rm-ipc/src/server.rs`
    contiene cuatro bloques `unsafe` mínimos (crear, conectar, cerrar en error,
    envolver en `File`), cada uno con comentario `// SAFETY:` de tres partes y
    handle siempre propietario de un RAII (`std::fs::File`). Alternativa
    descartada: añadir la crate `uds_windows`/`windows-sys` (fuera de §0.1).
12. **`rm-ui/src/hotkeys.rs`:** el mapa de hotkeys se registra una vez al
    arranque; `HotkeyManager::replace` permite reregistrar desde el hilo de UI.
    `global-hotkey` 0.6 exige el message loop Win32 en el mismo hilo que creó
    el manager: el manager se crea en el hilo principal (donde corre Slint) y
    el poll ocurre en el timer de UI de 50 ms.
13. **`rm-config` re-exporta `DspConfig`:** `rm-config::types` re-exporta
    `rm_dsp::types::DspConfig` además de `ChannelProfile`/`BusKind`/`SessionGuid`
    para que consumidores y tests construyan `ChannelProfile` sin depender
    directamente de `rm-dsp`.

---

## 4. Próximos pasos recomendados (§10)

1. En un host **Windows con Rust ≥ 1.95**: `cargo check --workspace --all-features`,
   corregir cualquier aviso de Clippy que no se haya podido ver aquí, generar
   `Cargo.lock` y commitearlo.
2. **Paso 5 (cierre):** probar en Windows real la apertura del endpoint
   (`RenderClient::open_default`), el arranque del hilo MTA y la recepción de
   `SessionEvent` con sesiones reales (Spotify/Discord); ajustar si
   `WAVEFORMATEX` debe ser `WAVEFORMATEXTENSIBLE`.
3. **Paso 9 (cierre):** arrastre de canales y porcentaje numérico del máster;
   captura por proceso (`process-loopback`) con `HeapRb` SPSC en Product 2.

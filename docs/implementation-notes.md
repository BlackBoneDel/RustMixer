# RustMixer — Notas de implementación (Products 1, 2 y 3)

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
6. **`Cargo.lock` generado por el workflow de Windows.** crates.io no es
   alcanzable desde el entorno de desarrollo (el índice responde HTTP 000), así
   que `cargo` no puede resolver el grafo completo (`slint 1.19.1`, `windows
   0.62.2`, `rubato 0.16`). Un `Cargo.lock` escrito a mano para ese grafo sería
   inventado; lo genera y lo commitea de vuelta a la rama el paso *Generate
   Cargo.lock* / *Commit Cargo.lock* de `.github/workflows/windows.yml`
   (regla 3 de §1). Comandos de verificación en host Windows:
   ```powershell
   rustc --version                       # >= 1.95
   cargo check --workspace --all-features
   cargo test --workspace --all-features
   cargo tree -d | Select-String windows # sin duplicados de windows-core
   cargo clippy --workspace --all-features -- -D warnings
   cargo fmt --all --check
   ```
7. **Verificación real realizada aquí:** el harness offline vive en el repo en
   [`tools/linux-verify/`](../tools/linux-verify/README.md) (ya no en `/tmp`).
   `tools/linux-verify/bootstrap.sh` instala `rustc`/`cargo` 1.100.1 desde PyPI
   (`rustc-bin`) y descarga las crates desde GitHub codeload a
   `/tmp/verify-vendor`; `run-tests.sh` compila y ejecuta los tests;
   `mutate.py` hace mutation testing. El workspace `tools/linux-verify/`
   referencia las fuentes reales (`[lib] path = "../../../../crates/..."`) y
   compila las dependencias Windows/GUI contra stubs de API exacta en
   `tools/linux-verify/stubs/` (`windows`, `windows_core`, `slint`,
   `global_hotkey`, `tracing_subscriber`, `ringbuf`, `parking_lot`, `once_cell`,
   `atomic_float`); `rubato` 0.16.2 es real (ver desviación 27). Cobertura
   actual: **19 ejecuciones y 2024 tests unitarios** — el desglose
   por crate y combinación de features está en §5 («Estado final de
   verificación») y en `tools/linux-verify/README.md` — y **430/430 mutantes muertos** en
   `mutate.py`, repartidos en dieciséis oleadas: constantes de spec, clamps,
   signos y comparaciones de frontera; procesado DSP (techo del limitador,
   umbral de puerta, pendiente y rodilla del compresor, histéresis de ducking,
   profundidad del de-esser, orden de la cadena, enrutado/silencio/mute del
   mezclador, anillo SPSC, retención de clip); motor (umbral de clip, medidores
   RMS/pico y clamp, mute y clamp de los másteres de ambos buses, clamp de
   salida, bloques del Stream Bus, captura con pid 0, marcador del watchdog,
   poda y guardado de perfiles); estado de UI/IPC (espejo de fader/mute al
   motor, persistencia del bus, perfil activo al cambiar, alias `control`,
   dígitos de hotkey, tope de respuestas IPC, guid vacío en `SetVolume`, idioma
   por defecto, valores iniciales de `ChannelProfile`/`ChannelState`);
   superficie `ipc-api` (handlers, errores de bus/sesión desconocidos y
   volúmenes no finitos); puente de audio, `process.rs`, detección de OBS,
   longitud máxima del nombre de perfil y entrega única del consumidor de
   captura; `rm-chat` completo (IRC, configuración, cliente, transporte TCP en
   loopback, runtime, barra `ChatBar` y comando IPC); ajuste de deriva con
   `rubato`; auto-configuración de sesiones y aviso OBS; arranque con Windows y
   línea de comandos; VU meters en dBFS; i18n y temas; grabador WAV de
   diagnóstico; Ajustes (tema, idioma, vista, umbrales, diagnóstico, atajos y
   perfiles) y, en la última oleada (m400–m430), el cliente de render con
   reintento, la conmutación de deriva en vivo, el dispositivo del Stream Bus,
   `ChannelProfile::visible`, la exportación de perfil, la rotación del
   `crash.log`, los topes del panel de Ajustes y la validación de los comandos
   IPC nuevos. No hay `clippy`, `rustfmt`, ni compilación para target
   Windows/MSVC, ni `slint`/`windows` reales compilados: las ramas
   `#[cfg(windows)]` y el código `.slint` se revisaron a mano contra las firmas
   documentadas de windows-rs 0.62.2 y Slint 1.19.1 (y los símbolos que Rust
   usa de la ventana se contrastaron además con un script contra `main.slint` y
   `models.slint`, ver §5).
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
| **3** `rm-config` | Completo | `types.rs` (§3.3 + `ChannelProfile` re-exportado), `error.rs` (§4.4), `profile.rs` (load/save atómico, validación de nombres, versión de formato, list/delete, 20 tests), `backup.rs` (poda > 30 días **o** > 50 archivos, snapshot al cerrar, volcado de crash, 12 tests). |
| **4** `rm-audio` tipos | Completo | `types.rs` (§3.1 + `ChannelProfile`, `AudioEngineConfig::default`, `WindowsCapabilities::from_version`), `error.rs` (§4.2), `AudioEngine::new` valida el formato interno §0.4 (3 tests), `system.rs`/`detect_windows_capabilities` (2 tests), `unsafe` solo en `system.rs` (`RtlGetVersion`). |
| **5** COM/WASAPI | Implementado (compilación Windows pendiente) | `engine.rs`: `MonitorMixer` (implementa `RenderSource`; silencio + medidores VU/clip por sesión + rampa de máster `Gain`", hilo #3 con MMCSS `"Audio"`), `AudioEngine::{new,start,stop}` con handles atómicos compartidos (`master_volume`, `master_muted`, `stream_volume`, `stream_muted`) y canal `SessionEvent` (`bounded(64)` + `try_send`); `session.rs`: `ComSessionManager` (`IMMDeviceEnumerator` → `GetDefaultAudioEndpoint(eRender, eConsole)` → `Activate` → `IAudioSessionManager2`), `SessionNotificationSink` con `#[windows::core::implement(IAudioSessionNotification)]`, `RegisterSessionNotification` + `GetSessionEnumerator` inmediato, dedupe por `SessionId`, `Drop` con `UnregisterSessionNotification`; `process.rs`: `executable_path_for_pid` (`OpenProcess` + `QueryFullProcessImageNameW`), `file_name_of`/`file_stem_of`/`display_name_from_path`; `wasapi/com.rs`: `ComGuard<T>`, `ComInitGuard` (MTA/STA + `CoUninitialize` en `Drop`); `wasapi/render.rs`: `RenderClient` (shared + event-driven + 480 frames, `WAVEFORMATEX` 48 kHz estéreo f32, MMCSS `"Audio"`, 3 reintentos a 1 s); `wasapi/capture.rs`: `ActivateAudioInterfaceAsync` con `ActivationHandler` `#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]`, `drain_capture`, `ProcessLoopbackTarget`. |
| **6** `rm-ipc` | Implementado (compilación Windows pendiente) | `types.rs` (§3.4), `error.rs` (§11.8), `server.rs`: `IpcServer` (hilo aceptador, `CreateNamedPipeW` + `ConnectNamedPipe`, framing JSON por línea, `bounded(64)` + `try_send`, respuesta con timeout de 2 s), `client::PipeClient` (`connect`, `request`, `ping`), `validate_command`/`clamp_volume`; 18 tests. |
| **7** `rm-watchdog` | Implementado (compilación Windows pendiente) | `main.rs`: espera acotada al pipe (5 s), `probe_pipe` con `Ping`/`Pong`, al desconectarse restaura con COM directo `ISimpleAudioVolume::SetMasterVolume(1.0)` + `SetMute(false)` en el endpoint por defecto, con presupuesto de 2 s; 3 tests. |
| **8** `rm-ui` bootstrap | Parcial | `main.rs` (tracing, `OnceLock<WindowsCapabilities>`, gating de `process-loopback`, `MainWindow`, `wire_callbacks`, timer de refresco 20 Hz, guardado al cerrar), `app.rs` (`AppState` + 6 tests de transiciones), `config_bridge.rs` (`effective_language`, 4 tests), `audio_bridge.rs` (`pending_channel_from_event`, 2 tests), `main.slint` + componentes + temas. |
| **9** Canales/faders/VU/tray | Completo (Product 1) | `rm-ui/ui/tray.slint` (`SystemTrayIcon` + menú Mostrar/Silenciar Monitor/Salir) instanciado en `main.rs` junto a la ventana; `rm-ui/src/hotkeys.rs` (`parse_hotkey`, `resolve_bindings`, `HotkeyManager::{new,poll,replace}` sobre `global-hotkey` 0.6) con polling en el timer de UI; `main.rs` arranca el `AudioEngine`, adjunta los atómicos de máster (`attach_engine`), el registro de sesiones (`attach_registry`) y los medidores de máster (`attach_meters`) al `AppState`, drena hasta 16 `SessionEvent` por tick con `try_recv` y aplica `apply_session_event` (alta/baja de canales, `AutoConfigured` aplica el perfil, `SessionError` marca error, `CrashRecovered` informa la recuperación), publica el `DspConfig` de cada sesión en el motor (`set_channel_dsp_config`) y refresca los VU de canales y buses (`refresh_engine_meters`). `session::SessionThread::spawn` (hilo #2, MTA, `ComSessionManager` + `ComApartment`, reconciliación cada 1 s con `Disappeared`). UI: fader arrastrable con `TouchArea`, porcentaje numérico del máster (`percent_text`, `master_monitor_volume_text`/`master_stream_volume_text`), badge de bus conmutable (`toggle_channel_bus`, OBS bloqueado del Stream Bus), reordenado de canales (`move_channel`, botones `<`/`>` en `channel_strip.slint`, persistido en `ChannelProfile::order`), `save_profile_as`/`switch_profile`/`available_profiles`. |

### Tabla Product 2 (cadena DSP, captura y Stream Bus)

| Área | Estado | Contenido |
| :--- | :--- | :--- |
| `rm-dsp` stages | Completo | `limiter.rs` (techo duro, release exponencial 50 ms), `gate.rs` (ataque/hold/release, umbral en dBFS), `compressor.rs` (rodilla suave, ratio, hold, curva estática `static_gain_db`), `eq.rs` (4 bandas biquad RBJ: LowCut/LowShelf/Peak/HighShelf/HighCut, `magnitude_db`, `set_band`), `deesser.rs` (band-pass detector + reducción broadband), `ducking.rs` (`DuckingTrigger` con histéresis, `DuckingTarget` con ataque/hold≥200 ms/release), `chain.rs` (`DspChain`: gain → gate → de-esser → EQ → compresor → limiter → ducking). 43 tests nuevos. |
| Mezclador (`rm-audio::mixer`) | Completo | Anillo SPSC propio (`capture_ring`, `CaptureProducer`/`CaptureConsumer`, orden Release/Acquire), `CaptureHub` (registro por `SessionId`, entrega única del consumidor), `ChannelProcessor` (pull de captura, fader con rampa, cadena DSP, ducking agregado entre canales, `mix_into` con exclusión de OBS del Stream Bus, medidores con hold de clip de 500 ms), `StreamBlockQueue` (cola SPSC de bloques de 480 frames). |
| Motor (`engine.rs`) | Completo | `MonitorMixer::with_stream_state` con procesadores por sesión, detección de cambios de `DspConfig` (`set_channel_dsp_config`), bus de streaming con su rampa de máster y cola hacia el hilo #4, `MasterMeters` (picos y clip de ambos buses), `AudioEngine::{capture_hub, register_capture, unregister_capture, set_channel_dsp_config, master_meters, take_stream_consumer}`. |
| Captura (`capture.rs`) | Implementado (compilación Windows pendiente) | `CaptureWorker` (hilo #5 por proceso, `ActivateAudioInterfaceAsync` + `IAgileObject` vía `wasapi/capture.rs`, loopback shared, MMCSS `"Audio"`, gating por build ≥ 20348), `CaptureController` (arranque/parada/reconciliación de workers por sesión, degradado con `last_error`). |
| Stream Bus (`stream.rs`, `wasapi/render.rs`) | Implementado (compilación Windows pendiente) | Hilo #4 `StreamBusThread` con `StreamRenderSource` sobre la cola de bloques; `RenderClient::open_device_by_id` para el dispositivo virtual `"RustMixer Stream"` o `stream_device_id`; degradado a silencio si el endpoint no abre. |
| Watchdog (`watchdog.rs`) | Completo | `WatchdogState` (marcador `runtime.marker` en `logs/`: si existe al arrancar ⇒ `CrashRecovered`, se borra en cierre limpio), integrado en `main.rs`. |
| IPC (feature `ipc-api`) | Completo (feature-gated, no en `default`) | `main.rs` arranca `IpcServer`, drena peticiones en el timer y responde `handle_ipc_request`: `Ping`, `GetState` (incluye `plugin`/`plugin_bypassed` por canal), `SetMasterVol`, `SetVolume`, `MuteSession`, `TriggerSoundboard`/`StopSoundboard`, `SetExclusiveMode`, `SetChatChannel`, `SetChannelPlugin`; cada comando de Product 3 responde `Error` en builds sin su feature. |

### Tabla Product 3 (features opcionales)

| Área | Estado | Contenido |
| :--- | :--- | :--- |
| Editor de DSP (M1) | Completo | `rm-ui/src/dsp_editor.rs`, `dsp_panel.slint`/`dsp_slider.slint`, `AppState::dsp_*`, `DspSink` → `AudioEngine::set_channel_dsp_config`, persistencia en el perfil. |
| Soundboard (M2, feature `soundboard`) | Completo | `rm-audio::soundboard` (`Soundboard`, `SoundboardPlayer`, `decode_wav`, `encode_wav_pcm16`, WAV PCM16/float32 48 kHz mono/estéreo, máx. 60 s, 64 disparos en cola, 16 voces), mezcla en `MonitorMixer` antes del máster (`AudioEngine::soundboard()`), `rm-ipc::{TriggerSoundboard, StopSoundboard}`, `rm-ui/src/soundboard.rs` (`SoundboardBridge`), `soundboard_bar.slint` en `main.slint` (botones por clip + Stop), `app::wire_soundboard_callbacks`/`refresh_soundboard_window`, `IpcCommand` drenado en el timer UI. |
| Plugins VST3/CLAP (M5, feature `clap-plugins`) | Completo | `rm-audio::plugins`: `PluginFormat` (`Clap`/`Vst3`/`Native`, `as_str`/`parse`), `PluginDescriptor` + `validate()` (id 1..=96 sin espacios, nombre no vacío), `PluginError` (`InvalidDescriptor`, `UnknownPlugin`, `LoadFailed{id,reason}`, `NotAnEffect`, `SlotsFull`), traits `PluginInstance` (proceso in-place de un bloque estéreo, `reset`, `descriptor`, bypass) y `PluginHost` (`scan`, `instantiate`), efectos nativos integrados `NativeGainInstance` (`native:gain-trim`, ganancia 0..=2 con rampa por muestra de 0.002) y `NativePassthroughInstance` (`native:passthrough`) + `NativePluginHost`; buzón por canal `PluginMailbox`/`PluginSlotHandle` (`PLUGIN_MAILBOX_CAPACITY = 64`, `push` no bloqueante, `try_pop` con `try_lock` en el lado de audio) y `PluginSlot` (`drain_commands`, `process`, `reset`, `loaded_id`, `is_active`); `PluginManager` (dueño del host, `scan` ordenado, `select`/`set_bypassed`/`clear`/`selection`/`slot_handle`/`retain_sessions`, instancia en el hilo de UI y envía `PluginCommand::{Load, SetBypassed, Clear}`). Integración: `ChannelProcessor::{set_plugin_slot, plugin_slot, plugin_slot_mut}` y `process()` ejecuta el slot **después** de la cadena DSP y **antes** de la mezcla al bus (el fader entra por debajo); `MonitorMixer::with_plugin_manager`/`channel_plugin_active`, `AudioEngine::plugin_manager()` + adjunta el buzón al crear cada `ChannelProcessor`; `rm-ipc::SetChannelPlugin{session_guid, plugin_id, bypassed}` (vacío = limpiar, `bypassed` aplicado tras seleccionar); `rm-ui`: `AppState::{attach_plugin_manager, plugin_choices, set_channel_plugin, set_channel_plugin_bypassed, toggle_channel_plugin_bypass, clear_channel_plugin, cycle_channel_plugin, channel_has_plugin, plugin_status_label, plugin_feature_enabled}`, campos `plugin_id`/`plugin_bypassed` en `ChannelViewModel`/`ChannelModel`, `plugin_bar.slint` + badge `fx`/bypass en `channel_strip.slint`, callbacks `channel-plugin-requested`/`channel-plugin-bypass-toggled` vía `app::wire_plugin_callbacks`; builds sin la feature muestran `"plugins disabled in this build"` y el comando IPC responde `Error`. |
| Modo exclusivo (M3, feature `exclusive-mode`) | Completo | `rm-audio::exclusive::{ExclusiveMode, ExclusiveOwner}` (flag `AtomicU32` + dueño `AtomicU64`, etiqueta en mutex fuera del hilo de audio), `MonitorMixer::with_exclusive_mode` (solo el dueño se mezcla, al Monitor; resto silenciado; Stream Bus en silencio; soundboard en pausa; sin ducking de canales suspendidos), `AudioEngine::exclusive_mode()`/`build_mixer`, `rm-ipc::SetExclusiveMode{session_guid}`, `AppState::{attach_exclusive_mode,enter_exclusive,leave_exclusive,toggle_channel_exclusive,exclusive_active,exclusive_owner_label}`, botón `EX` en `channel_strip.slint` + banner `exclusive-active/exclusive-owner` en `main.slint`, `app::wire_exclusive_callbacks`/`refresh_exclusive_window`. |
| Chat de Twitch (M4, feature `chat`) | Completo | `rm-chat`: `error.rs` (`ChatError`), `config.rs` (`ChatConfig`, validación de host/port/nick/token/canales, `pass_command_value`, `is_anonymous`, canales normalizados `#lowercase`), `irc.rs` (parser IRCv3 puro: tags con desescape `\s \: \r \n \\`, prefijo, `PRIVMSG`/`PING`/`PONG`/`001`/`JOIN`/`ERROR`, tope `MAX_LINE_BYTES = 8 KiB`), `transport.rs` (`ChatTransport` + `LineRead::{Line,Eof,WouldBlock}` + `MemoryTransport`), `client.rs` (`ChatClient`: handshake `CAP REQ`/`PASS`/`NICK`/`JOIN`, presupuesto `HANDSHAKE_MAX_LINES = 32`, respuesta `PONG`, eventos en cola acotada `CHAT_EVENT_CHANNEL_CAPACITY = 64`, `drain_events`, `say()` con sanitizado y `MAX_OUTGOING_CHARS = 500`), `tcp.rs` (`TcpTransport` con timeouts de lectura/escritura, framing CRLF y `TcpTransportFactory`), `runtime.rs` (`ChatRuntime`: hilo dedicado `rm-chat` con runtime Tokio multi-hilo propio — hilo #7 de §0.5 — y `stop()` con join). `rm-ipc::SetChatChannel{channel}`; `rm-ui/src/chat.rs` (`ChatBridge`, tope `MAX_VISIBLE_MESSAGES = 8`, variables `RUSTMIXER_TWITCH_{TOKEN,NICK,HOST,PORT}`), `AppState::{attach_chat_bridge, chat_bridge, poll_chat, connect_chat, disconnect_chat, set_chat_transport}`, `ChatTransportProvider`, `chat_bar.slint` en `main.slint` (`chat-enabled`/`chat-status`/`chat-transcript`/`chat-channel`, callbacks `chat-connect-requested`/`chat-disconnect-requested`), `app::{wire_chat_callbacks, refresh_chat_window, refresh_chat_disabled}`. En builds sin `chat` la barra queda deshabilitada y el comando IPC responde `Error`. |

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
13. **Harness de verificación versionado (`tools/linux-verify/`):** además de
    los stubs, el harness incluye `fetch-crates.sh` (descarga y parchea los
    manifests de `serde`, `serde_json`, `toml`, `thiserror`, `tracing`,
    `indexmap`, `winnow`, `crossbeam-*`, etc. para usar rutas locales y
    eliminar herencia de workspace/`[lints]`), `bootstrap.sh`, `run-tests.sh`
    y `mutate.py` (287 mutantes, informe JSON en
    `tools/linux-verify/mutants-report.json`, ignorado por git). No es miembro
    del workspace principal y no entra en el producto.
14. **`rm-config` re-exporta `DspConfig`:** `rm-config::types` re-exporta
    `rm_dsp::types::DspConfig` además de `ChannelProfile`/`BusKind`/`SessionGuid`
    para que consumidores y tests construyan `ChannelProfile` sin depender
    directamente de `rm-dsp`.
15. **Soundboard sin remuestreo (feature `soundboard`):** el documento canónico
    (§3.11) no fija el formato de los clips. Decisión: solo se aceptan WAV al
    formato interno de §0.4 — **48 kHz**, 1 o 2 canales, PCM 16 bits o float
    32 bits — y los demás se rechazan con `AudioError::Soundboard`. No se
    remuestrea (evita añadir `rubato` al camino de audio y mantiene el coste
    de mezcla constante). Duración máxima: **60 s** (`MAX_CLIP_FRAMES`).
16. **Directorio de clips del soundboard:** `%LOCALAPPDATA%\RustMixer\soundboard\*.wav`
    (`SoundboardBridge::for_base_path` lo deriva de `RustMixerPaths`), con el
    *stem* del archivo como id de clip y extensión comparada sin distinguir
    mayúsculas. Los archivos inválidos se registran en el log y se omiten sin
    abortar la carga.
17. **Ajustes de clip en memoria:** el bus (Monitor por defecto) y el volumen
    (1.0) de cada clip viven en `SoundboardBridge` y se conservan a través de
    `reload()`; no se persisten en el perfil en este hito. El comando IPC
    `trigger_soundboard` ignora esos ajustes y usa el bus/volumen explícitos de
    la petición (validados con `clamp_volume` sobre `0.0..=1.0`).
19. **Modo exclusivo sin endpoints exclusivos reales (feature `exclusive-mode`):**
    el documento canónico solo nombra la feature. Decisión: el modo exclusivo es
    una **suspensión lógica** del mix — `rm-audio::exclusive::ExclusiveMode`
    (flag `AtomicU32` + id de dueño `AtomicU64` + etiqueta tras un mutex que el
    hilo de audio nunca toma). Mientras hay dueño, `MonitorMixer` solo procesa
    ese canal (enrutado al **Monitor Bus** aunque su bus normal sea Stream), el
    resto de canales se drena pero no se mezcla, sus medidores y su
    *clip hold* se ponen a cero, el soundboard queda en pausa (los disparos
    encolados no se consumen hasta salir) y el bloque del **Stream Bus es
    silencio**. No se abre el endpoint en `AUDCLNT_SHAREMODE_EXCLUSIVE`.
20. **Duckings en modo exclusivo:** los canales suspendidos no contribuyen al
    OR de disparadores de ducking; el dueño sí. Así una app callada puede
    sonar sin que un canal suspendido la atenúe.
21. **Control del modo exclusivo:** botón `EX` por canal en
    `channel_strip.slint`, banner con botón `Release` en `main.slint`
    (`exclusive-active` / `exclusive-owner`), `AppState::{attach_exclusive_mode,
    enter_exclusive, leave_exclusive, toggle_channel_exclusive}`, y comando IPC
    `set_exclusive_mode { session_guid }` (`""` = salir). El dueño se libera
    solo cuando su sesión desaparece (`SessionEvent::Disappeared`). En builds
    sin `exclusive-mode` el comando IPC responde `Error`.
22. **Cola de disparos acotada:** `Soundboard::trigger` usa un canal
    `bounded(64)` con `try_send`, de modo que un burst nunca bloquea al hilo de
    UI ni al hilo de audio (§3.1); con la cola llena devuelve `false`
    ("soundboard queue full"). El render tiene como máximo **16 voces**
    simultáneas y descarta la más antigua (`SOUNDBOARD_MAX_VOICES`). Las voces
    se mezclan en el bloque del bus **antes** de la ganancia de máster, de modo
    que el mute/volumen del máster las afecta igual que al resto del bus.
23. **Chat de Twitch sobre IRC/TCP sin TLS (feature `chat`):** el documento
    canónico fija Twitch IRC con `tokio` aislado, pero no incluye una crate TLS
    (y crates.io no es alcanzable aquí). `rm-chat` implementa el protocolo IRC
    completo sobre una abstracción de líneas (`ChatTransport`/`LineRead`): el
    parser IRCv3, la configuración, el handshake (`CAP REQ`/`PASS`/`NICK`/
    `JOIN`), `PING`/`PONG`, la cola acotada de eventos y el runtime Tokio
    (hilo `rm-chat`, hilo #7 de §0.5, nunca toca el audio) están cubiertos por
    tests con `MemoryTransport`, y `TcpTransport` añade el framing CRLF real
    sobre `TcpStream` con timeouts (probado con un servidor loopback en los
    tests). El endpoint por defecto sigue siendo `irc.chat.twitch.tv:6697`;
    para producción real sobre TLS basta envolver el `TcpStream` en un
    `Stream` TLS que implemente la misma interfaz de líneas (`ChatTransport`),
    sin tocar `client.rs` ni el runtime. Documentado como desviación hasta
    disponer de una crate TLS vendorizada (p. ej. `rustls`/`tokio-rustls`).
24. **Autenticación y sólo lectura:** `ChatConfig::validate` exige al menos un
    canal, rechaza nicks con espacios, tokens > 256 bytes o con espacios,
    puertos 0 y `send_enabled` sin token (`justinfanNNNN` no puede publicar).
    `ChatClient::say` vuelve a comprobar `send_enabled` y que la sesión no sea
    anónima, elimina caracteres de control (un `
` inyectaría un segundo
    comando IRC) y recorta a 500 caracteres. El token nunca aparece en `Debug`
    (se muestra sólo `token_len`). Variables de entorno admitidas por el puente
    UI: `RUSTMIXER_TWITCH_TOKEN`, `RUSTMIXER_TWITCH_NICK`,
    `RUSTMIXER_TWITCH_HOST`, `RUSTMIXER_TWITCH_PORT`.
25. **Superficie UI/IPC del chat:** `chat_bar.slint` es la única superficie de
    chat; en builds sin `chat` la barra se publica deshabilitada
    (`AppState` no tiene `chat_bridge`) y `SetChatChannel` responde
    `Error("chat feature is disabled in this build")`. Con `chat`, un canal
    vacío desconecta (`Error("chat is not connected")` si no había sesión) y
    un canal inválido responde `Error` con el motivo de validación. El
    transporte lo inyecta `ChatTransportProvider` (producción:
    `TcpTransportFactory`; tests: `HoldOpenFactory`), de modo que la UI nunca
    abre sockets en tests. El bridge recorta el transcript a 8 líneas
    (`MAX_VISIBLE_MESSAGES`) y se desconecta solo si llega
    `ChatEvent::Disconnected`.
26. **Host de plugins como frontera de traits (feature `clap-plugins`):** el
    documento canónico nombra `clack-host` (y el wrapper CLAP-VST3) para
    Windows, pero `clack-host` y el SDK de VST3 no son vendorizables en este
    entorno offline y crates.io/red no están disponibles. `rm-audio::plugins`
    define la **frontera** exacta que consume el mezclador: `PluginHost`
    (`scan` → `Vec<PluginDescriptor>`, `instantiate` → `Box<dyn PluginInstance>`)
    y `PluginInstance` (`process(&mut [f32], frames)` in-place, `reset`,
    `descriptor`, `is_bypassed`/`set_bypassed`). Un host `clack-host` o VST3
    real sólo implementa esos dos traits; no cambian el mezclador, el protocolo
    IPC ni la UI. Para ejercitar el camino completo sin archivos dinámicos se
    incluyen dos **efectos nativos** (`native:gain-trim`, `native:passthrough`)
    y `NativePluginHost`; el formato `Native` los distingue de `Clap`/`Vst3`
    (todos los formatos comparten `PluginDescriptor`, validación y buzón).
    Orden en el canal: la cadena DSP integrada (ganancia → puerta → de-esser →
    EQ → compresor → limitador → ducking) y **después** el plugin, **antes** de
    la mezcla al bus, de modo que el fader/mute del canal y los másteres siguen
    gobernando la salida del plugin. Sin bloqueo en el hilo de audio: el slot
    sólo usa `try_lock` sobre el buzón (si está contendido, el comando espera
    al siguiente bloque) y el host se consulta **únicamente** en el hilo de UI
    (que instancia el plugin y envía `Box<dyn PluginInstance>` por el buzón).
    La feature de `rm-ui` (`clap-plugins = ["rm-audio/clap-plugins"]`) activa
    la de `rm-audio` para que la frontera viva en el crate de audio y la UI no
    duplique tipos; sigue sin estar en `default`.
    Un solo slot por canal (`MAX_PLUGINS_PER_CHANNEL = 1`); los instrumentos se
    rechazan con `PluginError::NotAnEffect` (`is_effect == false`) y el
    identificador se limita a 96 caracteres sin espacios. Los plugins no
    participan en el modo exclusivo distinto del resto del canal (el canal
    suspendido no se procesa, así que su plugin tampoco suena) y no se
    persisten en el perfil (selección efímera de sesión).

27. **Corrección de deriva Monitor↔Stream con `rubato` real (§0.5 hilo #4, §1):**
    > **Actualizada por la desviación 42:** la decisión de corregir ya **no** es
    > "con ambos en el endpoint por defecto no se remuestrea". Ahora la
    > corrección está **activada por defecto** y se reevalúa en caliente cada
    > vez que cambia un endpoint; el único caso sin remuestreo es que el
    > Monitor Bus apunte al mismo dispositivo virtual del Stream Bus, o que
    > ambos buses estén fijados al mismo endpoint.
    `crates/rm-audio/src/drift.rs` implementa el `SlipResampler` que el
    documento canónico exige cuando el Monitor Bus y el Stream Bus apuntan a
    endpoints distintos (`drift::stream_needs_drift_correction`, comparación de
    `monitor_device_id` con `stream_device_id`; la regla exacta actual está en
    la desviación 42). Es un `rubato::SincFixedOut` de bloques de 480
    frames estéreo (sinc de 64 taps, ventana Blackman-Harris², sobremuestreo 16,
    corte 0.95, interpolación cúbica; ~33 µs por bloque, 0.3 % del presupuesto
    de 10 ms) con un **controlador proporcional** `DriftController` que fija el
    ratio en `1.0 ± 0.5 %` (`MAX_RELATIVE_RATIO_DELTA = 0.005`, ganancia
    `0.001`) según el llenado de la cola respecto al objetivo de 1 920 frames
    (mitad de los 8 bloques). Un FIFO interno entrega exactamente los frames que
    pide el cliente de render, acotado a `wanted/block + 2` pasadas por bloque
    para que el hilo de audio nunca pueda quedar girando; un fallo del
    resampler emite silencio y registra un `warn` (§4.5, nunca pánico). El motor
    decide `needs_drift` en `AudioEngine::start` y lo pasa a
    `StreamBusThread::spawn(device_id, consumer, drift)`; el hilo lo expone en
    `is_drift_corrected()`. `StreamRenderSource::with_drift` cae a pass-through
    si `rubato` rechaza la configuración. El harness offline ahora vendoriza
    **`rubato` 0.16.2 real** desde GitHub codeload (con `num-integer`,
    `num-traits`, `autocfg`; backend FFT opcional desactivado porque
    `realfft`/`num-complex` no están vendorizados) y se eliminó el stub
    `stubs/rubato`; 14 tests nuevos en `drift.rs` y `stream.rs` cubren el
    controlador, la construcción (incluido `DspError::ResamplerInit` con bloque
    de 0 frames), el paso de señal, la deriva y el cableado del motor.

28. **Auto-configuración de sesiones conocidas y badge OBS (§0.6, §0.10):**
    al llegar `SessionEvent::Appeared`, `AppState::apply_session_event` busca
    ahora el perfil guardado por `SessionInstanceIdentifier` (clave
    `SessionGuid`): si existe, el canal nace con el perfil aplicado
    (`pending = false`, fader/mute/bus/nombre propio, cadena DSP en
    `dsp_configs`), y si no existe se crea el perfil por defecto y el canal
    queda en `pending = true`, tal como fija §0.6. Un canal OBS (`obs64.exe`,
    detección insensible a mayúsculas por nombre de archivo) se marca
    `loop_warning = true` y **nunca** se enruta al Stream Bus (§0.10): si un
    perfil antiguo guardaba el bus Stream, se fuerza a Monitor.
    `SessionEvent::ObsLoopWarning` ya se emite: `session::appeared_events`
    devuelve `Appeared` seguido de `ObsLoopWarning` para OBS y lo usan el sink
    COM (`OnSessionCreated`), `observe`, `reconcile` y el bloqueo de
    `OnSessionCreated`; el evento además fija el badge y limpia el bus Stream en
    la UI. `audio_bridge::pending_channel_from_event` marca también el OBS por
    `exe_path`. 8 tests nuevos (`rm-ui` 3, `audio_bridge` 1, `rm-audio` 1 y
    ajustes) y 8 mutantes nuevos.

29. **Timer de hotkeys arrancado antes de `ui.run()` (§10 Step 9):** el
    `slint::Timer` que hace `poll()` de `global-hotkey` se creaba y arrancaba
    *después* de `ui.run()`, pero `ui.run()` no retorna hasta que el bucle de
    eventos termina, así que ningún hotkey se sondeaba durante la vida de la
    app. Ahora el timer (y el `HotkeyManager`, creado antes como ya estaba) se
    arrancan antes de `ui.run()`; `ui.run()` sigue siendo la última llamada
    bloqueante y `drop(hotkey_timer)` ocurre tras él. La lógica de cada
    `HotkeyAction` se extrajo a `app::apply_hotkey_action(&mut AppState,
    &MainWindow, HotkeyAction) -> bool` para cubrirla con test sin ventana
    (`hotkey_actions_update_the_master_state_and_mirror_it_to_the_window`), con
    3 mutantes nuevos (m307–m309).

30. **Arranque con Windows y línea de comandos (§0.11):** `rm-audio::autostart`
    escribe/borra/lee el valor `RustMixer` de
    `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` con el comando
    exacto que fija §0.11: `"C:\...\rustmixer.exe" --minimized` (ruta entre
    comillas dobles + `--minimized`; `autostart_command`, `is_autostart_command`,
    `enable_autostart`, `disable_autostart`, `read_autostart_command`,
    `is_autostart_enabled`, `RUN_KEY_PATH`, `AUTOSTART_VALUE_NAME`,
    `MINIMIZED_FLAG`). Vive en `rm-audio` porque §6.3 solo permite `unsafe`
    allí y `windows` 0.62 expone `RegCreateKeyExW`/`RegSetValueExW`/
    `RegQueryValueExW`/`RegDeleteValueW` como `unsafe fn`; cada bloque lleva
    `// SAFETY:` de tres componentes y el `HKEY` se cierra en un `KeyGuard`
    RAII. En hosts no Windows las funciones son no-op seguras. `rm-ui::cli`
    parsea `--minimized` (alias `-m`), `--enable-autostart`,
    `--disable-autostart`; las dos últimas ejecutan la acción y salen antes de
    crear la ventana o el motor (punto de entrada para el instalador MSI y
    scripts), y los argumentos desconocidos se registran y se ignoran. Con
    `--minimized` la ventana se oculta (`ui.hide()`) y el bucle se conduce con
    `slint::run_event_loop()` en vez de `ui.run()` (que siempre llama a
    `show()` primero); el icono de bandeja mantiene vivo el bucle y su menú
    "Show RustMixer" enseña la ventana. 7 tests nuevos (4 en `autostart`, 3 en
    `cli`) y 7 mutantes nuevos (m310–m316).

31. **VU meters en dBFS (§0.6):** el motor sigue guardando picos lineales en
    sus `AtomicF32`, y la frontera UI los convierte con `20.0 * log10(v)`
    (`app::linear_to_dbfs`, con `v <= 0.0` → `-∞ dB`). El modelo Slint de
    canales (`ChannelModel::peak_l/peak_r`) y los cuatro másters
    (`set_master_*_peak_*`, tanto en `sync_to_window` como en
    `refresh_meters`) reciben ahora **dBFS**, no el valor lineal; los másters
    publican además un texto `"-6.0 dB"` / `"-inf dB"` (`master_*_peak_text`)
    que `master_bus.slint` muestra bajo el fader. `vu_meter.slint` trabaja en
    dBFS: la barra cubre `floor-dbfs` (-60 dBFS, `app::METER_FLOOR_DBFS`) a
    0 dBFS (`fraction-l/r` con `clamp`), -∞ llena 0, y la zona de color usa
    los umbrales reales de la spec: `>= -1 dBFS` rojo y `>= -3 dBFS` ámbar
    (antes 0.891 / 0.708 lineales). `dbfs_to_fraction` centraliza el mapeo
    para que Slint y los tests coincidan. 1 test nuevo con todas las
    conversiones y 6 mutantes nuevos (m317–m322).

32. **i18n operativo (§0.6, §6.4, §11.4):** `rm-ui/src/i18n.rs` embebe
    `ui/i18n/en.toml` y `ui/i18n/es.toml` con `include_str!` (sin dependencia
    de archivos en tiempo de ejecución), los parsea una vez
    (`OnceLock<Catalogs>`) con `toml::Table` y aplana `seccion.clave`; las
    claves no traducidas caen al catálogo inglés y, si tampoco existen, al
    valor por defecto del llamador (`translate_or`), nunca a cadena vacía.
    `AppState::language()` delega en `config_bridge::effective_language`;
    `AppState::ui_labels()` produce un `UiLabels` (títulos de MasterBus,
    texto de "stream no disponible", botón de mute "M"/"S", badge
    "pending"/"pendiente" y "! LOOP"/"! BUCLE") y `publish_labels` lo publica
    en la ventana (`monitor-bus-title`, `stream-bus-title`,
    `stream-unavailable-text`, `channel-*-text`); `channel_model()` traduce el
    nombre de reserva "Unknown" (solo ese literal; los nombres reales nunca se
    tocan) y el estado inicial `status_text` se toma de `app.status-ready`
    ("ready"/"listo"); los placeholders de dispositivo salen de
    `bus.monitor-placeholder`/`bus.stream-placeholder`. `main.slint`,
    `channel_strip.slint` y `master_bus.slint` consumen esas propiedades en
    lugar de literales. 5 tests nuevos en `i18n` + 1 en `app` y 9 mutantes
    nuevos (m323–m331).

33. **Temas y modos de vista (§0.6):** `rm-ui/src/theme.rs` resuelve
    `UiTheme` y `UiViewMode` del perfil. Paletas: `ThemePalette::dark()` y
    `light()` contienen los 13 tokens de color de `themes/*.slint` en
    `0xAARRGGBB` (opaco, listo para `slint::Color::from_argb_encoded`);
    `UiTheme::System` consulta `AppsUseLightTheme` en el registro
    (`rm_audio::system_theme_preference`, ver desviación 39) y cae a oscuro
    cuando no se puede leer; `UiTheme::Custom` carga
    `palette.toml` (`parse_palette` acepta `#rrggbb`/`#aarrggbb`, las claves
    ausentes conservan el valor oscuro, un color inválido conserva solo ese
    token; la ruta relativa se resuelve contra `paths.profiles`; archivo
    ausente o TOML roto → paleta oscura). Modos de vista: `view_mode_layout`
    define geometría y visibilidad (`FullColumn` 820×420 con canales y
    toolbars, `Compact` 640×320 sin toolbars, `Mini` 400×160 solo buses
    maestros), `next_view_mode` cicla y `AppState::toggle_mini_mode` alterna
    Mini↔FullColumn (acción del hotkey `ToggleMiniMode`, que ahora publica el
    layout y muestra "view mode: Mini/Full Column"). `AppState::publish_theme`
    y `publish_view_mode` se llaman desde `sync_to_window` y
    `refresh_meters`; `main.slint` conduce `background`/colores de todos los
    componentes por propiedades `theme-*`, el tamaño por `view-width`/
    `view-height`, y oculta la fila de canales (`show-channels`) y las
    toolbars (`show-toolbars`). 7 tests nuevos (5 en `theme`, 1 en `app`, y el
    de hotkeys ampliado) y 12 mutantes nuevos (m332–m343, m308 reescrito).

34. **Grabador WAV de diagnóstico (§3.1, feature `diagnostics`):**
    `crates/rm-audio/src/diagnostics.rs` implementa el grabador que
    `AudioEngineConfig::diagnostic_wav`/`diagnostic_path` describían y que
    hasta ahora no tenía consumidor. El hilo de audio **solo** acumula muestras
    en memoria (chunks de 1 s = 96 000 muestras estéreo,
    `CHUNK_SAMPLES`) y encola el chunk completo por un canal acotado de 8
    (`try_send`; si el escritor va atrasado el chunk se descarta y
    `dropped_chunks()` lo cuenta — nunca bloquea el render). Un hilo escritor
    por bus (`rm-audio-diag-monitor`/`-stream`) codifica con
    `soundboard::encode_wav_pcm16` (48 kHz/16 bits) y escribe
    `monitor-000001.wav`, `stream-000001.wav`, …; las muestras impares de un
    bloque se arrastran para no partir frames estéreo, un bus silencioso no
    produce WAV vacío y `finish()`/`Drop` vuelcan el chunk parcial y unen el
    hilo. `MonitorMixer::with_diagnostics` se activa en
    `AudioEngine::build_mixer` (`attach_diagnostics`): sin la feature
    `diagnostics` un `diagnostic_wav=true` registra un `warn` y no graba; con
    la feature y `diagnostic_path=None` también avisa; un fallo al crear el
    directorio degrada sin grabación (§4.5). `rm-ui::cli::engine_config`
    construye la configuración del motor desde `RUSTMIXER_DIAGNOSTIC_WAV`
    (`1`/`true`/`yes`) y `RUSTMIXER_DIAGNOSTIC_PATH` (por defecto
    `<logs>/diagnostics`) y `main.rs` la usa al crear el `AudioEngine`. El
    harness añade la novena ejecución `rm-audio-diag`
    (`--features diagnostics`). 6 tests nuevos (5 en `diagnostics`, 1 en
    `engine`, 1 en `cli`) y 9 mutantes nuevos (m344–m352, con la nueva clase
    `diag` en `mutate.py`).

35. **`SessionEvent::DefaultDeviceChanged` real (§3.1):** el evento se construye
    ya en el hilo COM. `session::default_device_changed_event(is_render,
    is_console_role, new_device_id)` (pura, testeable) devuelve el evento solo
    para endpoints de **render** en el rol **console** con id no vacío; el
    callback `IMMNotificationClient::OnDefaultDeviceChanged` mapea
    `flow == eRender` / `role == eConsole` y copia el `PCWSTR` sin retenerlo.
    `DefaultDeviceSink` (nuevo `#[implement(IMMNotificationClient)]`) se
    registra con `IMMDeviceEnumerator::RegisterEndpointNotificationCallback`
    dentro de `ComSessionManager::new` (el enumerador se guarda como campo
    para poder desregistrar en `Drop`); un fallo de registro se registra y el
    descubrimiento de sesiones sigue funcionando (§4.5). En la UI,
    `AppState::apply_session_event` guarda el nuevo id en
    `monitor_device_changed_to`: `monitor_device_label()` lo muestra cuando no
    hay `monitor_device_id` explícito en el perfil (el pin del usuario manda)
    y el estado pasa a `"default output device changed: <id>"`. 3 tests nuevos
    (1 en `session`, 1 en `app`, el helper ya cubierto) y 7 mutantes nuevos
    (m353–m359).

36. **`windows-core` como dependencia directa (`=0.62.2`):** la macro
    `#[implement(...)]` de `windows 0.62.2` expande a rutas
    `::windows_core::…`, así que el crate que la usa (`rm-audio`) necesita
    `windows-core` en su `Cargo.toml`. Se añadió a `[workspace.dependencies]`
    con la misma versión exacta que `windows` para que `cargo tree -d` no
    muestre duplicados; el stub del harness (`tools/linux-verify/stubs/windows_core`)
    replica la superficie usada (`RuntimeType`, `IUnknownImpl`, `Ref`, `Type`).

37. **Ajustes de Slint 1.19.1 reales (descubiertos al compilar en Windows):**
    - No existe la directiva `#[edition = "1.19"]` en el parser de Slint 1.19.1
      (solo se menciona en la documentación); se eliminó de los 14 `.slint`.
    - Slint no tiene operador `%`: `dsp_panel.slint` usa `Math.mod(idx, 4)` y
      `idx / 4` (división entera de `int`).
    - Las declaraciones `property <…>` dentro de un bloque de código (`moved =>
      { … }`) no son válidas; en `fader.slint` y `dsp_slider.slint` se usan
      variables locales `let nombre: tipo = …;`.
    - Un `in property` no puede asignarse desde dentro del componente:
      `DspSlider.value` pasó a `in-out`.
    - Los `struct` de Slint son privados al archivo: los cinco modelos
      (`ChannelModel`, `StageModel`, `SliderModel`, `EqBandModel`, `DspModel`,
      `ClipModel`) se movieron a `rm-ui/ui/models.slint` con `export struct` y
      lo importan `main.slint`, `dsp_panel.slint` y `soundboard_bar.slint`.
    - `x`/`y` no pueden fijarse en hijos directos de un layout: el overlay del
      panel DSP se sacó del `VerticalLayout` y es hermano suyo dentro de un
      `Rectangle` que llena la ventana (`main.slint`).
    - `slint::include_modules!()` solo genera tipos para componentes
      **exportados** desde `main.slint`: `tray.slint` se importa y se
      re-exporta (`export { TrayIcon }`) en `main.slint`.
    - Con `default-features = false`, Slint solo decodifica PNG/JPEG; el icono
      de la bandeja es un `.ico`, así que se activó el feature
      `image-default-formats` en `Cargo.toml`.

38. **Plataforma Slint headless en tests (`rm-ui/src/test_platform.rs`,
    `#[cfg(test)]`):** el backend winit de Slint real solo admite una
    inicialización por proceso (y en un único hilo); `cargo test` ejecuta cada
    test en su propio hilo y `MainWindow::new()` fallaba en 10 tests. Los tests
    instalan `TestPlatform` (solo API pública `slint::platform`, con
    `MinimalSoftwareWindow`) en su hilo mediante `test_platform::new_window()`.
    En el stub de `slint` del harness se añadió el mismo módulo `platform` para
    que el harness compile ese código.

39. **Ajustes (Settings UI), `UiTheme::System` real y watchdog lanzado (§0.6, §0.8, §0.9, §0.11):**
    - **Settings UI:** nuevo overlay `rm-ui/ui/components/settings_panel.slint`
      (`SettingsPanel`, 620×500 desde la desviación 47) montado en
      `main.slint` sobre `settings-open`
      y abierto con el botón **Settings** de la cabecera. Edita el perfil
      activo: tema (`Dark`/`Light`/`System`/`Custom` + ruta `palette.toml`),
      idioma (`en`/`es`), modo de vista (`FullColumn`/`Compact`/`Mini`),
      umbrales de backup (`auto_backup_on_close`, `max_age_days` 1–3650,
      `max_files` 1–1000 — §0.8 "Umbral configurable"), grabación WAV de
      diagnóstico, los cinco atajos globales (`HotkeyMap`) y la lista de
      perfiles con *guardar como* (`save_profile_as`) y cambio
      (`switch_profile`). El view-model puro vive en `rm-ui/src/settings.rs`
      (`theme_label`, `parse_theme_choice`, `theme_path`, `view_mode_name`,
      `parse_view_mode`, `stepped_u32`, `hotkey_binding`,
      `set_hotkey_binding`, `settings_labels`, `hotkey_rows`,
      `profile_entries`); `AppState` añade `open_settings`/`close_settings`,
      `set_theme_choice`/`set_theme_path`/`set_ui_language`/
      `set_view_mode_choice`, `toggle_backup_auto`/`step_backup_days`/
      `step_backup_files`, `toggle_diagnostic_wav`, `set_hotkey`/
      `take_hotkeys_dirty`, `set_settings_profile_name`/
      `save_settings_profile_as`/`choose_settings_profile` y
      `publish_settings` (llamado siempre desde `sync_to_window` y, con el
      panel abierto, desde `refresh_meters`). Un cambio de atajo marca
      `settings_hotkeys_dirty` y el timer de UI llama a
      `HotkeyManager::replace` en el siguiente tick (mismo hilo que creó el
      gestor). Textos traducidos en `ui/i18n/{en,es}.toml` (`[settings]`).
      El panel no está gateado por feature: un test en `main.rs`
      (`settings_wiring_tests`) comprueba el cableado en cada combinación.
    - **`UiTheme::System` real:** `crates/rm-audio/src/system_theme.rs` lee
      `HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize\AppsUseLightTheme`
      con `RegOpenKeyExW`/`RegQueryValueExW` (RAII `KeyGuard` + `RegCloseKey`,
      `// SAFETY:` por bloque; `unsafe` confinado a `rm-audio` §6.3), expone
      `SystemTheme{Dark,Light,Unknown}`, `interpret_dword`,
      `interpret_query`, `system_theme_from_preference`,
      `apps_use_light_theme()` y `system_theme_preference()`. `theme.rs`
      mapea `Light → paleta clara` y `Dark`/`Unknown` (host no Windows, clave
      o valor ausente, tipo distinto de `REG_DWORD`) → paleta oscura, que
      sigue siendo el default documentado.
    - **Watchdog lanzado:** `rm-ui/src/watchdog_launcher.rs` resuelve
      `rm-watchdog.exe` junto a `rustmixer.exe` (`watchdog_path_for`), lo
      arranca con `Command` (stdin/stdout/stderr nulos) justo después de
      crear el servidor IPC y degrada sin error si falta el binario o falla
      el `spawn` (§4.5). `RUSTMIXER_NO_WATCHDOG` (`1`/`true`/`yes`) desactiva
      el lanzamiento. `rm-watchdog` conserva su comportamiento §0.9:
      restaura todos los volúmenes a `1.0` en < 2 s cuando el pipe
      desaparece (también en cierre limpio, postura conservadora elegida
      para no dejar el audio atenuado).
    - **Modo portable (§0.7 `.zip`):** `rustmixer.exe --portable` (o
      `RUSTMIXER_PORTABLE=1`/`true`/`yes`) desactiva el Stream Bus
      (`cli::stream_bus_available(process_loopback, portable)`), porque el
      `.zip` portable no instala el dispositivo virtual `RustMixer Stream`.
    - **Empaquetado (§0.7):** `packaging/wix/RustMixer.wxs` (WiX v4/v5,
      per-machine, `Program Files\RustMixer`, acceso directo en el menú
      Inicio) y dos pasos nuevos en `.github/workflows/windows.yml`:
      `Package portable zip` (`rustmixer.exe` + `rm-watchdog.exe` + lanzador
      `Start RustMixer portable.cmd` que fija `RUSTMIXER_PORTABLE=1` →
      `dist/RustMixer-portable-win-x64.zip`) y `Build MSI with WiX`
      (`dotnet tool install --global wix`, `wix build … -dVersion=<X.Y.Z>` →
      `dist/RustMixer-<version>-x64.msi`); la release publica ambos artefactos
      además de los binarios y el `.wxs`.
    - Verificación: 5 tests nuevos en `app.rs` (panel, tema/idioma/vista,
      umbrales y diagnóstico, atajos y perfiles, todos los callbacks), 4 en
      `system_theme`, 1 en `theme`, 6 en `settings`, 5 en
      `watchdog_launcher`, 1 en `main.rs` y 1 en `cli` (portable); 40
      mutantes nuevos (m360–m399) y `m74`/`m285`/`m330`/`m336` actualizados
      (m74 era equivalente en `global-hotkey`: `HotKey::new(None, _)` y un
      `Modifiers::empty()` producen el mismo `HotKey`; ahora muta a
      `let modifiers = None;`).

40. **Build real en Windows (CI):** `.github/workflows/windows.yml` ejecuta en
    `windows-latest` con `x86_64-pc-windows-msvc`: `cargo generate-lockfile`,
    `cargo check --workspace --all-features`, `cargo test --workspace
    --all-features`, `cargo build --release --workspace --all-features`,
    `cargo fmt --all --check` y `cargo clippy --workspace --all-features -- -D
    warnings`, sube `rustmixer.exe`/`rm-watchdog.exe` como artefacto y
    commitea `Cargo.lock` de vuelta a la rama; una etiqueta `v*` (o el input
    `release_tag` de `workflow_dispatch`) publica la release con los dos
    binarios. Por limitación del sandbox (sin cargo ni crates.io) ese workflow
    es el entorno de compilación real.

41. **Cliente de render con reintento y reinicio en caliente (§3.1):** el
    documento canónico dice que ante un cambio de dispositivo hay que
    "reiniciar el cliente de render" y nada más. Detalles que hubo que fijar:
    - **Archivo propio:** la política de apertura/reintento vive en
      `crates/rm-audio/src/wasapi/output.rs` (nuevo, §6.5) con los traits
      `OutputEndpoint` (un cliente de render abierto) y `OutputOpener`
      (abre un endpoint por id, vacío = dispositivo por defecto), y el bucle
      `run_output_loop`. `wasapi/render.rs` conserva el cliente WASAPI real.
    - **Política de reintento:** una apertura fallida se registra y se
      reintenta cada `REOPEN_RETRY_DELAY_MS = 1000 ms` (igual que
      `render::RENDER_RETRY_DELAY_MS`) sin límite de intentos, hasta que se
      pida parar: el Monitor Bus queda en silencio pero la aplicación sigue
      viva (§4.5 y §9.2 prohíben abortar).
    - **Cuándo se reinicia:** `OutputControl::request_restart()` incrementa una
      generación que el bucle observa en el siguiente poll
      (`OUTPUT_POLL_MS = 10 ms`); el endpoint viejo se suelta antes de abrir el
      nuevo y el id se vuelve a leer en cada reapertura (por eso
      `device_id` es un `Fn() -> String`). Un fallo de *render* también vuelve
      al bucle, que reabre.
    - `AudioEngine::set_monitor_device(id)` solo pide reinicio si el id cambió
      de verdad; `on_default_device_changed(id)` no reinicia cuando el perfil
      tiene un `monitor_device_id` explícito (la elección del usuario manda) y
      deja el id efectivo en vacío (sigue al dispositivo por defecto del
      sistema). La UI recibe el aviso por `DeviceRestartSink`
      (`app::DeviceRestartSink::new(..).with_monitor_setter(..).with_stream_setter(..)`).

42. **Stream Bus con dispositivo intercambiable y deriva conmutada en caliente
    (§1, §0.5 hilo #4, §3.3):** sustituye el criterio de la desviación 27.
    - **Dispositivo del Stream Bus:** `AudioEngine::set_stream_device(Option<&str>)`
      guarda el id (espacios recortados; vacío/`None` = dispositivo virtual
      `"RustMixer Stream"`, `STREAM_VIRTUAL_DEVICE_NAME`) y, si el hilo #4 está
      corriendo, lo **detiene y lo vuelve a lanzar** sobre el endpoint nuevo: el
      hilo renderiza a un único endpoint durante toda su vida. La cola de
      bloques y la mezcla son compartidas, así que solo se pierden los pocos
      milisegundos del cambio; `stop()` vuelve a crear la cola del Stream Bus.
      Si el motor no está arrancado, la elección se guarda y se aplica en el
      siguiente `start()`.
    - **Corrección de deriva activada por defecto:** `stream_needs_drift_correction_for(config, monitor_device_id)`
      decide con el endpoint que el Monitor Bus abre *ahora*: sin dispositivo de
      Stream configurado el hilo renderiza al dispositivo virtual, que tiene su
      propio reloj, así que **se corrige**; solo se deja de corregir si el
      Monitor apunta explícitamente a ese mismo dispositivo virtual, o si ambos
      buses están fijados al mismo id. (Nota: la spec dice "ratio ~1.0 cuando
      monitor y stream van al mismo device; activado solo cuando apuntan a
      diferentes dispositivos físicos"; el dispositivo virtual cuenta como
      dispositivo distinto, y de ahí que el caso por defecto corrija.)
    - **Conmutación en vivo:** `StreamRenderSource::set_drift_corrected(bool)`
      enciende/apaga el camino corregido sin perder el resampler (se conserva
      al apagarlo y se reconstruye si hiciera falta);
      `StreamBusThread::set_drift_corrected(bool)` deja la petición en un
      `AtomicU32` que el hilo aplica antes del siguiente bloque, y
      `RenderClient::run_with` acepta un *filler* que no es un `RenderSource`.
      `set_monitor_device` y `on_default_device_changed` redeciden con
      `refresh_stream_drift()`, de modo que cambiar de dispositivo el Monitor no
      interrumpe el Stream Bus.
    - **Suposición documentada:** Windows nombra el endpoint virtual con su
      *friendly name*, `"RustMixer Stream"`, así que la comparación del
      dispositivo virtual con el id del Monitor es por esa cadena; si el driver
      del §0.10 publicara otro identificador, habría que comparar el id real
      del endpoint.

43. **Perfil: dispositivos de salida, canales ocultos, borrar y exportar
    (§3.3, §0.1):** el documento canónico enumera los campos
    `AppProfile::{monitor_device_id, stream_device_id}` y
    `ChannelProfile::visible`, y pide "borrar/exportar perfil" en Ajustes, sin
    fijar el cableado. Decisiones:
    - Los dispositivos del perfil activo **siembran el motor al arrancar**
      (`main.rs::engine_config_for` mete `monitor_device_id` en
      `AudioEngineConfig` y aplica `stream_device_id` con el setter en caliente).
    - Cambiar un dispositivo desde la UI o por IPC **guarda el perfil en el
      acto** (`persist_device_choice`): un cierre sucio no pierde la elección.
      La línea de estado usa las claves traducidas `bus.monitor-changed` /
      `bus.stream-changed`.
    - `ChannelProfile::visible = false` oculta la tira del canal **sin
      silenciarlo** (sigue mezclando). `AppState::{set_channel_visible,
      hidden_channel_count}` y `audio_bridge::mirror_visible` mantienen el
      espejo atómico del motor al día.
    - Comandos IPC nuevos, validados en `rm-ipc::server::validate_command`:
      `set_bus_device { bus, device_id }` (bus insensible a mayúsculas,
      `Monitor`/`Stream`; id vacío = por defecto/virtual), `set_channel_visible
      { session_guid, visible }`, `delete_profile { name }` y `export_profile
      { path }`. `GetState` añade `monitor_device`, `stream_device` y el campo
      `visible` de cada canal.
    - `rm-ipc::validators::valid_profile_name` repite la regla de nombres de
      `rm-config` en lugar de importarla: §3.5 mantiene el crate de protocolo
      libre de la capa de persistencia. Ambas reglas tienen test.

44. **Exportación de perfil (§0.1):** `rm_config::export_profile(profile,
    target)` escribe **TOML**, salvo que el destino termine en `.json`
    (comparación sin distinguir mayúsculas), en cuyo caso escribe JSON con
    `serde_json::to_string_pretty`; la escritura es atómica (`.export.tmp` +
    renombrado). El documento canónico nombra `serde_json` para la exportación
    de perfiles sin fijar formato ni ruta: se decide **por la extensión del
    destino**, y la ruta que propone Ajustes es
    `<datos>/exports/<perfil>.toml` (`AppState::default_export_path`), editable
    antes de exportar. Un destino no escribible devuelve `ConfigError::WriteError`
    y se muestra en la línea de estado.

45. **Compatibilidad con perfiles escritos por v0.2.0:** §3.3 describe el perfil
    sin mencionar migración y §4.5/§9.2 manda apartar el perfil que no se pueda
    leer. Sin cuidado, un perfil de v0.2.0 (que no tiene `monitor_device_id`,
    `stream_device_id` ni `visible`) se trataría como corrupto y el usuario
    arrancaría con los valores por defecto perdiendo su configuración. Se añade
    `#[serde(default = "visible_by_default")]` en `ChannelProfile::visible`
    (`true`: los canales antiguos estaban todos visibles) y `#[serde(default)]`
    en los dos ids de dispositivo. **Esto es una desviación consciente de
    "todos los campos obligatorios".** Nota medida: serde ya deserializa una
    clave `Option<T>` ausente como `None`, así que los dos `#[serde(default)]`
    de los ids son explícitos pero no necesarios (por eso no tienen mutante en
    `mutate.py`); el de `visible` sí es imprescindible y está cubierto por dos
    tests y un mutante.

46. **Registro de recuperación de crash (§0.9, §4.7):** §4.7 pide "un
    `crash.log` por ejecución" y conservar los últimos 10. Implementación:
    `rm_config::rotate_crash_log(logs, now)` renombra el `crash.log` con
    contenido a `crash-<YYYYMMDD-HHMMSS>.log` y borra los que sobran para dejar
    `MAX_CRASH_LOG_FILES = 10`; el `crash.log` de la ejecución se abre en modo
    *append* desde `main.rs::open_crash_log` y recibe también el log de tracing.
    Cuando el arranque detecta un cierre sucio o un perfil ilegible se añade
    **una línea JSON** (`crash_recovery_log_entry`) a `logs/crash.log` y la UI
    emite `SessionEvent::CrashRecovered`, cuyo estado se traduce con
    `app.crash-recovered` + `app.log` ("recovered from crash (log: …)"). El
    volcado en `backups/crash/crash-<sello>.json` **solo** se escribe cuando hubo
    un perfil roto que conservar (§9.2): en un cierre sucio sin perfil roto no
    hay nada que volcar.

47. **Panel de Ajustes: altura, bandas y topes (§0.6, §3.3):** el overlay tiene
    layout absoluto y ahora contiene cinco filas de atajos, cuatro de perfiles,
    los dos dispositivos de salida, la exportación y los canales ocultos. Para
    que nada se solape ni se salga de la ventana:
    - `SettingsPanel` mide **620×500** (`width: 620px; height: 500px;` como
      literales) y sus filas
      inferiores se ordenan en bandas verticales explícitas: atajos 248..356,
      perfiles 248..334 con la fila de nombre/guardar en 340, separador 366,
      dispositivos y exportación 372..416, canales ocultos desde 424 y estado
      al final (como máximo 492 px). El tamaño va con literales y no con una
      propiedad `preferred-height` porque **ese nombre ya existe en todo
      elemento de Slint**: declararlo como `in property` choca con él y el
      compilador de Slint rechaza el archivo (lo detectó el CI de Windows).
      El `Rectangle` de fondo de `main.slint` pasa a medir `parent.height` en
      vez de `view-height * 1px`, para cubrir la ventana cuando crece. Las dos
      únicas expresiones dinámicas del
      panel usan aritmética entera a propósito, porque no hay Slint real aquí
      que las compile: la fila de un chip es `idx / 6` (división entera, como
      en `dsp_panel.slint`) y el número de filas reservadas es
      `Math.max(1, (hidden-channels.length + 5) / 6)`, sin `Math.ceil` ni
      conversiones implícitas a `float`.
    - La ventana crece mientras hay un overlay abierto, **en alto y en ancho**:
      `settings-open` pide 512 px de alto (500 del panel colocado en y = 6 más el
      mismo margen inferior) y 740 px de ancho (el panel de 620 se coloca en
      x = 100); `dsp-active` pide 420 px de alto (el panel mide 372 en y = 24) y
      690 px de ancho (520 en x = 150), siempre con 20 px de margen derecho. Los
      modos Mini (400×160) y Compact (640×320) son más pequeños que ambos
      paneles **en las dos direcciones**, y el `x = 100` del panel de Ajustes
      hacía que se cortara por la derecha en esos dos modos; de ahí los cuatro
      mínimos por separado.
    - Topes en Rust (`rm-ui/src/settings.rs`): `MAX_VISIBLE_PROFILES = 4` (el
      perfil activo se coloca **primero**, así el tope nunca lo esconde) y
      `MAX_VISIBLE_HIDDEN_CHANNELS = 12` (seis chips por fila, dos filas). Si
      hay más canales ocultos de los que caben, `hidden_channels_label` añade
      el total real a la etiqueta ("Hidden channels (17)") en vez de recortar en
      silencio. Son límites de presentación, no del perfil: los 12 ocultos
      primeros se pueden volver a mostrar y el resto aparece a medida que se
      muestran los anteriores.

48. **§6.5 aplicado también a `rm-ipc` y `rm-chat`:** la revisión de estilo
    detectó dos `lib.rs` con código propio. El módulo `validators` de `rm-ipc`
    (constante y regla de nombre de perfil, con sus tests) se movió a
    `crates/rm-ipc/src/validators.rs`, y `is_enabled()` de `rm-chat` (con sus
    tests) a `crates/rm-chat/src/feature.rs`. `lib.rs` de ambos crates queda
    solo con `pub mod` y `pub use`, tal como exige §6.5; la API pública no
    cambia (`rm_ipc::{valid_profile_name, MAX_PROFILE_NAME_LEN}` y
    `rm_chat::is_enabled` se siguen re-exportando).

49. **Lo que sólo el CI de Windows podía detectar:** el primer `cargo check
    --workspace --all-features` real de esta rama (run 51446628175, issue #28)
    encontró dos errores E0425 en `crates/rm-audio/src/wasapi/render.rs` que el
    harness de Linux **no puede ver**, porque viven dentro de `mod windows_impl`
    (`#[cfg(windows)]`):
    - `fill: &mut super::super::BlockFiller<'_>` no resuelve: `windows_impl` es
      un módulo hijo de `render`, así que `super` es `crate::wasapi::render`
      (donde vive `BlockFiller`) y `super::super` es `crate::wasapi` (donde
      vive `output.rs`). El `impl OutputEndpoint` conserva
      `super::super::output::OutputEndpoint`; el alias pasa a `super::BlockFiller`.
    - Además el *filler* se toma ahora por `&mut` en todas partes
      (`RenderClient::run_with`/`render_once_with`, `run_shared`, el bucle del
      hilo #4 en `stream.rs` y los tests): un `dyn FnMut` no se puede llamar a
      través de una referencia compartida y `&mut &dyn FnMut` no coerciona a
      `&mut dyn FnMut` (E0277, reproducido y verificado con `rustc` suelto).
    Lección operativa: en este entorno el harness offline cubre todo el código
    que no está tras `#[cfg(windows)]`, pero cualquier cambio dentro de
    `windows_impl` hay que escribirlo con el árbol de módulos real delante y
    validarlo con el CI; el workflow ya publica el error de `cargo check` como
    issue, así que el diagnóstico llega aunque los logs de Actions no se puedan
    descargar desde el sandbox.

    El CI de Windows encontró **cuatro** fallos en total, todos de la misma
    familia —el stub de Linux es un *espejo*, no la biblioteca real— y ninguno
    visible desde este entorno:

    | # | Dónde | Error en Windows | Causa |
    |---|-------|------------------|-------|
    | 1 | `wasapi/render.rs:369,466` | `E0425 cannot find type BlockFiller` | `super::super` en vez de `super` dentro de `mod windows_impl` |
    | 2 | `app.rs` (13 sitios) | `E0599 no method named as_weak` | faltaba `use slint::ComponentHandle`, que esta rama había quitado porque en Linux «sobraba» |
    | 3 | `main.rs:66` | `E0432 unresolved import slint::HiddenChannelModel` | `include_modules!()` ya re-exporta los structs generados en `crate::ui`; en el stub el tipo vive en el crate `slint` |
    | 4 | `render.rs` (test) y `app.rs:5663` | `E0423` y un `assert!` fallido | `let mut client = RenderClient;` sólo existe en no-Windows, y `ends_with("exports/Default.toml")` no vale cuando el separador es `\` |

    Los dos últimos sólo aparecen al compilar y ejecutar los tests, así que
    `cargo check` en verde no garantiza `cargo test` en verde. Con los cuatro
    corregidos, el run 51673223929 pasa `cargo check` **y** `cargo test` en
    Windows (rm-audio 173, rm-chat 36, rm-config 55, rm-dsp 63, rm-ipc 33 y
    rm-ui 161 tests).

50. **§6.8: la política de lints estaba escrita pero nunca se había ejecutado
    (y ahora es vinculante):** al conseguir que el CI de Windows publicara la
    salida de `cargo clippy --workspace --all-features -- -D warnings` (issues
    #36 a #41) aparecieron dos cosas que el harness de Linux no podía ver,
    porque conduce `rustc` y no Clippy, y que el propio workflow tapaba: el paso
    de Clippy era `continue-on-error: true` **y no miraba `$LASTEXITCODE`**, así
    que se marcaba en verde aunque Clippy fallara.

    - `clippy::pedantic` y `clippy::nursery` estaban activados como `warn` en
      todos los crates; con `-D warnings` cada uno de sus avisos pasaba a ser un
      error duro — varios cientos (`missing_const_for_fn`, `suboptimal_flops`,
      `doc_markdown`, `cast_precision_loss`…). Cumplirlos habría significado,
      entre otras cosas, reescribir con `mul_add` la aritmética del DSP,
      cambiando el redondeo y con él los tests de precisión y los mutantes. Los
      dos grupos **se desactivan**; lo que el CI hace cumplir son los `deny` de
      §6.2 declarados en cada raíz de crate y los grupos `clippy::all`.
    - Varios de esos `deny` los incumplía el propio código, de forma sistémica:
      `arithmetic_side_effects`, `cast_precision_loss`, `cast_possible_truncation`,
      `cast_sign_loss` e `indexing_slicing` en `rm-dsp` y `rm-audio` (audio
      muestra a muestra: aritmética `f32` por diseño, frecuencias de muestreo
      que pasan a `f32` para calcular coeficientes —validadas a 8000..=192000 Hz,
      dentro del rango entero exacto de `f32`— e índices constantes sobre trozos
      de longitud conocida), `arithmetic_side_effects` en la capa de vista de
      `rm-ui` (índices pequeños y acotados) y `must_use_candidate` en `rm-audio`.
      Cada uno pasa a `allow` **a nivel de crate con la justificación escrita al
      lado**, tal y como §6.2 permite.
    - Se corrigieron las violaciones reales: un **bug de audio** en el guardia de
      sobrepico del *ducking* (`target > gain && gain > target` es una
      contradicción, y la primera cláusula disparaba en cada frame de ataque: la
      ganancia saltaba al valor ducked en el primer frame en vez de seguir
      `ducking_attack_ms`, lo que se oye como un chasquido; ahora el guardia
      depende de la dirección de la rampa y hay un test que fija la rampa, el
      valor final exacto y la ausencia de sobrepico), documentación que faltaba
      (`# Errors` en `ComApartment::init_mta`, el módulo `system::windows_impl`,
      `run_windows_capture`, los coeficientes del biquad de `eq.rs` y del
      de-esser, el acceso al catálogo i18n), cinco imports que nada usaba,
      `chunks_exact{,_mut}` → `as_chunks{,_mut}`, `sort_by_key`, `contains`,
      `Option::is_some_and`, `#[derive(Default)]` en dos tipos, el patrón
      irrefutable del de-esser y el alias de tipo de las tres callbacks del
      motor en `app.rs`.
    - Unos treinta `#[allow(dead_code)]` justificados cubren los items que sólo
      llaman los tests o los handlers de Slint: `cargo clippy` corre sin
      `--all-targets`, así que nunca ve a sus llamantes y los declara muertos.
      Los cinco imports que de verdad no usaba nadie se eliminaron en lugar de
      silenciarse.
    - El módulo que genera Slint incluye `todo!()`; su bloque `#[allow]` ahora
      cubre también `clippy::todo`, `dbg_macro` y `print_*`.

    Con eso, `cargo clippy --workspace --all-features --keep-going -- -D
    warnings` termina **limpio en Windows** (run 51708095452) y el paso del CI
    deja de ser `continue-on-error`: a partir de ahora **§6.8 es vinculante** y
    cualquier regresión de la política de lints rompe la build. El paso publica
    sus hallazgos como issue cuando falla, que es la única forma de leerlos
    desde este entorno.

51. **§6.8: `cargo fmt --all --check` tampoco se había comprobado nunca, y el
    sandbox no puede formatear:** el paso del CI era un `continue-on-error` a
    secas, así que nadie sabía si el árbol estaba formateado; y aquí no hay
    `rustfmt` —no se instala desde PyPI, que es el único registro de toolchains
    alcanzable—, de modo que el formato canónico no se podía ni producir ni
    verificar. Al hacer que el paso publicara su resultado (issue #44) resultó
    que **el árbol no estaba formateado**: rustfmt reescribía 61 archivos.

    La solución usa lo que sí existe: el runner de Windows tiene `rustfmt`. Un
    paso nuevo ejecuta `cargo fmt --all` una vez por push, sobre la rama, y
    **commitea el resultado**, exactamente igual que el paso que genera y
    versiona `Cargo.lock`. Con el árbol ya formateado, `cargo fmt --all --check`
    pasa y **deja de ser `continue-on-error`**: los cinco comandos del checklist
    §6.8 fallan la build si no pasan.

    Dos detalles que hubo que cuidar:

    - `.gitattributes` fija `*.rs text eol=lf`, así que formatear en Windows no
      introduce CRLF (comprobado: 0 archivos con CRLF tras el commit del bot) y
      los patrones de texto exacto del arnés de mutantes siguen siendo válidos.
    - El `git add` del paso pasó de `-A` a `-u`: la primera vez coló en el
      repositorio `check.log`, `test.log` y `build.log`, los registros que el
      propio CI escribe para publicarlos como issues. Se eliminaron y se
      añadieron al `.gitignore`.

    El formateo sí cambió la disposición de varias sentencias, con lo que **22
    patrones de `mutate.py` dejaron de aplicar** (los mutantes se buscan por
    texto exacto). Se reescribieron con el formato nuevo y se volvió a pasar la
    batería completa: 430/430 mutantes muertos, sin `MISS`.

52. **Sección Beta Test: la app genera sola el informe de soporte (§9.3):** la
    validación en Windows real sólo puede hacerla quien tiene la máquina, así
    que la aplicación incorpora su propio instrumento de medida. Un botón
    **Beta Test** en el panel de Ajustes (junto al interruptor de WAV de
    diagnóstico) escribe `<logs>/beta-report-<timestamp>.md` y deja el aviso
    en la línea de estado; el mismo informe se obtiene sin abrir la ventana
    con `rustmixer.exe --beta-report[=RUTA]` o `RUSTMIXER_BETA_REPORT=<ruta|1>`.
    El archivo se manda tal cual: no hay que copiar valores a mano ni adjuntar
    capturas.

    El informe (en español, con veredictos `[OK]`/`[AVISO]`/`[FALLO]`/`[INFO]`
    y un resumen final contado) mide:

    - **Audio:** apertura real del endpoint de render por defecto y longitud
      de su buffer (`rm_audio::beta::probe_default_render_endpoint`), build de
      Windows y soporte de *process loopback* (≥ 20348, §0.5), dispositivos de
      Monitor/Stream del perfil, si el handler de `DefaultDeviceChanged` está
      registrado (§3.1), si el motor está adjunto a la UI y las
      sesiones/canales que la UI conoce en ese momento.
    - **DSP:** autoprueba sintética de la rampa de ataque del *ducking* con la
      configuración por defecto: ganancia a mitad del ataque, ganancia final,
      objetivo y número de sobrepicos. Es la regresión de la desviación 50
      convertida en medida visible para el tester, y da el mismo resultado en
      cualquier host.
    - **Rendimiento:** latencia teórica por bloque (480 frames a 48 kHz =
      10 ms, objetivo §9.3 <30 ms) y CPU del proceso desde el arranque
      (`GetProcessTimes` en Windows, `/proc/self/stat` en Linux).
    - **Perfiles y logs:** que el perfil activo se parsea, cuántos perfiles hay
      en disco, existencia del directorio de logs y estado de la rotación de
      `crash.log` (últimos 10, §4.7) con los que se podarían en el próximo
      arranque.
    - **Distribución:** presencia de `rm-watchdog(.exe)` junto al ejecutable,
      modo portable y *Stream Bus* habilitado, y las features compiladas.

    El workspace sube a **0.3.0** y esta desviación se publica como release
    `v0.3.0`. Con esto, la checklist de validación en Windows real se reduce a
    «pulsa Beta Test y envía el `.md`»: las líneas `[FALLO]`/`[AVISO]` son las
    que hay que mirar primero.

53. **Arranque visible, instancia única, actualizaciones y firma (§0.11):**
    en Windows 11 la app instalada arrancaba como un proceso sin ventana
    (captura del administrador de tareas: «RustMixer Native Windows Au…»,
    0 % de CPU, sin ventana). Causas, todas del arranque: el binario es de
    subsistema GUI (sin consola), la ventana se creaba y mostraba al final
    de `run_app` —después del motor de audio, el hilo de sesiones COM, el
    servidor IPC, el watchdog, la bandeja y los atajos— y cualquier fallo
    previo moría en silencio (`panic = "abort"` y trazas a un `stderr`
    inexistente). Además, `--minimized` ocultaba la ventana aunque la
    bandeja hubiera fallado, y no había protección de instancia única:
    relanzar el acceso directo con la app ya en bandeja no mostraba nada.

    Correcciones (degradables §4.5, sin dependencias nuevas):

    - **Ventana primero:** `ui.show()` explícito justo tras crear y cablear
      la ventana; el hilo de sesiones COM y el arranque del loop de render
      se movieron detrás. Un endpoint lento o ausente ya no puede esconder
      la app: la ventana aparece y el audio se degrada con aviso en el log.
    - **Instancia única** (`rm-ui/src/single_instance.rs`): mutex con nombre
      `Local\RustMixerSingleInstance`; el segundo lanzamiento restaura y
      enfoca la ventana existente (búsqueda por el título `RustMixer`) y
      sale. El guard se adquiere *después* del modo `--beta-report`, que
      debe poder correr con la app abierta.
    - **Fallo de arranque visible:** `main` envuelve el arranque en
      `run_app() -> Result`; ante un error fatal escribe `FATAL …` en
      `<logs>/startup.log` y muestra un `MessageBoxW`. `startup_checkpoint`
      deja migas en ese mismo archivo (`process entered`,
      `profile loaded`, `main window shown`, …) para diagnosticar un
      arranque roto sin consola: el tester adjunta el `startup.log` junto
      al informe Beta Test.
    - **`--minimized` honesto:** la ventana sólo arranca oculta si el icono
      de bandeja se creó de verdad (`should_start_hidden`); sin bandeja se
      muestra, porque una ventana oculta sin bandeja es inalcanzable.
    - **Actualizaciones** (`rm-ui/src/updater.rs` + botón **Update** en
      Ajustes, junto a Beta Test): al arrancar se pregunta en segundo plano
      a la API de GitHub por la última release (hilo que usa el `curl.exe`
      que trae Windows 10 1803+/11, con `CREATE_NO_WINDOW`; el resultado
      llega por un canal `crossbeam` que drena el temporizador de UI). Si
      hay versión más nueva, el aviso de la ventana la anuncia y el botón
      abre la página de la release en el navegador. La instalación sigue
      siendo el MSI de un clic —el prompting de UAC no se rodea nunca— y
      `MajorUpgrade` actualiza en el sitio sin duplicar la entrada en
      «Programas y características».
    - **VERSIONINFO sincronizada:** `rustmixer.rc` arrastraba 0.1.0.0 desde
      el primer commit; ahora coincide con la versión del workspace.
    - **Firma Authenticode preparada, no fingida:** el job `release` firma
      `rustmixer.exe`, `rm-watchdog.exe` y el MSI con `signtool` (SHA-256,
      timestamp de DigiCert y verificación `signtool verify /pa`
      obligatoria) **sólo si** existen los secrets `WINDOWS_CODESIGN_PFX`
      (el `.pfx` en base64) y `WINDOWS_CODESIGN_PASSWORD`. Una firma «de
      Microsoft» sin un certificado OV/EV real comprado a una CA es
      imposible de fabricar: sin certificado, SmartScreen muestra su aviso
      en la primera ejecución de cada binario (y deja de mostrarlo en
      cuanto la reputación crece). El pipeline ya no es el cuello de
      botella: basta adquirir el certificado y cargar los dos secrets.
    - **Desinstalador:** el MSI ya era el desinstalador estándar de Windows
      (archivos, acceso directo del menú Inicio y clave `HKLM`, con la
      entrada en «Programas y características»). Lo único que no puede
      retirar es el valor `RustMixer` en
      `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`: el
      instalador per-machine no toca el `HKCU` del usuario y la propia app
      es la dueña de esa clave (§0.11), así que se limpia con
      `rustmixer.exe --disable-autostart` antes de desinstalar (o borrando
      el valor a mano). Una entrada muerta es inofensiva, pero queda
      documentado en el README.

    El workspace sube a **0.3.1** y esta desviación se publica como release
    `v0.3.1`.

54. **La ventana va primera de verdad, Setup de Inno y CRT estático:** tras
    publicar v0.3.1, la app siguió sin abrir ventana en Windows 11 (el
    administrador de tareas mostraba el mismo proceso zombi de 2,2 MB / 0 %
    que en v0.3.0). Sin el `startup.log` del usuario en la mano hay dos
    sospechosos compatibles con esa evidencia, y la corrección cubre ambos
    sin necesidad de adivinar cuál fue:

    - **Un zombi de v0.3.0 bloqueando la actualización:** el `MajorUpgrade`
      del MSI no puede reemplazar un `rustmixer.exe` en uso; la instalación
      deja el binario viejo en disco y el acceso directo sigue lanzando el
      código viejo, que es el que llega a mostrar la ventana tarde o nunca.
      Ningún arreglo en el binario nuevo sirve si el nuevo no llega a disco.
    - **Bloqueo antes de `show()`:** en v0.3.1 la ventana se mostraba tras
      detectar capacidades, cargar perfil y estado, construir el motor y
      escanear el soundboard; cualquier paso lento dejaba al usuario sin
      ventana (y el `engine.start()` síncrono de builds viejos, más aún).

    Correcciones:

    - **Ventana lo primero:** `MainWindow::new()` + `ui.show()` justo tras
      el mutex de instancia única (que nunca bloquea) y antes de perfil,
      motor, escaneos e hilos. En Windows la ventana nativa es visible de
      forma síncrona en `show()`, sin esperar al event loop: aunque un paso
      posterior se cuelgue para siempre, la ventana está ahí, se puede
      cerrar y `startup.log` dice exactamente dónde se paró. El estado se
      publica encima con `sync_to_window` en cuanto existe. El modo
      `--beta-report` conserva su camino mínimo anterior a la ventana y
      ahora **incrusta la cola de `startup.log`** en el informe, así el
      tester envía un solo archivo aunque la GUI no llegue a abrir.
    - **`engine.start()` en su propio hilo** (y el probe del endpoint del
      informe Beta con timeout de 5 s): construir la mezcla y hablar con el
      servicio de audio ya no puede congelar la ventana; con audiosrv
      colgado, la UI sigue respondiendo en silencio.
    - **Setup con Inno Setup** (`packaging/inno/RustMixer.iss`, artefacto
      `RustMixer-Setup-<versión>-x64.exe`): cierra cualquier instancia
      viva (`taskkill` a `rustmixer.exe`/`rm-watchdog.exe`) antes de
      instalar y antes de desinstalar —incluido el zombi—, instala en
      `Program Files\RustMixer` con acceso directo (menú Inicio y
      escritorio opcional) y su propio desinstalador. El MSI se mantiene
      para despliegues gestionados; el Setup es la descarga recomendada y
      la que encabeza las notas de la release.
    - **CRT estático en el build de release**
      (`-C target-feature=+crt-static`): los ejecutables ya no dependen del
      redistribuible de VC++, así que el Setup no tiene prerrequisitos.
    - **Smoke test en el job `release`:** el binario publicado ejecuta
      `--beta-report` headless en el runner y debe salir con código 0 y
      escribir el informe. La GUI no se puede ejercitar sin un escritorio
      interactivo; ésta es la comprobación automática honesta de que el
      binario arranca en una máquina limpia.

    El workspace sube a **0.3.2** y esta desviación se publica como release
    `v0.3.2`, cuyas notas ordenan las descargas por sistema y tipo de
    archivo (Setup → MSI → ZIP → ejecutables → fuentes; Linux/macOS sin
    build, porque WASAPI es exclusivo de Windows).

55. **Vigía de visibilidad de la ventana y prueba real de instalación en
    CI:** con v0.3.2 la app siguió sin mostrar ventana en el Windows 11
    del tester (el mismo proceso zombi a 2,2 MB), y el tester dudó con
    razón de dos cosas: si el binario publicado era de verdad la
    compilación completa de todo el código, y dónde estaba el
    desinstalador. Respuestas y correcciones:

    - **Evidencia del binario:** el job `build` compila
      `--all-features` desde este árbol (`check`, `test` y `clippy`
      vinculantes), el smoke `--beta-report` ejecuta el artefacto
      publicado y GitHub guarda el digest SHA-256 de cada asset de la
      release. El tamaño (~16 MB) es el normal de un único binario
      Rust+Slint sin assets multimedia: la UI se dibuja por código, sin
      imágenes incrustadas; el watchdog va aparte (0,9 MB) y el CRT es
      estático desde la desviación 54. Tamaño pequeño no es sinónimo de
      binario incompleto: es lo que pesa el programa entero.
    - **Vigía de visibilidad** (`rm-ui/src/window_guard.rs`): `show()`
      garantiza el objeto ventana, no su visibilidad efectiva (puede
      quedar minimizada, en una pantalla desconectada o virtual, o no
      crearse si el backend gráfico falla). Un hilo vigía comprueba a
      los 3 s —sólo en arranques no minimizados— que la ventana existe
      por su título y está visible en la pantalla principal; si está
      oculta, minimizada o fuera de pantalla la fuerza al centro
      (`SetWindowPos` + `SetForegroundWindow`), y si no existe muestra
      el mensaje de error fatal. Todo queda en `startup.log`: el
      próximo «no se ve nada» trae su propio diagnóstico en vez de
      silencio. Quirk aceptado y documentado: minimizar a mano dentro
      de los 3 s de gracia restaura la ventana una vez.
    - **Prueba de instalación/desinstalación en CI:** el job `release`
      instala el MSI en el runner, ejecuta la app instalada (smoke
      headless), lo desinstala y verifica que no queda el ejecutable;
      repite el ciclo con el Setup de Inno (incluida la presencia de
      `unins000.exe`). Ambos instaladores quedan registrados en
      *Configuración → Aplicaciones*: ése es el desinstalador.

    El workspace sube a **0.3.3** y esta desviación se publica como release
    `v0.3.3`.

56. **El vigía va antes de crear la ventana, con relanzamiento
    auto-reparable:** v0.3.3 siguió sin ventana en el Windows 11 del
    tester. Revisando el orden de arranque de v0.3.3 se encontró el fallo
    de lógica: el vigía de visibilidad se lanzaba **después** de
    `ui.show()`, así que si el hilo principal se quedaba bloqueado dentro
    de la creación de la ventana nativa —el backend winit sondeando la
    pila gráfica es el sospechoso principal: proceso vivo, 0 % CPU, unos
    pocos MB, sin ventana ni mensaje—, el vigía nunca llegaba a existir
    y el fallo seguía mudo. Verificación cruzada: el CI de v0.3.3
    compiló el árbol completo, ejecutó el binario publicado (smoke
    headless e instalado) y probó instalar/desinstalar ambos
    instaladores, todo verde; el punto ciego restante era la creación
    de la ventana interactiva, que ningún runner sin escritorio puede
    ejercitar.

    Correcciones:

    - **El vigía nace antes que la ventana** (justo tras el mutex de
      instancia única) y comprueba a los ~3 s y de nuevo a los ~12 s:
      si la ventana existe la fuerza visible en el centro; si sigue
      sin existir, **relanza el proceso una única vez** con
      `SLINT_BACKEND=winit-software` (render por CPU, sin crear contexto
      GPU) pasando los mismos argumentos, sale del proceso colgado y
      deja que el reemplazo tome el mutex (el `acquire` reintenta
      durante ~2 s cuando ve la marca `RUSTMIXER_RELAUNCHED`, para no
      chocar con el padre agonizando). La marca y un backend ya fijado
      por entorno impiden bucles: si el relanzamiento no aplica, se
      muestra el mensaje fatal y queda el diagnóstico.
    - **Checkpoints alrededor de la creación de la ventana**
      (`creating main window` → `main window object created` →
      `showing main window` → `main window shown`): la cola de
      `startup.log` que incrusta el informe Beta enseña ahora en qué
      llamada exacta se bloquea un arranque roto.

    El workspace sube a **0.3.4** y esta desviación se publica como release
    `v0.3.4`.

---

## 4. Próximos pasos recomendados

1. ~~En un host Windows con Rust ≥ 1.95: `cargo check --workspace --all-features`,
   corregir cualquier aviso de Clippy que no se haya podido ver aquí, generar
   `Cargo.lock` y commitearlo.~~ **Hecho**: el CI de Windows ejecuta `cargo check`,
   `cargo test`, `cargo build --release`, `cargo fmt --check` y
   `cargo clippy --workspace --all-features -- -D warnings` (vinculante) en cada
   push, y el propio workflow genera y versiona `Cargo.lock` (desviaciones 49 y 50).
2. **Validación en Windows real (Product 1):** apertura del endpoint
   (`RenderClient::open_default`), hilo MTA y recepción de `SessionEvent` con
   sesiones reales; ajustar si `WAVEFORMATEX` debe ser `WAVEFORMATEXTENSIBLE`.
3. **Validación en Windows real (Product 2):** `CaptureWorker` con un proceso
   real (Spotify/Discord), `RenderClient::open_device_by_id` contra el
   dispositivo virtual `"RustMixer Stream"`, y la cola `StreamBlockQueue` desde
   el hilo #4. Verificar latencia Monitor Bus < 30 ms y CPU < 10 % (§9.3).
4. **Product 3 (feature-gated, no en default):**
   - **Editor de DSP (hecho):** `rm-ui/src/dsp_editor.rs` (modelo puro del
     borrador `DspConfig` con clamp por etapa y validación `DspChain`),
     `rm-ui/ui/components/dsp_panel.slint` + `dsp_slider.slint` (overlay en
     `main.slint`, botón `fx` en `channel_strip.slint`), y en `app.rs`: mapa
     `dsp_configs` por GUID, `open/close/dsp_toggle_stage/dsp_set_param/
     dsp_set_eq_band/dsp_reset/dsp_commit`, `DspSink` hacia
     `AudioEngine::set_channel_dsp_config`, `dsp_model`/`refresh_dsp_panel`,
     persistencia en el perfil (incluido `save_on_close`) y recarga al
     aparecer la sesión o al cambiar de perfil.
   - **Soundboard (hecho):** `rm-audio/src/soundboard.rs` (decodificador WAV
     interno, cola acotada de disparos, hasta 16 voces, `SoundboardPlayer`
     mezclando por bus antes del máster), `MonitorMixer::with_soundboard` +
     `AudioEngine::soundboard()`, comandos IPC `trigger_soundboard` /
     `stop_soundboard`, `rm-ui/src/soundboard.rs` (`SoundboardBridge` sobre
     `%LOCALAPPDATA%\RustMixer\soundboard\*.wav`), `soundboard_bar.slint` y
     `AppState`/`app.rs` (`wire_soundboard_callbacks`, `refresh_soundboard_window`).
     Builds sin la feature responden `Error` a ambos comandos IPC.
   - **Modo exclusivo (hecho):** `rm-audio/src/exclusive.rs` (handle
     compartido), suspensión en `MonitorMixer::render_block`, comando IPC
     `set_exclusive_mode`, botón `EX` por canal y banner con `Release`, con
     liberación automática si la sesión dueña desaparece.
   - **Chat de Twitch (hecho):** `rm-chat` (parser IRCv3, `ChatConfig`,
     `ChatClient`, `ChatTransport`/`MemoryTransport`/`TcpTransport`,
     `ChatRuntime` sobre Tokio en hilo dedicado), `rm-ui/src/chat.rs`
     (`ChatBridge`), `ChatBar` en `main.slint`, `SetChatChannel` en el API IPC
     y `app::{wire_chat_callbacks, refresh_chat_window, refresh_chat_disabled}`.
   - **Plugins VST3/CLAP (hecho):** `rm-audio/src/plugins.rs` (frontera
     `PluginHost`/`PluginInstance`, efectos nativos `native:gain-trim` y
     `native:passthrough`, buzón por canal `PluginMailbox`/`PluginSlot`,
     `PluginManager`), integración en `ChannelProcessor`/`MonitorMixer`/
     `AudioEngine`, comando IPC `set_channel_plugin`, `PluginBar` + badge `fx`
     y bypass en `channel_strip.slint`, y `app::{wire_plugin_callbacks}`.
     Queda como trabajo de host real implementar `PluginHost` sobre
     `clack-host`/VST3 (desviación 26).
5. **Validación en Windows real de lo añadido en las desviaciones 41–47, 49 y 50:**
   - Reinicio del cliente de render ante `DefaultDeviceChanged` y al elegir
     otro dispositivo del Monitor Bus (el reintento de 1 s no se puede observar
     en Linux porque el opener real es `#[cfg(windows)]`).
   - Cambio del dispositivo del Stream Bus con audio sonando: el hilo #4 se
     relanza sobre el endpoint nuevo y la corrección de deriva se decide otra
     vez (comprobar que no hay chasquido audible).
   - Dispositivo virtual `"RustMixer Stream"` real (§0.10): confirmar el id con
     el que Windows registra el endpoint, porque la comparación de la
     desviación 42 se apoya en ese nombre.
   - Aspecto del panel de Ajustes (620×500) en las tres resoluciones de modo de
     vista y con 0, 1, 6 y 12 canales ocultos: el stub de Slint del harness no
     evalúa `Math.*` ni dibuja, así que el layout solo se verificó leyendo el
     archivo (desviación 47).

---

## 5. Cierre del proyecto (hitos M1–M23)

Los hitos de Products 1–3, los ajustes posteriores y el cierre de huecos
respecto al documento canónico se completaron en la rama
`arena/37e8c166-rustmixer`, cada uno con harness offline verde, 100 % de
mutantes muertos y notas actualizadas:

| Hito | Commit | Contenido | Tests (hasta ese hito) | Mutantes |
| :--- | :--- | :--- | :---: | :---: |
| M1 | `4ba4505` | Editor de DSP por canal (`dsp_editor.rs`, `dsp_panel.slint`, `DspSink` → `set_channel_dsp_config`, persistencia en el perfil) | acumulado hasta el hito | acumulado hasta el hito |
| M2 | `bb7bfd8` | Soundboard (`rm-audio::soundboard`, `SoundboardBridge`, `soundboard_bar.slint`, IPC `trigger_soundboard`/`stop_soundboard`) | ↑ | ↑ |
| M3 | `82497cb` | Modo exclusivo (`rm-audio::exclusive`, suspensión en el mezclador, IPC `set_exclusive_mode`, botón `EX` + banner) | ↑ | ↑ |
| M4 | `3871fd9` | Chat de Twitch (`rm-chat`, `ChatBridge`, `chat_bar.slint`, IPC `set_chat_channel`, hilo Tokio #7 aislado) | 15 ejecuciones / 738 tests | 227/227 |
| M5 | `b8e2a0d` | Host de plugins (`rm-audio::plugins`, efectos nativos, buzón por canal, `PluginManager`, IPC `set_channel_plugin`, `plugin_bar.slint` + badge `fx`/bypass) | 18 ejecuciones / 994 tests | 287/287 |
| M6 | `aec28ae` | Cierre: README, notas, fila IPC actualizada y resumen de hitos (sin cambios de código) | 18 ejecuciones / 994 tests | 287/287 |
| M7 | `f3b569a` | Corrección de deriva Monitor↔Stream (`rm-audio::drift` sobre `rubato` 0.16.2 real, §0.5 hilo #4, §1), cableado en `StreamBusThread`/`AudioEngine::start`, `rubato` vendorizado en el harness en lugar del stub | 18 ejecuciones / 1018 tests | 298/298 |
| M8 | `6622e4e` | Auto-configuración de sesiones conocidas por GUID y emisión de `ObsLoopWarning` (§0.6, §0.10) | 18 ejecuciones / 1058 tests | 306/306 |
| M9 | `a0a054c` | Timer de hotkeys arrancado antes de `ui.run()` y acción de hotkey extraída a `app::apply_hotkey_action` (§10 Step 9) | 18 ejecuciones / 1068 tests | 309/309 |
| M10 | `3f67d19` | Arranque con Windows (§0.11: valor `Run` = `"…\rustmixer.exe" --minimized` en `rm-audio::autostart`) y opciones de línea de comandos (`--minimized`, `--enable-autostart`, `--disable-autostart`) en `rm-ui::cli` | 18 ejecuciones / 1136 tests | 316/316 |
| M11 | `3b7bd3c` | VU meters en dBFS (§0.6): `linear_to_dbfs`/`dbfs_to_fraction`/`dbfs_text`, modelo de canales y másters en dBFS, `vu_meter.slint` sobre dBFS con zona -1/-3 dBFS | 18 ejecuciones / 1146 tests | 322/322 |
| M12 | `6996c85` | i18n real (§0.6, §6.4, §11.4): `rm-ui::i18n` carga `ui/i18n/{en,es}.toml` embebidos, `AppState::ui_labels`/`publish_labels` traducen títulos de bus, placeholders, mute y badges | 18 ejecuciones / 1206 tests | 331/331 |
| M13 | `2c8747b` | Temas y modos de vista (§0.6): `rm-ui::theme` (paletas oscuro/claro/system/custom `palette.toml`, geometría y filas por modo, ciclo y toggle Mini), `publish_theme`/`publish_view_mode`, `main.slint` con propiedades de paleta y visibilidad | 18 ejecuciones / 1276 tests | 343/343 |
| M14 | `c3c5769` | Grabador WAV de diagnóstico (§3.1 `diagnostic_wav`/`diagnostic_path`, feature `diagnostics`): `rm-audio::diagnostics` con hilo escritor y chunks de 1 s, cableado en `MonitorMixer::render_block`/`AudioEngine::build_mixer`, `rm-ui::cli::engine_config` desde `RUSTMIXER_DIAGNOSTIC_WAV`/`_PATH` | 19 ejecuciones / 1425 tests | 352/352 |
| M15 | `dc191c6` | `SessionEvent::DefaultDeviceChanged` real (§3.1): `session::default_device_changed_event` + `IMMNotificationClient` (`DefaultDeviceSink`) registrado en `ComSessionManager`, UI actualiza etiqueta del Monitor y estado | 19 ejecuciones / 1438 tests | 358/358 |
| M16 | `c2e84f9` (PR #27) | Cierre de huecos respecto al documento canónico: §3.1 cliente de render con reintento y reinicio en caliente (41), Stream Bus intercambiable con deriva conmutada en vivo (42), §3.3 dispositivos del perfil, canales ocultos, borrar/exportar perfil y los comandos IPC asociados (43–44), compatibilidad con perfiles v0.2.0 (45), registro de recuperación en `logs/crash.log` con rotación a 10 (46), panel de Ajustes sin solapes y con topes (47) y §6.5 aplicado a `rm-ipc`/`rm-chat` (48) y lo que sólo el CI de Windows detectó (49) | 19 ejecuciones / 2024 tests | 430/430 |
| M17 | `aef90a7` (PR #42) | §6.8 hecho vinculante: la política de lints se ejecuta de verdad en el CI de Windows (50), se corrigen sus violaciones —entre ellas un bug real en la rampa de ataque del *ducking*— y `cargo clippy -- -D warnings` pasa limpio y deja de ser `continue-on-error` | 19 ejecuciones / 2025 tests | 430/430 |
| M18 | `5111619` | `cargo fmt --all --check` también vinculante (51): el runner de Windows aplica el formato canónico y lo versiona, el árbol queda rustfmt-limpio en 61 archivos y se reescriben los 22 patrones de mutantes que el formateo movió | 19 ejecuciones / 2025 tests | 430/430 |
| M19 | este commit | Sección **Beta Test** (52): informe Markdown de autodiagnóstico con mediciones reales (endpoint, loopback, handler de cambio de dispositivo, sesiones, rampa de ducking, latencia, CPU, perfiles, rotación de `crash.log`, watchdog) desde Ajustes o `--beta-report`; workspace 0.3.0 y release `v0.3.0` | 19 ejecuciones / 2124 tests | 430/430 |
| M20 | este commit | Arranque visible e instancia única en Windows (53): ventana mostrada antes de arrancar el audio, mutex de instancia única que activa la ventana existente, `startup.log` + `MessageBoxW` ante fallo fatal, `--minimized` honesto sin bandeja; botón **Update** con chequeo en segundo plano contra GitHub Releases e instalación por el MSI (`MajorUpgrade`); firma Authenticode en CI condicionada a los secrets del certificado; VERSIONINFO sincronizada; workspace 0.3.1 y release `v0.3.1` | 19 ejecuciones / 2164 tests | 430/430 |
| M21 | este commit | Ventana primero de verdad + Setup de Inno (54): la ventana se muestra antes de perfil/motor/hilos y `engine.start()` corre en su propio hilo, así ningún cuelgue de audio puede esconder la app; el informe Beta incrusta la cola de `startup.log` y el probe del endpoint lleva timeout; nuevo instalador `RustMixer-Setup-<versión>-x64.exe` (Inno) que cierra instancias vivas antes de instalar/desinstalar; CRT estático (sin prerrequisitos); smoke test `--beta-report` en CI; workspace 0.3.2 y release `v0.3.2` | 19 ejecuciones / 2174 tests | 430/430 |
| M22 | este commit | Vigía de visibilidad de la ventana y prueba real de instalación en CI (55): un hilo comprueba a los 3 s que la ventana existe y está en pantalla (la fuerza al centro si está oculta/minimizada/fuera; avisa si no existe); el CI instala, ejecuta y desinstala MSI y Setup en el runner verificando que no queda nada; workspace 0.3.3 y release `v0.3.3` | 19 ejecuciones / 2194 tests | 430/430 |
| M23 | este commit | El vigía va antes de crear la ventana, con relanzamiento auto-reparable (56): se lanza antes de `MainWindow::new()`, comprueba a los ~3 s y ~12 s, y si la creación se cuelga (backend/GPU) relanza una vez con `SLINT_BACKEND=winit-software` y sale del proceso colgado (reintento del mutex en el hijo); checkpoints alrededor de la creación para pinchar el bloqueo exacto en `startup.log`; workspace 0.3.4 y release `v0.3.4` | 19 ejecuciones / 2204 tests | 430/430 |

### Estado final de verificación

- `bash tools/linux-verify/run-tests.sh` → **19 ejecuciones, 2204 tests, todas
  verdes**: rm-dsp 64; rm-audio 161, 176 con `clap-plugins` y 161 con
  `diagnostics`; rm-config 55; rm-ipc 33; rm-chat 2 sin feature y 36 con
  `chat`; rm-watchdog 3; rm-ui 140 base, 153 con `ipc-api`, 144 con
  `soundboard`, 160 con `soundboard,ipc-api`, 140 con `exclusive-mode`, 154 con
  `exclusive-mode,ipc-api`, 155 con `chat`, 168 con `chat,ipc-api`, 143 con
  `clap-plugins` y 156 con `clap-plugins,ipc-api` (un test nuevo sobre los
  2194 de la desviación 55: la decisión de relanzamiento del vigía).
- `python3 tools/linux-verify/mutate.py` → **430/430 mutantes muertos**, sin patrones
  perdidos (`MISS`) ni supervivientes. Los 30 mutantes de la tanda m400–m430
  cubren lo añadido en esta ronda: política de reintento del cliente de
  render, conmutación de deriva en vivo, dispositivo del Stream Bus,
  `ChannelProfile::visible` por defecto, exportación TOML/JSON, rotación del
  `crash.log`, ocultar sin silenciar, topes del panel de Ajustes y validación
  de los comandos IPC nuevos. Dos mutantes se retiraron por ser equivalentes
  (quitar `#[serde(default)]` de un `Option<String>` no cambia el
  comportamiento; el motivo está comentado en `mutate.py`).
- **Símbolos de Slint verificados estáticamente:** un script extrae las 209
  llamadas `set_/get_/on_/invoke_` que hace Rust sobre la ventana y las contrasta
  con las 75 propiedades y 44 callbacks declarados en `main.slint` (todas
  resuelven y no queda ninguna declaración sin usar); otro compara campo a campo
  los literales de `ChannelModel`, `HiddenChannelModel`, `SettingsLabels`, etc.
  con `rm-ui/ui/models.slint`. Ninguna de las dos comprobaciones es una
  compilación real de Slint.
- **Windows real (GitHub Actions `windows-latest`, run 51708095452, commit
  `165912d`):** `cargo check --workspace --all-features`, `cargo test
  --workspace --all-features`, `cargo build --release --workspace
  --all-features`, `cargo fmt --all --check` y `cargo clippy --workspace
  --all-features --keep-going -- -D warnings` **todos en verde**, con
  `windows 0.62.2` y `slint 1.19.1` reales; artefacto `rustmixer-windows`
  (`rustmixer.exe` + `rm-watchdog.exe`) subido y `Cargo.lock` generado y
  versionado por el propio workflow. Los cinco comandos del checklist §6.8
  (`check`, `test`, `build --release`, `fmt --check` y `clippy -- -D warnings`)
  **fallan la build si no pasan**; `fmt --check` se añadió en la desviación 51. Tests en Windows: rm-audio 173, rm-chat 36,
  rm-config 55, rm-dsp 64, rm-ipc 33 y rm-ui 161. **Esta ejecución sí incluye las
  desviaciones 41–50.** La afirmación equivalente sobre el run 51188394241 era
  incorrecta en lo relativo a Clippy: aquel paso era `continue-on-error` y no
  comprobaba su código de salida, así que se marcaba en verde sin haber pasado;
  corregirlo es justamente la desviación 50.
- **Empaquetado §0.7 verificado en Windows real:** el workflow `packaging.yml`
  (run 51224208240, commit `44e1f9c`) construye `RustMixer-0.0.1-x64.msi`
  con WiX 5.0.2 y `RustMixer-portable-win-x64.zip` con binarios de relleno;
  las tres correcciones que hicieron falta (variables `-d Name=Value`, comentario
  XML sin `--`, un componente por `.exe` para `Guid="*"`) están aplicadas. El
  job `release` de `windows.yml` produce ambos artefactos con los binarios
  reales y los adjunta a la release junto con el `.wxs`.
- `default` del workspace sigue **100 % offline**: `tokio`/`rm-chat`/`chat`,
  `ipc-api`, `soundboard`, `exclusive-mode` y `clap-plugins` son
  feature-gated y ninguno entra en `default`.
- Pendiente fuera de este entorno (documentado en §4 y en las desviaciones):
  QA de ejecución en un host Windows real (validación de WASAPI/pipe/Slint
  reales y las métricas de §9.3), lo específico de las desviaciones 41–47
  listado en §4.5, el host `clack-host`/VST3 real sobre la frontera de traits
  (desviación 26), el dispositivo virtual `RustMixer Stream` (§0.10, driver
  aparte) y la firma EV del ejecutable y del `.msi` (certificado externo).

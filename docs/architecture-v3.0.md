# RustMixer — Architecture v3.0 (referencia)

> **Nota:** este documento es un resumen de referencia de la arquitectura. La
> fuente de verdad es [`../pre-code-package-v2.0.md`](../pre-code-package-v2.0.md)
> (v2 canónica, 2026-12-17). Las decisiones de detalle y las resoluciones de
> §11 están en [`../implementation-notes.md`](../implementation-notes.md).

## Resumen

RustMixer es un mezclador de audio nativo de Windows escrito en Rust (MSRV
1.95, target `x86_64-pc-windows-msvc`, Windows 10 build 20348+ / Windows 11).
Controla el volumen de sesiones de audio por proceso a través de la API COM de
WASAPI y, en el Producto 2, captura el audio de cada proceso mediante
`ActivateAudioInterfaceAsync` (process loopback) para enviarlo a un único
dispositivo virtual `"RustMixer Stream"` que OBS captura como una fuente.

## Capas

```text
rm-ui (Slint, renderer-software, STA)
  ├─ app.rs / config_bridge.rs ──► rm-config ──► rm-audio ──► rm-dsp
  ├─ audio_bridge.rs ───────────► rm-audio
  └─ rm-ipc (feature ipc-api)
rm-audio: COM/MTA thread, Audio Engine (MMCSS "Audio"), Stream Bus, Capture
rm-dsp:  ganancia con rampa (P1); limitador, gate, compresor, EQ, de-esser, ducking (P2)
rm-config: perfiles TOML, backups, rutas %LOCALAPPDATA%\RustMixer
rm-ipc: named pipe \\.\pipe\RustMixerControl (JSON)
rm-watchdog: restaura volúmenes a 1.0 si rustmixer.exe cae (< 2 s)
rm-chat: Twitch, solo con feature `chat` (nunca en default, 100 % offline)
```

## Modelo de hilos (§0.5)

1. **UI Thread** (STA): event loop de Slint; nunca llama COM de audio.
2. **COM/MTA Thread**: `IMMDeviceEnumerator`, `IAudioSessionManager2`,
   `RegisterSessionNotification` (+ `GetCount()` inmediato).
3. **Audio Engine Thread** (MMCSS `"Audio"`): Monitor Bus render loop + DSP.
4. **Stream Bus Thread** (MMCSS `"Audio"`): solo con `process-loopback`.
5. **Capture Thread(s)**: uno por proceso; completion handler con
   `IAgileObject`; escritura SPSC en `HeapRb`.
6. **IPC Thread**: pipe `\\.\pipe\RustMixerControl`; degradable.
7. **Tokio Runtime**: solo feature `chat`, aislado del motor de audio.

## Formato interno

48 000 Hz, estéreo entrelazado, `f32`, bloques de 480 frames (10 ms).

## Estado de implementación

Ver la tabla de §3 en [`../implementation-notes.md`](../implementation-notes.md).

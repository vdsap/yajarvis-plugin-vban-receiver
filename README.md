# vban-receiver (YaJarvis Plugin)

Rust `api: 2` (`min_core: 0.11.3`) plugin that receives VBAN Audio UDP packets and plays them on a Yandex Station via `music.pcm` (PCM16 LE, stereo, 48 kHz).

## Structure

- `plugin.json` — manifest, web settings card (`settings`), dashboard widget (`widgets`).
- `icon.svg` — monochrome outline icon (`viewBox="0 0 24 24"`).
- `src/rpc.rs` — bidirectional JSON-over-stdio RPC (`u32 LE` length prefix, protocol `2`, up to 24 concurrent calls).
- `src/vban.rs` — VBAN 28-byte header parser, PCM decoding (`BYTE8`, `INT16`, `INT24`, `INT32`, `FLOAT32`), native-rate passthrough (no double 96→48→96 kHz resample), seamless 2× 48→96 kHz upsampler, mono-to-stereo, gain scaling.
- `src/alsa_out.rs` — in-process `libasound.so.2` (`dlopen`, zero subprocess/pipe, `start_threshold=1`, guaranteed `snd_pcm_close`) with `/usr/bin/aplay` fallback (`F_SETPIPE_SZ(4096)`, `-R 1`, graceful `SIGINT`).
- `src/config.rs` — typed config mapped from web panel `settings`.
- `src/receiver.rs` — decoupled UDP ingress (`SO_RCVBUF=32 KB`, `4128 B` recv buffer, stale packet drain) + dedicated ALSA output thread, `DirectLocal` zero-RPC path (`mixer` 4ch 96 kHz bypasses `softvol` in `vban` mode) + automatic `CoreRouted` fallback (`music.pcm`) when EQ/multiroom/BT is active.
- `src/main.rs` — plugin handlers (`configure`, `command`, `panel.widget.render`, `panel.widget.action`, `music`, `stop`).
- `scripts/package.ps1` — builds target binary, writes arch-matched `plugin.json`, creates `dist/jarvis-plugin-<arch>.zip`, updates `dist/SHA256SUMS`.

## Web Settings Card (`plugin.json` -> `settings`)

| Key | Type | Default | Section |
| --- | --- | --- | --- |
| `enabled` | `bool` | `true` | Приёмник |
| `listen_port` | `text` (`1024..65535`) | `"6980"` | Приёмник |
| `stream_name` | `text` (max 16 chars) | `"Stream1"` | Приёмник |
| `allowed_ip` | `text` | `""` | Приёмник |
| `volume_mode` | `select` (`station` / `vban`) | `"station"` | Аудио |
| `gain` | `range` (`0..150%`, step `5`) | `100` | Аудио |
| `jitter_ms` | `range` (`10..200 ms`, step `5`) | `40` | Аудио |
| `alsa_buffer_ms` | `range` (`20..300 ms`, step `10`) | `60` | Аудио |
| `idle_timeout_s` | `number` (`1..30 s`) | `3` | Аудио |
| `output_rate` | `select` (`48000` / `96000`) | `"96000"` | Совместимость |
| `auto_resample` | `bool` | `true` | Совместимость |
| `mono_to_stereo` | `bool` | `true` | Совместимость |

## Voice Commands

- `включи vban` / `выключи vban` / `статус vban`

## Build & Test

```powershell
cargo test
.\scripts\package.ps1 -Arch arm64
```

For `armv7`, install `armv7-unknown-linux-musleabihf` + matching cross-linker, then run:

```powershell
.\scripts\package.ps1 -Arch armv7
```

## Failure Points

- `UDP bind error`: another process uses port `6980` -> change `listen_port` in the web settings card.
- `No audio`: verify sender targets station IP, matching `stream_name`, subprotocol Audio (`0x00`), codec PCM (`0x00`).
- `music.pcm` rejected: ensure station runs YaJarvis `>= 0.11.3`.

## Low-Latency & Desync Fix (Ping / Delay)

If audio lags behind the PC or desyncs after brief pauses/spikes, check the full delay chain (network is rarely the main culprit):

| Layer | Cause | Typical delay |
| --- | --- | --- |
| `aplay` in `src/receiver.rs` | No `--buffer-time` / `--period-time` (ALSA defaults to ~500 ms buffer) | `250–500 ms` |
| Station ALSA `dmix` (`/etc/asound.conf`) | `rate 96000`, `buffer_size 15360`, `period_size 1920` + `speexrate_medium` (`48k -> 96k`) | `~160 ms` (+ resampler) |
| Plugin prebuffer (`jitter_ms`) | Default `40 ms` + `PREFERRED_CHUNK_BYTES` (`20 ms`) | `40–60 ms` |
| Wi-Fi (`2.4 GHz`) | Channel contention jitter (e.g. `1–9 ms` spikes) | `1–10 ms` |
| Sender (Voicemeeter VBAN) | `Net Quality` / sample rate mismatch / large audio engine buffer | `10–200+ ms` |

### 1. Diagnostics (read-only)

From PC:

```powershell
ping -n 20 <station-ip>
```

On the station (`ssh -p 2222 root@<station-ip>`):

```sh
iw dev wlan0 link
iw dev wlan0 get power_save
grep -i 1B44 /proc/net/udp
head -n 40 /proc/asound/card0/pcm0p/sub0/hw_params /proc/asound/card0/pcm0p/sub0/status
tail -n 30 /tmp/jarvisd/jarvisd.log
```

Look for:
- `underrun!!!` in `/tmp/jarvisd/jarvisd.log` (ALSA starves and can drift out of sync).
- `buffer_size` / `period_size` in `hw_params` (delay in ms = `buffer_size / rate * 1000`).
- `rx_queue` (4th colon-delimited hex column in `/proc/net/udp`) staying `> 0`.
- `Power save: on` or `2.4 GHz` link with high jitter.

### 2. Plugin & `aplay` Fix (biggest win)

1. In the web settings card, lower **`jitter_ms`** to `15–25 ms` (raise only if packets drop/crackle).
2. In `src/receiver.rs` (`AlsaPlayer::ensure_started`), pass explicit low-latency flags to `aplay` instead of using the ~500 ms default:
   ```rust
   cmd.arg("-q")
       .arg("-f").arg("S16_LE")
       .arg("-r").arg(TARGET_SAMPLE_RATE.to_string())
       .arg("-c").arg("2")
       .arg("-t").arg("raw")
       .arg("--buffer-time=60000")   // 60 ms max ALSA buffer (try 40000–80000)
       .arg("--period-time=15000");  // 15 ms period
   ```
   Also lower `PREFERRED_CHUNK_BYTES` from `3_840` (20 ms) to `1_920` (10 ms) if CPU allows, and consider resetting/draining `pcm_buf` if it grows beyond `2–3 * prebuffer_bytes` to prevent sticky desync after stalls.
3. Optional: if no multiroom/EQ/BT routing is needed, bypass the per-chunk `music.pcm` Base64 RPC overhead in `src/receiver.rs` when `volume_mode == "station"` (note: `volume_mode == "vban"` still needs `music.pcm` for `music.volume` lease).

### 3. Station OS / ALSA & Wi-Fi Fix

- **Disable Wi-Fi power save** (if `on`): `iw dev wlan0 set power_save off`.
- **Use 5 GHz SSID** if the router and station support it (reduces jitter from ~`3–9 ms` on 2.4 GHz down to `1–2 ms`).
- **ALSA `dmix` buffer** (`/etc/asound.conf`, back up first; affects all station audio including maind/voice):
  - Default on Yandex Station Midi is `rate 96000`, `buffer_size 15360` (160 ms), `period_size 1920` (20 ms).
  - Lowering `buffer_size` to `7680` (80 ms) or `3840` (40 ms) with `period_size 960` (10 ms) cuts hardware latency proportionally. Test carefully for crackles/underruns.
  - Note: `rate_converter "speexrate_medium"` converts `48 kHz -> 96 kHz`. Matching output to `96 kHz` (if supported by sender and plugin) removes resampling delay/CPU.

### 4. Sender (PC / Voicemeeter) Fix

- Set VBAN **Net Quality** to **`Fast`** (or **`Optimal`** if dropouts appear).
- Match sample rate to **`48000 Hz`**, **`16-bit PCM`**, **`2 ch`** (avoids plugin resampling).
- Keep the Voicemeeter bus/device buffer small (`256–512` samples at 48 kHz = `5–11 ms`).
- Remember: in a multi-speaker setup (PC fronts + Station rear), add matching **delay/sync offset** on the faster output (Voicemeeter `System Settings -> Buffering / Delay`) so all speakers arrive in phase.

## Станции на Android

Для Яндекс Станции 1 на Android нужен отдельный пакет `jarvis-plugin-android-arm64.zip`: программа для Linux-станций на Android не подходит. Пакет собирается из готового `jarvis-plugin-arm64.zip`, нужен Android NDK r25 или новее:

```sh
sh scripts/android.sh путь/к/jarvis-plugin-arm64.zip
```

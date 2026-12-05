# LightReplay

**An instant-replay recorder for Windows that sits at about 11-22 MB of RAM.**

[日本語](README.ja.md)

LightReplay is my attempt at rebuilding the NVIDIA overlay's Instant Replay (the overlay with its gallery, the replay buffer, the little FPS readout) as something much smaller. It sits in the tray, keeps the last 30 seconds (or up to 5 minutes) of your screen, and saves them when you press a hotkey.

The reason it exists is memory. The NVIDIA App and its helper processes together take hundreds of megabytes on my PC. LightReplay is a single ~720 KB exe:

| State (1080p60, NVENC, system audio) | Memory |
|---|---|
| Replay on, overlay closed | **~11-22 MB** working set (it bounces in that range because unused pages are trimmed every 20 s) |
| While you use the overlay / player | up to ~50 MB, back to that range within about 30 s of closing it |
| Replay off | the capture pipeline is fully stopped, so close to nothing |

These are numbers from Task Manager on my machine (RTX 5060 Ti, Windows 11), not a benchmark suite. Yours will differ a bit, but the order of magnitude should hold.

> LightReplay is an independent project. It is not made by, or affiliated with, NVIDIA. "NVIDIA" is a trademark of NVIDIA Corporation; the name is used here only to describe what the UI is modeled after.

<p>
  <img src="docs/overlay-home.png" width="300" alt="Overlay home">
  <img src="docs/overlay-behavior.png" width="300" alt="Behavior settings">
  <img src="docs/overlay-shortcuts.png" width="300" alt="Shortcut settings">
</p>

## What you get

- **Instant Replay**: save the last N seconds (5 s - 5 min) with one hotkey. The video is copied out of the buffer without re-encoding, so saving takes about 0.1-0.2 s.
- **Recording** and **screenshots** (PNG, optionally copied to the clipboard).
- **An overlay in the style of the NVIDIA App**: left sidebar, gallery with thumbnails, a player card for videos and photos, settings pages. Click outside it to close it. It never shows up in your recordings.
- **Stats readout** (Alt+R): FPS, GPU, CPU and RAM as plain text in the top-right corner, no background.
- **Desktop capture off = record only the foreground window**, with audio from that app only (per-process loopback).
- Microphone on its own audio track, with volume and boost.
- 9 UI languages: Japanese, English, Chinese (Simplified), Korean, Spanish, French, German, Portuguese, Russian. It follows the Windows language by default.
- Crash-safe files (fragmented MP4), and an optional disk-space limit that deletes the oldest files first.

## Install

1. Download `lightreplay.exe` from the [Releases](https://github.com/emna7-san/LightReplay/releases) page (or build it yourself, see below).
2. Run it. It starts in the tray. There is no installer, and nothing is written outside `%APPDATA%\LightReplay` and your Videos folder.
3. Press **Alt+X** to open the overlay.

Requirements: Windows 10 (2004) or newer and a GPU with a hardware H.264 encoder (NVENC, AMF or Quick Sync).

## Default hotkeys

All of them can be changed in the overlay under Settings > Shortcuts (there is a reset button).

| Action | Key |
|---|---|
| Open / close overlay | Alt+X |
| Save replay | Alt+F10 |
| Start / stop recording | Alt+F9 |
| Instant Replay on / off | Alt+F11 |
| Screenshot | Alt+F8 |
| Stats readout on / off | Alt+R |

## About the FPS readout

It shows how often the foreground app puts a new frame on screen.

- Without admin rights it counts new frames on the monitor the foreground window is on (Desktop Duplication). For a game running full screen or borderless this matches the game's own counter closely: in a quick check Valorant's built-in counter and LightReplay both sat around 340 fps.
- With admin rights, or if your account is in the "Performance Log Users" group, it switches to counting `Present` calls of the foreground process through ETW, the same idea PresentMon uses. Nothing is injected into the game, so anti-cheat has nothing to complain about.

GPU usage comes from NVML and is only available on NVIDIA GPUs; on others it shows N/A.

## How it stays small

| Stage | How |
|---|---|
| Capture | Desktop Duplication; frames stay as GPU textures |
| Color conversion / crop / scale | D3D11 video processor (fixed-function hardware) |
| Encoding | Media Foundation hardware encoder (NVENC / AMF / QSV), zero copy |
| Buffer | compressed packets in a ring file backed by the OS cache (or in RAM, your choice) |
| Audio | PCM kept only for the replay window; AAC encoding happens when you save |
| Saving | video is remuxed, not re-encoded |
| Idle | `RegisterHotKey` plus kernel event waits, no polling. Unused pages are handed back to Windows every 20 s while no UI is open |

## Build

```
cargo build --release
```

Needs a recent stable Rust toolchain on Windows. The binary ends up in `target/release/lightreplay.exe`. UI strings are written in Japanese in the source and translated through `src/lang_table.rs`; see [CONTRIBUTING.md](CONTRIBUTING.md) if you want to add a language.

## Limits

- Some old exclusive-fullscreen games may not be capturable through Desktop Duplication. Borderless / fullscreen-optimized mode works.
- No HDR, and the mouse cursor is not captured.
- Window-only mode follows the foreground window only on the monitor that is being recorded.
- Windows only.

## Files and settings

- Settings: `%APPDATA%\LightReplay\config.ini` (everything is also editable from the overlay). The log is `log.txt` next to it.
- Videos are saved to `Videos\LightReplay\`, screenshots to `Videos\LightReplay\Screenshots\`. Both can be changed in the overlay.

## License

MIT, see [LICENSE](LICENSE).

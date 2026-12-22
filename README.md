<!-- @author kongweiguang -->

<div align="center">
  <img src="resources/icons/nndesk-256.png" width="76" height="76" alt="nnDesk logo" />
  <h1>nnDesk</h1>
  <p><strong>Native Ultra-Low-Latency P2P Remote Desktop built with Rust, GPUI &amp; Iroh 1.5</strong></p>
  <p>Zero-copy hardware encoding · 4:4:4 crisp text &amp; 10-bit HDR · Zero-config LAN/WAN P2P direct connect with optional self-hosted server</p>
  <p><strong>English</strong> · <a href="README.zh-CN.md">简体中文</a></p>
  <p>
    <a href="#screenshots">Screenshots</a> ·
    <a href="#key-highlights">Key Highlights</a> ·
    <a href="#how-connectivity-works">Connectivity</a> ·
    <a href="#ecosystem">Ecosystem</a> ·
    <a href="#quick-start">Quick Start</a> ·
    <a href="#architecture">Architecture</a> ·
    <a href="#platform-support">Platforms</a>
  </p>
</div>

![nnDesk remote desktop session window: multi-display & virtual display topbar, right-side Security Shield, Apple HIG 5-tab Control Center panel, and bottom-right performance HUD](docs/assets/readme/session-control-center.png)

**nnDesk** is an open-source, native remote desktop application built with **Rust**, **GPUI**, and **GPUI Kit**. Powered by **Iroh 1.5 QUIC** with end-to-end TLS 1.3 encryption, it pairs native **DXGI VRAM capture + Native NVENC 4:4:4 / 10-bit HDR hardware encoding + D3D11VA hardware decoding** to deliver near-local responsiveness and razor-sharp text rendering.

It works out of the box with zero registration or central servers over LAN and WAN. When you need multi-device syncing and a private encrypted relay, pair it with the single-binary self-hosted [**nnDesk Server**](https://github.com/kongweiguang/nndesk-server), control your desktops from phones or tablets using [**nnDesk Mobile**](https://github.com/kongweiguang/nndesk-mobile), or connect directly from any modern browser with zero installation via [**nnDesk Web**](https://github.com/kongweiguang/nndesk-web).

<sub>Captured from native Windows 11 GPUI windows (demo &amp; local loopback data).</sub>

## Screenshots

![nnDesk light console: minimal topbar with Account & Settings, clean sidebar without redundant entries, Apple HIG device command card, 2x2 quick tools grid, and horizontal quick-launch apps](docs/assets/readme/console-light.png)

<details>
<summary>View more screenshots (Dark Console / Quick Connect / Drivers Settings)</summary>

<br />

![nnDesk dark console](docs/assets/readme/console-dark.png)

![nnDesk Quick Connect: automatic ticket splitting, local assist credentials with 30-min PIN rotation, and real-time LAN mDNS discovery](docs/assets/readme/quick-assist.png)

![nnDesk Settings — Drivers tab: virtual display driver (MttVDD / SudoVDA / Parsec VDD) and virtual microphone driver management](docs/assets/readme/settings-drivers.png)

</details>

## Key Highlights

- **Zero-Copy Hardware Encoding, 4:4:4 True Color &amp; 4K**: On Windows, DXGI VRAM capture (with transparent GDI fallback and `1–2 fps` idle keepalive) feeds HLSL color shaders, Native NVENC (2-pass + spatial AQ) for **H.264 / HEVC 4:4:4** and **10-bit HDR** up to 4K, and **zero-dependency D3D11VA HEVC (`4:2:0 / 4:4:4`) hardware decoding**. On macOS, ScreenCaptureKit delivers `IOSurface` zero-copy capture with Metal area downscaling and low-latency VideoToolbox HEVC. Automatic fallback chain: `Native NVENC / VideoToolbox → Media Foundation → OpenH264`.
- **4-Plane QUIC Isolation &amp; BBRv3**: A single encrypted QUIC connection isolates control (`P0`), pointer &amp; audio (`P1`), GoP-ordered video (`P2`, congestion-reset with bidirectional IDR self-healing), and bulk file / port-forward streams (`P3`, windowed chunking). Saturated file transfers never stall input or video. Includes BBRv3 congestion control, Wi-Fi/AWDL jitter-resistant ABR, STUN probing, WebRTC P2P bridge for browser controllers, and relay framerate protection.
- **Ultra-Low-Latency Audio &amp; Bidirectional Voice Intercom**: Pure Rust Opus (`48 kHz`), adaptive declick jitter buffer, WASAPI process loopback, **AEC3** acoustic echo cancellation, surround downmix, hot audio device switching, and bidirectional microphone passthrough.
- **Multi-Display Windows, Headless Virtual Displays &amp; Watchdog Self-Healing**: Open multiple remote monitors in independent windows within a single session, auto-attach headless virtual displays when no physical monitor is plugged in, or create exclusive/extended virtual displays via `IddCx` with CCD three-tier topology restore, DPI linkage, true physical monitor power-off privacy, and crash/force-kill watchdog self-healing. A dedicated **Settings → Drivers** tab manages virtual display (`MttVDD`, `SudoVDA`, `Parsec VDD`) and virtual audio drivers.
  - Troubleshooting: when Windows hands a reused display number to a different monitor after a hot-plug or virtual-display detach, remote pointer input for that screen stays paused by design to avoid clicking the wrong device — reconnect the session once to rebuild the pointer's device bindings.
- **Complete Remote Toolbox &amp; Bidirectional Virtual File Clipboard**: Built-in **GPUI remote terminal** (ConPTY / POSIX PTY with Session 0 persistence), dual-pane streaming file transfer with `BLAKE3` resume, **bidirectional OS-level virtual file clipboard copy-paste (`Ctrl+C / Ctrl+V` &amp; `⌘C / ⌘V`)** with non-blocking async streaming, **drag-and-drop files and nested folders directly onto the remote desktop canvas**, TCP port forwarding, privacy curtain, remote input lock, one-click host mute, `ViewOnly` mode, inbound controlled-session floating capsule, and headless `nndesk-host` Windows Service (UAC &amp; lock-screen passthrough).
- **Local-First Security &amp; Signed Self-Updates**: SQLite WAL device book, atomic TOML settings, `Argon2id + XChaCha20-Poly1305` encrypted credential vault, **Ed25519-signed in-app self-updates** (Settings → About), and same-account passwordless trust (`controller_endpoint_ids`) across `nnDesk Mobile` and `nnDesk Web`.

## How Connectivity Works

<p align="center">
  <img src="docs/assets/readme/iroh-discovery.svg" width="100%" alt="nnDesk Iroh P2P discovery and routing paths across LAN, public WAN, and self-hosted server" />
</p>

Every nnDesk node is identified by a persistent Ed25519 public key (`EndpointId`) and automatically selects the optimal route:

| Scenario | Relay Policy | Discovery | Transport Path |
| --- | --- | --- | --- |
| **Same LAN** | `DefaultN0` or `Disabled` | mDNS auto-discovery / `nnd1:` ticket | `DirectLan` pure LAN direct connect (~1–4 ms RTT, zero WAN traffic) |
| **Across WAN (Out of the Box)** | `DefaultN0` (default) | n0 DNS / STUN / `nnd1:` ticket | Concurrent UDP hole-punching to `DirectWan`; encrypted relay fallback if blocked |
| **Across WAN (Self-Hosted)** | `Custom` (`nnDesk Server`) | Self-hosted device book / `nnd1:` ticket | Pinned QAD cert + direct hole-punching first; private encrypted relay fallback, zero public external dependencies |
| **Air-Gapped / Offline LAN** | `Disabled` | mDNS / direct IP ticket | Direct connections only; zero outbound internet requests |

> [!TIP]
> When both peers are behind standard NAT across the internet, keep the default `DefaultN0` or point nnDesk to a self-hosted [**nnDesk Server**](https://github.com/kongweiguang/nndesk-server) / `iroh-relay` to coordinate hole-punching. Relays only forward ciphertext and can never decrypt video, audio, input, or files.

## Ecosystem

| Repository | Description |
| --- | --- |
| [**kongweiguang/nndesk**](https://github.com/kongweiguang/nndesk) | Desktop client (controller + host) and headless service `nndesk-host` (Windows / macOS / Linux) |
| [**kongweiguang/nndesk-web**](https://github.com/kongweiguang/nndesk-web) | Official zero-install browser controller (pure Rust/WASM + WebRTC P2P + WebCodecs hardware decode) |
| [**kongweiguang/nndesk-mobile**](https://github.com/kongweiguang/nndesk-mobile) | Official native mobile controller client for Android (Jetpack Compose) &amp; iOS / iPadOS (SwiftUI) |
| [**kongweiguang/nndesk-server**](https://github.com/kongweiguang/nndesk-server) | Single-binary self-hosted server with SQLite account/device sync, embedded Iroh 1.5 relay, UDP QAD &amp; `/web` hosting |

To connect your self-hosted server, enter its URL in **Settings → Network / Account &amp; Server** — nnDesk automatically discovers the private relay URL, UDP QAD port, and pinned TLS certificate.

## Quick Start

### Option 1: Download Prebuilt Installers

Download native installers for **Windows**, **macOS**, and **Linux** from [**GitHub Releases**](https://github.com/kongweiguang/nndesk/releases). macOS builds are currently ad-hoc signed (not Apple Developer ID notarized). Installed builds support Ed25519-verified in-app self-updates under **Settings → About**.

> **Windows system requirement**: 64-bit Windows 10/11 or Windows Server 2016 and later. Windows 7/8/8.1, Windows Server 2008 R2, and Windows Server 2012 R2 are not supported.

### Option 2: Build from Source

#### Prerequisites

- Install the Rust toolchain pinned in [rust-toolchain.toml](rust-toolchain.toml) (Edition `2024` / MSRV `1.98`):
  - **Windows**: Visual Studio MSVC Build Tools
  - **macOS**: Xcode Command Line Tools
  - **Linux (Ubuntu/Debian)**: X11 / Wayland / Vulkan / ALSA development packages (see [.github/workflows/ci.yml](.github/workflows/ci.yml))

#### Run Desktop Client

```bash
git clone https://github.com/kongweiguang/nndesk.git
cd nndesk

# Launch desktop app (controller + host)
cargo run --release -p nndesk-desktop
```

#### Run Headless Host Service (`nndesk-host`)

```bash
# Foreground console mode (Windows / macOS / Linux)
cargo run --release -p nndesk-host -- --run-console

# Install / uninstall Windows System Service (Administrator, enables UAC & lock-screen passthrough)
nndesk-host.exe --install-service
nndesk-host.exe --uninstall-service
```

> **Data Isolation**: Release builds store data in `~/.nndesk` and debug builds in `~/.nndesk-dev` (overridable via `NNDESK_CONFIG_ROOT`). Run the full workspace CI gate with `cargo --locked run -p xtask -- ci`.

## Architecture

<p align="center">
  <img src="docs/assets/readme/architecture.svg" width="100%" alt="nnDesk low-latency media pipeline, Iroh 4-plane QUIC multiplexing, and 9-crate DDD architecture" />
</p>

<details>
<summary>View 9-Crate Responsibilities &amp; Windows 11 Hardware Benchmarks</summary>

<br />

| Crate | Responsibility |
| --- | --- |
| `nndesk-domain` | Devices, session state machines, quality presets, and access policies (zero I/O or OS deps) |
| `nndesk-protocol` | `nndesk/1` wire protocol (v3), 24B video frame header, multi-slot displays, VTE terminal grid, and HID keycode contracts |
| `nndesk-application` | Outbound port traits and orchestration for controller, host, account sync, file transfer, terminal, and port forwarding |
| `nndesk-transport` | Iroh 1.5 endpoints, mDNS, STUN / QAD cert pinning, 4-plane QUIC multiplexing, BBRv3, and ABR |
| `nndesk-media` | Cross-platform capture, hardware codecs, Opus + AEC3 audio with hot switching, and input injection |
| `nndesk-infrastructure` | SQLite WAL, atomic TOML, encrypted vault, clipboard, power/service management, PTY pool, and virtual display drivers |
| `nndesk-ui` | Native GPUI + `gpui-kit` multi-window UI, theme tokens, Control Center, terminal view, and 6-tab Settings |
| `nndesk-desktop` / `nndesk-host` | Independent composition roots for the desktop app (with tray) and headless host daemon |

**Windows 11 Local Reference Benchmarks** (RTX 5080, 1080p 300-frame `--release` loopback; actual results vary by hardware and network):

- **VRAM Color Conversion**: HLSL `BGRA → AYUV (4:4:4)` `P50 = 14 µs`; `D3D11VP BGRA → NV12` `P50 = 56 µs`
- **Native NVENC Zero-Copy Encoding**: H.264 4:4:4 `P50 = 2.02 ms`; HEVC 4:4:4 `P50 = 2.21 ms`; HEVC 10-bit HDR `P50 = 2.32 ms`
- **Encode–Decode Loop**: H.264 `P50 ≈ 4.1 ms`; HEVC `P50 ≈ 5.0 ms`; under full-speed 32 MiB file transfer, Plane 0 control RTT `P50 = 5.08 ms` with zero dropped frames at 60 fps

</details>

## Platform Support

| Platform | Status | Native Backends |
| --- | --- | --- |
| **Windows 11 (x64)** | Verified on hardware | DXGI, Native NVENC / MF / D3D11VA, WASAPI + AEC3, `SendInput`, `IddCx` Virtual Displays, Windows Service |
| **macOS (Apple Silicon &amp; Intel x64)** | Native backends &amp; release builds enabled; **macOS 13.0+** (system audio capture requires **14.2+**) | ScreenCaptureKit, VideoToolbox, CoreAudio Process Tap, `CGEvent` (ad-hoc signed; Intel hardware regression ongoing) |
| **Linux (x64, X11 / Wayland)** | Native backends &amp; CI enabled; **software video codec only** | Wayland PipeWire Portal / X11 XShm, OpenH264 software video encode/decode (VA-API / NVENC hardware acceleration not yet implemented), `.monitor` audio, Portal / XTest / `uinput` (hardware regression ongoing) |
| **Android (9+, API 28+)** | Controller-only ([nnDesk Mobile](https://github.com/kongweiguang/nndesk-mobile)) | Jetpack Compose, NDK `AMediaCodec`, Opus, shared `nndesk-mobile-core` Rust runtime |
| **iOS / iPadOS (17+)** | Controller-only ([nnDesk Mobile](https://github.com/kongweiguang/nndesk-mobile)) | SwiftUI, `AVSampleBufferVideoRenderer`, Opus, XCFramework + `xtool` |
| **Web (Modern Browsers)** | Controller-only ([nnDesk Web](https://github.com/kongweiguang/nndesk-web)) | Pure Rust/WASM Iroh QUIC, WebRTC P2P upgrade, WebCodecs H.264/HEVC, `64 KiB` streaming files |

## License

nnDesk is licensed under **GPL-3.0-or-later**. See [LICENSE](LICENSE), [design.md](design.md), [nnDesk Web](https://github.com/kongweiguang/nndesk-web), [nnDesk Mobile](https://github.com/kongweiguang/nndesk-mobile), and [nnDesk Server](https://github.com/kongweiguang/nndesk-server).

<!-- @author kongweiguang -->

<div align="center">
  <img src="resources/icons/nndesk-256.png" width="76" height="76" alt="nnDesk 图标" />
  <h1>nnDesk</h1>
  <p><strong>Rust + GPUI + Iroh 1.5 原生超低延迟 P2P 远程桌面</strong></p>
  <p>零拷贝硬编硬解 · 4:4:4 锐利文字与 10-bit HDR · 无需中心服务器即可跨网与局域网直连，亦支持一键对接自建服务端</p>
  <p><a href="README.md">English</a> · <strong>简体中文</strong></p>
  <p>
    <a href="#界面一览">界面一览</a> ·
    <a href="#核心亮点">核心亮点</a> ·
    <a href="#跨网与局域网连接原理">连接原理</a> ·
    <a href="#nndesk-产品生态">产品生态</a> ·
    <a href="#快速开始">快速开始</a> ·
    <a href="#系统架构">系统架构</a> ·
    <a href="#平台支持">平台支持</a>
  </p>
</div>

![nnDesk 远程桌面会话实窗：多屏与虚拟屏超薄顶栏、右侧安全防护盾牌、Apple HIG 五分段控制中心面板与右下角双列性能遥测浮窗](docs/assets/readme/session-control-center.png)

**nnDesk** 是一款用 **Rust**、**GPUI** 和 **GPUI Kit** 构建的开源原生远程桌面软件。基于 **Iroh 1.5 QUIC** 提供全程 TLS 1.3 端到端加密通道，配合 Windows 原生 **DXGI 显存采集 + Native NVENC 4:4:4 / 10-bit HDR 硬编 + D3D11VA 硬解**，兼顾接近本机的操控跟手感与锐利文字显示。

无需注册账号即可开箱直连，也支持配合单二进制自建服务端 [**nnDesk Server**](https://github.com/kongweiguang/nndesk-server) 实现多端设备同步、私有加密中继与零安装浏览器端 [**nnDesk Web**](https://github.com/kongweiguang/nndesk-web) 同源托管，并通过官方移动端 [**nnDesk Mobile**](https://github.com/kongweiguang/nndesk-mobile) 在手机和平板上远程操控电脑。

<sub>Windows 11 原生 GPUI 窗口实拍（演示与本机回环数据）。</sub>

## 界面一览

![nnDesk 浅色主控制台：顶部导航栏账号与设置入口、纯净侧栏、Apple HIG 设备指挥卡、2×2 快捷工具网格与水平常用应用栏](docs/assets/readme/console-light.png)

<details>
<summary>查看更多实窗截图（深色控制台 / 快速连接 / 驱动设置）</summary>

<br />

![nnDesk 深色主控制台](docs/assets/readme/console-dark.png)

![nnDesk 快速连接页：分享口令自动拆填、本机协助凭证（30 分钟轮换）与局域网 mDNS 实时发现](docs/assets/readme/quick-assist.png)

![nnDesk 设置页独立「驱动」分页：虚拟显示器驱动（MttVDD / SudoVDA / Parsec VDD）与虚拟麦克风驱动管理](docs/assets/readme/settings-drivers.png)

</details>

## 核心亮点

- **零拷贝硬编硬解、真彩 4:4:4 与 4K 支持**：Windows 端采用 DXGI 显存采集（支持 GDI 透明降级与静态 `1–2 fps` 保活节能）+ HLSL 色彩着色器 + 动态加载 Native NVENC（双遍编码 + 空间 AQ），支持最高 4K **H.264 / HEVC 4:4:4 真彩**与 **10-bit HDR**，并内置**零依赖 D3D11VA HEVC（4:2:0 / 4:4:4）硬解**；macOS 端采用 ScreenCaptureKit `IOSurface` 零拷贝直通、Metal 面积平均缩小与低延迟 VideoToolbox HEVC；硬件不可用时按 `Native NVENC / VideoToolbox → Media Foundation → OpenH264` 自动回退。
- **四平面 QUIC 隔离与 BBRv3 拥塞控制**：单条加密连接隔离控制（P0）、鼠移与音频（P1）、GoP 保序视频帧（P2，拥塞即时 `reset` 与双向 IDR 自愈）和文件/端口映射（P3，限窗切片），满速传大文件不卡顿画面与键鼠；内置 BBRv3、Wi-Fi/AWDL 抗抖动 ABR、国内 STUN 探测、面向浏览器主控的 WebRTC P2P 桥接与中继帧率保护。
- **超低延迟音频与双向语音对讲**：内置纯 Rust Opus（`48 kHz`）、自适应防爆音抖动缓冲、WASAPI 进程环回采集、**AEC3** 回声消除、多声道混音与音频设备热切换，支持双向麦克风语音对讲透传。
- **多屏独立窗、无头虚拟屏与看门狗自愈**：支持单会话多屏独立拆窗、无物理显示器主机自动挂载虚拟屏兜底，以及基于 `IddCx` 的独占/扩展虚拟屏（含 CCD 三级拓扑恢复、DPI 联动、双端真熄屏隐私防护与进程强杀看门狗自愈）；设置页独立「**驱动**」分页统一管理虚拟屏（`MttVDD`、`SudoVDA`、`Parsec VDD`）与虚拟声卡驱动。
  - 排障提示：Windows 在热插拔或拔除虚拟屏后可能把同一个显示编号复用给另一块屏，该屏的远端鼠标定位会出于防误点保护暂停，重连一次会话即可按真实设备身份重建鼠标绑定。
- **完整远控工具箱与双向虚拟文件剪贴板**：内置 **GPUI 原生远程终端**（ConPTY / POSIX PTY，支持 Session 0 持久化）、双栏流式文件传输与 `BLAKE3` 断点续传、**双向系统级虚拟文件剪贴板（`Ctrl+C/V` 与 `⌘C/V` 无阻塞异步流式复制粘贴文件）**、**直接拖放文件与嵌套文件夹到远控画布**、TCP 端口映射、隐私黑屏、锁定远端输入、被控端一键静音、`ViewOnly` 只读观看模式、入站被控防采集悬浮胶囊与独立 `nndesk-host` Windows 系统服务（UAC / 锁屏穿透）。
- **本地优先安全与签名自更新**：SQLite WAL 设备簿、原子 TOML 配置与 `Argon2id + XChaCha20-Poly1305` 凭据加密库；内置 **Ed25519 签名验证应用内自更新**（设置 → 关于），并配合 `nnDesk Server` 打通与 `nnDesk Mobile` / `nnDesk Web` 的同账号免密信任闭环（`controller_endpoint_ids`）。

## 跨网与局域网连接原理

<p align="center">
  <img src="docs/assets/readme/iroh-discovery.svg" width="100%" alt="nnDesk Iroh P2P 寻址与同局域网、跨公网默认、自建服务端三种路由路径" />
</p>

每个 nnDesk 节点由持久化 Ed25519 公钥标识（`EndpointId`），按网络环境自动选择最优路径：

| 场景 | 中继策略 | 发现方式 | 实际传输路径 |
| --- | --- | --- | --- |
| **同局域网** | `DefaultN0` 或 `Disabled` | mDNS 自动发现 / `nnd1:` 票据 | `DirectLan` 纯局域网直连（实测 RTT 约 1–4 ms，零公网流量） |
| **跨公网（开箱即用）** | `DefaultN0`（默认） | n0 DNS / STUN / `nnd1:` 票据 | 优先并发 UDP 打洞切 `DirectWan` 直连；打不通自动加密中继兜底 |
| **跨公网（自建私有）** | `Custom`（对接 `nnDesk Server`） | 自建账号设备簿 / `nnd1:` 票据 | QAD 证书固定 + 打洞直连优先，失败走私有加密中继，零公共外联 |
| **纯内网 / 离线** | `Disabled` | mDNS / 直连 IP 票据 | 仅直连，不发起任何公网请求 |

> [!TIP]
> 跨公网且双方均在普通 NAT 后时，需要保持默认 `DefaultN0` 或配置自建 [**nnDesk Server**](https://github.com/kongweiguang/nndesk-server) / `iroh-relay` 来协调打洞；中继层仅转发密文，无法解密任何画面、音频、键鼠或文件。

## nnDesk 产品生态

| 仓库 | 定位 |
| --- | --- |
| [**kongweiguang/nndesk**](https://github.com/kongweiguang/nndesk) | 桌面客户端（主控 + 被控）与无头被控服务 `nndesk-host`（Windows / macOS / Linux） |
| [**kongweiguang/nndesk-web**](https://github.com/kongweiguang/nndesk-web) | 官方零安装浏览器纯主控端（纯 Rust/WASM + WebRTC P2P + WebCodecs 硬解） |
| [**kongweiguang/nndesk-mobile**](https://github.com/kongweiguang/nndesk-mobile) | 官方原生移动端纯主控客户端（Android Jetpack Compose / iOS &amp; iPadOS SwiftUI） |
| [**kongweiguang/nndesk-server**](https://github.com/kongweiguang/nndesk-server) | 单二进制自建服务端（SQLite 账号/多端设备簿、内置 Iroh 1.5 加密中继、UDP QAD 与 `/web` 静态托管） |

在客户端「设置 → 网络 / 账号与服务端」填入自建服地址，客户端会自动发现私有中继地址、UDP QAD 端口与固定证书并支持一键切换。

## 快速开始

### 方式一：直接下载预编译安装包

前往 [**GitHub Releases**](https://github.com/kongweiguang/nndesk/releases) 下载 **Windows / macOS / Linux** 原生安装包（macOS 当前采用 ad-hoc 签名，非 Apple Developer ID 公证包）。安装版可在「设置 → 关于」中完成 Ed25519 签名验证的一键应用内升级。

> **Windows 系统要求**：64 位 Windows 10/11 或 Windows Server 2016 及以上；不支持 Windows 7/8/8.1、Windows Server 2008 R2 与 Windows Server 2012 R2。

### 方式二：从源码编译运行

#### 环境准备

- 安装仓库锁定的 Rust 工具链（见 [rust-toolchain.toml](rust-toolchain.toml)，Edition `2024` / MSRV `1.98`）：
  - **Windows**：Visual Studio MSVC 构建工具
  - **macOS**：Xcode Command Line Tools
  - **Linux (Ubuntu/Debian)**：安装 X11 / Wayland / Vulkan / ALSA 等系统开发包（见 [.github/workflows/ci.yml](.github/workflows/ci.yml)）

#### 运行桌面客户端

```bash
git clone https://github.com/kongweiguang/nndesk.git
cd nndesk

# 启动桌面端（内置主控 + 被控双能力）
cargo run --release -p nndesk-desktop
```

#### 运行无头被控服务（`nndesk-host`）

```bash
# 前台调试运行（Windows / macOS / Linux）
cargo run --release -p nndesk-host -- --run-console

# 安装 / 卸载 Windows 系统服务（管理员权限，用于 UAC 与锁屏穿透）
nndesk-host.exe --install-service
nndesk-host.exe --uninstall-service
```

> **数据隔离**：正式构建默认使用 `~/.nndesk`，开发构建使用 `~/.nndesk-dev`，可通过 `NNDESK_CONFIG_ROOT` 指定独立目录。运行全仓 CI 门禁：`cargo --locked run -p xtask -- ci`。

## 系统架构

<p align="center">
  <img src="docs/assets/readme/architecture.svg" width="100%" alt="nnDesk 低延迟媒体管线、Iroh 四平面 QUIC 复用与 9-Crate DDD 单向架构" />
</p>

<details>
<summary>查看 9-Crate 模块职责与本机硬件实测参考</summary>

<br />

| Crate | 职责 |
| --- | --- |
| `nndesk-domain` | 设备、会话状态机、画质预设与访问策略（零 I/O 与 OS 依赖） |
| `nndesk-protocol` | `nndesk/1` 线缆协议（v3）、24B 视频帧头、多屏槽位、VTE 终端网格与 HID 键码契约 |
| `nndesk-application` | 出站端口 Traits 与主控/被控/账号同步/文件传输/远程终端/端口映射编排 |
| `nndesk-transport` | Iroh 1.5 端点、mDNS、STUN / QAD 证书固定、四平面 QUIC、BBRv3 与 ABR |
| `nndesk-media` | 跨平台桌面采集、硬件编解码、Opus + AEC3 音频热切换与键鼠输入注入 |
| `nndesk-infrastructure` | SQLite WAL、原子 TOML、加密 Vault、剪贴板、电源/服务、PTY 池与虚拟屏驱动管理 |
| `nndesk-ui` | GPUI + `gpui-kit` 纯原生多窗界面、主题令牌、控制中心、终端视图与 6 分页设置页 |
| `nndesk-desktop` / `nndesk-host` | 桌面客户端（含托盘）与无头守护服务两个独立组合根 |

**Windows 11 实测参考**（RTX 5080 + 1080p 300 帧 `--release` 本机基准，结果随硬件与网络变化）：

- **VRAM 色彩转换**：HLSL `BGRA → AYUV (4:4:4)` `P50 = 14 µs`；`D3D11VP BGRA → NV12` `P50 = 56 µs`
- **Native NVENC 零拷贝硬编**：H.264 4:4:4 `P50 = 2.02 ms`；HEVC 4:4:4 `P50 = 2.21 ms`；HEVC 10-bit HDR `P50 = 2.32 ms`
- **编解码闭环**：H.264 `P50 ≈ 4.1 ms`；HEVC `P50 ≈ 5.0 ms`；32 MiB 文件满速传输时 Plane 0 控制往返 `P50 = 5.08 ms`、视频 60fps 零丢帧

</details>

## 平台支持

| 平台 | 当前状态 | 后端实现 |
| --- | --- | --- |
| **Windows 11 (x64)** | 已原生实测 | DXGI、Native NVENC / MF / D3D11VA、WASAPI + AEC3、`SendInput`、`IddCx` 虚拟屏、Windows Service |
| **macOS (Apple Silicon &amp; Intel x64)** | 原生后端与发布构建已接入；最低 **macOS 13.0+**（系统音频采集需 **14.2+**） | ScreenCaptureKit、VideoToolbox、CoreAudio Process Tap、`CGEvent`（ad-hoc 签名；Intel 实机回归完善中） |
| **Linux (x64, X11 / Wayland)** | 原生后端与 CI 已接入；**视频编解码暂仅软件实现** | Wayland PipeWire Portal / X11 XShm、OpenH264 软件视频编解码（VA-API / NVENC 硬件加速尚未实现）、`.monitor` 音频、Portal / XTest / `uinput`（实机回归完善中） |
| **Android (9+, API 28+)** | 纯主控端（见 [nnDesk Mobile](https://github.com/kongweiguang/nndesk-mobile)） | Jetpack Compose、NDK `AMediaCodec`、Opus、共享 `nndesk-mobile-core` Rust 内核 |
| **iOS / iPadOS (17+)** | 纯主控端（见 [nnDesk Mobile](https://github.com/kongweiguang/nndesk-mobile)） | SwiftUI、`AVSampleBufferVideoRenderer`、Opus、XCFramework + `xtool` |
| **浏览器（现代桌面/移动浏览器）** | 纯主控端（见 [nnDesk Web](https://github.com/kongweiguang/nndesk-web)） | 纯 Rust/WASM Iroh QUIC、WebRTC P2P 升级、WebCodecs H.264/HEVC 硬解、64 KiB 流式传输 |

## 开源协议

nnDesk 使用 **GPL-3.0-or-later** 协议开源。详见 [LICENSE](LICENSE)、[设计规范](design.md)、浏览器端 [nnDesk Web](https://github.com/kongweiguang/nndesk-web)、移动端 [nnDesk Mobile](https://github.com/kongweiguang/nndesk-mobile) 与自建服务端 [nnDesk Server](https://github.com/kongweiguang/nndesk-server)。

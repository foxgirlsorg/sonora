<div align="center">

<img src=".github/readme-icon.svg" width="120" alt="Tenko logo" />

<h1>TENKO</h1>

**A native desktop music player for Navidrome.**

[![Website](https://img.shields.io/badge/Website-foxgirls.org-de6161?style=flat-square)](https://foxgirls.org)
[![Release](https://img.shields.io/github/v/release/foxgirlsorg/tenko_desktop?style=flat-square&color=de6161&label=Release)](https://github.com/foxgirlsorg/tenko_desktop/releases)
[![Rust](https://img.shields.io/badge/Rust-1.100-de6161?style=flat-square&logo=rust&logoColor=white)](rust-toolchain.toml)
[![Platforms](https://img.shields.io/badge/Platforms-Windows%20|%20macOS%20|%20Linux-de6161?style=flat-square)](https://github.com/foxgirlsorg/tenko_desktop/releases)
[![License](https://img.shields.io/badge/License-GPL--3.0-de6161?style=flat-square)](COPYING)

</div>

---

Tenko plays the music on your own [Navidrome](https://www.navidrome.org/) server, or any other Subsonic or OpenSubsonic server. It is written in Rust with [GPUI](https://github.com/zed-industries/zed), with no web view for an interface. The phone app is [Tenko for Android](https://github.com/foxgirlsorg/tenko).

Tenko is based on [Sonora](https://github.com/sonorahq/sonora), trimmed to one job: your own server.

## Features

- **Your server's library**: several libraries, playlists and smart playlists
- **Smart shuffle and song radio**: songs that sound alike, without an end
- **Playlists in the sidebar**, with their covers
- **Lyrics** that follow the song, and a fullscreen view
- **Sound**: equalizer and visualizer
- **Radio stations** kept on the server
- **Themes**, a mini player and a command line to control the running app
- **Updates itself** from GitHub Releases, with the release notes

## Server

Some features depend on what the server can do:

| Feature | Needs |
| --- | --- |
| Controlling playback on your other devices | The [foxgirls.org Navidrome fork](https://github.com/foxgirlsorg/navidrome) |
| Blocked artists | The [foxgirls.org Navidrome fork](https://github.com/foxgirlsorg/navidrome) |
| Smart shuffle | A sonic similarity plugin such as [AudioMuse-AI](https://github.com/NeptuneHub/AudioMuse-AI) |

## Download

Builds are on the [GitHub Releases](https://github.com/foxgirlsorg/tenko_desktop/releases) page:

| File | What |
| --- | --- |
| `Tenko-Setup.exe` | Windows installer |
| `tenko-v<version>-windows-x64.exe` | Windows, portable |
| `tenko-v<version>-macos.dmg` | macOS, Apple silicon and Intel |
| `tenko-v<version>-<arch>.AppImage` | Linux, x86_64 and aarch64 |

Release 0.58.0 also carries `Sonora-Setup.exe`, the same installer under its old name, so that copies from before the rename can update to it. The files are not signed, so Windows SmartScreen and macOS Gatekeeper may warn. On Linux, make the AppImage executable before running it.

## Building

You need [rustup](https://rustup.rs) and [CMake](https://cmake.org), plus the Visual Studio C++ build tools on Windows, Xcode on macOS, or the development packages listed in [the release workflow](.github/workflows/release.yml) on Linux.

```powershell
git clone https://github.com/foxgirlsorg/tenko_desktop.git
cd tenko_desktop
cargo build --release --package sonora
```

On GitHub, a push to `main` runs the tests, and a tag `vX.Y.Z` that matches the version in `Cargo.toml` builds every platform and publishes a release.

## License

Copyright (c) 2026 Sonora Contributors. Copyright (c) 2024 foxgirls.org.

Tenko is a modified version of Sonora and free software under the [GNU General Public License version 3 or later](COPYING). It comes with no warranty. [`docs/THIRD-PARTY.md`](docs/THIRD-PARTY.md) lists the bundled dependencies.

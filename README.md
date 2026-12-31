## Requirements (Windows x64)

- Windows 10 (version 2004+) or Windows 11
- NVIDIA GPU with NVENC API 12.1+ driver (used for hardware replay buffering and default exports)
- Microsoft Edge WebView2 Runtime (pre-installed on Windows 11 and most Windows 10 systems)

## Build

### Prerequisites (Windows x64)

- [Node.js](https://nodejs.org/) (v20+) and [pnpm](https://pnpm.io/)
- [Rust](https://www.rust-lang.org/tools/install) (`x86_64-pc-windows-msvc` toolchain)
- Visual Studio Build Tools (Desktop development with C++)
- Microsoft Edge WebView2 Runtime (included on Windows 10/11)

### Setup

```powershell
pnpm install
pnpm fetch-ffmpeg
```

`pnpm fetch-ffmpeg` downloads and SHA-256 verifies the `ffmpeg` and `ffprobe` sidecar binaries into `src-tauri/binaries/`.

### Development

```powershell
pnpm tauri dev
```

### Release Build

```powershell
pnpm build:exe
```

Outputs:
- Standalone folder: `release/` containing `QuickClipping.exe`, `ffmpeg.exe`, `ffprobe.exe`, `LICENSE`, and `THIRD_PARTY_NOTICES.md`
- Portable archive: `release/QuickClipping-win64-portable.zip` (unzip anywhere and double-click `QuickClipping.exe`)

Release builds strip symbols and remap local source/Cargo paths so builder usernames and directories are not embedded in `QuickClipping.exe`.

For the optional Windows installer (NSIS):

```powershell
pnpm tauri build
```

Output:
- Windows installer (NSIS): `src-tauri/target/release/bundle/nsis/QuickClipping_0.1.0_x64-setup.exe`

### Tests

```powershell
pnpm test
cargo test --manifest-path src-tauri/Cargo.toml --lib
```

## License

QuickClipping is released under the [MIT License](LICENSE). Portable builds bundle unmodified FFmpeg/FFprobe sidecar executables licensed under GPLv3; see [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

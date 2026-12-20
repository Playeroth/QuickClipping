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
- Standalone folder: `release/QuickClipping.exe` (includes `ffmpeg.exe` and `ffprobe.exe` alongside it)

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

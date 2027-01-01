## Why this?
I was used to Medal. Medal is good in sense of being a clipper and having clips list. You can quick edit or use a more complete editing.
However Medal is bloated, has network i dont want, and its slow. I clip, takes 6s to appear on list, which i have to refresh, then i want to edit and i can cut quickly, but then i need to wait for their export. If i want to cut more cleanly like removing middle parts, i need to open the advanced editor which takes very long.

**QuickClipping** aims for speed, ease and efficiency. On Clipping, it instantly loads the clip, you can press another bind to open the editor immediatelly. Editing is meant to be quick, and once you want to export, it simply re-edits the own clip, instead of exporting the whole clip again. That way, you have basically instant clip & edit. Are you in middle of a gameplay and want to clip & edit? you can and should be able with this tool.

### Disclaimer:
LLM is used as assist on the coding backend. Hud was initially created by LLM but i designed to change its obvious nonsenses and include shift the UI for better UX. ICON(WIP) will be created by me based on the visual of Clip & edit.

## Requirements (Windows x64)

- Windows 10 (Build 20348+) or Windows 11 (required for process-loopback audio capture)
- NVIDIA GPU with NVENC API 12.1+ driver (used for hardware replay buffering and default exports)
- Microsoft Edge WebView2 Runtime (pre-installed on Windows 11 and most Windows 10 systems)

## Build

### Prerequisites (Windows x64)

- [Node.js](https://nodejs.org/) (v20+ recommended) and [pnpm](https://pnpm.io/)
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
- Standalone folder: `release/` containing `QuickClipping.exe`, `ffmpeg.exe`, `ffprobe.exe`, `LICENSE`, `THIRD_PARTY_NOTICES.md`, and `GPL-3.0.txt`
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
pnpm test:rust
```

`pnpm test:rust` runs `cargo test --lib --manifest-path src-tauri/Cargo.toml`. These tests need an NVIDIA GPU and the sidecars from `pnpm fetch-ffmpeg`. You can also verify driver compatibility with `pnpm check:nvenc` (requires Python).

## License

QuickClipping is released under the [MIT License](LICENSE). Portable builds and optional NSIS installers bundle unmodified FFmpeg/FFprobe sidecar executables licensed under GPLv3 alongside [LICENSE](LICENSE), [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md), and [GPL-3.0.txt](GPL-3.0.txt).

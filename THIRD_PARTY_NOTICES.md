# Third-Party Notices

QuickClipping itself is licensed under the MIT License (see `LICENSE`).

## FFmpeg / FFprobe (GPLv3 sidecar binaries)

Portable release bundles and Windows installers (NSIS) include unmodified `ffmpeg.exe` and
`ffprobe.exe` binaries downloaded from the pinned upstream build configured in
`scripts/fetch-ffmpeg.ps1`:

- **Build:** `ffmpeg-N-131233-gbb18a56c46-win64-gpl.zip` (`autobuild-2026-12-31-12-43`)
- **Upstream project & builds:** https://github.com/FFmpeg-Builds/FFmpeg-Builds
- **FFmpeg source code:** https://ffmpeg.org/download.html
- **SHA-256 (zip):** `22992c7e8dc7562ca1e8997ec17be73a4b912dac186246b7f0879ec8d397cf8e`
- **License:** GNU General Public License v3.0 (GPLv3) — built with `--enable-gpl --enable-version3`.
  Full license text is bundled in `GPL-3.0.txt` (also at https://www.gnu.org/licenses/gpl-3.0.txt).

QuickClipping invokes `ffmpeg.exe` and `ffprobe.exe` as standalone external processes and does
not statically link FFmpeg libraries into `QuickClipping.exe`. You may obtain the complete
corresponding source code for FFmpeg from the links above (or from the FFmpeg-Builds repository).

# Third-Party Notices

QuickClipping itself is licensed under the MIT License (see `LICENSE`).

## FFmpeg / FFprobe (GPLv3 sidecar binaries)

Portable release bundles and Windows installers (NSIS) include unmodified `ffmpeg.exe` and
`ffprobe.exe` binaries downloaded from the pinned upstream build configured in
`scripts/fetch-ffmpeg.ps1`:

- **Build:** `ffmpeg-N-130109-g56e11dfd4e-win64-gpl.zip` (`autobuild-2026-12-17-12-44`)
- **Upstream project & builds:** https://github.com/FFmpeg-Builds/FFmpeg-Builds
- **FFmpeg source code:** https://ffmpeg.org/download.html
- **SHA-256 (zip):** `d2dc94a644b9f9fbaa443c6eae7672af47ed34c7dfd4d2ec5f1889d83c7a614b`
- **License:** GNU General Public License v3.0 (GPLv3) — built with `--enable-gpl --enable-version3`.
  Full license text is bundled in `GPL-3.0.txt` (also at https://www.gnu.org/licenses/gpl-3.0.txt).

QuickClipping invokes `ffmpeg.exe` and `ffprobe.exe` as standalone external processes and does
not statically link FFmpeg libraries into `QuickClipping.exe`. You may obtain the complete
corresponding source code for FFmpeg from the links above (or from the FFmpeg-Builds repository).

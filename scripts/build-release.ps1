$ErrorActionPreference = "Stop"

$RepoRoot = Resolve-Path (Join-Path $PSScriptRoot "..")
$BinDir = Join-Path $RepoRoot "src-tauri\binaries"
$TargetTriple = "x86_64-pc-windows-msvc"
$FfmpegSrc = Join-Path $BinDir "ffmpeg-$TargetTriple.exe"
$FfprobeSrc = Join-Path $BinDir "ffprobe-$TargetTriple.exe"
$ReleaseDir = Join-Path $RepoRoot "release"
$TargetReleaseDir = Join-Path $RepoRoot "src-tauri\target\release"
$BuiltExe = Join-Path $TargetReleaseDir "quickclipping.exe"

Write-Host "Stopping any running QuickClipping process..."
Stop-Process -Name quickclipping -Force -ErrorAction SilentlyContinue

if (-not (Test-Path $FfmpegSrc) -or -not (Test-Path $FfprobeSrc)) {
    Write-Host "FFmpeg sidecars missing; running fetch-ffmpeg.ps1..."
    & powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $PSScriptRoot "fetch-ffmpeg.ps1")
    if ($LASTEXITCODE -ne 0) {
        throw "fetch-ffmpeg.ps1 failed with exit code $LASTEXITCODE"
    }
}

Push-Location $RepoRoot
try {
    # Remap local source, Cargo, and user-profile directories so builder usernames/paths
    # are not embedded inside panic strings in QuickClipping.exe.
    $CargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE ".cargo" }
    $RustupHome = if ($env:RUSTUP_HOME) { $env:RUSTUP_HOME } else { Join-Path $env:USERPROFILE ".rustup" }
    $RemapFlags = @(
        "--remap-path-prefix=$RepoRoot=."
        "--remap-path-prefix=$($RepoRoot -replace '\\', '/')=."
        "--remap-path-prefix=$CargoHome=.cargo"
        "--remap-path-prefix=$($CargoHome -replace '\\', '/')=.cargo"
        "--remap-path-prefix=$RustupHome=.rustup"
        "--remap-path-prefix=$($RustupHome -replace '\\', '/')=.rustup"
        "--remap-path-prefix=$env:USERPROFILE=~"
        "--remap-path-prefix=$($env:USERPROFILE -replace '\\', '/')=~"
        "-C"
        "link-arg=/PDBALTPATH:%_PDB%"
    )
    $PriorEncodedFlags = $env:CARGO_ENCODED_RUSTFLAGS
    $PriorRustFlags = $env:RUSTFLAGS
    $Sep = [char]0x1F
    $BaseFlags = if ($PriorEncodedFlags) {
        $PriorEncodedFlags
    } elseif ($PriorRustFlags) {
        ($PriorRustFlags -split '\s+' | Where-Object { $_ }) -join $Sep
    } else {
        ""
    }
    $env:RUSTFLAGS = $null
    $env:CARGO_ENCODED_RUSTFLAGS = if ($BaseFlags) {
        $BaseFlags + $Sep + ($RemapFlags -join $Sep)
    } else {
        $RemapFlags -join $Sep
    }
    try {
        Write-Host "Building standalone executable (with path remapping)..."
        & pnpm.cmd tauri build --no-bundle
        if ($LASTEXITCODE -ne 0) {
            throw "pnpm tauri build --no-bundle failed with exit code $LASTEXITCODE"
        }
    } finally {
        $env:CARGO_ENCODED_RUSTFLAGS = $PriorEncodedFlags
        $env:RUSTFLAGS = $PriorRustFlags
    }
} finally {
    Pop-Location
}

if (-not (Test-Path $BuiltExe)) {
    throw "Expected built executable not found at $BuiltExe"
}

Write-Host "Updating release\ folder..."
if (Test-Path $ReleaseDir) {
    Remove-Item -Path $ReleaseDir -Recurse -Force
}
New-Item -ItemType Directory -Force -Path $ReleaseDir | Out-Null

$OutExe = Join-Path $ReleaseDir "QuickClipping.exe"
Copy-Item -Path $BuiltExe -Destination $OutExe -Force

foreach ($doc in @("LICENSE", "THIRD_PARTY_NOTICES.md")) {
    $DocPath = Join-Path $RepoRoot $doc
    if (-not (Test-Path $DocPath)) {
        throw "Required release documentation file missing: $DocPath"
    }
    Copy-Item -Path $DocPath -Destination (Join-Path $ReleaseDir $doc) -Force
}

foreach ($pair in @(
    @{ Src = $FfmpegSrc; Dst = (Join-Path $ReleaseDir "ffmpeg.exe") },
    @{ Src = $FfprobeSrc; Dst = (Join-Path $ReleaseDir "ffprobe.exe") }
)) {
    try {
        New-Item -ItemType HardLink -Path $pair.Dst -Target $pair.Src -ErrorAction Stop | Out-Null
    } catch {
        Copy-Item -Path $pair.Src -Destination $pair.Dst -Force
    }
}

# Automated guard: fail if the local Windows username path leaked into the release binary (ASCII or UTF-16LE).
$ExeBytes = [System.IO.File]::ReadAllBytes($OutExe)
$ExeLatin1 = [System.Text.Encoding]::GetEncoding(28591).GetString($ExeBytes)
$ExeUtf16 = [System.Text.Encoding]::Unicode.GetString($ExeBytes)
$EscapedProfile = [regex]::Escape($env:USERPROFILE)
$EscapedProfileFwd = [regex]::Escape(($env:USERPROFILE -replace '\\', '/'))
$LeakRegex = "(?i)($EscapedProfile|$EscapedProfileFwd|[A-Za-z]:[\\/]Users[\\/])"
if (($ExeLatin1 -match $LeakRegex) -or ($ExeUtf16 -match $LeakRegex)) {
    throw "PRIVACY CHECK FAILED: local user profile path leaked into $OutExe"
}

Write-Host "Cleaning leftover release artifacts..."
foreach ($stale in @(
    (Join-Path $TargetReleaseDir "bundle"),
    (Join-Path $TargetReleaseDir "nsis")
)) {
    if (Test-Path $stale) {
        Remove-Item -Path $stale -Recurse -Force -ErrorAction SilentlyContinue
    }
}
Get-ChildItem -Path $TargetReleaseDir -Filter "*.pdb" -ErrorAction SilentlyContinue | Remove-Item -Force -ErrorAction SilentlyContinue

$ZipPath = Join-Path $ReleaseDir "QuickClipping-win64-portable.zip"
Write-Host "Creating portable zip archive: $ZipPath"
$ZipItems = @(
    $OutExe,
    (Join-Path $ReleaseDir "ffmpeg.exe"),
    (Join-Path $ReleaseDir "ffprobe.exe"),
    (Join-Path $ReleaseDir "LICENSE"),
    (Join-Path $ReleaseDir "THIRD_PARTY_NOTICES.md")
)
Compress-Archive -Path $ZipItems -DestinationPath $ZipPath -Force

$SizeMb = [Math]::Round((Get-Item $OutExe).Length / 1MB, 2)
$ZipMb = [Math]::Round((Get-Item $ZipPath).Length / 1MB, 2)
Write-Host "Standalone build ready: $OutExe ($SizeMb MB), portable zip: $ZipPath ($ZipMb MB)"

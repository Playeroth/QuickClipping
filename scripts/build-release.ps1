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
    Write-Host "Building standalone executable..."
    & pnpm.cmd tauri build --no-bundle
    if ($LASTEXITCODE -ne 0) {
        throw "pnpm tauri build --no-bundle failed with exit code $LASTEXITCODE"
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

Write-Host "Cleaning leftover release artifacts..."
foreach ($stale in @(
    (Join-Path $TargetReleaseDir "bundle"),
    (Join-Path $TargetReleaseDir "nsis")
)) {
    if (Test-Path $stale) {
        Remove-Item -Path $stale -Recurse -Force -ErrorAction SilentlyContinue
    }
}
Get-ChildItem -Path $TargetReleaseDir -Filter "recorderx*" -ErrorAction SilentlyContinue | Remove-Item -Recurse -Force -ErrorAction SilentlyContinue
Get-ChildItem -Path $TargetReleaseDir -Filter "*.pdb" -ErrorAction SilentlyContinue | Remove-Item -Force -ErrorAction SilentlyContinue

$SizeMb = [Math]::Round((Get-Item $OutExe).Length / 1MB, 2)
Write-Host "Standalone build ready: $OutExe ($SizeMb MB)"

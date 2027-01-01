$ErrorActionPreference = "Stop"

$Url = "https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/autobuild-2026-12-31-12-43/ffmpeg-N-131233-gbb18a56c46-win64-gpl.zip"
$ExpectedSha256 = "22992c7e8dc7562ca1e8997ec17be73a4b912dac186246b7f0879ec8d397cf8e"

$RepoRoot = Resolve-Path (Join-Path $PSScriptRoot "..")
$BinDir = Join-Path $RepoRoot "src-tauri\binaries"
$TargetTriple = "x86_64-pc-windows-msvc"
$FfmpegOut = Join-Path $BinDir "ffmpeg-$TargetTriple.exe"
$FfprobeOut = Join-Path $BinDir "ffprobe-$TargetTriple.exe"

# Remembers which build is installed, so a new pinned version replaces the old binaries
$StampFile = Join-Path $BinDir "ffmpeg.sha256"
$InstalledSha256 = if (Test-Path $StampFile) { (Get-Content $StampFile -Raw).Trim() } else { "" }

if ((Test-Path $FfmpegOut) -and (Test-Path $FfprobeOut) -and ($InstalledSha256 -eq $ExpectedSha256)) {
    Write-Host "FFmpeg sidecar binaries already present in $BinDir"
    exit 0
}

New-Item -ItemType Directory -Force -Path $BinDir | Out-Null
$TempDir = Join-Path $env:TEMP ("quickclipping-ffmpeg-" + [Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $TempDir | Out-Null
$ZipPath = Join-Path $TempDir "ffmpeg.zip"

try {
    Write-Host "Downloading pinned FFmpeg build..."
    & curl.exe -fL --retry 3 -o $ZipPath $Url
    if ($LASTEXITCODE -ne 0) {
        throw "curl.exe failed with exit code $LASTEXITCODE"
    }

    Write-Host "Verifying SHA-256 checksum..."
    $ActualHash = (Get-FileHash -Path $ZipPath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($ActualHash -ne $ExpectedSha256) {
        throw "SHA-256 mismatch! Expected $ExpectedSha256, got $ActualHash"
    }

    Write-Host "Extracting ffmpeg.exe and ffprobe.exe..."
    Expand-Archive -Path $ZipPath -DestinationPath $TempDir -Force
    $FfmpegSrc = Get-ChildItem -Path $TempDir -Recurse -Filter "ffmpeg.exe" | Select-Object -First 1
    $FfprobeSrc = Get-ChildItem -Path $TempDir -Recurse -Filter "ffprobe.exe" | Select-Object -First 1

    if (-not $FfmpegSrc -or -not $FfprobeSrc) {
        throw "Could not find ffmpeg.exe or ffprobe.exe in extracted archive"
    }

    Copy-Item -Path $FfmpegSrc.FullName -Destination $FfmpegOut -Force
    Copy-Item -Path $FfprobeSrc.FullName -Destination $FfprobeOut -Force
    Set-Content -Path $StampFile -Value $ExpectedSha256 -Encoding ascii
    Write-Host "Installed FFmpeg sidecars to $BinDir"
} finally {
    if (Test-Path $TempDir) {
        Remove-Item -Path $TempDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}

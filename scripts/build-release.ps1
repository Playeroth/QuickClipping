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

# Determine whether the repo defines a custom Windows .ico (matching build.rs / tauri-build).
$TauriConfPath = Join-Path $RepoRoot "src-tauri\tauri.conf.json"
$IconRel = "icons/icon.ico"
if (Test-Path $TauriConfPath) {
    $TauriConf = Get-Content -Path $TauriConfPath -Raw | ConvertFrom-Json
    if ($TauriConf.bundle -and $TauriConf.bundle.icon) {
        $FirstIco = @($TauriConf.bundle.icon) | Where-Object { ($_ -is [string]) -and $_.EndsWith(".ico") } | Select-Object -First 1
        if ($FirstIco) {
            $IconRel = $FirstIco
        }
    }
}
$CustomIconPath = if ([System.IO.Path]::IsPathRooted($IconRel)) {
    $IconRel
} else {
    Join-Path (Join-Path $RepoRoot "src-tauri") $IconRel
}
if (-not (Test-Path -Path $CustomIconPath -PathType Leaf)) {
    Write-Host "No custom app icon configured; stripping placeholder RT_ICON/RT_GROUP_ICON resources from QuickClipping.exe..."
    if (-not ("QcPeResourceStripper" -as [type])) {
        Add-Type -TypeDefinition @"
using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.Runtime.InteropServices;

public static class QcPeResourceStripper {
    private const uint LOAD_LIBRARY_AS_DATAFILE = 0x00000002;
    private const uint LOAD_LIBRARY_AS_IMAGE_RESOURCE = 0x00000020;
    private const int ERROR_RESOURCE_DATA_NOT_FOUND = 1812;
    private const int ERROR_RESOURCE_TYPE_NOT_FOUND = 1813;
    private const int ERROR_RESOURCE_NAME_NOT_FOUND = 1814;
    private const int ERROR_RESOURCE_LANG_NOT_FOUND = 1815;
    private static readonly IntPtr RT_ICON = new IntPtr(3);
    private static readonly IntPtr RT_GROUP_ICON = new IntPtr(14);

    private delegate bool EnumResNameDelegate(IntPtr hModule, IntPtr lpszType, IntPtr lpszName, IntPtr lParam);
    private delegate bool EnumResLangDelegate(IntPtr hModule, IntPtr lpszType, IntPtr lpszName, ushort wIDLanguage, IntPtr lParam);

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern IntPtr LoadLibraryExW(string lpFileName, IntPtr hFile, uint dwFlags);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool FreeLibrary(IntPtr hModule);

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern bool EnumResourceNamesW(IntPtr hModule, IntPtr lpszType, EnumResNameDelegate lpEnumFunc, IntPtr lParam);

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern bool EnumResourceLanguagesW(IntPtr hModule, IntPtr lpszType, IntPtr lpszName, EnumResLangDelegate lpEnumFunc, IntPtr lParam);

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern IntPtr BeginUpdateResourceW(string pFileName, bool bDeleteExistingResources);

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern bool UpdateResourceW(IntPtr hUpdate, IntPtr lpType, IntPtr lpName, ushort wLanguage, IntPtr lpData, uint cbData);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool EndUpdateResourceW(IntPtr hUpdate, bool fDiscard);

    private sealed class ResEntry {
        public IntPtr Type;
        public string NameStr;
        public IntPtr NameId;
        public ushort Lang;
    }

    private static bool IsIntResource(IntPtr ptr) {
        return ((ulong)ptr.ToInt64() >> 16) == 0;
    }

    private static List<ResEntry> ListEntries(string path, IntPtr type) {
        List<ResEntry> entries = new List<ResEntry>();
        IntPtr hMod = LoadLibraryExW(path, IntPtr.Zero, LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_AS_IMAGE_RESOURCE);
        if (hMod == IntPtr.Zero) {
            throw new Win32Exception(Marshal.GetLastWin32Error(), "LoadLibraryExW failed");
        }
        try {
            int langEnumError = 0;
            EnumResNameDelegate nameCb = delegate(IntPtr mod, IntPtr t, IntPtr name, IntPtr param) {
                bool isInt = IsIntResource(name);
                string nameStr = isInt ? null : Marshal.PtrToStringUni(name);
                EnumResLangDelegate langCb = delegate(IntPtr mod2, IntPtr t2, IntPtr n2, ushort lang, IntPtr p2) {
                    ResEntry e = new ResEntry();
                    e.Type = t;
                    e.NameStr = nameStr;
                    e.NameId = isInt ? name : IntPtr.Zero;
                    e.Lang = lang;
                    entries.Add(e);
                    return true;
                };
                if (!EnumResourceLanguagesW(mod, t, name, langCb, IntPtr.Zero)) {
                    int err = Marshal.GetLastWin32Error();
                    if (err != ERROR_RESOURCE_DATA_NOT_FOUND && err != ERROR_RESOURCE_NAME_NOT_FOUND && err != ERROR_RESOURCE_LANG_NOT_FOUND) {
                        langEnumError = err;
                        return false;
                    }
                }
                return true;
            };
            bool ok = EnumResourceNamesW(hMod, type, nameCb, IntPtr.Zero);
            if (langEnumError != 0) {
                throw new Win32Exception(langEnumError, "EnumResourceLanguagesW failed");
            }
            if (!ok) {
                int err = Marshal.GetLastWin32Error();
                if (err != ERROR_RESOURCE_DATA_NOT_FOUND && err != ERROR_RESOURCE_TYPE_NOT_FOUND && err != ERROR_RESOURCE_NAME_NOT_FOUND) {
                    throw new Win32Exception(err, "EnumResourceNamesW failed");
                }
            }
        } finally {
            FreeLibrary(hMod);
        }
        return entries;
    }

    public static int StripIcons(string exePath) {
        List<ResEntry> targets = new List<ResEntry>();
        targets.AddRange(ListEntries(exePath, RT_ICON));
        targets.AddRange(ListEntries(exePath, RT_GROUP_ICON));
        if (targets.Count == 0) {
            return 0;
        }
        IntPtr hUpd = BeginUpdateResourceW(exePath, false);
        if (hUpd == IntPtr.Zero) {
            throw new Win32Exception(Marshal.GetLastWin32Error(), "BeginUpdateResourceW failed");
        }
        bool finalized = false;
        try {
            foreach (ResEntry e in targets) {
                IntPtr namePtr = IntPtr.Zero;
                bool alloc = false;
                try {
                    if (e.NameStr != null) {
                        namePtr = Marshal.StringToHGlobalUni(e.NameStr);
                        alloc = true;
                    } else {
                        namePtr = e.NameId;
                    }
                    if (!UpdateResourceW(hUpd, e.Type, namePtr, e.Lang, IntPtr.Zero, 0)) {
                        throw new Win32Exception(Marshal.GetLastWin32Error(), "UpdateResourceW failed");
                    }
                } finally {
                    if (alloc && namePtr != IntPtr.Zero) {
                        Marshal.FreeHGlobal(namePtr);
                    }
                }
            }
            finalized = true;
            if (!EndUpdateResourceW(hUpd, false)) {
                throw new Win32Exception(Marshal.GetLastWin32Error(), "EndUpdateResourceW failed");
            }
        } finally {
            if (!finalized) {
                EndUpdateResourceW(hUpd, true);
            }
        }
        int remaining = ListEntries(exePath, RT_ICON).Count + ListEntries(exePath, RT_GROUP_ICON).Count;
        if (remaining != 0) {
            throw new InvalidOperationException("Expected 0 icon resources after stripping, found " + remaining);
        }
        return targets.Count;
    }
}
"@
    }
    $StrippedCount = [QcPeResourceStripper]::StripIcons($OutExe)
    Write-Host "Stripped $StrippedCount placeholder icon resource(s); verified 0 remaining."
}

foreach ($doc in @("LICENSE", "THIRD_PARTY_NOTICES.md", "GPL-3.0.txt")) {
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
    (Join-Path $ReleaseDir "THIRD_PARTY_NOTICES.md"),
    (Join-Path $ReleaseDir "GPL-3.0.txt")
)
Compress-Archive -Path $ZipItems -DestinationPath $ZipPath -Force

$SizeMb = [Math]::Round((Get-Item $OutExe).Length / 1MB, 2)
$ZipMb = [Math]::Round((Get-Item $ZipPath).Length / 1MB, 2)
Write-Host "Standalone build ready: $OutExe ($SizeMb MB), portable zip: $ZipPath ($ZipMb MB)"

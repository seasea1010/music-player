<#
.SYNOPSIS
    Pinned ffmpeg build -> Tauri externalBin layout (Windows / PowerShell).

.DESCRIPTION
    Downloads the pinned ffmpeg archive, verifies its SHA256 against the
    value hardcoded below (checked 2026-12-30), extracts only the expected
    ffmpeg binary, and places it as
        src-tauri/binaries/ffmpeg-<target-triple>[.exe]
    (.exe goes AFTER the triple). tauri.conf.json externalBin stays
    ["binaries/ffmpeg"].

    LICENSE NOTE: these are GPL builds of ffmpeg (yt-dlp/FFmpeg-Builds
    "gpl" variants and the martin-riedl.de GPL builds). Bundling or
    redistributing the binary triggers GPL obligations (license text,
    corresponding source availability, etc.). Check before distributing.

    After placing, the binary SHA256 and archive SHA256 are recorded in
    a "<placed file>.sha256" sidecar; a later run skips the download
    when both still match the pin (-Force disables the skip). The
    sidecar format is shared with fetch-ffmpeg.sh.

    Only .zip archives are supported here (Expand-Archive). The Linux
    .tar.xz target must use fetch-ffmpeg.sh instead.

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File scripts\fetch-ffmpeg.ps1
    powershell -ExecutionPolicy Bypass -File scripts\fetch-ffmpeg.ps1 -AllDesktop
    powershell -ExecutionPolicy Bypass -File scripts\fetch-ffmpeg.ps1 -Target aarch64-pc-windows-msvc -Force

.NOTES
    Supported triples and sources:
      x86_64-pc-windows-msvc    yt-dlp/FFmpeg-Builds win64-gpl
      aarch64-pc-windows-msvc   yt-dlp/FFmpeg-Builds winarm64-gpl
      aarch64-apple-darwin      ffmpeg.martin-riedl.de macos/arm64 9.0.2
      x86_64-apple-darwin       ffmpeg.martin-riedl.de macos/amd64 9.0.2
      universal-apple-darwin    expands to both Mac triples
      x86_64-unknown-linux-gnu  yt-dlp/FFmpeg-Builds linux64-gpl (dev;
                                .tar.xz, fetch-ffmpeg.sh only)
#>
[CmdletBinding()]
param(
    [string[]]$Target = @(),
    [string]$OutDir = "",
    [switch]$AllDesktop,
    [switch]$Force
)

$ErrorActionPreference = "Stop"
# Older Windows PowerShell defaults can break TLS to GitHub; force TLS 1.2+.
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

# Missing values (e.g. "-Target" with nothing after it) are rejected by
# PowerShell parameter binding itself; empty strings are checked here.
foreach ($t in $Target) {
    if ([string]::IsNullOrWhiteSpace($t)) {
        throw "-Target must not be empty"
    }
}

$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
if (-not $OutDir) {
    $OutDir = Join-Path (Split-Path -Parent $scriptDir) "src-tauri\binaries"
}
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$OutDir = (Resolve-Path $OutDir).Path

# --- pinned table (checked 2026-12-30) -------------------------------------
# Suffix: the archive entry ending with this (or equal to it without the
# leading "/") must exist exactly once; only that entry is taken out.
# Verified against the real archives' central directories (2026-12-30):
#   win64-gpl.zip    ffmpeg-N-130994-gbce9601cf5-win64-gpl/bin/ffmpeg.exe
#   winarm64-gpl.zip ffmpeg-N-130994-gbce9601cf5-winarm64-gpl/bin/ffmpeg.exe
#   mac ffmpeg.zip   ffmpeg            (bare, at the archive root)
# So "/bin/ffmpeg.exe" / "/ffmpeg" below are correct as-is. The Windows
# Actions failure was NOT this table: fetch-ffmpeg.sh under Git Bash had
# MSYS rewrite the "/bin/ffmpeg.exe" argument into a Git install path
# before python.exe saw it (fixed in the .sh by stripping the leading "/").
$ytDlpFfmpegBase = "https://github.com/yt-dlp/FFmpeg-Builds/releases/download/autobuild-2026-12-27-19-04"
$pinMap = @{
    "x86_64-pc-windows-msvc" = @{
        Url     = "$ytDlpFfmpegBase/ffmpeg-N-130994-gbce9601cf5-win64-gpl.zip"
        Sha256  = "449d54661d819627b8b4a4741b29621dfdd0166410456807a60f415c807b83b5"
        Suffix  = "/bin/ffmpeg.exe"
    }
    "aarch64-pc-windows-msvc" = @{
        Url     = "$ytDlpFfmpegBase/ffmpeg-N-130994-gbce9601cf5-winarm64-gpl.zip"
        Sha256  = "3291e9a8f8b379b0edc6d701fb611308342206214985db4e64a97f9db51cf637"
        Suffix  = "/bin/ffmpeg.exe"
    }
    "aarch64-apple-darwin" = @{
        Url     = "https://ffmpeg.martin-riedl.de/download/macos/arm64/1789931890_9.0.2/ffmpeg.zip"
        Sha256  = "c8ed4c4e6978a03c485edbfe4e0a5dc2380f8a30bba5150531b31b094492d924"
        Suffix  = "/ffmpeg"
    }
    "x86_64-apple-darwin" = @{
        Url     = "https://ffmpeg.martin-riedl.de/download/macos/amd64/1789931006_9.0.2/ffmpeg.zip"
        Sha256  = "7c6b4125b191cbf773832dc51f424cf2b6bb7da43007d1e066f95909e47cacd4"
        Suffix  = "/ffmpeg"
    }
    "x86_64-unknown-linux-gnu" = @{
        Url     = "$ytDlpFfmpegBase/ffmpeg-N-130994-gbce9601cf5-linux64-gpl.tar.xz"
        Sha256  = "996d880355e04d9bc02a8fcc1e2420c7d3a9bde4541fe9f27573b0296057ecc3"
        Suffix  = "/bin/ffmpeg"
    }
}

# --- decide target triples -------------------------------------------------
if ($AllDesktop) {
    $Target = @("x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc",
                "aarch64-apple-darwin", "x86_64-apple-darwin")
}
if (-not $Target -or $Target.Count -eq 0) {
    $rustc = Get-Command rustc -ErrorAction SilentlyContinue
    if ($rustc) {
        $hostTuple = (& rustc --print host-tuple 2>$null)
        if (-not $hostTuple) {
            $hostTuple = (& rustc -vV | Select-String '^host:').ToString() -replace '^host:\s*', ''
        }
        if ($hostTuple) { $Target = @($hostTuple.Trim()) }
    }
}
if (-not $Target -or $Target.Count -eq 0) {
    switch ($env:PROCESSOR_ARCHITECTURE) {
        "ARM64" { $Target = @("aarch64-pc-windows-msvc") }
        default { $Target = @("x86_64-pc-windows-msvc") }
    }
}
# Allow comma-separated values: -Target "a,b"
$Target = @($Target | ForEach-Object { $_ -split ',' } | ForEach-Object { $_.Trim() } | Where-Object { $_ })
# universal expands to both Mac triples (Tauri requires both sidecars).
$expanded = @()
foreach ($t in $Target) {
    if ($t -eq "universal-apple-darwin") {
        $expanded += @("aarch64-apple-darwin", "x86_64-apple-darwin")
    } else {
        $expanded += $t
    }
}
$Target = $expanded

function Get-DestPath([string]$Triple) {
    if ($Triple -like "*-pc-windows-*") {
        return Join-Path $OutDir "ffmpeg-$Triple.exe"
    }
    return Join-Path $OutDir "ffmpeg-$Triple"
}

function Invoke-Download([string]$Url, [string]$Dest) {
    # Prefer curl.exe (bundled with Win10 1803+): faster and better redirects.
    $curl = Get-Command curl.exe -ErrorAction SilentlyContinue
    if ($curl) {
        & curl.exe -fsSL --retry 3 --retry-delay 2 -o $Dest $Url
        if ($LASTEXITCODE -ne 0) { throw "download failed: $Url" }
    } else {
        Invoke-WebRequest -Uri $Url -OutFile $Dest -UseBasicParsing
    }
}

# Inspect zip entries before Expand-Archive: reject path-traversal entries
# outright, and require the expected ffmpeg entry to exist exactly once.
# Returns the entry name (with "/" separators) of the expected binary.
function Test-ZipEntries([string]$Archive, [string]$Suffix) {
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $bare = $Suffix.TrimStart('/')
    $zip = [System.IO.Compression.ZipFile]::OpenRead($Archive)
    try {
        $hits = @()
        foreach ($entry in $zip.Entries) {
            $name = $entry.FullName -replace '\\', '/'
            if ($name -match '(^|/)\.\.(/|$)' -or $name.StartsWith('/') -or $name -match '^[A-Za-z]:') {
                throw "unsafe entry in archive (path traversal): $($entry.FullName)"
            }
            if ($entry.Name -and ($name -eq $bare -or $name.EndsWith($Suffix))) {
                $hits += $name
            }
        }
        if ($hits.Count -ne 1) {
            throw "expected entry $Suffix found $($hits.Count) time(s) in $Archive (must be exactly 1)"
        }
        return $hits[0]
    }
    finally {
        $zip.Dispose()
    }
}

# --- download, verify, extract ---------------------------------------------
$tmpDir = Join-Path ([IO.Path]::GetTempPath()) ("fetch-ffmpeg-" + [Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $tmpDir | Out-Null

try {
    Write-Host "ffmpeg (GPL build, pinned) -> $OutDir"

    foreach ($triple in $Target) {
        if (-not $pinMap.ContainsKey($triple)) {
            throw "unsupported target triple: $triple"
        }
        $pin = $pinMap[$triple]
        $dest = Get-DestPath $triple
        $sidecar = "$dest.sha256"

        # Skip when the placed binary and the recorded archive hash both
        # still match the current pin.
        if (-not $Force -and (Test-Path $dest) -and (Test-Path $sidecar)) {
            $recorded = ((Get-Content $sidecar -TotalCount 1) -split '\s+')
            if ($recorded.Count -ge 2 -and $recorded[1] -eq $pin.Sha256) {
                $have = (Get-FileHash -Algorithm SHA256 -Path $dest).Hash.ToLower()
                if ($have -eq $recorded[0]) {
                    Write-Host "  skip  $(Split-Path -Leaf $dest) (already matches pin)"
                    continue
                }
            }
        }

        if ($pin.Url -notlike "*.zip") {
            throw "$triple is a .tar.xz archive; use scripts/fetch-ffmpeg.sh for it"
        }

        $archiveName = Split-Path -Leaf ([Uri]$pin.Url).AbsolutePath
        $archive = Join-Path $tmpDir $archiveName
        if (-not (Test-Path $archive)) {
            Invoke-Download $pin.Url $archive
        }
        $got = (Get-FileHash -Algorithm SHA256 -Path $archive).Hash.ToLower()
        if ($got -ne $pin.Sha256) {
            throw "SHA256 mismatch for $($pin.Url)`n  expected: $($pin.Sha256)`n  actual:   $got"
        }

        $entryName = Test-ZipEntries $archive $pin.Suffix
        $extractDir = Join-Path $tmpDir ("extract-" + $triple)
        Expand-Archive -LiteralPath $archive -DestinationPath $extractDir -Force
        $extracted = Join-Path $extractDir ($entryName -replace '/', '\')
        if (-not (Test-Path $extracted) -or (Get-Item $extracted).Length -eq 0) {
            throw "extracted ffmpeg is missing or empty: $triple"
        }

        # Atomic-ish replace via a temp file in the same directory.
        $tmpDest = "$dest.tmp.$PID"
        Copy-Item -Force $extracted $tmpDest
        Move-Item -Force $tmpDest $dest
        $binarySha = (Get-FileHash -Algorithm SHA256 -Path $dest).Hash.ToLower()
        # sidecar: "<binary SHA256> <archive SHA256>" (shared with .sh)
        Set-Content -LiteralPath "$sidecar.tmp.$PID" -Value "$binarySha $($pin.Sha256)" -Encoding Ascii
        Move-Item -Force "$sidecar.tmp.$PID" $sidecar
        Write-Host "  ok    $(Split-Path -Leaf $dest)  <- $archiveName  sha256:$($binarySha.Substring(0, 16))..."
    }
    Write-Host "done: ffmpeg"
}
finally {
    Remove-Item -Recurse -Force $tmpDir -ErrorAction SilentlyContinue
}

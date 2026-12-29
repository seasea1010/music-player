<#
.SYNOPSIS
    yt-dlp official release -> Tauri externalBin layout (Windows / PowerShell).

.DESCRIPTION
    Downloads the pinned yt-dlp release from GitHub, verifies SHA256 against
    the official SHA2-256SUMS, and places binaries as
        src-tauri/binaries/yt-dlp-<target-triple>[.exe]
    (.exe goes AFTER the triple). tauri.conf.json externalBin stays
    ["binaries/yt-dlp"].

    Pinned version by default for reproducibility. Override with -Version
    or the YTDLP_VERSION environment variable. See docs/ytdlp-packaging.md.

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File scripts\fetch-ytdlp.ps1
    powershell -ExecutionPolicy Bypass -File scripts\fetch-ytdlp.ps1 -AllDesktop
    powershell -ExecutionPolicy Bypass -File scripts\fetch-ytdlp.ps1 -Target aarch64-pc-windows-msvc -Force

.NOTES
    Supported triples and official assets:
      x86_64-pc-windows-msvc    -> yt-dlp.exe        (Win10+ x64)
      aarch64-pc-windows-msvc   -> yt-dlp_arm64.exe  (Win11 ARM64)
      aarch64-apple-darwin      -> yt-dlp_macos      (universal, 10.15+)
      x86_64-apple-darwin       -> yt-dlp_macos      (same file, both names)
      universal-apple-darwin    -> expands to both Mac triples
      x86_64-unknown-linux-gnu  -> yt-dlp_linux      (dev/verify bonus)
      aarch64-unknown-linux-gnu -> yt-dlp_linux_aarch64
#>
[CmdletBinding()]
param(
    [string]$Version = $(if ($env:YTDLP_VERSION) { $env:YTDLP_VERSION } else { "2026.12.12" }),
    [string[]]$Target = @(),
    [string]$OutDir = "",
    [switch]$AllDesktop,
    [switch]$Force
)

$ErrorActionPreference = "Stop"
# Older Windows PowerShell defaults can break TLS to GitHub; force TLS 1.2+.
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

# Missing values (e.g. "-Version" with nothing after it) are rejected by
# PowerShell parameter binding itself; empty strings are checked here so
# they cannot turn into a bogus download URL or a silent host fallback.
if ([string]::IsNullOrWhiteSpace($Version)) {
    throw "-Version must not be empty"
}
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

$assetMap = @{
    "x86_64-pc-windows-msvc"    = "yt-dlp.exe"
    "aarch64-pc-windows-msvc"   = "yt-dlp_arm64.exe"
    "aarch64-apple-darwin"      = "yt-dlp_macos"
    "x86_64-apple-darwin"       = "yt-dlp_macos"
    "x86_64-unknown-linux-gnu"  = "yt-dlp_linux"
    "aarch64-unknown-linux-gnu" = "yt-dlp_linux_aarch64"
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
        return Join-Path $OutDir "yt-dlp-$Triple.exe"
    }
    return Join-Path $OutDir "yt-dlp-$Triple"
}

function Invoke-Download([string]$Url, [string]$Dest) {
    # Prefer curl.exe (bundled with Win10 1803+): faster and better redirects.
    $curl = Get-Command curl.exe -ErrorAction SilentlyContinue
    if ($curl) {
        & curl.exe -fL --retry 3 --retry-delay 2 -o $Dest $Url
        if ($LASTEXITCODE -ne 0) { throw "download failed: $Url" }
    } else {
        Invoke-WebRequest -Uri $Url -OutFile $Dest -UseBasicParsing
    }
}

# --- download and verify ---------------------------------------------------
$baseUrl = "https://github.com/yt-dlp/yt-dlp/releases/download/$Version"
$tmpDir = Join-Path ([IO.Path]::GetTempPath()) ("fetch-ytdlp-" + [Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $tmpDir | Out-Null

try {
    Write-Host "yt-dlp $Version -> $OutDir"
    $sumsPath = Join-Path $tmpDir "SHA2-256SUMS"
    Invoke-Download "$baseUrl/SHA2-256SUMS" $sumsPath

    $expected = @{}
    foreach ($line in Get-Content $sumsPath) {
        if ($line -match '^([0-9a-fA-F]{64})\s+\*?(.+)$') {
            $expected[$Matches[2].Trim()] = $Matches[1].ToLower()
        }
    }

    foreach ($triple in $Target) {
        if (-not $assetMap.ContainsKey($triple)) {
            throw "unsupported target triple: $triple"
        }
        $asset = $assetMap[$triple]
        $dest = Get-DestPath $triple
        $want = $expected[$asset]
        if (-not $want) {
            throw "SHA2-256SUMS has no entry for $asset (version $Version)"
        }

        if (-not $Force -and (Test-Path $dest)) {
            $have = (Get-FileHash -Algorithm SHA256 -Path $dest).Hash.ToLower()
            if ($have -eq $want) {
                Write-Host "  skip  $(Split-Path -Leaf $dest) (already $Version)"
                continue
            }
        }

        $tmpAsset = Join-Path $tmpDir $asset
        if (-not (Test-Path $tmpAsset)) {
            Invoke-Download "$baseUrl/$asset" $tmpAsset
        }
        $got = (Get-FileHash -Algorithm SHA256 -Path $tmpAsset).Hash.ToLower()
        if ($got -ne $want) {
            throw "SHA256 mismatch for $asset`n  expected: $want`n  actual:   $got"
        }

        # Atomic-ish replace via a temp file in the same directory.
        $tmpDest = "$dest.tmp.$PID"
        Copy-Item -Force $tmpAsset $tmpDest
        Move-Item -Force $tmpDest $dest
        Write-Host "  ok    $(Split-Path -Leaf $dest)  <- $asset  sha256:$($want.Substring(0, 16))..."
    }
    Write-Host "done: yt-dlp $Version"
}
finally {
    Remove-Item -Recurse -Force $tmpDir -ErrorAction SilentlyContinue
}

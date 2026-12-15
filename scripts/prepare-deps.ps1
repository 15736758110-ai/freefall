#!/usr/bin/env pwsh
<#
.SYNOPSIS
Download and patch .deps/webrtc-sctp for Cargo builds on Windows.
#>
param(
    [switch]$Force
)

$ErrorActionPreference = 'Stop'

$CrateName = 'webrtc-sctp'
$CrateVersion = '0.17.4'
$CrateUrl = "https://static.crates.io/crates/$CrateName/$CrateName-$CrateVersion.crate"
# Matches sha256-Y2Y+1XP2DvJubPnmzPDxNQ2roewOn8E/m1UhWc7sj5o= in flake.nix.
$CrateSha256 = '63663ed573f60ef26e6cf9e6ccf0f1350daba1ec0e9fc13f9b552159ceec8f9a'

$RootDir = Split-Path -Parent $PSScriptRoot
$DepsDir = Join-Path $RootDir '.deps'
$DestDir = Join-Path $DepsDir $CrateName
$PatchFile = Join-Path $RootDir 'reserve-stream-zero.patch'

if (-not (Test-Path $PatchFile)) {
    throw "Missing patch file: $PatchFile"
}

$GitCmd = Get-Command git -ErrorAction SilentlyContinue
if (-not $GitCmd) {
    throw 'git is required to apply reserve-stream-zero.patch (install Git for Windows)'
}

$TarCmd = Get-Command tar -ErrorAction SilentlyContinue
if (-not $TarCmd) {
    throw 'tar is required to extract the crate archive'
}

function Test-Prepared {
    $cargoToml = Join-Path $DestDir 'Cargo.toml'
    $assocMod = Join-Path $DestDir 'src/association/mod.rs'
    if (-not (Test-Path $cargoToml) -or -not (Test-Path $assocMod)) {
        return $false
    }
    $tomlText = Get-Content -Raw $cargoToml
    if (-not $tomlText.Contains("version = `"$CrateVersion`"")) {
        return $false
    }
    & git apply --reverse --check --directory $DestDir $PatchFile 2>$null
    return ($LASTEXITCODE -eq 0)
}

if (-not $Force -and (Test-Prepared)) {
    Write-Host "$DestDir is already prepared and patched ($CrateName $CrateVersion)."
    exit 0
}

$TmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("freefall-prepare-deps-" + [System.Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $TmpDir | Out-Null

try {
    $Archive = Join-Path $TmpDir "$CrateName-$CrateVersion.crate"
    Write-Host "Downloading $CrateName $CrateVersion..."
    Invoke-WebRequest -Uri $CrateUrl -OutFile $Archive -UseBasicParsing

    $ActualSha256 = (Get-FileHash -Algorithm SHA256 -Path $Archive).Hash.ToLowerInvariant()
    if ($ActualSha256 -ne $CrateSha256) {
        throw "SHA-256 mismatch for $Archive`n  expected: $CrateSha256`n  actual:   $ActualSha256"
    }

    & tar -xzf $Archive -C $TmpDir
    if ($LASTEXITCODE -ne 0) {
        throw "tar extraction failed with exit code $LASTEXITCODE"
    }

    $ExtractedDir = Join-Path $TmpDir "$CrateName-$CrateVersion"
    if (-not (Test-Path (Join-Path $ExtractedDir 'Cargo.toml'))) {
        throw "Expected extracted crate directory not found: $ExtractedDir"
    }

    Write-Host "Applying $(Split-Path -Leaf $PatchFile)..."
    Push-Location $ExtractedDir
    try {
        & git apply --whitespace=nowarn $PatchFile
        if ($LASTEXITCODE -ne 0) {
            throw "git apply failed with exit code $LASTEXITCODE"
        }
    } finally {
        Pop-Location
    }

    if (-not (Test-Path $DepsDir)) {
        New-Item -ItemType Directory -Path $DepsDir | Out-Null
    }
    if (Test-Path $DestDir) {
        Remove-Item -Recurse -Force $DestDir
    }
    Move-Item -Path $ExtractedDir -Destination $DestDir
    Write-Host "Prepared $DestDir ($CrateName $CrateVersion)."
} finally {
    if (Test-Path $TmpDir) {
        Remove-Item -Recurse -Force $TmpDir
    }
}

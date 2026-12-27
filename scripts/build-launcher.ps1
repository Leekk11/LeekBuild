<#
.SYNOPSIS
Builds the standalone offline Leek Build Windows launcher (leek_build-launcher.exe).
.DESCRIPTION
Compiles the Vite/TypeScript frontend and the Tauri Rust backend into dist\leek_build-launcher.exe.
When -CopyExistingRuntimes is passed (or when %LOCALAPPDATA%\VODKA exists and -StagePortable is set),
creates a ready-to-run offline portable folder in dist\LeekBuild with your existing vodka.exe v0.9.1
and local D3D12/DLSS/Streamline/SDL3/shader-replace runtimes.
#>
[CmdletBinding()]
param(
    [switch]$StagePortable,
    [string]$RuntimeSource = "$env:LOCALAPPDATA\VODKA"
)

$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
$launcherDir = Join-Path $repo 'launcher'
$tauriDir = Join-Path $launcherDir 'src-tauri'
$distDir = Join-Path $repo 'dist'

$cargoBin = Join-Path $env:USERPROFILE '.cargo\bin'
if (Test-Path $cargoBin) { $env:PATH = "$cargoBin;$env:PATH" }

foreach ($tool in @('node', 'npm', 'cargo', 'rustc')) {
    if (-not (Get-Command $tool -ErrorAction SilentlyContinue)) {
        throw "Required tool '$tool' was not found on PATH. Install Rust (rustup) + Visual Studio Build Tools 2022 (C++ & Windows SDK) first."
    }
}

Write-Host '==> Building Leek Build frontend (TypeScript + Vite)...'
Push-Location $launcherDir
try {
    if (-not (Test-Path 'node_modules')) {
        & npm install --no-audit --no-fund
        if ($LASTEXITCODE -ne 0) { throw 'npm install failed.' }
    }
    & npm run build
    if ($LASTEXITCODE -ne 0) { throw 'Frontend build failed.' }
} finally {
    Pop-Location
}

Write-Host '==> Building leek_build-launcher.exe (Rust / Tauri release)...'
Push-Location $tauriDir
try {
    $env:LEEK_BUILD_ID = 'dev'
    & cargo +stable build --release --bin leek_build-launcher
    if ($LASTEXITCODE -ne 0) { throw 'Cargo build of leek_build-launcher failed.' }
} finally {
    Pop-Location
}

$builtExe = Join-Path $tauriDir 'target\release\leek_build-launcher.exe'
if (-not (Test-Path $builtExe)) {
    throw "Expected binary not found at $builtExe"
}

New-Item -ItemType Directory -Force -Path $distDir | Out-Null
$outExe = Join-Path $distDir 'leek_build-launcher.exe'
Copy-Item -LiteralPath $builtExe -Destination $outExe -Force
Write-Host "Built: $outExe"

if ($StagePortable) {
    $portable = Join-Path $distDir 'LeekBuild'
    New-Item -ItemType Directory -Force -Path $portable | Out-Null
    Copy-Item -LiteralPath $builtExe -Destination (Join-Path $portable 'leek_build-launcher.exe') -Force
    if (Test-Path $RuntimeSource) {
        foreach ($item in @('vodka.exe', 'SDL3.dll', 'D3D12', 'dlss', 'dlss-int8', 'dlss-nr-compat', 'streamline', 'shader-replace')) {
            $src = Join-Path $RuntimeSource $item
            if (Test-Path $src) {
                Copy-Item -LiteralPath $src -Destination $portable -Recurse -Force
            }
        }
        Write-Host "Staged portable offline bundle with existing runtimes from $RuntimeSource -> $portable"
    } else {
        Write-Warning "RuntimeSource '$RuntimeSource' not found; staged launcher only at $portable"
    }
}

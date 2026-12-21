#requires -Version 5.1
<#
.SYNOPSIS
    Builds Rustonos for Windows and copies the executable to dist\rustonos.exe.

.DESCRIPTION
    Needs the Rust toolchain (https://rustup.rs) with the MSVC build tools
    ("Desktop development with C++" from the Visual Studio Installer).
    The first build downloads and compiles Rune, so it takes a few minutes.
#>
$ErrorActionPreference = "Stop"
Set-Location -LiteralPath $PSScriptRoot

if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    Write-Host "cargo was not found. Install Rust from https://rustup.rs and open a new terminal." -ForegroundColor Red
    exit 1
}

Write-Host "Building Rustonos (release)..." -ForegroundColor Cyan
cargo build --release --locked
if ($LASTEXITCODE -ne 0) {
    Write-Host "Build failed." -ForegroundColor Red
    exit $LASTEXITCODE
}

$exe = Join-Path $PSScriptRoot "target\release\rustonos.exe"
if (-not (Test-Path -LiteralPath $exe)) {
    Write-Host "Build finished but $exe was not produced." -ForegroundColor Red
    exit 1
}

$dist = Join-Path $PSScriptRoot "dist"
New-Item -ItemType Directory -Force -Path $dist | Out-Null
$out = Join-Path $dist "rustonos.exe"
Copy-Item -LiteralPath $exe -Destination $out -Force

Write-Host ""
Write-Host "Built $out" -ForegroundColor Green
Write-Host "Run it, then allow Rustonos on Private networks in the Windows Firewall prompt."
Write-Host "Your PC and your Sonos speakers must be on the same Wi-Fi network."

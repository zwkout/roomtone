# Build Roomtone and install it to %LOCALAPPDATA%\Programs\Roomtone, then start it.
#
#   powershell -ExecutionPolicy Bypass -File scripts\install.ps1
#   powershell -ExecutionPolicy Bypass -File scripts\install.ps1 -NoStart
#
# NOTE: keep this file ASCII-only. Windows PowerShell 5.1 reads a .ps1 without
# a BOM in the system ANSI codepage (cp932 here), so UTF-8 Japanese would break.

param([switch]$NoStart)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$dest = Join-Path $env:LOCALAPPDATA 'Programs\Roomtone'
# Before the rename the app was called SonosMod and lived here
$oldDest = Join-Path $env:LOCALAPPDATA 'Programs\SonosMod'

$cargo = (Get-Command cargo -ErrorAction SilentlyContinue).Source
if (-not $cargo) { $cargo = Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe' }
if (-not (Test-Path $cargo)) { throw "Rust not found. Run: winget install Rustlang.Rustup" }

& $cargo build --release --manifest-path (Join-Path $root 'Cargo.toml')
if ($LASTEXITCODE -ne 0) { throw "build failed ($LASTEXITCODE)" }

# The running exe is locked, so stop the installed copy (and the old SonosMod) first.
$running = Get-Process Roomtone, SonosMod -ErrorAction SilentlyContinue |
    Where-Object { $_.Path -and ($_.Path.StartsWith($dest, [StringComparison]::OrdinalIgnoreCase) -or
                                 $_.Path.StartsWith($oldDest, [StringComparison]::OrdinalIgnoreCase)) }
if ($running) {
    Write-Host "Stopping running app..."
    $running | Stop-Process -Force
    $running | Wait-Process -Timeout 10 -ErrorAction SilentlyContinue
}

New-Item -ItemType Directory -Force $dest | Out-Null
Copy-Item (Join-Path $root 'target\release\Roomtone.exe') (Join-Path $dest 'Roomtone.exe') -Force

# The old install only ever held our own SonosMod.exe (and a .pdb), so it is safe to remove.
if (Test-Path $oldDest) {
    Remove-Item (Join-Path $oldDest 'SonosMod.exe'), (Join-Path $oldDest 'SonosMod.pdb') -ErrorAction SilentlyContinue
    if (-not (Get-ChildItem $oldDest -Force)) { Remove-Item $oldDest }
}

Write-Host "Installed: $dest\Roomtone.exe"
if (-not $NoStart) { Start-Process (Join-Path $dest 'Roomtone.exe') }

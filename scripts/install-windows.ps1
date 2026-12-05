<#
.SYNOPSIS
  Install or safely update WING PhotoVault (CLI + Desktop UI) into the current user's local app directory.
  No Administrator privileges required.

.DESCRIPTION
  Deploys production binaries into:
    %LOCALAPPDATA%\WING-PhotoVault\bin\wingpv.exe
    %LOCALAPPDATA%\WING-PhotoVault\bin\wingpv-mini-ui.exe
  Standard production directories (isolated from the dev repository):
    %LOCALAPPDATA%\WING-PhotoVault\config\wing-photovault.toml
    %LOCALAPPDATA%\WING-PhotoVault\data\wing-photovault.db
    %LOCALAPPDATA%\WING-PhotoVault\backups\

  Before replacing binaries, any existing production DB is automatically snapshotted via `wingpv db backup`.

.PARAMETER SkipBuild
  Skip `cargo build --release` and install already-built binaries from target/release.

.PARAMETER NoPath
  Do not add the install bin directory to the user PATH.

.PARAMETER NoStartMenu
  Do not create a Start Menu shortcut for WING PhotoVault UI.

.PARAMETER SkipUi
  Install only `wingpv.exe` (skip building/installing `wingpv-mini-ui.exe`).
#>
[CmdletBinding()]
param(
    [switch]$SkipBuild,
    [switch]$NoPath,
    [switch]$NoStartMenu,
    [switch]$SkipUi
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$AppRoot = Join-Path $env:LOCALAPPDATA "WING-PhotoVault"
$BinDir = Join-Path $AppRoot "bin"
$ConfigDir = Join-Path $AppRoot "config"
$DataDir = Join-Path $AppRoot "data"
$BackupDir = Join-Path $AppRoot "backups"

$ProdCli = Join-Path $BinDir "wingpv.exe"
$ProdUi = Join-Path $BinDir "wingpv-mini-ui.exe"
$ProdConfig = Join-Path $ConfigDir "wing-photovault.toml"

Write-Host "=== WING PhotoVault Windows Installer / Updater ===" -ForegroundColor Cyan
Write-Host "Repository : $RepoRoot"
Write-Host "Install to : $AppRoot"
Write-Host ""

# 1. Check running production processes under $BinDir
$running = Get-Process -Name "wingpv", "wingpv-mini-ui" -ErrorAction SilentlyContinue | Where-Object {
    try { $_.Path -and $_.Path.StartsWith($BinDir, [System.StringComparison]::OrdinalIgnoreCase) } catch { $false }
}
if ($running) {
    Write-Error "Production WING PhotoVault process(es) are currently running from '$BinDir'. Close them and re-run this script."
    exit 1
}

# 2. Ensure directory structure
foreach ($d in @($BinDir, $ConfigDir, $DataDir, $BackupDir)) {
    New-Item -ItemType Directory -Force -Path $d | Out-Null
}

# 3. Auto-backup existing production DB before updating binaries
if ((Test-Path $ProdCli) -and (Test-Path $ProdConfig)) {
    Write-Host "[1/4] Taking automatic WAL-safe snapshot of existing production DB..." -ForegroundColor Yellow
    & $ProdCli --config $ProdConfig db backup
    if ($LASTEXITCODE -ne 0) {
        # Fallback for upgrading from pre-v0.2 binaries where the command was `db-backup`
        & $ProdCli --config $ProdConfig db-backup
    }
    if ($LASTEXITCODE -ne 0) {
        Write-Warning "Automatic pre-update db backup returned exit code $LASTEXITCODE (DB may not be initialized yet). Continuing."
    }
} else {
    Write-Host "[1/4] No existing production DB/config detected (fresh install)." -ForegroundColor Gray
}

# 4. Build release binaries unless -SkipBuild
if (-not $SkipBuild) {
    Write-Host "[2/4] Building release CLI (wingpv)..." -ForegroundColor Yellow
    Push-Location $RepoRoot
    try {
        cargo build --release -p wing-photovault-cli
        if ($LASTEXITCODE -ne 0) { throw "cargo build (cli) failed" }

        if (-not $SkipUi) {
            Write-Host "[2/4] Building release Desktop UI (wingpv-mini-ui)..." -ForegroundColor Yellow
            cargo build --release --manifest-path (Join-Path $RepoRoot "tools\wingpv-mini-ui\Cargo.toml")
            if ($LASTEXITCODE -ne 0) { throw "cargo build (mini-ui) failed" }
        }
    } finally {
        Pop-Location
    }
} else {
    Write-Host "[2/4] Skipping cargo build (-SkipBuild)." -ForegroundColor Gray
}

$BuiltCli = Join-Path $RepoRoot "target\release\wingpv.exe"
$BuiltUi = Join-Path $RepoRoot "tools\wingpv-mini-ui\target\release\wingpv-mini-ui.exe"

if (-not (Test-Path $BuiltCli)) {
    throw "Built CLI binary not found: $BuiltCli"
}

# 5. Copy binaries into production bin/
Write-Host "[3/4] Installing binaries to $BinDir..." -ForegroundColor Yellow
Copy-Item -Force $BuiltCli $ProdCli
if (-not $SkipUi) {
    if (-not (Test-Path $BuiltUi)) {
        throw "Built UI binary not found: $BuiltUi"
    }
    Copy-Item -Force $BuiltUi $ProdUi
}

# 6. User PATH registration (idempotent)
if (-not $NoPath) {
    $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
    $segments = @()
    if ($userPath) { $segments = $userPath -split ';' | Where-Object { $_ -ne '' } }
    if (-not ($segments | Where-Object { $_.TrimEnd('\') -ieq $BinDir.TrimEnd('\') })) {
        $newPath = (($segments + $BinDir) -join ';')
        [Environment]::SetEnvironmentVariable("Path", $newPath, "User")
        Write-Host "Added '$BinDir' to User PATH (restart terminal to take effect)." -ForegroundColor Green
    }
}

# 7. Start Menu shortcut (idempotent)
if ((-not $NoStartMenu) -and (-not $SkipUi) -and (Test-Path $ProdUi)) {
    $StartMenuDir = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs"
    $ShortcutPath = Join-Path $StartMenuDir "WING PhotoVault.lnk"
    $wsh = New-Object -ComObject WScript.Shell
    $sc = $wsh.CreateShortcut($ShortcutPath)
    $sc.TargetPath = $ProdUi
    $sc.WorkingDirectory = $AppRoot
    $sc.Description = "WING PhotoVault — Photo Asset Manager"
    $sc.Save()
    Write-Host "Start Menu shortcut updated: $ShortcutPath" -ForegroundColor Green
}

# 8. Smoke check
Write-Host "[4/4] Verifying installed binary..." -ForegroundColor Yellow
& $ProdCli --version
if ($LASTEXITCODE -ne 0) { throw "Verification failed for $ProdCli" }

if (Test-Path $ProdConfig) {
    & $ProdCli --config $ProdConfig db status
} else {
    Write-Host ""
    Write-Host "Next step for first-time production setup:" -ForegroundColor Cyan
    Write-Host "  1. Launch 'WING PhotoVault' from the Start Menu, or run:"
    Write-Host "     wingpv --config `"$ProdConfig`" setup"
    Write-Host "  2. Set general.db_path = `"$($DataDir -replace '\\', '/')/wing-photovault.db`""
    Write-Host "  3. To copy an existing DB safely into production:"
    Write-Host "     wingpv db backup `"$DataDir\wing-photovault.db`""
}

Write-Host "`nDone." -ForegroundColor Green

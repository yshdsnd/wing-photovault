<#
.SYNOPSIS
  Create an isolated blind-test workspace for WING PhotoVault without exposing source code.

.DESCRIPTION
  Copies only the compiled `wingpv.exe` binary, user-facing documentation, and the
  blind-test mission sheet into `-TargetDir` so an AI operator (e.g., Codex) can test
  the CLI strictly from docs and `--help` output.

.PARAMETER TargetDir
  Destination directory for the isolated blind-test workspace (recommended: outside this repo).

.PARAMETER Build
  Run `cargo build --release -p wing-photovault-cli` before copying the binary.

.PARAMETER BinaryPath
  Optional explicit path to `wingpv.exe`. If omitted, searches `target/release/wingpv.exe`
  then `target/debug/wingpv.exe`.

.PARAMETER Force
  Overwrite existing `BLIND_TEST_MISSION.md` if it already exists in `-TargetDir`.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$TargetDir,

    [switch]$Build,

    [string]$BinaryPath,

    [switch]$Force
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path

Write-Host "=== WING PhotoVault Blind-Test Workspace Stager ===" -ForegroundColor Cyan
Write-Host "Repository : $RepoRoot"
Write-Host "TargetDir  : $TargetDir"
Write-Host ""

# 1. Optionally build release binary
if ($Build) {
    Write-Host "[1/4] Building wing-photovault-cli (release)..." -ForegroundColor Yellow
    Push-Location $RepoRoot
    try {
        & cargo build --release -p wing-photovault-cli
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build failed with exit code $LASTEXITCODE"
        }
    } finally {
        Pop-Location
    }
}

# 2. Locate wingpv.exe
if (-not $BinaryPath) {
    $releaseBin = Join-Path $RepoRoot "target\release\wingpv.exe"
    $debugBin = Join-Path $RepoRoot "target\debug\wingpv.exe"
    if (Test-Path $releaseBin) {
        $BinaryPath = $releaseBin
    } elseif (Test-Path $debugBin) {
        $BinaryPath = $debugBin
    } else {
        throw "wingpv.exe not found in target\release or target\debug. Re-run with -Build or specify -BinaryPath."
    }
}
$ResolvedBin = (Resolve-Path $BinaryPath).Path

# 3. Create target directories
Write-Host "[2/4] Preparing isolated workspace directories..." -ForegroundColor Yellow
$null = New-Item -ItemType Directory -Path $TargetDir -Force
$ResolvedTarget = (Resolve-Path $TargetDir).Path

if ($ResolvedTarget.StartsWith($RepoRoot, [System.StringComparison]::OrdinalIgnoreCase)) {
    Write-Warning "TargetDir is inside the source repository! For a true blind test, place TargetDir outside '$RepoRoot'."
}

$subDirs = @("docs", "data", "mock-card", "quarantine-box", "work-export")
foreach ($sub in $subDirs) {
    $null = New-Item -ItemType Directory -Path (Join-Path $ResolvedTarget $sub) -Force
}

# 4. Copy binary and user-facing docs ONLY (never source code, STATUS.md, or GEMINI.md)
Write-Host "[3/4] Copying wingpv.exe and user-facing docs..." -ForegroundColor Yellow
Copy-Item -Path $ResolvedBin -Destination (Join-Path $ResolvedTarget "wingpv.exe") -Force

$userDocs = @(
    "docs\AI_OPERATOR_GUIDE.md",
    "docs\GUIDE.md",
    "docs\CLI.md",
    "docs\RECOVERY.md",
    "docs\nas-local-scan-freebsd.md",
    "docs\templates\USER_VAULT_AGENTS.md"
)
foreach ($relDoc in $userDocs) {
    $srcDoc = Join-Path $RepoRoot $relDoc
    if (Test-Path $srcDoc) {
        $destDoc = Join-Path $ResolvedTarget $relDoc
        $null = New-Item -ItemType Directory -Path (Split-Path -Parent $destDoc) -Force
        Copy-Item -LiteralPath $srcDoc -Destination $destDoc -Force
        Write-Host "  copied $relDoc"
    } else {
        Write-Warning "Doc not found (skipped): $srcDoc"
    }
}

# 5. Copy mission sheet
Write-Host "[4/4] Installing BLIND_TEST_MISSION.md..." -ForegroundColor Yellow
$missionSrc = Join-Path $RepoRoot "docs\development\testing\templates\BLIND_TEST_MISSION.md"
$missionDst = Join-Path $ResolvedTarget "BLIND_TEST_MISSION.md"
if (-not (Test-Path $missionSrc)) {
    throw "Mission sheet template not found: $missionSrc"
}
if ((Test-Path $missionDst) -and (-not $Force)) {
    Write-Host "  kept existing BLIND_TEST_MISSION.md (use -Force to overwrite)" -ForegroundColor DarkYellow
} else {
    Copy-Item -Path $missionSrc -Destination $missionDst -Force
    Write-Host "  copied BLIND_TEST_MISSION.md"
}

Write-Host ""
Write-Host "Blind-test workspace is ready: $ResolvedTarget" -ForegroundColor Green
Write-Host "Next steps:"
Write-Host "  1. Copy 50-200 sample photos (RAW+JPEG+XMP+Video) into '$ResolvedTarget\mock-card'."
Write-Host "  2. Edit section 1 of '$ResolvedTarget\BLIND_TEST_MISSION.md' with your test storage paths."
Write-Host "  3. Take a baseline snapshot with scripts\blind-test-verify.ps1 -Mode Snapshot."
Write-Host "  4. Start Codex with '$ResolvedTarget' as its working directory."

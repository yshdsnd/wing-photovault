<#
.SYNOPSIS
  Package a self-contained ZIP kit for running WING PhotoVault blind tests on another machine.

.DESCRIPTION
  Bundles:
    - wingpv.exe (compiled CLI binary)
    - User-facing guides and the vault instructions template
    - Codex mission sheet template (templates/BLIND_TEST_MISSION.md)
    - Host operator guide (BLIND_TEST_GUIDE.md)
    - Remote setup & verification scripts (tools/blind-test-init.ps1, tools/blind-test-verify.ps1)
    - Optional real-photo test corpus (corpus/, auto-detected from $env:WINGPV_TEST_CORPUS or D:\wingpv-test-corpus)

  No source code, Cargo files, or internal developer docs (STATUS.md, GEMINI.md) are included.

.PARAMETER OutZip
  Output ZIP file path (default: `<RepoRoot>\dist\wingpv-blind-test-YYYYMMDD-HHmmss.zip`).

.PARAMETER Build
  Run `cargo build --release -p wing-photovault-cli` before packaging.

.PARAMETER BinaryPath
  Optional explicit path to `wingpv.exe`. Defaults to `target\release\wingpv.exe` then `target\debug\wingpv.exe`.

.PARAMETER CorpusDir
  Path to the sample corpus directory. Defaults to `$env:WINGPV_TEST_CORPUS` or `D:\wingpv-test-corpus` if present.

.PARAMETER NoCorpus
  Exclude the test corpus from the ZIP (creates a lightweight binary + docs + scripts kit).

.PARAMETER KeepStagingDir
  Keep the temporary staging directory after creating the ZIP (for inspection).
#>
[CmdletBinding()]
param(
    [string]$OutZip,
    [switch]$Build,
    [string]$BinaryPath,
    [string]$CorpusDir,
    [switch]$NoCorpus,
    [switch]$KeepStagingDir
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).ProviderPath
$timestamp = Get-Date -Format "yyyyMMdd-HHmmss"

if (-not $OutZip) {
    $distDir = Join-Path $RepoRoot "dist"
    $null = New-Item -ItemType Directory -Path $distDir -Force
    $OutZip = Join-Path $distDir "wingpv-blind-test-$timestamp.zip"
} else {
    $outParent = Split-Path -Parent $OutZip
    if ($outParent -and (-not (Test-Path -LiteralPath $outParent))) {
        $null = New-Item -ItemType Directory -Path $outParent -Force
    }
}

Write-Host "=== WING PhotoVault Blind-Test ZIP Packager ===" -ForegroundColor Cyan
Write-Host "Repository : $RepoRoot"
Write-Host "Output ZIP : $OutZip"
Write-Host ""

# 1. Optional release build
if ($Build) {
    Write-Host "[1/5] Building wing-photovault-cli (release)..." -ForegroundColor Yellow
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
    if (Test-Path -LiteralPath $releaseBin) {
        $BinaryPath = $releaseBin
    } elseif (Test-Path -LiteralPath $debugBin) {
        $BinaryPath = $debugBin
    } else {
        throw "wingpv.exe not found in target\release or target\debug. Re-run with -Build or specify -BinaryPath."
    }
}
$ResolvedBin = (Resolve-Path -LiteralPath $BinaryPath).ProviderPath

# 3. Resolve optional corpus directory
$ResolvedCorpus = $null
if (-not $NoCorpus) {
    if ($CorpusDir) {
        if (-not (Test-Path -LiteralPath $CorpusDir)) {
            throw "Specified -CorpusDir does not exist: $CorpusDir"
        }
        $ResolvedCorpus = (Resolve-Path -LiteralPath $CorpusDir).ProviderPath
    } elseif ($env:WINGPV_TEST_CORPUS -and (Test-Path -LiteralPath $env:WINGPV_TEST_CORPUS)) {
        $ResolvedCorpus = (Resolve-Path -LiteralPath $env:WINGPV_TEST_CORPUS).ProviderPath
    } elseif (Test-Path -LiteralPath "D:\wingpv-test-corpus") {
        $ResolvedCorpus = (Resolve-Path -LiteralPath "D:\wingpv-test-corpus").ProviderPath
    } else {
        Write-Warning "No test corpus found (checked WINGPV_TEST_CORPUS and D:\wingpv-test-corpus). Packaging without corpus."
    }
}

# 4. Populate clean staging directory
$StageDir = Join-Path ([System.IO.Path]::GetTempPath()) ("wingpv-blind-kit-" + $timestamp + "-" + [System.Guid]::NewGuid().ToString("N").Substring(0, 6))
Write-Host "[2/5] Staging package files in $StageDir..." -ForegroundColor Yellow

try {
    foreach ($sub in @("docs", "templates", "tools")) {
        $null = New-Item -ItemType Directory -Path (Join-Path $StageDir $sub) -Force
    }

    # Binary
    Copy-Item -LiteralPath $ResolvedBin -Destination (Join-Path $StageDir "wingpv.exe") -Force
    Write-Host "  + wingpv.exe ($ResolvedBin)"

    # User-facing docs ONLY
    $userDocs = @(
        "docs\AI_OPERATOR_GUIDE.md",
        "docs\GUIDE.md",
        "docs\CLI.md",
        "docs\RECOVERY.md",
        "docs\nas-local-scan-freebsd.md",
        "docs\templates\USER_VAULT_AGENTS.md"
    )
    foreach ($relDoc in $userDocs) {
        $src = Join-Path $RepoRoot $relDoc
        if (Test-Path -LiteralPath $src) {
            $destDoc = Join-Path $StageDir $relDoc
            $null = New-Item -ItemType Directory -Path (Split-Path -Parent $destDoc) -Force
            Copy-Item -LiteralPath $src -Destination $destDoc -Force
            Write-Host "  + $relDoc"
        } else {
            Write-Warning "Missing user doc (skipped): $src"
        }
    }

    # Host guide, host-only answer key, editable env config, & mission template
    Copy-Item -LiteralPath (Join-Path $RepoRoot "docs\development\testing\BLIND_TEST_GUIDE.md") -Destination (Join-Path $StageDir "BLIND_TEST_GUIDE.md") -Force
    Copy-Item -LiteralPath (Join-Path $RepoRoot "docs\development\testing\BLIND_TEST_ANSWER_KEY.md") -Destination (Join-Path $StageDir "BLIND_TEST_ANSWER_KEY.md") -Force
    Copy-Item -LiteralPath (Join-Path $RepoRoot "docs\development\testing\templates\test-env.psd1") -Destination (Join-Path $StageDir "test-env.psd1") -Force
    Copy-Item -LiteralPath (Join-Path $RepoRoot "docs\development\testing\templates\BLIND_TEST_MISSION.md") -Destination (Join-Path $StageDir "templates\BLIND_TEST_MISSION.md") -Force
    Write-Host "  + BLIND_TEST_GUIDE.md"
    Write-Host "  + BLIND_TEST_ANSWER_KEY.md (host-only)"
    Write-Host "  + test-env.psd1 (edit drive/SMB paths here BEFORE running init)"
    Write-Host "  + templates\BLIND_TEST_MISSION.md"

    # Host scripts
    Copy-Item -LiteralPath (Join-Path $RepoRoot "scripts\blind-test-init.ps1") -Destination (Join-Path $StageDir "tools\blind-test-init.ps1") -Force
    Copy-Item -LiteralPath (Join-Path $RepoRoot "scripts\blind-test-verify.ps1") -Destination (Join-Path $StageDir "tools\blind-test-verify.ps1") -Force
    Write-Host "  + tools\blind-test-init.ps1"
    Write-Host "  + tools\blind-test-verify.ps1"

    # Optional corpus
    $corpusCount = 0
    if ($ResolvedCorpus) {
        Write-Host "[3/5] Copying test corpus from $ResolvedCorpus..." -ForegroundColor Yellow
        $corpusDst = Join-Path $StageDir "corpus"
        Copy-Item -LiteralPath $ResolvedCorpus -Destination $corpusDst -Recurse -Force
        $corpusCount = @(Get-ChildItem -LiteralPath $corpusDst -File -Recurse).Count
        Write-Host "  + corpus/ ($corpusCount files)" -ForegroundColor Green
    } else {
        Write-Host "[3/5] Skipping corpus (not included)." -ForegroundColor DarkYellow
    }

    # Package metadata (no source details)
    Write-Host "[4/5] Writing PACKAGE_INFO.txt..." -ForegroundColor Yellow
    $cliVersion = "unknown"
    try {
        $vOut = & $ResolvedBin --version 2>&1
        if ($LASTEXITCODE -eq 0) { $cliVersion = ($vOut -join " ").Trim() }
    } catch {}

    $gitRev = "unknown"
    try {
        Push-Location $RepoRoot
        $gOut = & git rev-parse --short HEAD 2>&1
        if ($LASTEXITCODE -eq 0) { $gitRev = ($gOut -join "").Trim() }
    } catch {} finally {
        Pop-Location
    }

    $infoLines = @(
        "WING PhotoVault Blind-Test Kit",
        "PackagedAtUtc : $((Get-Date).ToUniversalTime().ToString('o'))",
        "CliVersion    : $cliVersion",
        "GitCommit     : $gitRev",
        "CorpusFiles   : $corpusCount",
        "",
        "Quick Start on Target Machine:",
        "  1. Extract this ZIP to a folder (e.g. C:\work\wingpv-kit).",
        "  2. Edit 'test-env.psd1' in this folder and fill in your drive letters / SMB paths",
        "     (MockCardRoot, HotRoot, WarmRoot, ArchiveRoot, BackupManagedRoot, BackupExternalRoot).",
        "  3. Run:",
        "     powershell -ExecutionPolicy Bypass -File .\tools\blind-test-init.ps1",
        "     -> Distributes corpus to each drive, fills in codex-workspace\BLIND_TEST_MISSION.md,",
        "        and takes the baseline snapshot automatically.",
        "  4. Open Codex strictly inside the generated 'codex-workspace' folder."
    )
    [System.IO.File]::WriteAllText((Join-Path $StageDir "PACKAGE_INFO.txt"), ($infoLines -join "`r`n"), [System.Text.UTF8Encoding]::new($false))

    # 5. Create ZIP archive
    Write-Host "[5/5] Creating ZIP archive..." -ForegroundColor Yellow
    if (Test-Path -LiteralPath $OutZip) {
        Remove-Item -LiteralPath $OutZip -Force
    }
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    [System.IO.Compression.ZipFile]::CreateFromDirectory($StageDir, $OutZip, [System.IO.Compression.CompressionLevel]::Optimal, $false)

    $zipInfo = Get-Item -LiteralPath $OutZip
    $sizeMb = [Math]::Round($zipInfo.Length / 1MB, 2)
    Write-Host ""
    Write-Host "Package created successfully!" -ForegroundColor Green
    Write-Host "  ZIP Path : $($zipInfo.FullName)"
    Write-Host "  ZIP Size : $sizeMb MB"
    Write-Host "  Corpus   : $corpusCount file(s)"
} finally {
    if (-not $KeepStagingDir -and (Test-Path -LiteralPath $StageDir)) {
        Remove-Item -LiteralPath $StageDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}

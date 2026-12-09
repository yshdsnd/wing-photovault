<#
.SYNOPSIS
  Initialize an isolated blind-test workspace on the target test machine from an extracted kit.

.DESCRIPTION
  Reads target drive / SMB share paths from `test-env.psd1` in the kit root (command-line
  parameters override values in `test-env.psd1`; empty values fall back to local directories).

  It then:
    1. Creates a clean Codex workspace (`codex-workspace/`) containing ONLY `wingpv.exe`,
       user-facing docs, and `BLIND_TEST_MISSION.md` (with concrete paths filled in).
    2. Distributes the read-only sample corpus (`corpus/`) to MockCardRoot and the test storages.
    3. Takes the baseline invariant snapshot (`baseline-snapshot.json`).
    4. Generates a one-click `verify-after-test.ps1` post-test checker.

.PARAMETER EnvFile
  Path to the environment definition file (default: `<KitRoot>\test-env.psd1` if present).

.PARAMETER WorkspaceDir
  Directory where Codex will run (default: `<KitRoot>\codex-workspace`).

.PARAMETER MockCardRoot
  Path for the mock SD card (`import` source; receives `corpus\2026\*`).
  Defaults to `<WorkspaceDir>\mock-card`.

.PARAMETER HotRoot
  Path for `ssd_hot` storage (default: `<KitRoot>\storages\ssd_hot`).

.PARAMETER WarmRoot
  Path for `ssd_warm` storage (default: `<KitRoot>\storages\ssd_warm`).

.PARAMETER ArchiveRoot
  Path for `hdd_archive` storage (default: `<KitRoot>\storages\hdd_archive`).

.PARAMETER BackupManagedRoot
  Path for `nas_backup` storage (default: `<KitRoot>\storages\nas_backup`).

.PARAMETER BackupExternalRoot
  Path for `nas_ext_ro` read-only external backup storage (default: `<KitRoot>\storages\nas_ext_ro`).

.PARAMETER CorpusDir
  Optional override path to the real-photo corpus (default: `<KitRoot>\corpus`).

.PARAMETER Force
  Overwrite an existing `BLIND_TEST_MISSION.md`.
#>
[CmdletBinding()]
param(
    [string]$EnvFile,
    [string]$WorkspaceDir,
    [string]$MockCardRoot,
    [string]$HotRoot,
    [string]$WarmRoot,
    [string]$ArchiveRoot,
    [string]$BackupManagedRoot,
    [string]$BackupExternalRoot,
    [string]$CorpusDir,
    [switch]$Force
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$KitRoot = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot "..")).ProviderPath

# Load test-env.psd1 if available (CLI parameters always take precedence)
if (-not $EnvFile) {
    $defaultEnv = Join-Path $KitRoot "test-env.psd1"
    if (Test-Path -LiteralPath $defaultEnv) {
        $EnvFile = $defaultEnv
    }
}

$envData = @{}
if ($EnvFile) {
    if (-not (Test-Path -LiteralPath $EnvFile)) {
        throw "EnvFile not found: $EnvFile"
    }
    $envData = Import-PowerShellDataFile -Path $EnvFile
}

function Resolve-Setting {
    param(
        [string]$CliValue,
        [hashtable]$Data,
        [string]$Key,
        [string]$DefaultValue
    )
    if ($CliValue -and $CliValue.Trim() -ne "") { return $CliValue.Trim() }
    if ($Data.ContainsKey($Key) -and $Data[$Key] -and ([string]$Data[$Key]).Trim() -ne "") {
        return ([string]$Data[$Key]).Trim()
    }
    return $DefaultValue
}

function Ensure-Directory {
    param(
        [Parameter(Mandatory = $true)]
        [string]$Path,
        [switch]$AllowExistingReadOnly
    )
    if (Test-Path -LiteralPath $Path) {
        return (Resolve-Path -LiteralPath $Path).ProviderPath
    }
    if ($AllowExistingReadOnly) {
        throw "Path does not exist or is unreachable: $Path"
    }
    $null = New-Item -ItemType Directory -Path $Path -Force
    return (Resolve-Path -LiteralPath $Path).ProviderPath
}

$WorkspaceDir       = Resolve-Setting $WorkspaceDir       $envData "WorkspaceDir"       (Join-Path $KitRoot "codex-workspace")
$HotRoot            = Resolve-Setting $HotRoot            $envData "HotRoot"            (Join-Path $KitRoot "storages\ssd_hot")
$WarmRoot           = Resolve-Setting $WarmRoot           $envData "WarmRoot"           (Join-Path $KitRoot "storages\ssd_warm")
$ArchiveRoot        = Resolve-Setting $ArchiveRoot        $envData "ArchiveRoot"        (Join-Path $KitRoot "storages\hdd_archive")
$BackupManagedRoot  = Resolve-Setting $BackupManagedRoot  $envData "BackupManagedRoot"  (Join-Path $KitRoot "storages\nas_backup")
$BackupExternalRoot = Resolve-Setting $BackupExternalRoot $envData "BackupExternalRoot" (Join-Path $KitRoot "storages\nas_ext_ro")
if (-not $CorpusDir) { $CorpusDir = Join-Path $KitRoot "corpus" }

$VerifyScript = Join-Path $PSScriptRoot "blind-test-verify.ps1"
$BinSrc = Join-Path $KitRoot "wingpv.exe"
$DocsSrc = Join-Path $KitRoot "docs"
$MissionTemplate = Join-Path $KitRoot "templates\BLIND_TEST_MISSION.md"

if (-not (Test-Path -LiteralPath $BinSrc)) {
    throw "wingpv.exe not found in kit root: $BinSrc"
}
if (-not (Test-Path -LiteralPath $MissionTemplate)) {
    throw "Mission template not found: $MissionTemplate"
}

$ResolvedWs = Ensure-Directory -Path $WorkspaceDir
$MockCardRoot = Resolve-Setting $MockCardRoot $envData "MockCardRoot" (Join-Path $ResolvedWs "mock-card")

Write-Host "=== WING PhotoVault Blind-Test Remote Initializer ===" -ForegroundColor Cyan
if ($EnvFile) { Write-Host "EnvFile            : $EnvFile" }
Write-Host "KitRoot            : $KitRoot"
Write-Host "Codex Workspace    : $ResolvedWs"
Write-Host "MockCardRoot       : $MockCardRoot"
Write-Host "ssd_hot            : $HotRoot"
Write-Host "ssd_warm           : $WarmRoot"
Write-Host "hdd_archive        : $ArchiveRoot"
Write-Host "nas_backup         : $BackupManagedRoot"
Write-Host "nas_ext_ro (RO)    : $BackupExternalRoot"
Write-Host ""

# 1. Create clean Codex workspace and storage directories
Write-Host "[1/5] Preparing workspace and storage directories..." -ForegroundColor Yellow
$ResolvedMockCard      = Ensure-Directory -Path $MockCardRoot
$ResolvedHot           = Ensure-Directory -Path $HotRoot
$ResolvedWarm          = Ensure-Directory -Path $WarmRoot
$ResolvedArchive       = Ensure-Directory -Path $ArchiveRoot
$ResolvedBackupManaged = Ensure-Directory -Path $BackupManagedRoot
$ResolvedBackupExt     = Ensure-Directory -Path $BackupExternalRoot

foreach ($sub in @("docs", "data", "work-export")) {
    $null = Ensure-Directory -Path (Join-Path $ResolvedWs $sub)
}

# 2. Copy binary and user-facing docs ONLY into Codex workspace
Write-Host "[2/5] Installing wingpv.exe and user-facing docs into WorkspaceDir..." -ForegroundColor Yellow
Copy-Item -LiteralPath $BinSrc -Destination (Join-Path $ResolvedWs "wingpv.exe") -Force
if (Test-Path -LiteralPath $DocsSrc) {
    Copy-Item -Path (Join-Path $DocsSrc "*") -Destination (Join-Path $ResolvedWs "docs") -Recurse -Force
}

# 3. Distribute sample corpus (read-only copy; corpus itself is never modified)
Write-Host "[3/5] Distributing test corpus across drives/storages..." -ForegroundColor Yellow
$copiedCount = 0
if (Test-Path -LiteralPath $CorpusDir) {
    $ResolvedCorpus = (Resolve-Path -LiteralPath $CorpusDir).ProviderPath.TrimEnd('\', '/')
    $corpusFiles = @(Get-ChildItem -LiteralPath $ResolvedCorpus -File -Recurse)
    foreach ($f in $corpusFiles) {
        $rel = $f.FullName.Substring($ResolvedCorpus.Length).TrimStart('\', '/')
        $relSlash = $rel -replace '\\', '/'
        $destTargets = @()

        if ($relSlash.StartsWith("2026/")) {
            # Put 2026/* on MockCardRoot so Codex tests `import` into ssd_hot
            $destTargets += @{ Root = $ResolvedMockCard; IsExtRo = $false }
        } elseif ($relSlash.StartsWith("2025/")) {
            # Put 2025/* (RAW + JPG + Enhanced DNG) into ssd_warm
            $destTargets += @{ Root = $ResolvedWarm; IsExtRo = $false }
        } elseif ($relSlash.StartsWith("2011/")) {
            # Put 2011/* into both hdd_archive and nas_ext_ro (read_only external backup)
            $destTargets += @{ Root = $ResolvedArchive; IsExtRo = $false }
            $destTargets += @{ Root = $ResolvedBackupExt; IsExtRo = $true }
        } elseif ($relSlash.StartsWith("2024/") -or $relSlash.StartsWith("2020/")) {
            $destTargets += @{ Root = $ResolvedArchive; IsExtRo = $false }
        } else {
            # Any extra custom sample files go to MockCardRoot
            $destTargets += @{ Root = $ResolvedMockCard; IsExtRo = $false }
        }

        foreach ($target in $destTargets) {
            $dstFile = Join-Path $target.Root $rel
            if ($target.IsExtRo -and (Test-Path -LiteralPath $dstFile)) {
                # Already pre-populated on read-only external share; keep as-is
                continue
            }
            try {
                $dstParent = Split-Path -Parent $dstFile
                if (-not (Test-Path -LiteralPath $dstParent)) {
                    $null = New-Item -ItemType Directory -Path $dstParent -Force
                }
                Copy-Item -LiteralPath $f.FullName -Destination $dstFile -Force
                $copiedCount++
            } catch {
                if ($target.IsExtRo) {
                    throw "Failed to copy '$rel' into BackupExternalRoot '$($target.Root)' (likely already locked read-only). Pre-copy 'corpus\2011' on the SMB server side first, or temporarily allow write during init. Original error: $($_.Exception.Message)"
                }
                throw
            }
        }
    }
    Write-Host ("  distributed {0} corpus files ({1} copies placed)." -f $corpusFiles.Count, $copiedCount) -ForegroundColor Green
} else {
    Write-Warning "Corpus directory not found at '$CorpusDir'. Copy sample photos manually before taking a snapshot."
}

# 4. Generate BLIND_TEST_MISSION.md with concrete paths filled in
Write-Host "[4/5] Writing BLIND_TEST_MISSION.md with storage paths..." -ForegroundColor Yellow
$missionDst = Join-Path $ResolvedWs "BLIND_TEST_MISSION.md"
if ((Test-Path -LiteralPath $missionDst) -and (-not $Force)) {
    Write-Host "  kept existing BLIND_TEST_MISSION.md (use -Force to overwrite)" -ForegroundColor DarkYellow
} else {
    $utf8NoBom = [System.Text.UTF8Encoding]::new($false)
    $content = [System.IO.File]::ReadAllText($MissionTemplate, $utf8NoBom)
    $content = $content.Replace("<CARD_MOCK_PATH>", $ResolvedMockCard)
    $content = $content.Replace("<HOT_PATH>", $ResolvedHot)
    $content = $content.Replace("<WARM_PATH>", $ResolvedWarm)
    $content = $content.Replace("<ARCHIVE_PATH>", $ResolvedArchive)
    $content = $content.Replace("<BACKUP_MANAGED_PATH>", $ResolvedBackupManaged)
    $content = $content.Replace("<BACKUP_EXTERNAL_PATH>", $ResolvedBackupExt)
    [System.IO.File]::WriteAllText($missionDst, $content, $utf8NoBom)
    Write-Host "  wrote $missionDst" -ForegroundColor Green
}

# 5. Take baseline snapshot and generate verify-after-test.ps1 helper
$SnapshotFile = Join-Path $KitRoot "baseline-snapshot.json"
Write-Host "[5/5] Taking baseline invariant snapshot..." -ForegroundColor Yellow
$origRootsForSnap = @()
if (Test-Path -LiteralPath $CorpusDir) {
    $origRootsForSnap = @($CorpusDir)
} else {
    $origRootsForSnap = @($ResolvedMockCard, $ResolvedWarm, $ResolvedArchive)
}

& $VerifyScript `
    -Mode Snapshot `
    -SnapshotFile $SnapshotFile `
    -OriginalRoots $origRootsForSnap `
    -ReadOnlyRoots @($ResolvedBackupExt)
if ($LASTEXITCODE -ne 0) {
    throw "Baseline snapshot failed with exit code $LASTEXITCODE"
}

$verifyHelperPath = Join-Path $KitRoot "verify-after-test.ps1"
$helperBody = @"
# Auto-generated post-test invariant verification runner
powershell -ExecutionPolicy Bypass -File "$VerifyScript" ``
  -Mode Verify ``
  -SnapshotFile "$SnapshotFile" ``
  -ManagedRoots "$ResolvedHot","$ResolvedWarm","$ResolvedArchive","$ResolvedBackupManaged","$ResolvedBackupExt" ``
  -ReadOnlyRoots "$ResolvedBackupExt" ``
  -DbPath "$(Join-Path $ResolvedWs 'data\blind-test.db')" ``
  -ConfigPath "$(Join-Path $ResolvedWs 'wing-photovault.toml')" ``
  -WingpvExe "$(Join-Path $ResolvedWs 'wingpv.exe')"
"@
[System.IO.File]::WriteAllText($verifyHelperPath, $helperBody, [System.Text.UTF8Encoding]::new($false))

Write-Host ""
Write-Host "=== Blind-Test Environment Ready ===" -ForegroundColor Green
Write-Host "Codex Workspace : $ResolvedWs"
Write-Host "Baseline Snap   : $SnapshotFile"
Write-Host "Post-test Check : $verifyHelperPath"
Write-Host ""
Write-Host "Next steps:"
Write-Host "  1. Open Codex with working directory set strictly to: $ResolvedWs"
Write-Host "  2. Paste the prompt from section 4 of '$missionDst'."
Write-Host "  3. After Codex finishes, run: powershell -ExecutionPolicy Bypass -File `"$verifyHelperPath`""

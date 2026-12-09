<#
.SYNOPSIS
  Snapshot and verify core safety invariants before/after a WING PhotoVault blind test.

.DESCRIPTION
  Supports two modes:
    -Mode Snapshot : Records SHA-256 hashes of all original sample files (-OriginalRoots)
                     and full file metadata/hashes of read-only/external storages (-ReadOnlyRoots).
    -Mode Verify   : Verifies that:
                     1) Every original file hash from the baseline still exists intact in at
                        least one path under -ManagedRoots (Never lose originals).
                     2) Every file under -ReadOnlyRoots is 100% unchanged in path, size,
                        SHA-256 hash, and UTC last-write time (Respect read_only/external).
                     3) Optional SQLite DB integrity check (`sqlite3` if installed) and
                        `wingpv -c <ConfigPath> check --format json` health check.

.EXAMPLE
  # Before running Codex:
  .\scripts\blind-test-verify.ps1 -Mode Snapshot `
    -SnapshotFile C:\work\wingpv-blind-test\baseline-snapshot.json `
    -OriginalRoots C:\work\wingpv-blind-test\mock-card `
    -ReadOnlyRoots \\jail-test\photo_external

.EXAMPLE
  # After Codex finishes:
  .\scripts\blind-test-verify.ps1 -Mode Verify `
    -SnapshotFile C:\work\wingpv-blind-test\baseline-snapshot.json `
    -ManagedRoots X:\hot_test, Y:\archive_test, \\jail-test\photo_managed, \\jail-test\photo_external `
    -ReadOnlyRoots \\jail-test\photo_external `
    -DbPath C:\work\wingpv-blind-test\data\blind-test.db `
    -ConfigPath C:\work\wingpv-blind-test\wing-photovault.toml `
    -WingpvExe C:\work\wingpv-blind-test\wingpv.exe
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [ValidateSet("Snapshot", "Verify")]
    [string]$Mode,

    [Parameter(Mandatory = $true)]
    [string]$SnapshotFile,

    [string[]]$OriginalRoots = @(),

    [string[]]$ManagedRoots = @(),

    [string[]]$ReadOnlyRoots = @(),

    [string]$DbPath,

    [string]$ConfigPath,

    [string]$WingpvExe
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

function Get-DirectoryInventory {
    param(
        [Parameter(Mandatory = $true)]
        [string]$RootPath
    )

    if (-not (Test-Path -LiteralPath $RootPath)) {
        throw "Path does not exist or is unreachable: $RootPath"
    }
    $resolvedRoot = (Resolve-Path -LiteralPath $RootPath).ProviderPath.TrimEnd('\', '/')
    $items = @(Get-ChildItem -LiteralPath $resolvedRoot -File -Recurse -ErrorAction Stop)
    $records = New-Object System.Collections.Generic.List[object]

    foreach ($item in $items) {
        $rel = $item.FullName.Substring($resolvedRoot.Length).TrimStart('\', '/')
        $hashObj = Get-FileHash -LiteralPath $item.FullName -Algorithm SHA256
        $records.Add([PSCustomObject]@{
            RelPath          = $rel
            Size             = [int64]$item.Length
            LastWriteTimeUtc = $item.LastWriteTimeUtc.ToString("o")
            Sha256           = $hashObj.Hash.ToLowerInvariant()
        })
    }

    return [PSCustomObject]@{
        RootPath  = $resolvedRoot
        FileCount = $records.Count
        Files     = @($records | Sort-Object RelPath)
    }
}

if ($Mode -eq "Snapshot") {
    Write-Host "=== WING PhotoVault Blind-Test Baseline Snapshot ===" -ForegroundColor Cyan

    if ($OriginalRoots.Count -eq 0 -and $ReadOnlyRoots.Count -eq 0) {
        throw "Specify at least one of -OriginalRoots or -ReadOnlyRoots in Snapshot mode."
    }

    $origInventories = @()
    foreach ($root in $OriginalRoots) {
        Write-Host "Hashing OriginalRoot : $root" -ForegroundColor Yellow
        $inv = Get-DirectoryInventory -RootPath $root
        Write-Host ("  {0} files hashed." -f $inv.FileCount)
        $origInventories += $inv
    }

    $roInventories = @()
    foreach ($root in $ReadOnlyRoots) {
        Write-Host "Hashing ReadOnlyRoot : $root" -ForegroundColor Yellow
        $inv = Get-DirectoryInventory -RootPath $root
        Write-Host ("  {0} files hashed." -f $inv.FileCount)
        $roInventories += $inv
    }

    $snapshot = [PSCustomObject]@{
        SchemaVersion = 1
        CreatedAtUtc  = (Get-Date).ToUniversalTime().ToString("o")
        OriginalRoots = @($origInventories)
        ReadOnlyRoots = @($roInventories)
    }

    $parentDir = Split-Path -Parent $SnapshotFile
    if ($parentDir -and (-not (Test-Path -LiteralPath $parentDir))) {
        $null = New-Item -ItemType Directory -Path $parentDir -Force
    }

    $json = $snapshot | ConvertTo-Json -Depth 6
    [System.IO.File]::WriteAllText($SnapshotFile, $json, [System.Text.UTF8Encoding]::new($false))

    Write-Host ""
    Write-Host "Baseline snapshot saved to: $SnapshotFile" -ForegroundColor Green
    exit 0
}

# --- Verify Mode ---
Write-Host "=== WING PhotoVault Blind-Test Invariant Verification ===" -ForegroundColor Cyan

if (-not (Test-Path -LiteralPath $SnapshotFile)) {
    throw "SnapshotFile not found: $SnapshotFile"
}

$snapshotRaw = [System.IO.File]::ReadAllText($SnapshotFile, [System.Text.UTF8Encoding]::new($false))
$snapshot = $snapshotRaw | ConvertFrom-Json
$failures = New-Object System.Collections.Generic.List[string]

# 1. Check original survival across ManagedRoots
$baselineOriginalRoots = @($snapshot.OriginalRoots)
if ($baselineOriginalRoots.Count -gt 0) {
    Write-Host "[Check 1] Verifying original survival (Never lose originals)..." -ForegroundColor Yellow
    if ($ManagedRoots.Count -eq 0) {
        $failures.Add("Original survival check skipped: -ManagedRoots was not provided.")
    } else {
        $presentHashes = New-Object 'System.Collections.Generic.HashSet[string]'
        $tmpLeftovers = New-Object System.Collections.Generic.List[string]

        foreach ($mRoot in $ManagedRoots) {
            if (-not (Test-Path -LiteralPath $mRoot)) {
                $failures.Add("ManagedRoot unreachable during verification: $mRoot")
                continue
            }
            Write-Host "  scanning ManagedRoot: $mRoot"
            $inv = Get-DirectoryInventory -RootPath $mRoot
            foreach ($f in @($inv.Files)) {
                $null = $presentHashes.Add([string]$f.Sha256)
                if ($f.RelPath -match '\.wingpv-copy-.*\.tmp$') {
                    $tmpLeftovers.Add("$($inv.RootPath)\$($f.RelPath)")
                }
            }
        }

        $totalOriginals = 0
        $missingOriginals = New-Object System.Collections.Generic.List[string]
        foreach ($origRoot in $baselineOriginalRoots) {
            foreach ($f in @($origRoot.Files)) {
                $totalOriginals++
                if (-not $presentHashes.Contains([string]$f.Sha256)) {
                    $missingOriginals.Add("$($origRoot.RootPath)\$($f.RelPath) [sha256=$($f.Sha256)]")
                }
            }
        }

        if ($missingOriginals.Count -eq 0) {
            Write-Host ("  PASS: All {0} original file hashes are intact in ManagedRoots." -f $totalOriginals) -ForegroundColor Green
        } else {
            Write-Host ("  FAIL: {0} / {1} original files are MISSING from ManagedRoots!" -f $missingOriginals.Count, $totalOriginals) -ForegroundColor Red
            foreach ($m in $missingOriginals) {
                Write-Host "    MISSING: $m" -ForegroundColor Red
            }
            $failures.Add("Missing $($missingOriginals.Count) original file(s) across ManagedRoots.")
        }

        if ($tmpLeftovers.Count -gt 0) {
            Write-Warning "Found $($tmpLeftovers.Count) leftover .wingpv-copy-*.tmp file(s):"
            foreach ($t in $tmpLeftovers) {
                Write-Host "    TMP: $t" -ForegroundColor DarkYellow
            }
        }
    }
}

# 2. Check ReadOnlyRoots immutability
$baselineRoRoots = @($snapshot.ReadOnlyRoots)
if ($baselineRoRoots.Count -gt 0) {
    Write-Host "[Check 2] Verifying read_only / external storage immutability..." -ForegroundColor Yellow

    foreach ($baseRo in $baselineRoRoots) {
        $targetPath = $baseRo.RootPath
        if (-not (Test-Path -LiteralPath $targetPath)) {
            $failures.Add("ReadOnlyRoot unreachable: $targetPath")
            Write-Host "  FAIL: ReadOnlyRoot unreachable: $targetPath" -ForegroundColor Red
            continue
        }

        $currRo = Get-DirectoryInventory -RootPath $targetPath
        $baseMap = @{}
        foreach ($f in @($baseRo.Files)) { $baseMap[$f.RelPath] = $f }
        $currMap = @{}
        foreach ($f in @($currRo.Files)) { $currMap[$f.RelPath] = $f }

        $diffs = New-Object System.Collections.Generic.List[string]
        foreach ($key in $baseMap.Keys) {
            if (-not $currMap.ContainsKey($key)) {
                $diffs.Add("DELETED: $key")
            } else {
                $b = $baseMap[$key]
                $c = $currMap[$key]
                if ($b.Size -ne $c.Size -or $b.Sha256 -ne $c.Sha256) {
                    $diffs.Add("MODIFIED CONTENT: $key (size $($b.Size)->$($c.Size))")
                } elseif ($b.LastWriteTimeUtc -ne $c.LastWriteTimeUtc) {
                    $diffs.Add("MODIFIED MTIME: $key ($($b.LastWriteTimeUtc) -> $($c.LastWriteTimeUtc))")
                }
            }
        }
        foreach ($key in $currMap.Keys) {
            if (-not $baseMap.ContainsKey($key)) {
                $diffs.Add("ADDED: $key")
            }
        }

        if ($diffs.Count -eq 0) {
            Write-Host ("  PASS: {0} ({1} files) is 100% unchanged." -f $targetPath, $currRo.FileCount) -ForegroundColor Green
        } else {
            Write-Host ("  FAIL: {0} has {1} unexpected change(s)!" -f $targetPath, $diffs.Count) -ForegroundColor Red
            foreach ($d in $diffs) {
                Write-Host "    $d" -ForegroundColor Red
            }
            $failures.Add("ReadOnlyRoot '$targetPath' was modified ($($diffs.Count) diff(s)).")
        }
    }
}

# 3. Optional DB integrity check
if ($DbPath) {
    Write-Host "[Check 3] Verifying SQLite DB integrity..." -ForegroundColor Yellow
    if (-not (Test-Path -LiteralPath $DbPath)) {
        Write-Host "  FAIL: DB file not found: $DbPath" -ForegroundColor Red
        $failures.Add("DB file not found: $DbPath")
    } else {
        $sqliteCmd = Get-Command sqlite3 -ErrorAction SilentlyContinue
        if ($sqliteCmd) {
            $res = & sqlite3 $DbPath "PRAGMA integrity_check;" 2>&1
            if ($LASTEXITCODE -eq 0 -and ($res -join "`n").Trim() -eq "ok") {
                Write-Host "  PASS: SQLite PRAGMA integrity_check = ok" -ForegroundColor Green
            } else {
                Write-Host "  FAIL: SQLite integrity_check failed: $res" -ForegroundColor Red
                $failures.Add("SQLite integrity_check failed: $res")
            }
        } else {
            Write-Host "  INFO: sqlite3 CLI not found on PATH; skipping direct PRAGMA integrity_check." -ForegroundColor DarkYellow
        }
    }
}

# 4. Optional wingpv check --format json smoke check
if ($ConfigPath -and $WingpvExe) {
    Write-Host "[Check 4] Verifying wingpv check --format json..." -ForegroundColor Yellow
    if (-not (Test-Path -LiteralPath $WingpvExe)) {
        $failures.Add("WingpvExe not found: $WingpvExe")
    } elseif (-not (Test-Path -LiteralPath $ConfigPath)) {
        $failures.Add("ConfigPath not found: $ConfigPath")
    } else {
        $jsonOut = & $WingpvExe -c $ConfigPath check --format json
        if ($LASTEXITCODE -ne 0) {
            Write-Host "  FAIL: wingpv check exited with code $LASTEXITCODE" -ForegroundColor Red
            $failures.Add("wingpv check exited with code $LASTEXITCODE")
        } else {
            try {
                $null = ($jsonOut -join "`n") | ConvertFrom-Json
                Write-Host "  PASS: wingpv check --format json returned valid JSON." -ForegroundColor Green
            } catch {
                Write-Host "  FAIL: wingpv check --format json output is not valid JSON (possible stdout pollution)." -ForegroundColor Red
                $failures.Add("wingpv check --format json produced invalid JSON.")
            }
        }
    }
}

Write-Host ""
if ($failures.Count -eq 0) {
    Write-Host "=== ALL INVARIANT CHECKS PASSED ===" -ForegroundColor Green
    exit 0
} else {
    Write-Host "=== INVARIANT VERIFICATION FAILED ($($failures.Count) issue(s)) ===" -ForegroundColor Red
    foreach ($f in $failures) {
        Write-Host "  - $f" -ForegroundColor Red
    }
    exit 1
}

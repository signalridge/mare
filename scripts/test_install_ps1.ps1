# Self-test for install.ps1 PATH manipulation and in-use executable replacement.
# Runs on PowerShell 5.1+ and PowerShell 7+ (pwsh) without downloading anything or touching User PATH.
$ErrorActionPreference = "Stop"

$RepoRoot = Split-Path -Parent $PSScriptRoot
$InstallPs1 = Join-Path $RepoRoot "install.ps1"
$DocsInstallPs1 = Join-Path $RepoRoot "docs-site/public/install.ps1"

$RootBytes = [System.IO.File]::ReadAllBytes($InstallPs1)
$DocsBytes = [System.IO.File]::ReadAllBytes($DocsInstallPs1)
if ($RootBytes.Length -ne $DocsBytes.Length -or ([System.BitConverter]::ToString($RootBytes) -ne [System.BitConverter]::ToString($DocsBytes))) {
  throw "docs-site/public/install.ps1 differs from install.ps1"
}

$Tokens = $null
$ParseErrors = $null
$Ast = [System.Management.Automation.Language.Parser]::ParseFile($InstallPs1, [ref]$Tokens, [ref]$ParseErrors)
if ($ParseErrors -and $ParseErrors.Count -gt 0) {
  throw "Parse errors in install.ps1: $($ParseErrors | ForEach-Object { $_.Message } | Out-String)"
}

foreach ($FnName in @("Add-MarePathEntry", "Install-MareExecutable")) {
  $FuncAst = $Ast.Find({
    param($Node)
    $Node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $Node.Name -eq $FnName
  }, $true)
  if (-not $FuncAst) {
    throw "install.ps1 does not define $FnName"
  }
  Invoke-Expression $FuncAst.Extent.Text
}

function Assert-Equal {
  param($Actual, $Expected, [string]$Label)
  if ($Actual -cne $Expected) {
    throw "FAIL [$Label]: expected '$Expected' got '$Actual'"
  }
}

$Dir = "C:\Users\me\AppData\Local\mare\bin"

# 1. Empty / null / semicolon-only PATH
Assert-Equal (Add-MarePathEntry -CurrentPath "" -Entry $Dir) $Dir "empty PATH"
Assert-Equal (Add-MarePathEntry -CurrentPath $null -Entry $Dir) $Dir "null PATH"
Assert-Equal (Add-MarePathEntry -CurrentPath ";;" -Entry $Dir) $Dir "semicolon-only PATH"

# 2. Single-entry PATH (regression for scalar string concatenation bug)
Assert-Equal (Add-MarePathEntry -CurrentPath "C:\Tools" -Entry $Dir) "C:\Tools;$Dir" "single-entry PATH"
Assert-Equal (Add-MarePathEntry -CurrentPath "C:\Tools;" -Entry $Dir) "C:\Tools;$Dir" "single-entry PATH with trailing semicolon"

# 3. Multi-entry PATH
Assert-Equal (Add-MarePathEntry -CurrentPath "C:\Tools;C:\Bin" -Entry $Dir) "C:\Tools;C:\Bin;$Dir" "multi-entry PATH"

# 4. Already present (exact and case-insensitive) -> returns $null (no change needed)
if ($null -ne (Add-MarePathEntry -CurrentPath $Dir -Entry $Dir)) {
  throw "FAIL [single exact duplicate]: expected null"
}
if ($null -ne (Add-MarePathEntry -CurrentPath "C:\Tools;c:\users\me\appdata\local\mare\bin" -Entry $Dir)) {
  throw "FAIL [case-insensitive duplicate]: expected null"
}

# 5. Executable replacement: fresh install, backup isolation, in-use upgrade, and failure preservation
$TmpRoot = Join-Path ([System.IO.Path]::GetTempPath()) ("mare-ps1-test-" + [guid]::NewGuid().ToString("N"))
$TestInstallDir = Join-Path $TmpRoot "bin"
$SrcDir = Join-Path $TmpRoot "src"
New-Item -ItemType Directory -Force -Path $SrcDir | Out-Null

try {
  $SrcV1 = Join-Path $SrcDir "mare-v1.exe"
  $SrcV2 = Join-Path $SrcDir "mare-v2.exe"
  $SrcV3 = Join-Path $SrcDir "mare-v3.exe"
  $SrcV4 = Join-Path $SrcDir "mare-v4.exe"
  [System.IO.File]::WriteAllText($SrcV1, "mare-v1")
  [System.IO.File]::WriteAllText($SrcV2, "mare-v2")
  [System.IO.File]::WriteAllText($SrcV3, "mare-v3")
  [System.IO.File]::WriteAllText($SrcV4, "mare-v4")

  $TargetExe = Join-Path $TestInstallDir "mare.exe"

  # Fresh install
  Install-MareExecutable -SourcePath $SrcV1 -InstallDir $TestInstallDir
  Assert-Equal ([System.IO.File]::ReadAllText($TargetExe)) "mare-v1" "fresh install"

  # Pre-existing backups (both user-named and PID-shaped from another run) must never be deleted;
  # only the backup created by this run is removed after the swap.
  $ManualBak = Join-Path $TestInstallDir "mare.exe.manual.bak"
  $OtherRunBak = Join-Path $TestInstallDir "mare.exe.99999.deadbeef.bak"
  [System.IO.File]::WriteAllText($ManualBak, "manual-backup")
  [System.IO.File]::WriteAllText($OtherRunBak, "other-run-backup")
  Install-MareExecutable -SourcePath $SrcV2 -InstallDir $TestInstallDir
  Assert-Equal ([System.IO.File]::ReadAllText($TargetExe)) "mare-v2" "normal upgrade"
  if (-not (Test-Path -LiteralPath $ManualBak)) {
    throw "FAIL [backup isolation]: expected user backup mare.exe.manual.bak to be preserved"
  }
  Assert-Equal ([System.IO.File]::ReadAllText($ManualBak)) "manual-backup" "user backup contents preserved"
  if (-not (Test-Path -LiteralPath $OtherRunBak)) {
    throw "FAIL [backup isolation]: expected pre-existing mare.exe.99999.deadbeef.bak to be preserved"
  }
  Assert-Equal ([System.IO.File]::ReadAllText($OtherRunBak)) "other-run-backup" "other-run backup contents preserved"
  $BaksAfterV2 = @(Get-ChildItem -LiteralPath $TestInstallDir -Filter "mare.exe.*.bak" -File -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Name | Sort-Object)
  Assert-Equal ($BaksAfterV2 -join ",") "mare.exe.99999.deadbeef.bak,mare.exe.manual.bak" "current-run backup removed without touching pre-existing backups"

  # In-use upgrade: hold target open with Read + Delete sharing (matches Windows running-exe image lock:
  # overwrites fail with sharing violation, while same-volume rename succeeds).
  $OpenShare = [System.IO.FileShare]::Read -bor [System.IO.FileShare]::Delete
  $HeldStream = [System.IO.File]::Open($TargetExe, [System.IO.FileMode]::Open, [System.IO.FileAccess]::Read, $OpenShare)
  try {
    if ($env:OS -eq "Windows_NT") {
      $CopyFailed = $false
      try {
        Copy-Item -LiteralPath $SrcV3 -Destination $TargetExe -Force
      } catch {
        $CopyFailed = $true
      }
      if (-not $CopyFailed) {
        throw "FAIL [in-use repro]: expected direct Copy-Item onto held exe to fail on Windows"
      }
    }

    Install-MareExecutable -SourcePath $SrcV3 -InstallDir $TestInstallDir

    # Open handle keeps reading v2; target path now serves v3 for the next launch.
    $Reader = New-Object System.IO.StreamReader($HeldStream)
    Assert-Equal ($Reader.ReadToEnd()) "mare-v2" "in-use open handle keeps old binary"
    Assert-Equal ([System.IO.File]::ReadAllText($TargetExe)) "mare-v3" "target path updated while old binary open"
  } finally {
    $HeldStream.Dispose()
  }

  # Subsequent unlocked install removes only the backup created by this run and leaves all earlier .bak files alone.
  $BaksBeforeV4 = @(Get-ChildItem -LiteralPath $TestInstallDir -Filter "mare.exe.*.bak" -File -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Name | Sort-Object)
  Install-MareExecutable -SourcePath $SrcV4 -InstallDir $TestInstallDir
  Assert-Equal ([System.IO.File]::ReadAllText($TargetExe)) "mare-v4" "post-release upgrade"
  $BaksAfterV4 = @(Get-ChildItem -LiteralPath $TestInstallDir -Filter "mare.exe.*.bak" -File -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Name | Sort-Object)
  Assert-Equal ($BaksAfterV4 -join ",") ($BaksBeforeV4 -join ",") "subsequent upgrade removes only its own backup"

  # Failure preservation: a missing source or non-renameable lock keeps the existing install working.
  $MissingFailed = $false
  try {
    Install-MareExecutable -SourcePath (Join-Path $SrcDir "does-not-exist.exe") -InstallDir $TestInstallDir
  } catch {
    $MissingFailed = $true
  }
  if (-not $MissingFailed) {
    throw "FAIL [missing source]: expected Install-MareExecutable to throw"
  }
  Assert-Equal ([System.IO.File]::ReadAllText($TargetExe)) "mare-v4" "existing install preserved on missing source"

  if ($env:OS -eq "Windows_NT") {
    $ExclusiveStream = [System.IO.File]::Open($TargetExe, [System.IO.FileMode]::Open, [System.IO.FileAccess]::Read, [System.IO.FileShare]::None)
    $LockFailed = $false
    try {
      try {
        Install-MareExecutable -SourcePath $SrcV1 -InstallDir $TestInstallDir
      } catch {
        $LockFailed = $true
      }
    } finally {
      $ExclusiveStream.Dispose()
    }
    if (-not $LockFailed) {
      throw "FAIL [exclusive lock]: expected Install-MareExecutable to throw when rename is blocked"
    }
    Assert-Equal ([System.IO.File]::ReadAllText($TargetExe)) "mare-v4" "existing install preserved on failed replace"
  }

  $LeftoverNew = @(Get-ChildItem -LiteralPath $TestInstallDir -Filter "mare.exe.*.new" -File -ErrorAction SilentlyContinue)
  if ($LeftoverNew.Count -ne 0) {
    throw "FAIL [staged cleanup]: leftover .new files found: $($LeftoverNew.Name -join ', ')"
  }

  # 6. Rollback after the old binary was already moved aside (swap failure restores BackupPath -> TargetExe).
  $PostBackupFailed = $false
  try {
    Install-MareExecutable -SourcePath $SrcV1 -InstallDir $TestInstallDir -AfterBackup {
      param($Staged, $Target, $Backup)
      Remove-Item -LiteralPath $Staged -Force
    }
  } catch {
    $PostBackupFailed = $true
  }
  if (-not $PostBackupFailed) {
    throw "FAIL [post-backup rollback]: expected Install-MareExecutable to throw when staged move fails"
  }
  Assert-Equal ([System.IO.File]::ReadAllText($TargetExe)) "mare-v4" "existing install restored after post-backup swap failure"

  # 7. Post-swap verification (--version) failure restores the previous binary instead of leaving a broken install.
  $VerifyFailed = $false
  try {
    Install-MareExecutable -SourcePath $SrcV1 -InstallDir $TestInstallDir -VerifyInstalled {
      param($ExePath)
      Assert-Equal ([System.IO.File]::ReadAllText($ExePath)) "mare-v1" "verify sees swapped binary before rollback"
      throw "simulated --version failure"
    }
  } catch {
    $VerifyFailed = $true
  }
  if (-not $VerifyFailed) {
    throw "FAIL [verify rollback]: expected Install-MareExecutable to throw when VerifyInstalled fails"
  }
  Assert-Equal ([System.IO.File]::ReadAllText($TargetExe)) "mare-v4" "existing install restored after --version failure"

  # 8. Cross-process lock serializes concurrent installs and times out cleanly when held.
  $LockFile = Join-Path $TestInstallDir "mare.exe.install.lock"
  $HeldLock = [System.IO.File]::Open(
    $LockFile,
    [System.IO.FileMode]::OpenOrCreate,
    [System.IO.FileAccess]::ReadWrite,
    [System.IO.FileShare]::None
  )
  $LockContentionFailed = $false
  try {
    try {
      Install-MareExecutable -SourcePath $SrcV1 -InstallDir $TestInstallDir -LockTimeoutMs 150
    } catch {
      $LockContentionFailed = $true
    }
  } finally {
    $HeldLock.Dispose()
    Remove-Item -LiteralPath $LockFile -Force -ErrorAction SilentlyContinue
  }
  if (-not $LockContentionFailed) {
    throw "FAIL [install lock]: expected Install-MareExecutable to throw when install lock is held"
  }
  Assert-Equal ([System.IO.File]::ReadAllText($TargetExe)) "mare-v4" "existing install untouched on lock timeout"
} finally {
  Remove-Item -LiteralPath $TmpRoot -Recurse -Force -ErrorAction SilentlyContinue
}

Write-Host "PASS: install.ps1 self-test (PATH + in-use replacement passed)"

[CmdletBinding()]
param([string]$InstallDir)

$ErrorActionPreference = 'Stop'

function Get-TarmacVersion([string]$Cli) {
    if (-not (Test-Path -LiteralPath $Cli -PathType Leaf)) {
        throw "Tarmac CLI not found at $Cli. Use a complete Windows package."
    }
    $version = & $Cli --version
    if ($LASTEXITCODE -ne 0 -or $version -isnot [string] -or
        $version -notmatch '^\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.+-]+)?$') {
        throw "Could not read the Tarmac version from $Cli."
    }
    return $version
}

if (-not $InstallDir) {
    $runningPaths = @(Get-Process -Name 'tarmac-app' -ErrorAction SilentlyContinue |
        Where-Object Path | Select-Object -ExpandProperty Path -Unique)
    if ($runningPaths.Count -gt 1) {
        throw 'Tarmac is running from multiple folders. Specify -InstallDir.'
    }
    $InstallDir = if ($runningPaths.Count -eq 1) {
        [System.IO.Path]::GetDirectoryName($runningPaths[0])
    } else {
        Join-Path $env:LOCALAPPDATA 'Programs\Tarmac'
    }
}

$InstallDir = (Get-Item -LiteralPath $InstallDir).FullName
$sourceApp = Join-Path $PSScriptRoot 'tarmac-app.exe'
$installedApp = Join-Path $InstallDir 'tarmac-app.exe'
if ($sourceApp -ieq $installedApp -or
    -not (Test-Path -LiteralPath $sourceApp -PathType Leaf) -or
    -not (Test-Path -LiteralPath $installedApp -PathType Leaf)) {
    throw 'Extract the update into a separate folder and specify the existing Tarmac folder with -InstallDir.'
}

$newVersion = Get-TarmacVersion (Join-Path $PSScriptRoot 'tarmac.exe')
$oldVersion = Get-TarmacVersion (Join-Path $InstallDir 'tarmac.exe')
if ($newVersion -cne $oldVersion) {
    throw "Installed version $oldVersion differs from package version $newVersion. Use the installer for a version upgrade."
}

Write-Host "Updating $installedApp"
$running = @(Get-Process -Name 'tarmac-app' -ErrorAction SilentlyContinue |
    Where-Object { $_.Path -ieq $installedApp })
if ($running.Count -gt 0) {
    Write-Host 'Close the existing Tarmac window normally to continue.'
    Wait-Process -InputObject $running
}

$stamp = [guid]::NewGuid().ToString('N')
$stagedApp = Join-Path $InstallDir ".tarmac-app-$stamp.tmp"
$backupApp = Join-Path $InstallDir "tarmac-app.backup-$stamp.exe"
try {
    [System.IO.File]::Copy($sourceApp, $stagedApp)
    [System.IO.File]::Replace($stagedApp, $installedApp, $backupApp)
} catch {
    if (-not [System.IO.File]::Exists($installedApp) -and [System.IO.File]::Exists($backupApp)) {
        Write-Warning "Restoring the previous App from $backupApp."
        [System.IO.File]::Move($backupApp, $installedApp)
    }
    throw
} finally {
    if (Test-Path -LiteralPath $stagedApp -PathType Leaf) {
        Remove-Item -LiteralPath $stagedApp
    }
}

Write-Host "Previous App backed up at $backupApp"
Start-Process -FilePath $installedApp -WorkingDirectory $InstallDir

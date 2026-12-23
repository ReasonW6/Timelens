[CmdletBinding()]
param(
    [ValidateSet('Keep', 'Delete')][string] $DataMode = 'Delete',
    [string] $TaskPath = '\Timelens\',
    [string] $DataDirectory = '',
    # The scripts live in the elevated directory; the core may be installed elsewhere.
    # Left out, both are found below: here $PSScriptRoot is still empty under -File.
    [string] $ElevatedDir = '',
    [string] $InstallDir = '',
    # Receives the failure reason so the uninstaller can show it.
    [string] $ErrorFile = ''
)

# Elevation keeps the user's environment, so PSModulePath may lead to modules the
# user can write. Every elevated script therefore first allows only the ones that
# come with Windows; nothing before this line, defaults of parameters included,
# may call a cmdlet.
$env:PSModulePath = "$PSHOME\Modules"

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (-not $ElevatedDir) { $ElevatedDir = Split-Path -Parent $PSScriptRoot }
if (-not $InstallDir) { $InstallDir = $ElevatedDir }
& (Join-Path $PSScriptRoot 'maintenance.ps1') -InstallDir $InstallDir -ElevatedDir $ElevatedDir `
    -Mode Uninstall -DataMode $DataMode -TaskPath $TaskPath -DataDirectory $DataDirectory -ErrorFile $ErrorFile
exit $LASTEXITCODE

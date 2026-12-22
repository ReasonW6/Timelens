[CmdletBinding()]
param(
    [Parameter(Mandatory)]
    [string] $InstallDir,

    # Holds the elevated collector; defaults to the installation directory itself.
    [string] $ElevatedDir = $InstallDir,

    [switch] $StartNow,
    [ValidatePattern('^\\Timelens(?:-Acceptance-[a-fA-F0-9-]+)?\\$')][string] $TaskPath = '\Timelens\',
    [string] $DataDirectory = '',

    # An empty directory chosen at setup for the signed-in user's new dataset.
    [string] $UserDataDirectory = '',

    # Receives the failure reason so the installer can show it. Exit code 3 means
    # that only the chosen data directory could not be used.
    [string] $ErrorFile = ''
)

# Elevation keeps the user's environment, so PSModulePath may lead to modules the
# user can write. Every elevated script therefore first allows only the ones that
# come with Windows; nothing before this line, defaults of parameters included,
# may call a cmdlet.
$env:PSModulePath = "$PSHOME\Modules"

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
trap {
    if ($ErrorFile) { Set-Content -LiteralPath $ErrorFile -Value $_.Exception.Message -Encoding UTF8 -ErrorAction SilentlyContinue }
    break
}
Import-Module "$PSHOME\Modules\ScheduledTasks\ScheduledTasks.psd1"
. (Join-Path $PSScriptRoot 'path-safety.ps1')

$taskFolderComPath = $TaskPath.TrimEnd('\')
$resolvedInstallDir = (Resolve-Path -LiteralPath $InstallDir).Path
$resolvedInstallDir = Assert-InstallDirectory $resolvedInstallDir
$resolvedElevatedDir = (Resolve-Path -LiteralPath $ElevatedDir).Path
$resolvedElevatedDir = Assert-InstallDirectory $resolvedElevatedDir -RequireProtectedAncestors
foreach ($directory in @($resolvedInstallDir, $resolvedElevatedDir)) {
    $drive = [System.IO.DriveInfo]::new([System.IO.Path]::GetPathRoot($directory))
    if ($drive.DriveType -ne [System.IO.DriveType]::Fixed) {
        throw 'Timelens tasks can only target an installation on a fixed local drive.'
    }
}

$corePath = Join-Path $resolvedInstallDir 'Timelens.exe'
$collectorPath = Join-Path $resolvedElevatedDir 'Timelens.Collector.exe'
foreach ($path in @($corePath, $collectorPath)) {
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
        throw "Required Timelens executable is missing: $path"
    }
}

function Get-InteractiveUserName {
    $sessionId = [System.Diagnostics.Process]::GetCurrentProcess().SessionId
    $users = @(
        Get-Process -Name explorer -IncludeUserName -ErrorAction SilentlyContinue |
            Where-Object SessionId -eq $sessionId |
            ForEach-Object UserName |
            Where-Object { $_ } |
            Sort-Object -Unique
    )
    if ($users.Count -ne 1) {
        throw "Expected one Explorer user in session $sessionId; found $($users.Count)."
    }
    return $users[0]
}

# Lets only administrators change the folder and what Setup put into it, and
# returns the folder's open handle. As long as that is open, the path keeps
# leading to this folder. Every change goes through a handle, so a folder that is
# swapped for a link halfway cannot redirect it.
function Set-InstallPathAcl {
    param([Parameter(Mandatory)][string] $Path)

    $handle = Open-InstallPath $Path
    try {
        # Again, now that the path is held: it must still be Timelens' own folder.
        [void] (Assert-InstallDirectory $Path)
        Set-HandleSecurity $handle $InstallGrants
        # The data folders keep their own grant to the user, and their datasets are not walked.
        Reset-InstallItemAcl -Folder $Path -Except $InstallDataFolders
    } catch {
        $handle.Dispose()
        throw
    }
    return $handle
}

# Leaves what is in a folder with nothing but the permissions it inherits.
function Reset-InstallItemAcl {
    param([Parameter(Mandatory)][string] $Folder, [string[]] $Except = @())

    foreach ($item in @(Get-ChildItem -LiteralPath $Folder -Force | Where-Object Name -NotIn $Except)) {
        $handle = Open-InstallPath $item.FullName -File:(-not $item.PSIsContainer)
        try {
            if ($item.PSIsContainer) {
                Set-HandleSecurity $handle $InheritedFolderGrants -Inherits
                Reset-InstallItemAcl -Folder $item.FullName
            } else {
                Set-HandleSecurity $handle $InheritedFileGrants -Inherits
            }
        } finally {
            $handle.Dispose()
        }
    }
}

$interactiveUser = Get-InteractiveUserName
[void] ([System.Security.Principal.NTAccount]::new($interactiveUser).Translate(
    [System.Security.Principal.SecurityIdentifier]
))
# Both stay open until the script ends, which closes them.
$heldFolders = @($resolvedInstallDir, $resolvedElevatedDir | Sort-Object -Unique | ForEach-Object { Set-InstallPathAcl -Path $_ })
$sharedDirectory = (Get-ComparablePath $resolvedInstallDir) -ieq (Get-ComparablePath $resolvedElevatedDir)

$taskService = New-Object -ComObject 'Schedule.Service'
$taskService.Connect()
try {
    [void] $taskService.GetFolder($taskFolderComPath)
} catch [System.IO.FileNotFoundException] {
    $rootTaskFolder = $taskService.GetFolder('\')
    [void] $rootTaskFolder.CreateFolder($TaskPath.Trim('\'))
}

# Checks a directory chosen for the user's data. Inside the installation directory
# only its TimelensData folder (or the earlier Data) may hold data, and never
# anything under the protected collector directory.
function Assert-UserDataDirectory {
    param([Parameter(Mandatory)][string] $Path)

    $data = [IO.Path]::GetFullPath($Path).TrimEnd('\')
    $root = [IO.Path]::GetPathRoot($data)
    if ($data.Length -le $root.Length -or $data.Contains('"')) { throw 'Invalid data directory.' }
    if (([IO.DriveInfo]::new($root)).DriveType -ne [IO.DriveType]::Fixed) {
        throw 'The data directory must be on a fixed local drive.'
    }
    $current = $data
    while ($current) {
        if ((Test-Path -LiteralPath $current) -and ((Get-Item -LiteralPath $current -Force).Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            throw "The data directory cannot pass through a link: $current"
        }
        $current = Split-Path -Parent $current
    }
    if (Test-SameOrInside $data $resolvedElevatedDir) { throw 'The data directory cannot be inside the protected collector directory.' }
    if (Test-SameOrInside $data $resolvedInstallDir) {
        $folder = $InstallDataFolders | Where-Object { (Get-ComparablePath $data) -ieq (Get-ComparablePath (Join-Path $resolvedInstallDir $_)) }
        if (-not $folder) { throw 'Inside the installation directory only its TimelensData folder can hold data.' }
        $data = Join-Path $resolvedInstallDir $folder
    }
    if ((Test-Path -LiteralPath $data) -and
        (-not (Test-Path -LiteralPath $data -PathType Container) -or @(Get-ChildItem -LiteralPath $data -Force).Count -gt 0)) {
        throw "The data directory must be empty: $data"
    }
    return $data
}

# Creates a data folder in the installation directory, where the user may not, and
# lets the user write to it. An empty one that is already there may be the user's
# own, and so could still turn into a link; it is replaced by a new one.
function New-InstallDataDirectory {
    param([Parameter(Mandatory)][string] $Path)

    if (Test-Path -LiteralPath $Path) { [IO.Directory]::Delete($Path, $false) }
    [void] [IO.Directory]::CreateDirectory($Path)
    $user = [System.Security.Principal.NTAccount]::new($interactiveUser).Translate([System.Security.Principal.SecurityIdentifier]).Value
    $handle = Open-InstallPath $Path
    try {
        # Modify for the user.
        Set-HandleSecurity $handle "(A;OICI;0x1301bf;;;$user)$InheritedFolderGrants" -Inherits
    } finally { $handle.Dispose() }
}

# The location pointer lives in the user's own profile, so the core records it
# with the user's ordinary rights before its logon task first starts. A data
# directory outside the installation directory is created then too, as the user:
# elevated work in folders the user controls could be led elsewhere.
function Invoke-CoreAsUser {
    param([Parameter(Mandatory)][string] $Arguments)

    $name = 'Setup-' + [Guid]::NewGuid().ToString('N')
    $action = New-ScheduledTaskAction -Execute $corePath -Argument $Arguments -WorkingDirectory $resolvedInstallDir
    $principal = New-ScheduledTaskPrincipal -UserId $interactiveUser -LogonType Interactive -RunLevel Limited
    $taskSettings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit (New-TimeSpan -Minutes 2) -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries
    Register-ScheduledTask -TaskPath $TaskPath -TaskName $name -Action $action -Principal $principal -Settings $taskSettings | Out-Null
    try {
        $started = Get-Date
        Start-ScheduledTask -TaskPath $TaskPath -TaskName $name
        do {
            Start-Sleep -Milliseconds 200
            $state = Get-ScheduledTask -TaskPath $TaskPath -TaskName $name
            $info = Get-ScheduledTaskInfo -TaskPath $TaskPath -TaskName $name
            if ((Get-Date) - $started -gt [TimeSpan]::FromMinutes(2)) { throw 'Recording the data location timed out.' }
        } while ($state.State -eq 'Running' -or $state.State -eq 'Queued' -or $info.LastRunTime -lt $started.AddSeconds(-1))
        if ($info.LastTaskResult -ne 0) { throw "The data directory could not be prepared as $interactiveUser (exit code $($info.LastTaskResult)). It must be an empty or new folder where this user can write." }
    } finally {
        Stop-ScheduledTask -TaskPath $TaskPath -TaskName $name -ErrorAction SilentlyContinue
        Unregister-ScheduledTask -TaskPath $TaskPath -TaskName $name -Confirm:$false -ErrorAction SilentlyContinue
    }
}

$dataProblem = ''
if ($UserDataDirectory) {
    if ($DataDirectory) { throw 'An isolated install cannot also choose a user data directory.' }
    # Setup asks for the directory only on the first installation, so failing here
    # would leave an installation without tasks and no way to choose again. The
    # core falls back to its default location, and its settings can move the data.
    try {
        $userData = Assert-UserDataDirectory -Path $UserDataDirectory
        if (Test-SameOrInside $userData $resolvedInstallDir) { New-InstallDataDirectory -Path $userData }
        Invoke-CoreAsUser -Arguments ('--set-data-location "' + $userData + '"')
    } catch {
        $dataProblem = $_.Exception.Message
    }
}
if ((-not $UserDataDirectory -or $dataProblem) -and -not $DataDirectory -and -not $sharedDirectory -and
    -not (Test-Path -LiteralPath (Join-Path $resolvedInstallDir 'TimelensData'))) {
    # The user cannot create folders in the protected installation directory, so
    # an empty TimelensData is prepared for moving existing data there from the app's data settings.
    # Installed into the collector's own directory, there is nowhere the data may go.
    try {
        New-InstallDataDirectory -Path (Join-Path $resolvedInstallDir 'TimelensData')
    } catch {
        # This may be the very folder that could not be prepared above; the tasks still matter more.
        if (-not $dataProblem) { throw }
    }
}

function New-ProductLogonTrigger([string] $Name) {
    $trigger = New-ScheduledTaskTrigger -AtLogOn -User $interactiveUser
    $previous = Get-ScheduledTask -TaskPath $TaskPath -TaskName $Name -ErrorAction SilentlyContinue
    if ($previous) {
        $logonTriggers = @($previous.Triggers | Where-Object { $_.CimClass.CimClassName -eq 'MSFT_TaskLogonTrigger' })
        $trigger.Enabled = $previous.Settings.Enabled -and @($logonTriggers | Where-Object Enabled).Count -gt 0
    }
    return $trigger
}
$coreTrigger = New-ProductLogonTrigger 'Core'
$collectorTrigger = New-ProductLogonTrigger 'Collector'
$settings = New-ScheduledTaskSettingsSet `
    -AllowStartIfOnBatteries `
    -DontStopIfGoingOnBatteries `
    -StartWhenAvailable `
    -RestartCount 3 `
    -RestartInterval (New-TimeSpan -Minutes 1) `
    -ExecutionTimeLimit ([TimeSpan]::Zero) `
    -MultipleInstances IgnoreNew

$arguments = '--background'
if ($DataDirectory) {
    $data = [IO.Path]::GetFullPath($DataDirectory).TrimEnd('\')
    if ($data.Contains('"') -or $data.Length -le 3) { throw 'Invalid isolated data directory.' }
    $arguments += ' --data-dir "' + $data + '"'
}
# The core restarts the collector through its task. It only assumes the default
# task when nothing is isolated, so an isolated install names its task explicitly.
# The collector itself never receives this argument.
$coreArguments = $arguments
if ($DataDirectory -or $TaskPath -ne '\Timelens\') {
    $coreArguments += ' --collector-task "' + $TaskPath + 'Collector"'
}
# The core reads the collector location from the collector task; the collector
# learns the core location from this argument. Both definitions are admin-only.
$collectorArguments = $arguments
if (-not $sharedDirectory) {
    $collectorArguments += ' --core-dir "' + $resolvedInstallDir + '"'
}
$coreTask = New-ScheduledTask `
    -Action (New-ScheduledTaskAction `
        -Execute $corePath `
        -Argument $coreArguments `
        -WorkingDirectory $resolvedInstallDir
    ) `
    -Trigger $coreTrigger `
    -Principal (New-ScheduledTaskPrincipal `
        -UserId $interactiveUser `
        -LogonType Interactive `
        -RunLevel Limited
    ) `
    -Settings $settings `
    -Description 'Timelens normal-privilege core and local database writer.'

$collectorTask = New-ScheduledTask `
    -Action (New-ScheduledTaskAction `
        -Execute $collectorPath `
        -Argument $collectorArguments `
        -WorkingDirectory $resolvedElevatedDir
    ) `
    -Trigger $collectorTrigger `
    -Principal (New-ScheduledTaskPrincipal `
        -UserId $interactiveUser `
        -LogonType Interactive `
        -RunLevel Highest
    ) `
    -Settings $settings `
    -Description 'Timelens narrow elevated window and input collector.'

Register-ScheduledTask -TaskPath $taskPath -TaskName 'Core' -InputObject $coreTask -Force | Out-Null
Register-ScheduledTask -TaskPath $taskPath -TaskName 'Collector' -InputObject $collectorTask -Force | Out-Null

if ($StartNow) {
    Start-ScheduledTask -TaskPath $taskPath -TaskName 'Core'
    Start-Sleep -Milliseconds 500
    Start-ScheduledTask -TaskPath $taskPath -TaskName 'Collector'
}

if ($dataProblem) {
    if ($ErrorFile) { Set-Content -LiteralPath $ErrorFile -Value $dataProblem -Encoding UTF8 }
    exit 3
}

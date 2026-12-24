[CmdletBinding()]
param(
    [Parameter(Mandatory)][string] $InstallDir,
    # Holds the elevated collector; defaults to the installation directory itself.
    [string] $ElevatedDir = $InstallDir,
    [ValidateSet('PrepareUpgrade', 'Uninstall', 'SetStartup')][string] $Mode = 'PrepareUpgrade',
    [ValidateSet('Enabled', 'Disabled')][string] $StartupState = 'Enabled',
    [ValidateSet('Keep', 'Delete')][string] $DataMode = 'Delete',
    [ValidatePattern('^\\Timelens(?:-Acceptance-[a-fA-F0-9-]+)?\\$')][string] $TaskPath = '\Timelens\',
    [string] $DataDirectory = '',
    # Receives the failure reason so the installer can show it instead of a generic message.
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

function Assert-FixedDirectory([string] $Path) {
    $full = [IO.Path]::GetFullPath($Path)
    $drive = [IO.DriveInfo]::new([IO.Path]::GetPathRoot($full))
    if ($drive.DriveType -ne [IO.DriveType]::Fixed) { throw 'A fixed local drive is required.' }
    $current = $full
    while ($current) {
        if ((Test-Path -LiteralPath $current) -and ((Get-Item -LiteralPath $current -Force).Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            throw "Reparse points are not permitted in the installation path: $current"
        }
        $current = Split-Path -Parent $current
    }
    return $full.TrimEnd('\')
}

function Get-InteractiveUser {
    $sessionId = [Diagnostics.Process]::GetCurrentProcess().SessionId
    $users = @(Get-Process -Name explorer -IncludeUserName -ErrorAction SilentlyContinue |
        Where-Object SessionId -eq $sessionId | ForEach-Object UserName | Where-Object { $_ } | Sort-Object -Unique)
    if ($users.Count -ne 1) { throw 'Exactly one interactive Explorer user is required for per-user maintenance.' }
    return $users[0]
}

function Resolve-UserSid([string] $User) {
    if ($User -match '^S-1-') { return [System.Security.Principal.SecurityIdentifier]::new($User) }
    return [System.Security.Principal.NTAccount]::new($User).Translate([System.Security.Principal.SecurityIdentifier])
}

# The user Timelens is registered for owns the running core and the local data.
# Someone else may be the one signed in by the time it is uninstalled.
function Get-ProductUser {
    if (-not $oldCoreTask) { return Get-InteractiveUser }
    $definition = [xml] (Export-ScheduledTask -TaskPath $TaskPath -TaskName 'Core')
    $registered = [string] $definition.Task.Principals.Principal.UserId
    $sid = Resolve-UserSid $registered
    $signedIn = @(Get-Process -Name explorer -IncludeUserName -ErrorAction SilentlyContinue |
        ForEach-Object UserName | Where-Object { $_ } | Sort-Object -Unique |
        Where-Object { (Resolve-UserSid $_) -eq $sid })
    if ($signedIn.Count -eq 0) {
        $name = try { $sid.Translate([System.Security.Principal.NTAccount]).Value } catch { $registered }
        throw "Timelens is installed for $name, who is not signed in. Sign in as that user to delete the data, or keep the data."
    }
    return $signedIn[0]
}

$targetDir = Assert-InstallDirectory $InstallDir
$elevatedDir = Assert-InstallDirectory $ElevatedDir -RequireProtectedAncestors
$core = Join-Path $targetDir 'Timelens.exe'
$tasks = @(Get-ScheduledTask -TaskPath $TaskPath -ErrorAction SilentlyContinue | Where-Object TaskName -In @('Core', 'Collector'))
# An upgrade may choose a different installation directory. Only the protected
# existing task definition is allowed to identify the previous executable.
$oldCoreTask = $tasks | Where-Object TaskName -eq 'Core' | Select-Object -First 1
if ($Mode -eq 'PrepareUpgrade' -and $oldCoreTask) {
    $oldCore = @($oldCoreTask.Actions)[0].Execute
    if ([IO.Path]::GetFileName($oldCore) -ine 'Timelens.exe') { throw 'Unexpected core task target.' }
    $targetDir = Assert-FixedDirectory (Split-Path -Parent $oldCore)
    $core = Join-Path $targetDir 'Timelens.exe'
}
if ($Mode -eq 'PrepareUpgrade') {
    # What register-tasks.ps1 needs once the files are replaced. If it cannot work
    # here, that must come out while the previous version is still in place.
    Import-PathHandle
    foreach ($directory in @($InstallDir, $ElevatedDir)) {
        if (Test-Path -LiteralPath $directory) { (Open-InstallPath $directory).Dispose() }
    }
}
# Earlier builds kept the collector beside the core; current ones keep it in the
# protected elevated directory.
$collectors = @((Join-Path $targetDir 'Timelens.Collector.exe'), (Join-Path $elevatedDir 'Timelens.Collector.exe'))
foreach ($task in $tasks) {
    $expected = if ($task.TaskName -eq 'Core') { @($core) } else { $collectors }
    if (@($task.Actions).Count -ne 1 -or @($task.Actions)[0].Execute -notin $expected) {
        throw "Refusing to alter a task with an unexpected executable: $($task.TaskName)"
    }
}

function Set-TaskStartup($Folder, [bool] $Enabled) {
    # TASK_UPDATE | TASK_DONT_ADD_PRINCIPAL_ACE | TASK_IGNORE_REGISTRATION_TRIGGERS.
    # Retain the existing definition and DACL; only logon triggers are changed.
    $flags = 4 -bor 16 -bor 32
    $updates = @('Core', 'Collector' | ForEach-Object {
        $registered = $Folder.GetTask($_)
        $definition = $registered.Definition
        $originalXml = $registered.Xml
        $logonTriggers = @($definition.Triggers | Where-Object Type -eq 9)
        if ($logonTriggers.Count -eq 0) { throw "The $_ task has no logon trigger." }
        foreach ($trigger in $logonTriggers) { $trigger.Enabled = $Enabled }
        # Keep manual starts and the collector watchdog available when startup is off.
        $definition.Settings.Enabled = $true
        [pscustomobject]@{
            Name = $_
            Definition = $definition
            OriginalXml = $originalXml
            Security = $registered.GetSecurityDescriptor(4)
            LogonType = $definition.Principal.LogonType
        }
    })
    $attempted = @()
    try {
        foreach ($update in $updates) {
            $attempted += $update
            [void]$Folder.RegisterTaskDefinition($update.Name, $update.Definition, $flags, $null, $null, $update.LogonType, $update.Security)
        }
        foreach ($update in $updates) {
            $saved = $Folder.GetTask($update.Name)
            $logonTriggers = @($saved.Definition.Triggers | Where-Object Type -eq 9)
            if (-not $saved.Enabled -or $logonTriggers.Count -eq 0 -or @($logonTriggers | Where-Object Enabled -ne $Enabled).Count -gt 0) {
                throw "The $($update.Name) startup setting was not saved."
            }
        }
    } catch {
        $failure = $_.Exception.Message
        $rollbackFailures = @()
        foreach ($update in $attempted) {
            try {
                [void]$Folder.RegisterTask($update.Name, $update.OriginalXml, $flags, $null, $null, $update.LogonType, $update.Security)
            } catch { $rollbackFailures += $_.Exception.Message }
        }
        if ($rollbackFailures.Count -gt 0) { throw "Startup update failed: $failure. Rollback failed: $($rollbackFailures -join '; ')" }
        throw "Startup update failed; previous settings restored: $failure"
    }
}

if ($Mode -eq 'SetStartup') {
    if ($tasks.Count -ne 2) { throw 'Both Timelens tasks must be installed before changing startup.' }
    $service = New-Object -ComObject 'Schedule.Service'
    $service.Connect()
    Set-TaskStartup -Folder $service.GetFolder($TaskPath.TrimEnd('\')) -Enabled ($StartupState -eq 'Enabled')
    exit 0
}

$dataArgument = ''
if ($DataDirectory) {
    $data = Assert-FixedDirectory $DataDirectory
    if ($data.Contains('"') -or $data.Length -le 3) { throw 'Invalid isolated data directory.' }
    $dataArgument = ' --data-dir "' + $data + '"'
}

# How `Timelens.exe --uninstall-data` ends when it is done but the data or a copy may
# still be somewhere only the user can tell. That is no failure: trying again would
# find the same. Handed on to the uninstaller, which tells the user.
$copyMayRemain = 20

# Returns how the core ended: 0, or $Accepted. Anything else fails.
function Invoke-UserCore([string] $Arguments, [int] $Accepted = 0) {
    if (-not (Test-Path -LiteralPath $core -PathType Leaf)) { throw 'The ordinary-privilege maintenance executable is missing.' }
    $user = Get-ProductUser
    $service = New-Object -ComObject 'Schedule.Service'
    $service.Connect()
    $folder = $TaskPath.TrimEnd('\')
    try { [void]$service.GetFolder($folder) } catch [IO.FileNotFoundException] {
        [void]$service.GetFolder('\').CreateFolder($folder.Trim('\'))
    }
    $name = 'Maintenance-' + [Guid]::NewGuid().ToString('N')
    $action = New-ScheduledTaskAction -Execute $core -Argument ($Arguments + $dataArgument) -WorkingDirectory $targetDir
    $principal = New-ScheduledTaskPrincipal -UserId $user -LogonType Interactive -RunLevel Limited
    $settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit (New-TimeSpan -Minutes 10) -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries
    Register-ScheduledTask -TaskPath $TaskPath -TaskName $name -Action $action -Principal $principal -Settings $settings | Out-Null
    try {
        $started = Get-Date
        Start-ScheduledTask -TaskPath $TaskPath -TaskName $name
        do {
            Start-Sleep -Milliseconds 200
            $state = Get-ScheduledTask -TaskPath $TaskPath -TaskName $name
            $info = Get-ScheduledTaskInfo -TaskPath $TaskPath -TaskName $name
            if ((Get-Date) - $started -gt [TimeSpan]::FromMinutes(5)) { throw 'Per-user maintenance timed out; uninstall has not continued.' }
        } while ($state.State -eq 'Running' -or $state.State -eq 'Queued' -or $info.LastRunTime -lt $started.AddSeconds(-1))
        if ($info.LastTaskResult -notin @(0, $Accepted)) { throw "Per-user maintenance returned $($info.LastTaskResult). Local data may require recovery. The reason is in timelens.log, by default in the user's %LOCALAPPDATA%\Timelens folder." }
        return [int] $info.LastTaskResult
    } finally {
        Stop-ScheduledTask -TaskPath $TaskPath -TaskName $name -ErrorAction SilentlyContinue
        Unregister-ScheduledTask -TaskPath $TaskPath -TaskName $name -Confirm:$false -ErrorAction SilentlyContinue
    }
}

$paths = @($core) + $collectors
function Get-ProductProcesses {
    @(Get-Process -Name 'Timelens', 'Timelens.Collector' -ErrorAction SilentlyContinue |
        Where-Object { $_.Path -and $paths -contains $_.Path })
}

if (@(Get-ProductProcesses).Count -gt 0) {
    try { [void] (Invoke-UserCore '--shutdown') } catch { Write-Verbose 'The prior version did not acknowledge graceful shutdown; stopping only its registered tasks.' }
    $deadline = (Get-Date).AddSeconds(20)
    while (@(Get-ProductProcesses).Count -gt 0 -and (Get-Date) -lt $deadline) { Start-Sleep -Milliseconds 200 }
}
foreach ($task in $tasks) { Stop-ScheduledTask -TaskPath $TaskPath -TaskName $task.TaskName -ErrorAction SilentlyContinue }
# Legacy builds can have been launched outside Task Scheduler. Match exact paths.
foreach ($process in @(Get-ProductProcesses)) {
    Stop-Process -Id $process.Id -ErrorAction Stop
    Wait-Process -Id $process.Id -Timeout 10 -ErrorAction SilentlyContinue
}
if (@(Get-ProductProcesses).Count -gt 0) { throw 'Timelens is still using its installation files.' }

if ($Mode -eq 'Uninstall') {
    $result = 0
    if ($DataMode -eq 'Delete') { $result = Invoke-UserCore '--uninstall-data' -Accepted $copyMayRemain }
    try {
        foreach ($task in $tasks) { Unregister-ScheduledTask -TaskPath $TaskPath -TaskName $task.TaskName -Confirm:$false }
        $service = New-Object -ComObject 'Schedule.Service'
        $service.Connect()
        try {
            $folder = $service.GetFolder($TaskPath.TrimEnd('\'))
            if ($folder.GetTasks(0).Count -eq 0) { $service.GetFolder('\').DeleteFolder($TaskPath.Trim('\'), 0) }
        } catch [IO.FileNotFoundException] { }
    } catch {
        if ($result -ne $copyMayRemain) { throw }
        # Trying again deletes the log that says where.
        throw "$($_.Exception.Message) Some data may also remain. Before trying again, look through the places listed at the end of timelens.log, by default in the user's %LOCALAPPDATA%\Timelens folder."
    }
    exit $result
}

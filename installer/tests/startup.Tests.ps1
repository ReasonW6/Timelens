$ErrorActionPreference = 'Stop'

# Load only the functions under test, without running installer maintenance.
function Import-InstallerFunction([string] $File, [string] $Name) {
    $tokens = $null
    $errors = $null
    $ast = [Management.Automation.Language.Parser]::ParseFile($File, [ref]$tokens, [ref]$errors)
    if ($errors.Count -gt 0) { throw $errors[0] }
    $function = $ast.Find({ param($node) $node -is [Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq $Name }, $true)
    if (-not $function) { throw "Missing function: $Name" }
    Invoke-Expression ($function.Extent.Text -replace '^function ', 'function script:')
}

$installer = Split-Path -Parent $PSScriptRoot
. (Join-Path $installer 'path-safety.ps1')
foreach ($name in @('Set-TaskStartup', 'Resolve-UserSid', 'Get-ProductUser', 'Get-InteractiveUser')) {
    Import-InstallerFunction (Join-Path $installer 'maintenance.ps1') $name
}
foreach ($name in @('New-ProductLogonTrigger', 'Set-InstallPathAcl', 'Reset-InstallItemAcl', 'Assert-UserDataDirectory', 'New-InstallDataDirectory')) {
    Import-InstallerFunction (Join-Path $installer 'register-tasks.ps1') $name
}

# Changing owners and writing to the Windows folder take an administrator.
$notElevated = -not ([Security.Principal.WindowsPrincipal] [Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)

function New-TestFolder {
    $folder = [pscustomobject]@{
        Tasks = @{}
        FailName = ''
        Failed = $false
        Calls = [Collections.ArrayList]::new()
    }
    foreach ($name in @('Core', 'Collector')) {
        $definition = [pscustomobject]@{
            Triggers = @([pscustomobject]@{ Type = 9; Enabled = $true; UserId = 'test-user' }, [pscustomobject]@{ Type = 1; Enabled = $false })
            Settings = [pscustomobject]@{ Enabled = $true; RestartCount = 3; ExecutionTimeLimit = 'PT0S' }
            Actions = @([pscustomobject]@{ Path = "C:\Program Files\Timelens\$name.exe"; Arguments = '--background' })
            Principal = [pscustomobject]@{ LogonType = 3; RunLevel = $(if ($name -eq 'Collector') { 1 } else { 0 }); UserId = 'test-user' }
        }
        $folder.Tasks[$name] = [pscustomobject]@{ Xml = ($definition | ConvertTo-Json -Depth 10 -Compress); Security = 'D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;GRGX;;;BU)' }
    }
    $folder | Add-Member ScriptMethod GetTask {
        param($name)
        $stored = $this.Tasks[$name]
        $definition = $stored.Xml | ConvertFrom-Json
        $task = [pscustomobject]@{ Definition = $definition; Xml = $stored.Xml; Security = $stored.Security; Enabled = $definition.Settings.Enabled }
        $task | Add-Member ScriptMethod GetSecurityDescriptor { param($flags) return $this.Security }
        return $task
    }
    $folder | Add-Member ScriptMethod RegisterTaskDefinition {
        param($name, $definition, $flags, $user, $password, $logonType, $security)
        [void]$this.Calls.Add("update:$name")
        if ($name -eq $this.FailName -and -not $this.Failed) {
            $this.Failed = $true
            throw 'Simulated second task registration failure'
        }
        $this.Tasks[$name] = [pscustomobject]@{ Xml = ($definition | ConvertTo-Json -Depth 10 -Compress); Security = $security }
    }
    $folder | Add-Member ScriptMethod RegisterTask {
        param($name, $xml, $flags, $user, $password, $logonType, $security)
        [void]$this.Calls.Add("rollback:$name")
        $this.Tasks[$name] = [pscustomobject]@{ Xml = $xml; Security = $security }
    }
    return $folder
}

Describe 'Installed startup toggle' {
    It 'disables both logon triggers while retaining manual starts, actions, principals, other triggers and DACLs' {
        $folder = New-TestFolder
        $original = @{}
        foreach ($name in @('Core', 'Collector')) { $original[$name] = $folder.GetTask($name) }
        Set-TaskStartup $folder $false
        foreach ($name in @('Core', 'Collector')) {
            $saved = $folder.GetTask($name)
            $saved.Enabled | Should Be $true
            $saved.Definition.Triggers[0].Enabled | Should Be $false
            $saved.Definition.Triggers[1].Enabled | Should Be $false
            ($saved.Definition.Actions | ConvertTo-Json -Compress) | Should Be ($original[$name].Definition.Actions | ConvertTo-Json -Compress)
            ($saved.Definition.Principal | ConvertTo-Json -Compress) | Should Be ($original[$name].Definition.Principal | ConvertTo-Json -Compress)
            ($saved.Definition.Settings | ConvertTo-Json -Compress) | Should Be ($original[$name].Definition.Settings | ConvertTo-Json -Compress)
            $saved.Security | Should Be $original[$name].Security
        }
    }
    It 'enables both logon triggers and restores a task disabled outside Timelens' {
        $folder = New-TestFolder
        Set-TaskStartup $folder $false
        $definition = $folder.Tasks.Core.Xml | ConvertFrom-Json
        $definition.Settings.Enabled = $false
        $folder.Tasks.Core.Xml = $definition | ConvertTo-Json -Depth 10 -Compress
        Set-TaskStartup $folder $true
        foreach ($name in @('Core', 'Collector')) {
            $folder.GetTask($name).Enabled | Should Be $true
            $folder.GetTask($name).Definition.Triggers[0].Enabled | Should Be $true
        }
    }
    It 'restores the original definitions if the second update fails' {
        $folder = New-TestFolder
        $coreXml = $folder.Tasks.Core.Xml
        $collectorXml = $folder.Tasks.Collector.Xml
        $folder.FailName = 'Collector'
        { Set-TaskStartup $folder $false } | Should Throw
        $folder.Tasks.Core.Xml | Should Be $coreXml
        $folder.Tasks.Collector.Xml | Should Be $collectorXml
        $folder.Calls.Contains('rollback:Core') | Should Be $true
        $folder.Calls.Contains('rollback:Collector') | Should Be $true
    }
    It 'does not update either task when a logon trigger is missing' {
        $folder = New-TestFolder
        $definition = $folder.Tasks.Collector.Xml | ConvertFrom-Json
        $definition.Triggers = @($definition.Triggers[1])
        $folder.Tasks.Collector.Xml = $definition | ConvertTo-Json -Depth 10 -Compress
        { Set-TaskStartup $folder $false } | Should Throw
        $folder.Calls.Count | Should Be 0
    }
}

Describe 'Startup choice during upgrades' {
    $script:interactiveUser = 'test-user'
    $script:TaskPath = '\Timelens\'
    Mock New-ScheduledTaskTrigger { [pscustomobject]@{ Enabled = $true } }
    It 'enables startup for a new installation' {
        Mock Get-ScheduledTask { $null }
        (New-ProductLogonTrigger 'Core').Enabled | Should Be $true
    }
    It 'retains a disabled logon trigger' {
        Mock Get-ScheduledTask { [pscustomobject]@{ Settings = [pscustomobject]@{ Enabled = $true }; Triggers = @([pscustomobject]@{ CimClass = [pscustomobject]@{ CimClassName = 'MSFT_TaskLogonTrigger' }; Enabled = $false }) } }
        (New-ProductLogonTrigger 'Core').Enabled | Should Be $false
    }
    It 'retains an enabled logon trigger' {
        Mock Get-ScheduledTask { [pscustomobject]@{ Settings = [pscustomobject]@{ Enabled = $true }; Triggers = @([pscustomobject]@{ CimClass = [pscustomobject]@{ CimClassName = 'MSFT_TaskLogonTrigger' }; Enabled = $true }) } }
        (New-ProductLogonTrigger 'Collector').Enabled | Should Be $true
    }
    It 'retains disabled startup when the task itself was disabled' {
        Mock Get-ScheduledTask { [pscustomobject]@{ Settings = [pscustomobject]@{ Enabled = $false }; Triggers = @([pscustomobject]@{ CimClass = [pscustomobject]@{ CimClassName = 'MSFT_TaskLogonTrigger' }; Enabled = $true }) } }
        (New-ProductLogonTrigger 'Collector').Enabled | Should Be $false
    }
}

Describe 'Installation directory contents' {
    $uninstallShortcut = [string][char]0x5378 + [char]0x8f7d + ' Timelens.lnk'
    function New-InstallFolder {
        $dir = Join-Path $TestDrive ([Guid]::NewGuid().ToString('N'))
        [void] (New-Item -ItemType Directory -Path $dir)
        Set-Content -LiteralPath (Join-Path $dir 'Timelens.exe') ''
        Set-Content -LiteralPath (Join-Path $dir $uninstallShortcut) ''
        return $dir
    }
    It 'accepts the uninstall shortcut and the data folders without walking their datasets' {
        $dir = New-InstallFolder
        foreach ($name in @('TimelensData', 'Data')) {
            [void] (New-Item -ItemType Directory -Path (Join-Path $dir $name))
            Set-Content -LiteralPath (Join-Path $dir "$name\timelens.db") ''
        }
        Assert-InstallDirectory $dir | Should Be $dir
    }
    It 'accepts the uninstall shortcut in every Setup language' {
        $dir = New-InstallFolder
        $names = @(
            'Uninstall Timelens.lnk',
            ([string][char]0x89e3 + [char]0x9664 + [char]0x5b89 + [char]0x88dd + ' Timelens.lnk'),
            ('Timelens ' + (-join ([char[]] @(0x3092, 0x30a2, 0x30f3, 0x30a4, 0x30f3, 0x30b9, 0x30c8, 0x30fc, 0x30eb, 0x3059, 0x308b))) + '.lnk'),
            ('Timelens ' + [char]0xc81c + [char]0xac70 + '.lnk')
        )
        foreach ($name in $names) { Set-Content -LiteralPath (Join-Path $dir $name) '' }
        Assert-InstallDirectory $dir | Should Be $dir
    }
    It 'rejects unrelated files' {
        $dir = New-InstallFolder
        Set-Content -LiteralPath (Join-Path $dir 'notes.lnk') ''
        { Assert-InstallDirectory $dir } | Should Throw
    }
    It 'rejects a data folder that is a file' {
        $dir = New-InstallFolder
        Set-Content -LiteralPath (Join-Path $dir 'TimelensData') ''
        { Assert-InstallDirectory $dir } | Should Throw
    }
}

Describe 'Modules of elevated scripts' {
    foreach ($name in @('maintenance.ps1', 'register-tasks.ps1', 'unregister-tasks.ps1')) {
        It "$name allows only Windows' own modules before it calls anything" {
            $tokens = $null
            $errors = $null
            $ast = [Management.Automation.Language.Parser]::ParseFile((Join-Path $installer $name), [ref]$tokens, [ref]$errors)
            $errors.Count | Should Be 0
            $ast.ParamBlock.Find({ param($node) $node -is [Management.Automation.Language.CommandAst] }, $true) | Should BeNullOrEmpty
            $ast.EndBlock.Statements[0].Extent.Text | Should Be '$env:PSModulePath = "$PSHOME\Modules"'
        }
    }
    It 'does not load a module of the same name from a folder in the environment' -Skip:$notElevated {
        $modules = Join-Path $TestDrive 'Modules'
        $marker = Join-Path $TestDrive 'loaded.txt'
        [void] (New-Item -ItemType Directory -Path (Join-Path $modules 'ScheduledTasks'))
        Set-Content -LiteralPath (Join-Path $modules 'ScheduledTasks\ScheduledTasks.psm1') @"
[IO.File]::WriteAllText('$marker', 'loaded')
function Get-ScheduledTask { }
Export-ModuleMember -Function Get-ScheduledTask
"@
        $powershell = Join-Path $PSHOME 'powershell.exe'
        # The elevated directory must have protected ancestors.
        $target = Join-Path $env:ProgramFiles ('Timelens-Test-' + [Guid]::NewGuid().ToString('N'))
        [void] (New-Item -ItemType Directory -Path $target)
        $reason = Join-Path $TestDrive 'reason.txt'
        $previous = $env:PSModulePath
        try {
            $env:PSModulePath = "$modules;$previous"
            & $powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -Command 'Get-ScheduledTask' | Out-Null
            # Otherwise this test would prove nothing.
            Test-Path -LiteralPath $marker | Should Be $true
            Remove-Item -LiteralPath $marker
            # The failure below is expected and also arrives on the error stream.
            $ErrorActionPreference = 'Continue'
            & $powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File (Join-Path $installer 'maintenance.ps1') `
                -Mode SetStartup -InstallDir $target -TaskPath '\Timelens-Acceptance-00000000-0000\' -ErrorFile $reason 2>&1 | Out-Null
            $LASTEXITCODE | Should Be 1
            # Or the step that runs these tests would end with it.
            $global:LASTEXITCODE = 0
        } finally {
            $env:PSModulePath = $previous
            Remove-Item -LiteralPath $target -Recurse -Force
        }
        # It got as far as asking for the tasks.
        (Get-Content -LiteralPath $reason -Raw) | Should Match 'Both Timelens tasks must be installed'
        Test-Path -LiteralPath $marker | Should Be $false
    }
}

Describe 'Failures of elevated scripts' {
    It 'compile their helper whatever libraries the environment names' -Skip:$notElevated {
        $previous = $env:LIB
        try {
            $env:LIB = 'C:\timelens-no-such-folder'
            $result = & (Join-Path $PSHOME 'powershell.exe') -NoProfile -NonInteractive -ExecutionPolicy Bypass -Command `
                "`$ErrorActionPreference = 'Stop'; . '$(Join-Path $installer 'path-safety.ps1')'; Import-PathHandle; [Timelens.PathHandle].Name; `$env:LIB"
        } finally { $env:LIB = $previous }
        $LASTEXITCODE | Should Be 0
        $result -join ' ' | Should Be 'PathHandle C:\timelens-no-such-folder'
    }
    It 'tell the uninstaller why' {
        $reason = Join-Path $TestDrive 'uninstall-reason.txt'
        $folder = Join-Path $TestDrive 'not-timelens'
        [void] (New-Item -ItemType Directory -Path $folder)
        Set-Content -LiteralPath (Join-Path $folder 'notes.txt') ''
        $ErrorActionPreference = 'Continue'
        & (Join-Path $PSHOME 'powershell.exe') -NoProfile -NonInteractive -ExecutionPolicy Bypass -File (Join-Path $installer 'unregister-tasks.ps1') `
            -InstallDir $folder -TaskPath '\Timelens-Acceptance-00000000-0000\' -DataMode Keep -ErrorFile $reason 2>&1 | Out-Null
        $LASTEXITCODE | Should Be 1
        $global:LASTEXITCODE = 0
        (Get-Content -LiteralPath $reason -Raw) | Should Match 'unrelated files'
    }
}

Describe 'Registering and removing an installation' {
    # Registers real tasks for the signed-in user, so only on a throwaway machine.
    $notDisposable = $notElevated -or -not $env:GITHUB_ACTIONS -or -not (Get-Process -Name explorer -ErrorAction SilentlyContinue)
    $task = '\Timelens-Acceptance-' + [Guid]::NewGuid().ToString() + '\'
    $app = Join-Path $TestDrive 'Apps\Timelens'
    $protected = Join-Path $env:ProgramFiles ('Timelens-Test-' + [Guid]::NewGuid().ToString('N'))
    $reason = Join-Path $TestDrive 'script-reason.txt'
    $calls = Join-Path $TestDrive 'calls.txt'

    # Runs an installed script as Setup does and returns its exit code.
    function Invoke-InstalledScript([string] $Name, [string[]] $Arguments) {
        Remove-Item -LiteralPath $reason -ErrorAction SilentlyContinue
        $ErrorActionPreference = 'Continue'
        $previous = $env:LIB
        try {
            $env:LIB = 'C:\timelens-no-such-folder'
            & (Join-Path $PSHOME 'powershell.exe') -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "$protected\internal\$Name" `
                -InstallDir $app -ElevatedDir $protected -TaskPath $task -ErrorFile $reason @Arguments 2>&1 | Out-Null
        } finally { $env:LIB = $previous }
        $code = $LASTEXITCODE
        $global:LASTEXITCODE = 0
        return $code
    }
    function Get-TaskNames { @(Get-ScheduledTask -TaskPath $task -ErrorAction SilentlyContinue | ForEach-Object TaskName | Sort-Object) -join ' ' }

    It 'works from the first installation to the removal' -Skip:$notDisposable {
        [void] (New-Item -ItemType Directory -Path "$protected\internal", $app)
        try {
            Copy-Item -Path (Join-Path $installer '*.ps1') -Destination "$protected\internal"
            # Stands in for both programs: notes how it was called and refuses one directory.
            Add-Type -OutputType ConsoleApplication -OutputAssembly "$app\Timelens.exe" -TypeDefinition @"
public static class Program {
    public static int Main(string[] arguments) {
        string line = string.Join("|", arguments);
        System.IO.File.AppendAllText(@"$calls", line + "\n");
        string result = @"$TestDrive\uninstall-result.txt";
        if (line == "--uninstall-data" && System.IO.File.Exists(result))
            return int.Parse(System.IO.File.ReadAllText(result));
        return line.Contains("Denied") ? 1 : 0;
    }
}
"@
            Copy-Item -LiteralPath "$app\Timelens.exe" -Destination "$protected\Timelens.Collector.exe"

            # A directory the user cannot use costs only the choice, not the installation.
            Invoke-InstalledScript 'register-tasks.ps1' @('-UserDataDirectory', "$TestDrive\Denied") | Should Be 3
            Get-Content -LiteralPath $reason -Raw | Should Match 'where this user can write'
            Get-TaskNames | Should Be 'Collector Core'
            # The message sends the user to the app's settings, which can move the data here.
            $user = [System.Security.Principal.WindowsIdentity]::GetCurrent().User
            $granted = (Get-Acl -LiteralPath "$app\TimelensData").GetAccessRules($true, $false, [System.Security.Principal.SecurityIdentifier]) |
                Where-Object { $_.IdentityReference -eq $user -and ([int] $_.FileSystemRights -band 2) }
            @($granted).Count | Should Be 1
            Invoke-InstalledScript 'register-tasks.ps1' @('-UserDataDirectory', "$protected\Data") | Should Be 3
            Get-Content -LiteralPath $reason -Raw | Should Match 'protected collector directory'

            Invoke-InstalledScript 'register-tasks.ps1' @('-UserDataDirectory', "$app\TimelensData") | Should Be 0
            Test-Path -LiteralPath "$app\TimelensData" | Should Be $true
            Get-Content -LiteralPath $calls -Raw | Should Match '--set-data-location\|.*TimelensData'
            (Get-ScheduledTask -TaskPath $task -TaskName 'Collector').Principal.RunLevel | Should Be 'Highest'
            (Get-ScheduledTask -TaskPath $task -TaskName 'Core').Principal.RunLevel | Should Be 'Limited'

            Invoke-InstalledScript 'maintenance.ps1' @('-Mode', 'SetStartup', '-StartupState', 'Disabled') | Should Be 0
            # An upgrade keeps that choice.
            Invoke-InstalledScript 'maintenance.ps1' @('-Mode', 'PrepareUpgrade') | Should Be 0
            Invoke-InstalledScript 'register-tasks.ps1' @() | Should Be 0
            @(Get-ScheduledTask -TaskPath $task | ForEach-Object { $_.Triggers[0].Enabled }) -join ' ' | Should Be 'False False'

            # Data that could not be deleted keeps the installation, to try again.
            Set-Content -LiteralPath "$TestDrive\uninstall-result.txt" 1
            Invoke-InstalledScript 'unregister-tasks.ps1' @('-DataMode', 'Delete') | Should Be 1
            Get-Content -LiteralPath $reason -Raw | Should Match 'returned 1'
            Get-TaskNames | Should Be 'Collector Core'
            # A copy may be somewhere else, but what comes after the data fails: the reason
            # says to look first, as trying again deletes the list.
            Set-Content -LiteralPath "$TestDrive\uninstall-result.txt" 20
            $service = New-Object -ComObject 'Schedule.Service'
            $service.Connect()
            $held = $task.Trim('\') + '\Held'
            [void] $service.GetFolder('\').CreateFolder($held)
            Invoke-InstalledScript 'unregister-tasks.ps1' @('-DataMode', 'Delete') | Should Be 1
            Get-Content -LiteralPath $reason -Raw | Should Match 'Before trying again.*timelens\.log'
            $service.GetFolder('\').DeleteFolder($held, 0)
            # With nothing in the way it is no failure: only the uninstaller hears of it.
            Invoke-InstalledScript 'unregister-tasks.ps1' @('-DataMode', 'Delete') | Should Be 20
            Test-Path -LiteralPath $reason | Should Be $false
            Get-TaskNames | Should Be ''
            Remove-Item -LiteralPath "$TestDrive\uninstall-result.txt"
            Invoke-InstalledScript 'register-tasks.ps1' @() | Should Be 0
            Get-TaskNames | Should Be 'Collector Core'

            Invoke-InstalledScript 'unregister-tasks.ps1' @('-DataMode', 'Delete') | Should Be 0
            Get-TaskNames | Should Be ''
            @(Get-Content -LiteralPath $calls)[-1] | Should Be '--uninstall-data'
            # The folder the scripts compile in is gone each time.
            @(Get-ChildItem -LiteralPath "$env:windir\Temp" -Filter 'Timelens-*').Count | Should Be 0
        } finally {
            Get-ScheduledTask -TaskPath $task -ErrorAction SilentlyContinue | Unregister-ScheduledTask -Confirm:$false
            Remove-Item -LiteralPath $protected -Recurse -Force
        }
    }
}

Describe 'Installation directory permissions' {
    $users = [System.Security.Principal.SecurityIdentifier]::new('S-1-5-32-545')
    $administrators = 'S-1-5-32-544'
    function New-TestInstall([string] $Name = [Guid]::NewGuid().ToString('N')) {
        $dir = Join-Path $TestDrive "$Name\Timelens"
        [void] (New-Item -ItemType Directory -Path (Join-Path $dir 'internal') -Force)
        Set-Content -LiteralPath (Join-Path $dir 'Timelens.exe') ''
        Set-Content -LiteralPath (Join-Path $dir 'internal\maintenance.ps1') ''
        return $dir
    }
    function New-Outside {
        $dir = Join-Path $TestDrive ([Guid]::NewGuid().ToString('N'))
        [void] (New-Item -ItemType Directory -Path $dir)
        return $dir
    }
    function Add-UserModify([string] $Path) {
        $acl = Get-Acl -LiteralPath $Path
        $acl.AddAccessRule([System.Security.AccessControl.FileSystemAccessRule]::new($users, 'Modify', 'Allow'))
        Set-Acl -LiteralPath $Path -AclObject $acl
    }
    function Get-Rules([string] $Path) {
        (Get-Acl -LiteralPath $Path).GetAccessRules($true, $true, [System.Security.Principal.SecurityIdentifier])
    }
    function Test-UserCanWrite([string] $Path) {
        # FILE_WRITE_DATA.
        @(Get-Rules $Path | Where-Object { $_.IdentityReference -eq $users -and ([int] $_.FileSystemRights -band 2) }).Count -gt 0
    }

    It 'leaves only administrators able to change what is installed, and the data folder to its user' -Skip:$notElevated {
        $dir = New-TestInstall
        $data = Join-Path $dir 'TimelensData'
        [void] (New-Item -ItemType Directory -Path $data)
        foreach ($item in @($dir, "$dir\Timelens.exe", "$dir\internal", "$dir\internal\maintenance.ps1", $data)) { Add-UserModify $item }

        (Set-InstallPathAcl -Path $dir).Dispose()

        $root = Get-Acl -LiteralPath $dir
        $root.AreAccessRulesProtected | Should Be $true
        @(Get-Rules $dir | ForEach-Object { $_.IdentityReference.Value } | Sort-Object) -join ' ' | Should Be 'S-1-5-18 S-1-5-32-544 S-1-5-32-545'
        foreach ($item in @($dir, "$dir\Timelens.exe", "$dir\internal", "$dir\internal\maintenance.ps1")) {
            Test-UserCanWrite $item | Should Be $false
            (Get-Acl -LiteralPath $item).GetOwner([System.Security.Principal.SecurityIdentifier]).Value | Should Be $administrators
        }
        foreach ($item in @("$dir\Timelens.exe", "$dir\internal", "$dir\internal\maintenance.ps1")) {
            @(Get-Rules $item).Count | Should Be 3
            @(Get-Rules $item | Where-Object { -not $_.IsInherited }).Count | Should Be 0
            (Get-Acl -LiteralPath $item).AreAccessRulesProtected | Should Be $false
        }
        Test-UserCanWrite $data | Should Be $true
    }
    It 'keeps the folder and those above it in place while its handle is open' -Skip:$notElevated {
        $dir = New-TestInstall 'held'
        $parent = Split-Path -Parent $dir
        $handle = Set-InstallPathAcl -Path $dir
        try {
            { [IO.Directory]::Move($dir, "$dir-moved") } | Should Throw
            { [IO.Directory]::Move($parent, "$parent-moved") } | Should Throw
        } finally { $handle.Dispose() }
        [IO.Directory]::Move($parent, "$parent-moved")
        Test-Path -LiteralPath $dir | Should Be $false
    }
    It 'refuses a link in the path or in the folder and leaves its target alone' -Skip:$notElevated {
        $target = New-TestInstall
        $before = (Get-Acl -LiteralPath $target).Sddl
        $link = Join-Path $TestDrive 'link'
        [void] (New-Item -ItemType Junction -Path $link -Value $target)
        { Set-InstallPathAcl -Path $link } | Should Throw
        $above = Join-Path $TestDrive 'above'
        [void] (New-Item -ItemType Junction -Path $above -Value (Split-Path -Parent $target))
        { Set-InstallPathAcl -Path (Join-Path $above 'Timelens') } | Should Throw
        (Get-Acl -LiteralPath $target).Sddl | Should Be $before

        $dir = New-TestInstall
        $outside = New-Outside
        $before = (Get-Acl -LiteralPath $outside).Sddl
        Remove-Item -LiteralPath (Join-Path $dir 'internal') -Recurse
        [void] (New-Item -ItemType Junction -Path (Join-Path $dir 'internal') -Value $outside)
        { Reset-InstallItemAcl -Folder $dir } | Should Throw
        { Set-InstallPathAcl -Path $dir } | Should Throw
        (Get-Acl -LiteralPath $outside).Sddl | Should Be $before
        foreach ($junction in @($link, $above, (Join-Path $dir 'internal'))) { [IO.Directory]::Delete($junction) }
    }
    It 'refuses a file that has a second name' -Skip:$notElevated {
        $dir = New-TestInstall
        $outside = Join-Path (New-Outside) 'other.txt'
        Set-Content -LiteralPath $outside ''
        $before = (Get-Acl -LiteralPath $outside).Sddl
        Remove-Item -LiteralPath (Join-Path $dir 'Timelens.exe')
        [void] (New-Item -ItemType HardLink -Path (Join-Path $dir 'Timelens.exe') -Value $outside)
        { Set-InstallPathAcl -Path $dir } | Should Throw
        (Get-Acl -LiteralPath $outside).Sddl | Should Be $before
    }
    It 'refuses a folder that is not only Timelens' -Skip:$notElevated {
        $dir = New-Outside
        Set-Content -LiteralPath (Join-Path $dir 'notes.txt') ''
        $before = (Get-Acl -LiteralPath $dir).Sddl
        { Set-InstallPathAcl -Path $dir } | Should Throw
        (Get-Acl -LiteralPath $dir).Sddl | Should Be $before
    }
    It 'makes a new data folder for the user in place of an empty one or a link' -Skip:$notElevated {
        $script:interactiveUser = $users.Translate([System.Security.Principal.NTAccount]).Value
        $dir = New-TestInstall
        $data = Join-Path $dir 'TimelensData'
        $outside = New-Outside
        $before = (Get-Acl -LiteralPath $outside).Sddl
        $handle = Set-InstallPathAcl -Path $dir
        try {
            New-InstallDataDirectory -Path $data
            Test-UserCanWrite $data | Should Be $true
            Test-UserCanWrite $dir | Should Be $false
            # What the user puts in it belongs to the user, as in any folder.
            Set-Content -LiteralPath (Join-Path $data 'probe.txt') ''
            Test-UserCanWrite (Join-Path $data 'probe.txt') | Should Be $true
            Remove-Item -LiteralPath (Join-Path $data 'probe.txt')
            New-InstallDataDirectory -Path $data
            [IO.Directory]::Delete($data)
            [void] (New-Item -ItemType Junction -Path $data -Value $outside)
            New-InstallDataDirectory -Path $data
        } finally { $handle.Dispose() }
        (Get-Item -LiteralPath $data).Attributes -band [IO.FileAttributes]::ReparsePoint | Should Be 0
        Test-UserCanWrite $data | Should Be $true
        (Get-Acl -LiteralPath $outside).Sddl | Should Be $before

        Set-Content -LiteralPath (Join-Path $data 'timelens.sqlite3') ''
        { New-InstallDataDirectory -Path $data } | Should Throw
        Test-Path -LiteralPath (Join-Path $data 'timelens.sqlite3') | Should Be $true
    }
}

Describe 'Data directory choice' {
    function New-Folder([string] $Name) {
        $dir = Join-Path $TestDrive $Name
        [void] (New-Item -ItemType Directory -Path $dir -Force)
        return $dir
    }
    function Get-ShortPath([string] $Path) { (New-Object -ComObject Scripting.FileSystemObject).GetFolder($Path).ShortPath }
    $script:resolvedInstallDir = New-Folder 'Long application folder\Timelens'
    $script:resolvedElevatedDir = New-Folder 'Long protected folder\Timelens'
    $shortInstall = Get-ShortPath $resolvedInstallDir
    $shortElevated = Get-ShortPath $resolvedElevatedDir
    $noShortNames = $notElevated -or (Split-Path -Parent $shortElevated | Split-Path -Leaf) -eq 'Long protected folder'

    It 'accepts an empty or new folder elsewhere' -Skip:$notElevated {
        $empty = New-Folder 'Records'
        Assert-UserDataDirectory $empty | Should Be $empty
        Assert-UserDataDirectory "$empty\New\Timelens\" | Should Be "$empty\New\Timelens"
        # The name only begins like the protected folder's.
        Assert-UserDataDirectory "$resolvedElevatedDir-data" | Should Be "$resolvedElevatedDir-data"
    }
    It 'accepts only the data folder inside the installation' -Skip:$notElevated {
        Assert-UserDataDirectory "$resolvedInstallDir\TimelensData" | Should Be "$resolvedInstallDir\TimelensData"
        foreach ($path in @($resolvedInstallDir, "$resolvedInstallDir\Other", "$resolvedInstallDir\TimelensData\Nested", $resolvedElevatedDir, "$resolvedElevatedDir\TimelensData")) {
            { Assert-UserDataDirectory $path } | Should Throw
        }
    }
    It 'sees through 8.3 names' -Skip:$noShortNames {
        Assert-UserDataDirectory "$shortInstall\TimelensData" | Should Be "$resolvedInstallDir\TimelensData"
        foreach ($path in @($shortElevated, "$shortElevated\TimelensData", "$shortInstall\Other")) {
            { Assert-UserDataDirectory $path } | Should Throw
        }
        Test-SameOrInside $shortElevated $resolvedElevatedDir | Should Be $true
        Test-SameOrInside $shortElevated $resolvedInstallDir | Should Be $false
    }
    It 'refuses a folder with files, a file and a link' -Skip:$notElevated {
        $used = New-Folder 'Used'
        Set-Content -LiteralPath (Join-Path $used 'notes.txt') ''
        { Assert-UserDataDirectory $used } | Should Throw
        { Assert-UserDataDirectory (Join-Path $used 'notes.txt') } | Should Throw
        $link = Join-Path $TestDrive 'data-link'
        [void] (New-Item -ItemType Junction -Path $link -Value (New-Folder 'Linked'))
        { Assert-UserDataDirectory (Join-Path $link 'Timelens') } | Should Throw
        [IO.Directory]::Delete($link)
    }
}

Describe 'User for maintenance' {
    $script:TaskPath = '\Timelens\'
    $current = [System.Security.Principal.WindowsIdentity]::GetCurrent()
    Mock Get-InteractiveUser { 'explorer-user' }
    Mock Get-Process { [pscustomobject]@{ UserName = [System.Security.Principal.WindowsIdentity]::GetCurrent().Name } }
    It 'is the one the core task is registered for' {
        $script:oldCoreTask = [pscustomobject]@{ TaskName = 'Core' }
        $script:registeredUser = $current.User.Value
        Mock Export-ScheduledTask { "<Task><Principals><Principal><UserId>$script:registeredUser</UserId></Principal></Principals></Task>" }
        Get-ProductUser | Should Be $current.Name
        $script:registeredUser = $current.Name
        Get-ProductUser | Should Be $current.Name
    }
    It 'is not whoever else is signed in' {
        $script:oldCoreTask = [pscustomobject]@{ TaskName = 'Core' }
        # The built-in Guest account.
        $script:registeredUser = $current.User.AccountDomainSid.Value + '-501'
        Mock Export-ScheduledTask { "<Task><Principals><Principal><UserId>$script:registeredUser</UserId></Principal></Principals></Task>" }
        { Get-ProductUser } | Should Throw 'who is not signed in'
    }
    It 'is the signed-in one while no task is registered' {
        $script:oldCoreTask = $null
        Get-ProductUser | Should Be 'explorer-user'
    }
}

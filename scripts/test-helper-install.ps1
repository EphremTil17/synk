#requires -Version 7
<#
.SYNOPSIS
Installs, uses and removes the real admin helper on a PC that may be thrown away.

.DESCRIPTION
The tests of crates/synk-helper use a fake PC. This script does the same on a real one: it installs
the helper for the current user, checks every place an install writes to, starts the service, says
hello to it as Synk does, repeats the install while a connection is open, removes everything and
checks that nothing is left. It sends no input event.

It changes HKLM, Program Files and the service manager, so it runs only as administrator, only with
-ThrowawayPc, and never on a PC that has the helper or a trace of it already. Meant for a CI runner
or Windows Sandbox.

.EXAMPLE
pwsh scripts/test-helper-install.ps1 -ThrowawayPc -Exe target/release/synk-helper.exe
#>
param(
    [string]$Exe = "target/release/synk-helper.exe",
    # Says that this PC may be changed and is not used for anything else.
    [switch]$ThrowawayPc
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$administrator = [Security.Principal.WindowsBuiltInRole]::Administrator
if (-not $ThrowawayPc) {
    throw "This installs a service with system rights on this PC. On a PC meant for that, add -ThrowawayPc."
}
if (-not ([Security.Principal.WindowsPrincipal]$identity).IsInRole($administrator)) {
    throw "Run this as administrator."
}

$exe = (Resolve-Path $Exe).Path
$me = $identity.User.Value
$session = [Diagnostics.Process]::GetCurrentProcess().SessionId
$system = "S-1-5-18"
$administrators = "S-1-5-32-544"
$users = "S-1-5-32-545"

# The names of crates/synk-helper (section 4.1 of its plan), spelled out: a test that took them from
# the code would not notice a wrong one.
$serviceName = "SynkHelper"
$folder = Join-Path ([Environment]::GetFolderPath("ProgramFiles")) "Synk Helper"
$installed = Join-Path $folder "synk-helper.exe"
$stateKey = "HKLM:\SOFTWARE\Synk Helper"
$appsKey = "HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\Synk Helper"
$eventKey = "HKLM:\SYSTEM\CurrentControlSet\Services\EventLog\Application\Synk Helper"
$serviceKey = "HKLM:\SYSTEM\CurrentControlSet\Services\$serviceName"
$pipeName = "ProtectedPrefix\Administrators\SynkHelper"
$protocol = 1

$script:checks = 0
function Assert-Same($what, $expected, $actual) {
    $script:checks++
    $wanted = @($expected) -join "`n"
    $found = @($actual) -join "`n"
    if ($wanted -cne $found) { throw "$what`: expected`n$wanted`nbut found`n$found" }
}
function Assert-That($what, [bool]$holds) {
    $script:checks++
    if (-not $holds) { throw "Not so: $what" }
}

function Wait-Until([string]$what, [int]$seconds, [scriptblock]$done) {
    $deadline = (Get-Date).AddSeconds($seconds)
    while (-not (& $done)) {
        if ((Get-Date) -gt $deadline) { throw "Timed out after $seconds s: $what" }
        Start-Sleep -Milliseconds 100
    }
}

# Runs the helper, a program without a console, and returns its exit code.
function Invoke-Helper([string]$program, [string[]]$arguments) {
    $start = [Diagnostics.ProcessStartInfo]::new($program)
    $start.UseShellExecute = $false
    foreach ($argument in $arguments) { $start.ArgumentList.Add($argument) }
    $process = [Diagnostics.Process]::Start($start)
    if (-not $process.WaitForExit(60000)) {
        $process.Kill()
        throw "synk-helper.exe $arguments did not end within 60 s."
    }
    $process.ExitCode
}

# Every entry of an access list as "<allow or deny> <who> <rights> <inheritance>", in order.
function Get-Entries([Security.AccessControl.RawSecurityDescriptor]$descriptor) {
    foreach ($entry in $descriptor.DiscretionaryAcl) {
        $inherits = $entry.AceFlags -band [Security.AccessControl.AceFlags]::InheritanceFlags
        "$($entry.AceQualifier) $($entry.SecurityIdentifier.Value) 0x$($entry.AccessMask.ToString('x')) $([int]$inherits)"
    }
}
function Get-FileDescriptor([string]$path) {
    [Security.AccessControl.RawSecurityDescriptor]::new((Get-Acl -LiteralPath $path).Sddl)
}
function Get-ServiceDescriptor([string]$name) {
    $sddl = (& "$env:SystemRoot\System32\sc.exe" sdshow $name) -join ""
    if ($LASTEXITCODE -ne 0) { throw "sc sdshow $name`: $sddl" }
    [Security.AccessControl.RawSecurityDescriptor]::new($sddl.Trim())
}

function Get-HelperService { Get-CimInstance Win32_Service -Filter "Name='$serviceName'" }
function Get-HelperProcess { Get-CimInstance Win32_Process -Filter "Name='synk-helper.exe'" }
function Get-Leftover {
    Get-ChildItem -LiteralPath "$env:SystemRoot\Temp" -Filter "synk-helper-*.old" -File | ForEach-Object FullName
}

function Assert-NothingInstalled([string]$when) {
    Assert-That "$when`: no service" ($null -eq (Get-HelperService))
    Assert-That "$when`: no service key" (-not (Test-Path -LiteralPath $serviceKey))
    foreach ($place in $folder, $stateKey, $appsKey, $eventKey) {
        Assert-That "$when`: no $place" (-not (Test-Path -LiteralPath $place))
    }
    Assert-Same "$when`: no process of the helper" 0 @(Get-HelperProcess).Count
}

function Assert-Installed([string]$when) {
    # The service
    $service = Get-HelperService
    Assert-That "$when`: the service exists" ($null -ne $service)
    Assert-Same "$when`: service configuration" @(
        "Synk Helper", "`"$installed`" --service", "LocalSystem", "Manual", "Own Process", "Normal"
    ) @(
        $service.DisplayName, $service.PathName, $service.StartName, $service.StartMode,
        $service.ServiceType, $service.ErrorControl
    )
    Assert-Same "$when`: the service's privileges" @(
        "SeTcbPrivilege", "SeAssignPrimaryTokenPrivilege", "SeIncreaseQuotaPrivilege"
    ) (Get-ItemProperty -LiteralPath $serviceKey).RequiredPrivileges
    Assert-Same "$when`: rights on the service (0x10 is start)" @(
        "AccessAllowed $system 0xf01ff 0", "AccessAllowed $administrators 0xf01ff 0", "AccessAllowed $me 0x10 0"
    ) (Get-Entries (Get-ServiceDescriptor $serviceName))

    # The folder and the program
    foreach ($place in @{ Path = $folder; Inherits = 3 }, @{ Path = $installed; Inherits = 0 }) {
        $descriptor = Get-FileDescriptor $place.Path
        Assert-Same "$when`: owner of $($place.Path)" $administrators $descriptor.Owner.Value
        Assert-That "$when`: $($place.Path) inherits no rights" (
            $descriptor.ControlFlags.HasFlag([Security.AccessControl.ControlFlags]::DiscretionaryAclProtected))
        Assert-Same "$when`: rights on $($place.Path)" @(
            "AccessAllowed $system 0x1f01ff $($place.Inherits)"
            "AccessAllowed $administrators 0x1f01ff $($place.Inherits)"
            "AccessAllowed $users 0x1200a9 $($place.Inherits)"
        ) (Get-Entries $descriptor)
    }
    Assert-Same "$when`: files in the folder" @("synk-helper.exe") (Get-ChildItem -LiteralPath $folder -Force).Name
    Assert-Same "$when`: the program is this one" (Get-FileHash -LiteralPath $exe).Hash (Get-FileHash -LiteralPath $installed).Hash

    # The state
    $state = Get-Item -LiteralPath $stateKey
    Assert-Same "$when`: values of the state key" @("Revision", "Users") ($state.GetValueNames() | Sort-Object)
    Assert-Same "$when`: kinds of the state" @("DWord", "MultiString") @(
        $state.GetValueKind("Revision"), $state.GetValueKind("Users"))
    Assert-That "$when`: a revision" ($state.GetValue("Revision") -ge 1)
    Assert-Same "$when`: users" @($me) $state.GetValue("Users")
    $writing = [Security.AccessControl.RegistryRights]"SetValue, CreateSubKey, CreateLink, Delete, ChangePermissions, TakeOwnership"
    # CREATOR OWNER stands for the owner, which is checked too. TERMINAL SERVER USER may write every
    # program's entry in Settings > Apps, by Windows' own rule; the helper reads nothing from there.
    $mayWrite = $system, $administrators, "S-1-3-0"
    foreach ($key in $stateKey, $appsKey, $eventKey) {
        $acl = Get-Acl -LiteralPath $key
        $owner = $acl.GetOwner([Security.Principal.SecurityIdentifier]).Value
        Assert-That "$when`: $key belongs to administrators or the system, not $owner" ($owner -in $system, $administrators)
        foreach ($rule in $acl.GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier])) {
            $writes = $rule.AccessControlType -eq "Allow" -and ([int]$rule.RegistryRights -band [int]$writing)
            Assert-That "$when`: $($rule.IdentityReference) may not write $key" (
                -not $writes -or $rule.IdentityReference.Value -in $mayWrite -or
                ($key -eq $appsKey -and $rule.IdentityReference.Value -eq "S-1-5-13"))
        }
    }

    # Settings > Apps and the Event Log source
    $apps = Get-ItemProperty -LiteralPath $appsKey
    Assert-Same "$when`: the entry in Settings > Apps" @(
        "Synk Helper", $installed, "`"$installed`" --uninstall", 1, 1
    ) @($apps.DisplayName, $apps.DisplayIcon, $apps.UninstallString, $apps.NoModify, $apps.NoRepair)
    Assert-That "$when`: a version and a publisher" ($apps.DisplayVersion -match '^\d+\.\d+\.\d+$' -and $apps.Publisher)
    $source = Get-Item -LiteralPath $eventKey
    Assert-Same "$when`: the Event Log source" @("%SystemRoot%\System32\EventCreate.exe", 7) @(
        $source.GetValue("EventMessageFile", $null, "DoNotExpandEnvironmentNames"), $source.GetValue("TypesSupported"))
}

# A connection as Synk makes it: start the service, open the pipe so that the service can see who
# this is but not act as this user, and check that it is the system's.
function Connect-Helper {
    if ((Get-Service $serviceName).Status -ne "Running") { Start-Service $serviceName }
    $pipe = [IO.Pipes.NamedPipeClientStream]::new(".", $pipeName, [IO.Pipes.PipeDirection]::InOut,
        [IO.Pipes.PipeOptions]::Asynchronous, [Security.Principal.TokenImpersonationLevel]::Identification)
    $pipe.Connect(5000)
    if ($session -eq 0) { return $pipe }
    $owner = [IO.Pipes.PipesAclExtensions]::GetAccessControl($pipe).GetOwner([Security.Principal.SecurityIdentifier])
    Assert-Same "the pipe's owner" $system $owner.Value
    $pipe
}
# The next byte, or -1 once the other end has closed the connection.
function Read-Byte([IO.Pipes.NamedPipeClientStream]$pipe) {
    $buffer = [byte[]]::new(1)
    try {
        $read = $pipe.ReadAsync($buffer, 0, 1)
        $answered = $read.Wait(10000)
    } catch {
        return -1
    }
    if (-not $answered) { throw "The helper did not answer within 10 s." }
    if ($read.Result -eq 0) { -1 } else { [int]$buffer[0] }
}
function Send-Bytes([IO.Pipes.NamedPipeClientStream]$pipe, [byte[]]$bytes) {
    $pipe.Write($bytes, 0, $bytes.Length)
    $pipe.Flush()
}
function Assert-Ended([IO.Pipes.NamedPipeClientStream]$pipe, [string]$why) {
    Assert-Same "the connection ends $why" -1 (Read-Byte $pipe)
    $pipe.Dispose()
}

# What the helper wrote to the Event Log since $since, as "<id> <text>".
function Get-HelperEvents([datetime]$since) {
    Get-WinEvent -FilterHashtable @{ LogName = "Application"; StartTime = $since } -ErrorAction SilentlyContinue |
        Where-Object ProviderName -EQ "Synk Helper" | ForEach-Object { "$($_.Id) $($_.Message)" }
}

if ((Get-HelperService) -or (Test-Path -LiteralPath $folder) -or (Test-Path -LiteralPath $stateKey)) {
    throw "The helper, or a part of it, is on this PC already. This test would remove it."
}
Assert-NothingInstalled "at first"
$leftoversBefore = @(Get-Leftover)
$began = Get-Date

try {
    Write-Output "Forms that are not documented, and SIDs that are no user, change nothing"
    $forms = @(@(), @("--help"), @("--install"), @("--install", $me, "more"), @("--uninstall", $me), @("--inject", "1"))
    foreach ($form in $forms) {
        Assert-Same "exit code of '$form'" 87 (Invoke-Helper $exe $form)
    }
    foreach ($nobody in $administrators, "S-1-1-0", "S-1-5-21-1-2-3-4", "someone") {
        Assert-That "'$nobody' is refused" ((Invoke-Helper $exe @("--install", $nobody)) -ne 0)
    }
    Assert-NothingInstalled "after refused forms"

    Write-Output "Install for $me"
    Assert-Same "exit code of the install" 0 (Invoke-Helper $exe @("--install", $me))
    Assert-Installed "after the install"
    Assert-Same "the service waits for Synk" "Stopped" (Get-HelperService).State

    $answers = $session -ne 0
    if ($answers) {
        Write-Output "Connect from session $session"
        $pipe = Connect-Helper
        Send-Bytes $pipe @($protocol)
        Assert-Same "the hello's answer" $protocol (Read-Byte $pipe)
        $running = Get-HelperProcess
        Assert-Same "the service's process and one injector" @(0, $session) ($running.SessionId | Sort-Object)
        foreach ($process in $running) {
            $owner = Invoke-CimMethod -InputObject $process -MethodName GetOwnerSid
            Assert-Same "the user of process $($process.ProcessId)" $system $owner.Sid
        }

        # A frame of no events is not a frame, so the injector ends the connection.
        Send-Bytes $pipe @(0, 0)
        Assert-Ended $pipe "after an invalid frame"
        Wait-Until "the injector ends" 5 { @(Get-HelperProcess).Count -le 1 }

        $first = Connect-Helper
        Send-Bytes $first @($protocol)
        Assert-Same "the answer on a new connection" $protocol (Read-Byte $first)
        $second = Connect-Helper
        Assert-Ended $first "when the same session connects again"
        Send-Bytes $second @($protocol)
        Assert-Same "the answer on the connection that replaced it" $protocol (Read-Byte $second)
        $second.Dispose()
    } else {
        # The helper serves users' sessions only, and the runner may run this one as a service.
        Write-Output "::warning::This runs in session 0, where the helper must refuse: the hello could not be tested."
        $pipe = Connect-Helper
        Assert-Ended $pipe "at once in session 0"
    }
    # Either way one program was refused. The text shows that the message file is the right one.
    Wait-Until "an Event Log entry about the refused program" 10 {
        @(Get-HelperEvents $began) -match '^2 A program was refused: '
    }

    Write-Output "The service stops by itself"
    Wait-Until "the idle service stops" 30 { (Get-HelperService).State -eq "Stopped" }
    Wait-Until "its process ends" 5 { @(Get-HelperProcess).Count -eq 0 }

    Write-Output "Install again while the service runs"
    if ($answers) {
        $pipe = Connect-Helper
        Send-Bytes $pipe @($protocol)
        Assert-Same "the answer before the second install" $protocol (Read-Byte $pipe)
    } else {
        Start-Service $serviceName
    }
    Assert-Same "exit code of the second install" 0 (Invoke-Helper $exe @("--install", $me))
    if ($answers) { Assert-Ended $pipe "when the helper is updated" }
    Assert-Installed "after the second install"

    Write-Output "Install over the helper of a newer Synk, which keeps everything but its users"
    Set-ItemProperty -LiteralPath $stateKey -Name Revision -Value 1000
    Set-ItemProperty -LiteralPath $stateKey -Name Users -Value ([string[]]@())
    Set-Service $serviceName -DisplayName "Newer Helper" -StartupType Automatic
    & "$env:SystemRoot\System32\sc.exe" sdset $serviceName "D:P(A;;0xf01ff;;;SY)(A;;0xf01ff;;;BA)(A;;LC;;;BU)" | Out-Null
    Assert-Same "exit code of the access list for the newer helper" 0 $LASTEXITCODE
    $hash = (Get-FileHash -LiteralPath $installed).Hash
    Add-Content -LiteralPath $installed -Value "newer"
    $newer = (Get-FileHash -LiteralPath $installed).Hash
    Assert-That "the newer program differs" ($newer -ne $hash)
    foreach ($time in "first", "second") {
        Assert-Same "exit code of the $time install over a newer helper" 0 (Invoke-Helper $exe @("--install", $me))
        Assert-Same "the newer program" $newer (Get-FileHash -LiteralPath $installed).Hash
        $service = Get-HelperService
        Assert-Same "the newer service's settings" @("Newer Helper", "Auto") @($service.DisplayName, $service.StartMode)
        Assert-Same "rights on the newer service after the $time install" @(
            "AccessAllowed $system 0xf01ff 0", "AccessAllowed $administrators 0xf01ff 0", "AccessAllowed $users 0x4 0",
            "AccessAllowed $me 0x10 0"
        ) (Get-Entries (Get-ServiceDescriptor $serviceName))
        $state = Get-Item -LiteralPath $stateKey
        Assert-Same "the newer state" @(1000, $me) (@($state.GetValue("Revision")) + $state.GetValue("Users"))
    }
    Set-ItemProperty -LiteralPath $stateKey -Name Revision -Value 0
    Assert-Same "exit code of the install over an older helper" 0 (Invoke-Helper $exe @("--install", $me))
    Assert-Installed "after the install over an older helper"

    Write-Output "Uninstall with the installed program, as Settings > Apps does"
    if (-not $answers) { Start-Service $serviceName } else { $pipe = Connect-Helper }
    Assert-Same "exit code of the uninstall" 0 (Invoke-Helper $installed @("--uninstall"))
    if ($answers) { $pipe.Dispose() }
    Assert-NothingInstalled "after the uninstall"
    # A program cannot delete itself: its file waits in Windows' temporary folder for the restart.
    $moved = @(Get-Leftover | Where-Object { $_ -notin $leftoversBefore })
    Assert-That "the program that removed itself waits for the restart" ($moved.Count -ge 1)
    $pending = (Get-ItemProperty "HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager").PendingFileRenameOperations
    foreach ($file in $moved) {
        Assert-That "Windows deletes $file at the restart" (@($pending | Where-Object { $_.EndsWith("\??\$file") }).Count -eq 1)
    }

    Write-Output "Uninstall when there is nothing, then install and uninstall with this program"
    Assert-Same "exit code with nothing to remove" 0 (Invoke-Helper $exe @("--uninstall"))
    Assert-Same "exit code of the third install" 0 (Invoke-Helper $exe @("--install", $me))
    Assert-Installed "after the third install"
    Assert-Same "exit code of the last uninstall" 0 (Invoke-Helper $exe @("--uninstall"))
    Assert-NothingInstalled "at the end"
    Assert-Same "nothing more waits for the restart" $moved.Count @(Get-Leftover | Where-Object { $_ -notin $leftoversBefore }).Count
} catch {
    Write-Output "What the helper wrote to the Event Log:"
    Get-HelperEvents $began | Out-Host
    [void](Invoke-Helper $exe @("--uninstall"))
    throw
}
Write-Output "The helper installs, answers and goes without a trace ($script:checks checks)."

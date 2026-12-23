#requires -Version 7
<#
.SYNOPSIS
Installs and uninstalls a renamed copy of Synk and checks what is left behind.

.DESCRIPTION
Builds installer/synk.iss as "SynkTest" around stub programs that do nothing but note how they were
called, installs it for the current user, puts something in every place an uninstall must clean and
next to it something it must leave alone, and uninstalls it silently and through its window.

The real Synk on this PC is safe: every path, key, process and mutex of the script comes from its
name, and nothing runs before the compiled script was searched for the real ones. A copy that is not
called Synk never asks for administrator rights. The windows are answered with window messages, not
with the mouse or the keyboard.

.EXAMPLE
pwsh scripts/test-installer.ps1 -Iscc "C:\Program Files (x86)\Inno Setup 6\ISCC.exe"
#>
param(
    [string]$Iscc = "ISCC.exe",
    # Builds and searches the script, and runs nothing.
    [switch]$BuildOnly,
    # Keeps a picture of the uninstall window here.
    [string]$Screenshots
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

$name = "SynkTest"
$root = Split-Path $PSScriptRoot
$work = Join-Path ([IO.Path]::GetTempPath()) "synktest-installer-$PID"
$calls = Join-Path $work "calls.txt"
$beside = "$name Neighbour"

$local = [Environment]::GetFolderPath("LocalApplicationData")
$roaming = [Environment]::GetFolderPath("ApplicationData")
$app = "$local\Programs\$name"
$exe = "$app\synktest-windows.exe"
$startLink = Join-Path ([Environment]::GetFolderPath("Programs")) "$name.lnk"
$desktopLink = Join-Path ([Environment]::GetFolderPath("Desktop")) "$name.lnk"
$sendTo = [Environment]::GetFolderPath("SendTo")
$received = Join-Path (New-Object -ComObject Shell.Application).Namespace("shell:Downloads").Self.Path $name

$windows = "HKCU:\Software\Microsoft\Windows\CurrentVersion"
$run = "$windows\Run"
$approved = "$windows\Explorer\StartupApproved\Run"
$uninstallKey = "$windows\Uninstall\${name}_is1"
$classId = "HKCU:\Software\Classes\CLSID\{6D1C2B0E-5A7F-4E0B-9C43-000000000000}"
$helperKey = "HKCU:\SOFTWARE\$name Helper"
$trayIcons = "HKCU:\Control Panel\NotifyIconSettings"
# Spelled out, because a path under HKCU: that holds another drive's name goes wrong in PowerShell.
$startMenu = "Registry::HKEY_CURRENT_USER\Software\Microsoft\Windows\CurrentVersion\Start\TileProperties"
$notifications = "HKCU:\Software\Classes\AppUserModelId", "$windows\Notifications\Settings", "$windows\PushNotifications\Backup"

# Tray icon numbers: Synk's own, and one that starts with the same digits.
$ownIcon = "900000000000000001"
$otherIcon = "9000000000000000012"

$always = @(
    $app, $startLink, $desktopLink, "$sendTo\$name.lnk", "$local\$name\updates", $uninstallKey, $classId
    "$trayIcons\$ownIcon", "$startMenu\W~EphremTil17.$name", "$startMenu\W~$app"
    $notifications | ForEach-Object { "$_\NotifyIconGeneratedAumid_$ownIcon"; "$_\EphremTil17.$name" }
)
$data = "$local\$name", "$local\aa.synktest.windows", "$roaming\$name", "$received\.synk-partial"
$neighbours = @(
    "$sendTo\$beside.lnk", "$local\$beside\kept.txt", "$local\$beside\linked\kept.txt", "$received\kept.txt"
    "$trayIcons\$otherIcon", "$startMenu\W~EphremTil17.${name}Neighbour", "$startMenu\W~$app Neighbour"
    $notifications | ForEach-Object { "$_\NotifyIconGeneratedAumid_$otherIcon"; "$_\EphremTil17.${name}Neighbour" }
)

$script:checks = 0
function Assert-That($what, [bool]$holds) {
    $script:checks++
    if (-not $holds) { throw "Not so: $what" }
}
function Assert-Same($what, $expected, $actual) {
    Assert-That "$what`: expected '$(@($expected) -join "', '")', found '$(@($actual) -join "', '")'" (
        (@($expected) -join "`n") -ceq (@($actual) -join "`n"))
}
function Wait-Until([string]$what, [scriptblock]$done) {
    $deadline = (Get-Date).AddSeconds(30)
    while (-not ($result = & $done)) {
        if ((Get-Date) -gt $deadline) { throw "Timed out: $what" }
        Start-Sleep -Milliseconds 100
    }
    $result
}

function Build-Installer {
    [void](New-Item -ItemType Directory $work)
    $stub = "$work\stub.cs"
    Set-Content $stub @'
using System;
static class Stub {
    static int Main(string[] args) {
        System.IO.File.AppendAllText(Environment.GetEnvironmentVariable("SYNKTEST_CALLS"),
            AppDomain.CurrentDomain.FriendlyName + " " + string.Join(" ", args) + "\n");
        return int.Parse(Environment.GetEnvironmentVariable("SYNKTEST_EXIT"));
    }
}
'@
    foreach ($program in "windows", "helper") {
        & "$env:SystemRoot\Microsoft.NET\Framework64\v4.0.30319\csc.exe" /nologo /target:winexe "/out:$work\synktest-$program.exe" $stub
        if ($LASTEXITCODE) { throw "The stub could not be built." }
    }

    # The script as it is, plus a copy of what the preprocessor made of it.
    Set-Content "$work\test.iss" @"
#include "$root\installer\synk.iss"
[Setup]
SourceDir=$root\installer
#expr SaveToFile("$work\preprocessed.iss")
"@
    & $Iscc /Q "/DMyAppName=$name" "/DMyAppVersion=0.0.0" "/DBuildDir=$work" "/DOutputDir=$work" "$work\test.iss" | Out-Host
    if ($LASTEXITCODE) { throw "The installer could not be built." }

    # What may name the real Synk: where the script and the icon to build with are, and a text on the window.
    $real = '\\Synk|synk-windows|synk-helper|Synk_is1|aa\.synk|EphremTil17\.Synk|SynkWindows|=Synk\r|''Synk''(?!'')|8E2F7A61D9B4|''runas''|HKLM'
    $found = Get-Content "$work\preprocessed.iss" |
        Where-Object { $_ -notmatch '^\s*(//|;)' -and $_ -notmatch '^(SetupIconFile|SourceDir)=' } |
        Where-Object { "$_`r" -replace $name, '' -replace 'Downloads\\Synk, or', '' -match $real }
    if ($found) { throw "The renamed copy still names the real Synk:`n$($found -join "`n")" }
}

# Every name in the places this test shares with other programs, the real Synk among them.
function Get-Shared {
    foreach ($key in $run, $approved) {
        $values = Get-Item $key -ErrorAction Ignore
        if ($values) { $values.GetValueNames() | ForEach-Object { "$key : $_ = $($values.GetValue($_))" } }
    }
    Get-ChildItem $startMenu -Recurse -ErrorAction Ignore | ForEach-Object Name
    foreach ($place in @($trayIcons, "$windows\Uninstall", "HKCU:\Software\Classes\CLSID") + $notifications +
        @($sendTo, (Split-Path $startLink), (Split-Path $desktopLink), $local, $roaming, "$local\Programs", "$local\Synk")) {
        Get-ChildItem $place -Force -ErrorAction Ignore | ForEach-Object { "$place : $($_.PSChildName)" }
    }
}

function New-File([string]$path) {
    [void](New-Item -ItemType File -Force $path -Value "synk installer test")
}
function New-Places {
    foreach ($key in $run, $approved) {
        if (-not (Test-Path $key)) { [void](New-Item -Force $key) }
        Set-ItemProperty $key $name "`"$exe`" --minimized"
        Set-ItemProperty $key $beside "kept"
    }
    New-File "$sendTo\$name.lnk"
    New-File "$sendTo\$beside.lnk"
    New-File "$local\$beside\kept.txt"
    New-File "$local\$beside\linked\kept.txt"

    New-File "$local\$name\updates\SynkTest-setup.exe"
    # Whatever a link in Synk's folders points to is not Synk's.
    [void](New-Item -ItemType Junction "$local\$name\updates\link" -Target "$local\$beside\linked")
    New-File "$local\$name\config.toml"
    New-File "$local\$name\identity\key"
    (Get-Item "$local\$name\identity\key").IsReadOnly = $true
    New-File "$local\aa.synktest.windows\EBWebView\state"
    New-File "$roaming\$name\config.toml"
    New-File "$received\.synk-partial\half.part"
    (Get-Item "$received\.synk-partial").Attributes = "Directory, Hidden"
    New-File "$received\kept.txt"

    foreach ($icon in @{ Number = $ownIcon; Path = $exe.ToUpper() }, @{ Number = $otherIcon; Path = "$local\$beside\synktest-windows.exe" }) {
        [void](New-Item -Force "$trayIcons\$($icon.Number)")
        Set-ItemProperty "$trayIcons\$($icon.Number)" ExecutablePath $icon.Path
    }
    foreach ($place in $notifications) {
        foreach ($id in "NotifyIconGeneratedAumid_$ownIcon", "NotifyIconGeneratedAumid_$otherIcon", "EphremTil17.$name", "EphremTil17.${name}Neighbour") {
            [void](New-Item -Force "$place\$id\Sub")
        }
    }
    foreach ($record in "EphremTil17.$name", "EphremTil17.${name}Neighbour", $exe, "$app Neighbour\synktest-windows.exe") {
        [void](New-Item -Force "$startMenu\W~$record")
    }
    [void](New-Item -Force $helperKey)
}
function Remove-Places {
    foreach ($key in $run, $approved) {
        foreach ($value in $name, $beside) { Remove-ItemProperty $key $value -ErrorAction Ignore }
    }
    foreach ($place in $always + $data + $neighbours + $helperKey + "$local\$beside" + $received) {
        Remove-Item -LiteralPath $place -Recurse -Force -ErrorAction Ignore
    }
}

function Install-Copy {
    $setup = Start-Process "$work\$name-0.0.0-setup.exe" "/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART", "/TASKS=desktopicon" -Wait -PassThru
    Assert-Same "exit code of setup" 0 $setup.ExitCode
    Assert-Same "the class Windows starts for a click on a notification" "`"$exe`"" (
        Get-ItemPropertyValue "$classId\LocalServer32" "(default)")
    $shell = New-Object -ComObject Shell.Application
    foreach ($link in $startLink, $desktopLink) {
        $item = $shell.Namespace((Split-Path $link)).ParseName((Split-Path $link -Leaf))
        Assert-Same "the ID of $link" "EphremTil17.$name" $item.ExtendedProperty("System.AppUserModel.ID")
        $class = "$($item.ExtendedProperty("System.AppUserModel.ToastActivatorCLSID"))"
        Assert-Same "the class of $link" ($link -eq $startLink ? (Split-Path $classId -Leaf) : "") $class
    }
}
# Starts the uninstaller and returns its log's path.
function Start-Uninstall([string]$case, [string[]]$options) {
    $log = "$work\$case.log"
    Set-Content $calls "" -NoNewline
    Start-Process "$app\unins000.exe" (@("/NORESTART", "/LOG=`"$log`"") + $options)
    $log
}
# The program that was started ends early: a copy of it does the work and closes the log last.
function Wait-Uninstalled([string]$log) {
    [void](Wait-Until "the uninstall ends" { (Get-Content $log -Raw -ErrorAction Ignore) -match "Log closed" })
}
function Get-Calls { Get-Content $calls | ForEach-Object Trim }

function Assert-Uninstalled([string]$when, [string[]]$gone, [string[]]$kept) {
    foreach ($place in $always + $gone) { Assert-That "$when`: $place is gone" (-not (Test-Path -LiteralPath $place)) }
    foreach ($place in $neighbours + $kept) { Assert-That "$when`: $place is still there" (Test-Path -LiteralPath $place) }
    foreach ($key in $run, $approved) {
        $values = (Get-Item $key).GetValueNames()
        Assert-That "$when`: $key has no $name" ($name -notin $values)
        Assert-That "$when`: $key has $beside" ($beside -in $values)
    }
    $now = @(Get-Shared)
    Assert-Same "$when`: missing of what was there before the test" @() ($before | Where-Object { $_ -notin $now })
}

Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;

public static class TestWindows {
    delegate bool Visit(IntPtr window, IntPtr unused);
    [DllImport("user32.dll")] static extern bool EnumWindows(Visit visit, IntPtr unused);
    [DllImport("user32.dll")] static extern bool EnumChildWindows(IntPtr parent, Visit visit, IntPtr unused);
    [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr window);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowTextW(IntPtr window, StringBuilder text, int size);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern IntPtr SendMessageW(IntPtr window, uint message, IntPtr size, StringBuilder text);
    [DllImport("user32.dll")] static extern IntPtr SendMessageW(IntPtr window, uint message, IntPtr a, IntPtr b);
    [DllImport("user32.dll")] static extern bool PostMessageW(IntPtr window, uint message, IntPtr a, IntPtr b);
    [DllImport("user32.dll")] static extern IntPtr GetParent(IntPtr window);
    [DllImport("user32.dll")] static extern int GetDlgCtrlID(IntPtr window);
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr window, out Edges edges);
    [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr window, IntPtr canvas, uint flags);
    [StructLayout(LayoutKind.Sequential)] public struct Edges { public int Left, Top, Right, Bottom; }

    public static IntPtr Find(string title) {
        IntPtr found = IntPtr.Zero;
        EnumWindows((window, _) => {
            var text = new StringBuilder(200);
            GetWindowTextW(window, text, text.Capacity);
            if (IsWindowVisible(window) && text.ToString() == title) found = window;
            return found == IntPtr.Zero;
        }, IntPtr.Zero);
        return found;
    }
    public static Dictionary<string, IntPtr> Controls(IntPtr window) {
        var controls = new Dictionary<string, IntPtr>();
        EnumChildWindows(window, (control, _) => {
            var text = new StringBuilder(1000);
            SendMessageW(control, 0x000D, (IntPtr)text.Capacity, text); // WM_GETTEXT
            controls[text.ToString().Replace("&", "")] = control;
            return true;
        }, IntPtr.Zero);
        return controls;
    }
    public static bool IsChecked(IntPtr box) { return SendMessageW(box, 0x00F0, IntPtr.Zero, IntPtr.Zero) == (IntPtr)1; } // BM_GETCHECK
    // What a button tells its window when it is clicked (WM_COMMAND). BM_CLICK can fail in a window that is not active.
    public static void Click(IntPtr button) { PostMessageW(GetParent(button), 0x0111, (IntPtr)(GetDlgCtrlID(button) & 0xFFFF), button); }
}
'@

# Waits for a window with this title and this button, and returns its controls by their text.
function Wait-Window([string]$title, [string]$button) {
    Wait-Until "a window '$title' with '$button'" {
        $window = [TestWindows]::Find($title)
        if ($window -ne [IntPtr]::Zero) {
            $controls = [TestWindows]::Controls($window)
            if ($controls.ContainsKey($button)) { $controls }
        }
    }
}
function Save-Picture([string]$title, [string]$file) {
    if (-not $Screenshots) { return }
    Start-Sleep -Milliseconds 500 # let it finish drawing
    $window = [TestWindows]::Find($title)
    $edges = [TestWindows+Edges]::new()
    [void][TestWindows]::GetWindowRect($window, [ref]$edges)
    $picture = [Drawing.Bitmap]::new($edges.Right - $edges.Left, $edges.Bottom - $edges.Top)
    $graphics = [Drawing.Graphics]::FromImage($picture)
    $canvas = $graphics.GetHdc()
    [void][TestWindows]::PrintWindow($window, $canvas, 2) # PW_RENDERFULLCONTENT
    $graphics.ReleaseHdc($canvas)
    $picture.Save((Join-Path (Resolve-Path $Screenshots) "$file.png"))
}
# Answers a message box: Inno Setup's own are titled "SynkTest Uninstall", the script's "Uninstall".
function Submit-Box([string]$title, [string]$button, [string]$picture) {
    $box = Wait-Window $title $button
    Save-Picture $title $picture
    [TestWindows]::Click($box[$button])
}
function Get-Box($window, [string]$text) {
    $window[@($window.Keys | Where-Object { $_.StartsWith($text) })[0]]
}
# Goes through the uninstall window: checks what is ticked at first, ticks $tick, and presses $button.
function Submit-Window([string[]]$tick, [string]$button, [string]$picture) {
    Submit-Box "$name Uninstall" "Yes" "confirm"
    $window = Wait-Window "Uninstall Synk" "Uninstall"
    Save-Picture "Uninstall Synk" $picture
    # In this order: my Synk data, Synk's Windows Firewall rule, and the admin helper when there is one.
    $boxes = $window.Keys | Where-Object { $_.StartsWith("Also remove") } | Sort-Object
    Assert-Same "ticked at first" ((Test-Path $helperKey) ? @($false, $false, $true) : @($false, $false)) (
        $boxes | ForEach-Object { [TestWindows]::IsChecked($window[$_]) })
    foreach ($text in $tick) {
        $box = Get-Box $window $text
        [TestWindows]::Click($box)
        [void](Wait-Until "'$text' is ticked" { [TestWindows]::IsChecked($box) })
    }
    [TestWindows]::Click($window[$button])
}

Build-Installer
if ($BuildOnly) {
    Write-Output "Built in $work; no real name of Synk is in it."
    return
}
foreach ($place in $always + $data + $neighbours + $helperKey) {
    if (Test-Path -LiteralPath $place) { throw "$place exists already, perhaps from a test that was stopped. Remove it first." }
}
$before = @(Get-Shared)
$env:SYNKTEST_CALLS = $calls
$env:SYNKTEST_EXIT = "0"

try {
    Write-Output "Silent: everything of Synk goes, except its data and the helper"
    Install-Copy
    # As an older Synk left it: the next version adds what is missing, silently too.
    Remove-Item $classId -Recurse
    Remove-Item $startLink
    Install-Copy
    New-Places
    Wait-Uninstalled (Start-Uninstall "silent" "/VERYSILENT", "/SUPPRESSMSGBOXES")
    Assert-Uninstalled "silent" @() (@("$local\$name\config.toml", "$local\$name\identity\key", $helperKey) + $data)
    Assert-Same "programs called by a silent uninstall" @() @(Get-Calls)
    Remove-Places

    Write-Output "Cancelled: nothing changes, and a running Synk is not closed"
    Install-Copy
    New-Places
    $installed = @(Get-Shared)
    $mutex = [Threading.Mutex]::new($false, "Local\${name}WindowsDaemon_SingleInstance_v1")
    try {
        $log = Start-Uninstall "cancelled" @()
        Submit-Window @() "Cancel" "window"
        Wait-Uninstalled $log
    } finally {
        $mutex.Dispose()
    }
    foreach ($place in $always + $data + $neighbours + $helperKey) {
        Assert-That "cancelled: $place is still there" (Test-Path -LiteralPath $place)
    }
    $now = @(Get-Shared)
    Assert-Same "cancelled: missing" @() ($installed | Where-Object { $_ -notin $now })
    Assert-Same "programs called by a cancelled uninstall" @() @(Get-Calls)

    Write-Output "Everything chosen: nothing is left"
    $log = Start-Uninstall "everything" @()
    Submit-Window "Also remove my Synk data", "Also remove Synk's Windows Firewall rule" "Uninstall" "window"
    Submit-Box "$name Uninstall" "OK" "done"
    Wait-Uninstalled $log
    Assert-Uninstalled "everything" $data @()
    Assert-Same "programs called" @("synktest-windows.exe --fix-firewall remove", "synktest-helper.exe --uninstall") @(Get-Calls)
    Assert-That "nothing was reported as left" ((Get-Content $log -Raw) -notmatch "could not be removed")
    Remove-Places

    Write-Output "Nothing chosen, and no helper: the data stays and nothing asks for administrator rights"
    Install-Copy
    New-Places
    Remove-Item $helperKey
    $log = Start-Uninstall "defaults" @()
    Submit-Window @() "Uninstall" "window-without-helper"
    Submit-Box "$name Uninstall" "OK" "done"
    Wait-Uninstalled $log
    Assert-Uninstalled "defaults" @() $data
    Assert-Same "programs called by default" @() @(Get-Calls)
    Remove-Places

    Write-Output "Refused and locked: the uninstall says what is left"
    Install-Copy
    New-Places
    $env:SYNKTEST_EXIT = "1"
    $locked = [IO.File]::Open("$local\$name\config.toml", "Open", "Read", "Read")
    try {
        $log = Start-Uninstall "refused" @()
        Submit-Window "Also remove my Synk data", "Also remove Synk's Windows Firewall rule" "Uninstall" "window"
        Submit-Box "Uninstall" "OK" "left"
        [void](Wait-Until "the last message" { (Get-Content $log -Raw) -match "has been uninstalled, and everything else" })
        Submit-Box "$name Uninstall" "OK" "done"
        Wait-Uninstalled $log
    } finally {
        $locked.Dispose()
        $env:SYNKTEST_EXIT = "0"
    }
    Assert-Uninstalled "refused" $data[1..2] @("$local\$name\config.toml", $helperKey)
    $said = Get-Content $log -Raw
    foreach ($left in "Windows Firewall rule. You", "The admin helper. You", "$local\$name") {
        Assert-That "'$left' was reported as left" ($said.Contains($left))
    }
} finally {
    # After a failure an uninstall may still be waiting for an answer.
    Get-CimInstance Win32_Process -Filter "Name='_unins.tmp'" |
        Where-Object CommandLine -Like "*\$name\unins000.exe*" | ForEach-Object { Stop-Process $_.ProcessId -Force }
    if (Test-Path "$app\unins000.exe") {
        Start-Process "$app\unins000.exe" "/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART" -Wait
        [void](Wait-Until "the test's copy is uninstalled" { -not (Test-Path $uninstallKey) })
    }
    Remove-Places
}
$now = @(Get-Shared)
Assert-Same "missing at the end" @() ($before | Where-Object { $_ -notin $now })
Remove-Item $work -Recurse -Force
Write-Output "The installer cleans up after itself and leaves everything else alone ($script:checks checks)."

#requires -Version 7
<#
.SYNOPSIS
Checks the parts of synk-helper.exe that only the linker decides.

.DESCRIPTION
The helper runs with system rights and on PCs without developer tools, so its exe
  - must not import VCRUNTIME140.dll (or any other VC runtime DLL), which a clean Windows lacks;
  - must carry the load flag 0x800: imported DLLs come from System32 only, never from its folder;
  - must be a windows-subsystem program: a console one could not start as the injector.
crates/synk-helper/build.rs sets all this; CI and the release fail here if it stops working.

.EXAMPLE
pwsh scripts/check-helper-exe.ps1 target/release/synk-helper.exe
#>
param([Parameter(Mandatory)][string]$Path)

$ErrorActionPreference = "Stop"
$bytes = [IO.File]::ReadAllBytes((Resolve-Path $Path).Path)
function U16([int]$at) { [BitConverter]::ToUInt16($bytes, $at) }
function U32([int]$at) { [BitConverter]::ToUInt32($bytes, $at) }

$pe = U32 0x3C
if ([Text.Encoding]::ASCII.GetString($bytes, $pe, 4) -ne "PE`0`0" -or (U16 ($pe + 24)) -ne 0x20B) {
    throw "$Path is not a 64-bit exe."
}
$optional = $pe + 24
$sections = $optional + (U16 ($pe + 20))
$sectionCount = U16 ($pe + 6)

# The place in the file of an address in the loaded image.
function FileOffset([uint32]$address) {
    for ($i = 0; $i -lt $sectionCount; $i++) {
        $section = $sections + 40 * $i
        $start = U32 ($section + 12)
        if ($address -ge $start -and $address -lt $start + (U32 ($section + 16))) {
            return [int]($address - $start + (U32 ($section + 20)))
        }
    }
    throw "Address $address is in no section of $Path."
}
# The address of data directory $index, 0 when there is none.
function Directory([int]$index) { U32 ($optional + 112 + 8 * $index) }

$imports = @()
$entry = FileOffset (Directory 1)
while ((U32 ($entry + 12)) -ne 0) {
    $name = FileOffset (U32 ($entry + 12))
    $end = [Array]::IndexOf($bytes, [byte]0, $name)
    $imports += [Text.Encoding]::ASCII.GetString($bytes, $name, $end - $name)
    $entry += 20
}

$problems = @()
$runtime = $imports -match '^(vcruntime|msvcp|concrt)'
if ($runtime) { $problems += "it imports $($runtime -join ', ')" }

$loadConfig = Directory 10
$flags = if ($loadConfig) { U16 ((FileOffset $loadConfig) + 0x4E) } else { 0 }
if ($flags -ne 0x800) { $problems += "its DependentLoadFlags are 0x$($flags.ToString('X')), not 0x800" }

$subsystem = U16 ($optional + 68)
if ($subsystem -ne 2) { $problems += "its subsystem is $subsystem, not 2 (windows)" }

if ($problems) { throw "$Path`: $($problems -join '; '). See crates/synk-helper/build.rs." }
Write-Output "$Path is fine. It imports: $(($imports | Sort-Object) -join ', ')"

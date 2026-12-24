#Requires -Version 7
<#
.SYNOPSIS
Cuts a Synk release, or writes the release documents of an existing tag.

.DESCRIPTION
`release.ps1 <version>` refuses a dirty tree, then:
  1. sets the version in Cargo.toml (and Cargo.lock), crates/synk-windows/tauri.conf.json and
     crates/synk-android/app/build.gradle.kts (versionName, and versionCode + 1);
  2. writes docs/changelog/v<version>.md (every commit since the previous tag, grouped by kind,
     from the commit messages) and docs/release-notes/v<version>.md (what's new for people
     updating, with an "Update both apps" notice when PROTOCOL_VERSION in crates/synk-core
     changed since the previous tag; it stops before changing anything when it cannot read
     PROTOCOL_VERSION at the previous tag or the new one);
  3. waits while you edit the release notes (skip with -NoPause);
  4. commits "build: Release <version>" and makes the annotated tag v<version> ("Synk v<version>").
Pushing the tag (git push origin v<version>) starts .github/workflows/release.yml.

`release.ps1 -DocsFor <tag>` writes the two documents of an existing tag and changes nothing else.

.EXAMPLE
pwsh scripts/release.ps1 0.4.0

.EXAMPLE
pwsh scripts/release.ps1 -DocsFor v0.2.0
#>
[CmdletBinding(DefaultParameterSetName = "Release")]
param(
    [Parameter(Mandatory, Position = 0, ParameterSetName = "Release")]
    [ValidatePattern('^\d+\.\d+\.\d+$')]
    [string]$Version,

    [Parameter(ParameterSetName = "Release")]
    [switch]$NoPause,

    [Parameter(Mandatory, ParameterSetName = "Docs")]
    [ValidatePattern('^v\d+\.\d+\.\d+$')]
    [string]$DocsFor
)

$ErrorActionPreference = "Stop"
$PSNativeCommandUseErrorActionPreference = $true
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$repo = (git -C $PSScriptRoot rev-parse --show-toplevel).Trim()
Set-Location $repo

$cargoToml = "Cargo.toml"
$tauriConf = "crates/synk-windows/tauri.conf.json"
$gradle = "crates/synk-android/app/build.gradle.kts"

# Kinds in the order the changelog lists them; anything else is "Other changes".
$kinds = [ordered]@{
    feat     = "Features"
    fix      = "Fixes"
    perf     = "Performance"
    refactor = "Refactoring"
    docs     = "Documentation"
    test     = "Tests"
    build    = "Build"
    ci       = "CI"
    style    = "Style"
    chore    = "Chores"
}

function Write-Text([string]$Path, [string]$Text) {
    $full = Join-Path $repo $Path
    New-Item -ItemType Directory -Force (Split-Path $full) | Out-Null
    [IO.File]::WriteAllText($full, $Text.Replace("`r`n", "`n"), [Text.UTF8Encoding]::new($false))
}

function Set-Line([string]$Path, [string]$Pattern, [scriptblock]$Replace) {
    $text = [IO.File]::ReadAllText((Join-Path $repo $Path))
    $match = [regex]::Match($text, $Pattern, "Multiline")
    if (-not $match.Success) { throw "$Path has no line matching $Pattern" }
    $text = $text.Substring(0, $match.Index) + (& $Replace $match) + $text.Substring($match.Index + $match.Length)
    Write-Text $Path $text
}

# The commits in `$Range` (oldest first, merges left out), each with its kind, breaking mark,
# description and body.
function Get-Commits([string]$Range) {
    $log = git log --no-merges --reverse "--format=%h%x1f%s%x1f%b%x1e" $Range | Out-String
    foreach ($record in $log.Split([char]0x1e)) {
        $fields = $record.Trim("`r", "`n").Split([char]0x1f)
        if ($fields.Count -lt 3) { continue }
        $subject = $fields[1].Trim()
        $parsed = [regex]::Match($subject, '^(?<kind>[a-z]+)(\([^)]*\))?(?<bang>!)?: (?<text>.+)$')
        [pscustomobject]@{
            Hash     = $fields[0].Trim()
            Subject  = $subject
            Kind     = if ($parsed.Success) { $parsed.Groups["kind"].Value } else { "" }
            Breaking = $parsed.Success -and $parsed.Groups["bang"].Success
            Text     = if ($parsed.Success) { $parsed.Groups["text"].Value } else { $subject }
            Body     = $fields[2].Trim()
        }
    }
}

function New-Changelog([string]$Ver, [string]$Date, [string]$Previous, [object[]]$Commits) {
    $count = if ($Commits.Count -eq 1) { "1 commit" } else { "$($Commits.Count) commits" }
    $out = [Text.StringBuilder]::new()
    [void]$out.AppendLine("# Synk $Ver changelog").AppendLine()
    if ($Previous) {
        [void]$out.AppendLine("Released $Date, $count since $Previous.")
    } else {
        [void]$out.AppendLine("Released $Date, the first release ($count).")
    }
    $sections = [ordered]@{ "Breaking changes" = @($Commits | Where-Object Breaking) }
    foreach ($kind in $kinds.Keys) {
        $sections[$kinds[$kind]] = @($Commits | Where-Object { -not $_.Breaking -and $_.Kind -eq $kind })
    }
    $sections["Other changes"] = @($Commits | Where-Object { -not $_.Breaking -and -not $kinds.Contains($_.Kind) })
    foreach ($title in $sections.Keys) {
        if ($sections[$title].Count -eq 0) { continue }
        [void]$out.AppendLine().AppendLine("## $title")
        foreach ($c in $sections[$title]) {
            [void]$out.AppendLine().AppendLine("### $($c.Text)").AppendLine()
            [void]$out.AppendLine("``$($c.Hash)`` $($c.Subject.Split(':')[0])")
            if ($c.Body) { [void]$out.AppendLine().AppendLine($c.Body) }
        }
    }
    $out.ToString()
}

function Get-ProtocolVersion([string]$Ref) {
    $prevPref = $PSNativeCommandUseErrorActionPreference
    $PSNativeCommandUseErrorActionPreference = $false
    try {
        $content = (git show "${Ref}:crates/synk-core/src/protocol/mod.rs" 2>$null) | Out-String
        if ($LASTEXITCODE -ne 0) { $global:LASTEXITCODE = 0; throw "Could not read ${Ref}:crates/synk-core/src/protocol/mod.rs to compare PROTOCOL_VERSION" }
    } finally {
        $PSNativeCommandUseErrorActionPreference = $prevPref
    }
    $m = [regex]::Match($content, '(?m)^\s*pub\s+const\s+PROTOCOL_VERSION\s*:\s*u8\s*=\s*(\d+)\s*;')
    if (-not $m.Success) { throw "Could not find PROTOCOL_VERSION in ${Ref}:crates/synk-core/src/protocol/mod.rs" }
    [int]$m.Groups[1].Value
}

function Test-ProtocolChanged([string]$Previous, [string]$NewRef) {
    if (-not $Previous) { return $false }
    $oldVer = Get-ProtocolVersion $Previous
    $newVer = Get-ProtocolVersion $NewRef
    return $oldVer -ne $newVer
}

function New-ReleaseNotes([string]$Ver, [object[]]$Commits, [bool]$Downloads, [bool]$ProtocolChanged) {
    $out = [Text.StringBuilder]::new()
    [void]$out.AppendLine("# Synk $Ver")
    if ($ProtocolChanged) {
        [void]$out.AppendLine().AppendLine("**Update both apps.** Synk $Ver changes how the PC and the phone talk to each other, so it connects only to Synk $Ver on the other side: install the new Windows app and the new Android app together.")
    }
    $lists = [ordered]@{
        "What's new"   = @($Commits | Where-Object Kind -EQ "feat")
        "Fixes"        = @($Commits | Where-Object Kind -EQ "fix")
        "Faster"       = @($Commits | Where-Object Kind -EQ "perf")
    }
    foreach ($title in $lists.Keys) {
        if ($lists[$title].Count -eq 0) { continue }
        [void]$out.AppendLine().AppendLine("## $title").AppendLine()
        foreach ($c in $lists[$title]) { [void]$out.AppendLine("- $($c.Text)") }
    }
    if ($Downloads) {
        $files = "https://github.com/EphremTil17/synk/releases/download/v$Ver"
        # Last: Synk shows the start of this text, as it is, in its update message.
        [void]$out.AppendLine().AppendLine("## Download").AppendLine()
        [void]$out.AppendLine("| | Download | Needs |")
        [void]$out.AppendLine("| :-- | :-- | :-- |")
        [void]$out.AppendLine("| **Windows** | [**Synk-$Ver-setup.exe**]($files/Synk-$Ver-setup.exe) | Windows 10 or 11, 64-bit (x64) |")
        [void]$out.AppendLine("| **Android** | [**Synk-$Ver-android-arm64.apk**]($files/Synk-$Ver-android-arm64.apk) | Android 11 or later, 64-bit (arm64) |")
        [void]$out.AppendLine().AppendLine("Already have Synk? On the PC, click Update when Synk offers it. On the phone, open the new file: it updates the app and keeps your paired PCs.")
        [void]$out.AppendLine().AppendLine("``Synk-setup.exe`` and ``Synk-android.apk`` below are the same two files under names that never change. The rest is for Synk's own updater and for checking a download. Every change is listed in ``Synk-$Ver-changelog.md``.")
    }
    $out.ToString()
}

# The tag before `$Ref`, or "" when there is none.
function Get-PreviousTag([string]$Ref) {
    $tag = git describe --tags --abbrev=0 --match "v*" $Ref 2>$null
    if ($LASTEXITCODE -ne 0) { $global:LASTEXITCODE = 0; return "" }
    $tag.Trim()
}

if ($PSCmdlet.ParameterSetName -eq "Docs") {
    $PSNativeCommandUseErrorActionPreference = $false
    $previous = Get-PreviousTag "$DocsFor^"
    $PSNativeCommandUseErrorActionPreference = $true
    $range = if ($previous) { "$previous..$DocsFor" } else { $DocsFor }
    $ver = $DocsFor.TrimStart("v")
    $date = (git log -1 --format=%cs $DocsFor).Trim()
    $commits = @(Get-Commits $range)
    $protocolChanged = Test-ProtocolChanged $previous $DocsFor
    Write-Text "docs/changelog/$DocsFor.md" (New-Changelog $ver $date $previous $commits)
    Write-Text "docs/release-notes/$DocsFor.md" (New-ReleaseNotes $ver $commits $false $protocolChanged)
    Write-Host "Wrote docs/changelog/$DocsFor.md and docs/release-notes/$DocsFor.md from $($commits.Count) commit(s)"
    return
}

$tag = "v$Version"
if (git status --porcelain) { throw "The working tree has changes; commit or stash them first." }
if (git tag --list $tag) { throw "Tag $tag already exists." }
$PSNativeCommandUseErrorActionPreference = $false
$previous = Get-PreviousTag "HEAD"
$PSNativeCommandUseErrorActionPreference = $true
$range = if ($previous) { "$previous..HEAD" } else { "HEAD" }
$commits = @(Get-Commits $range)
if ($commits.Count -eq 0) { throw "No commits since $previous." }
$protocolChanged = Test-ProtocolChanged $previous "HEAD"

$current = [regex]::Match([IO.File]::ReadAllText((Join-Path $repo $cargoToml)), '(?m)^version = "(.+)"$').Groups[1].Value
if ([version]$Version -le [version]$current) { throw "Version $Version is not above the current $current." }

Set-Line $cargoToml '^version = ".+"$' { "version = `"$Version`"" }
Set-Line $tauriConf '^  "version": ".+",$' { "  `"version`": `"$Version`"," }
Set-Line $gradle '^(\s+)versionName = ".+"$' { param($m) "$($m.Groups[1].Value)versionName = `"$Version`"" }
$code = 0
Set-Line $gradle '^(\s+)versionCode = (\d+)$' {
    param($m)
    $script:code = [int]$m.Groups[2].Value + 1
    "$($m.Groups[1].Value)versionCode = $script:code"
}
cargo update --workspace --offline --quiet

$changelog = "docs/changelog/$tag.md"
$notes = "docs/release-notes/$tag.md"
Write-Text $changelog (New-Changelog $Version (Get-Date -Format "yyyy-MM-dd") $previous $commits)
Write-Text $notes (New-ReleaseNotes $Version $commits $true $protocolChanged)
Write-Host "Synk $Version`: $($commits.Count) commit(s) since $(if ($previous) { $previous } else { 'the start' }); Android version code $code."
Write-Host "Wrote $changelog and $notes."

if (-not $NoPause) {
    Write-Host "Edit $notes now (it is the GitHub Release text), then press Enter to commit and tag."
    Write-Host "Ctrl+C stops here; 'git checkout -- .' and deleting the two new files undo everything."
    [void](Read-Host)
}

$message = @"
build: Release $Version

**Infra**
- build ``Cargo.toml``, ``Cargo.lock``: every crate is version $Version
- build ``tauri.conf.json``: the PC app is version $Version
- build ``app/build.gradle.kts``: the Android app is version $Version (version code $code)

**Docs**
- docs ``changelog/$tag.md``: every commit since $(if ($previous) { $previous } else { 'the start' }), grouped by kind, from the commit messages
- docs ``release-notes/$tag.md``: what's new in $Version for people updating, the text of the GitHub Release
"@
$messageFile = New-TemporaryFile
try {
    [IO.File]::WriteAllText($messageFile, $message.Replace("`r`n", "`n"), [Text.UTF8Encoding]::new($false))
    git add -- $cargoToml Cargo.lock $tauriConf $gradle $changelog $notes
    git commit --quiet -F $messageFile
} finally {
    Remove-Item $messageFile
}
git tag -a $tag -m "Synk $tag"
Write-Host "Committed and tagged $tag. Publish with: git push origin HEAD $tag"

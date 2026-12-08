# Builds Rust arm64-v8a `libsynk_ffi.so` + Android `aa.synk` APK using isolated `.toolchain/`.
param(
    [switch]$Install,
    [string]$Device = ""
)

$ErrorActionPreference = "Stop"
$repoRoot = Split-Path -Parent $PSScriptRoot
Push-Location $repoRoot

$jdkDir = (Get-ChildItem "$repoRoot\.toolchain\jdk21" -Directory | Select-Object -First 1).FullName
$gradleBin = "$repoRoot\.toolchain\gradle\gradle-8.11.1\bin\gradle.bat"
$env:ANDROID_HOME = "$env:LOCALAPPDATA\Android\Sdk"
$env:ANDROID_NDK_HOME = "$env:ANDROID_HOME\ndk\27.1.12297006"
$env:JAVA_HOME = $jdkDir
$env:GRADLE_USER_HOME = "$repoRoot\.toolchain\gradle-home"
$env:PATH = "$repoRoot\.toolchain\cargo-bin\bin;$jdkDir\bin;$env:PATH"

Write-Host "[1/2] Building libsynk_ffi.so (arm64-v8a release)..." -ForegroundColor Cyan
cargo ndk -t arm64-v8a -P 30 -o "crates\synk-android\app\src\main\jniLibs" build -p synk-ffi --release
if ($LASTEXITCODE -ne 0) { Pop-Location; exit $LASTEXITCODE }

Write-Host "[2/2] Assembling Android APK..." -ForegroundColor Cyan
Push-Location "crates\synk-android"
& $gradleBin assembleDebug --no-daemon
$gradleExit = $LASTEXITCODE
Pop-Location
if ($gradleExit -ne 0) { Pop-Location; exit $gradleExit }

$apk = "$repoRoot\crates\synk-android\app\build\outputs\apk\debug\app-debug.apk"
Write-Host "APK ready: $apk ($((Get-Item $apk).Length) bytes)" -ForegroundColor Green

if ($Install) {
    $adb = "$env:ANDROID_HOME\platform-tools\adb.exe"
    if ($Device -ne "") {
        & $adb -s $Device install -r $apk
    } else {
        & $adb install -r $apk
    }
}

Pop-Location

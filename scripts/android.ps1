[CmdletBinding()]
param(
    [ValidateSet('arm64-v8a', 'x86_64', 'all')][string]$Abi = 'all',
    [ValidateSet('local', 'debug', 'release')][string]$Variant = 'local',
    [switch]$ToolchainOnly,
    [switch]$NativeOnly,
    [switch]$Offline
)
$ErrorActionPreference = 'Stop'
$root = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
Push-Location $root
try {
    . "$PSScriptRoot\toolchain.ps1"
    Initialize-N2kBuildTools -Gradle:(!$NativeOnly -and !$ToolchainOnly)
    if (!$env:ANDROID_HOME) { $env:ANDROID_HOME = "$env:LOCALAPPDATA\Android\Sdk" }
    if (!$env:ANDROID_NDK_HOME) { $env:ANDROID_NDK_HOME = "$env:ANDROID_HOME\ndk\28.2.13676358" }
    $env:ANDROID_NDK_ROOT = $env:ANDROID_NDK_HOME
    $env:ANDROID_NDK = $env:ANDROID_NDK_HOME
    $bin = Join-Path $env:ANDROID_NDK_HOME 'toolchains\llvm\prebuilt\windows-x86_64\bin'
    if (!(Test-Path -LiteralPath "$bin\clang.exe")) { throw 'Set ANDROID_NDK_HOME to an Android NDK installation.' }
    $env:WRY_ANDROID_PACKAGE = 'dev.dioxus.main'
    $env:WRY_ANDROID_LIBRARY = 'n2k'
    # A standalone clippy or test build can use upstream Wry. Keep its
    # generated Activity separate from the patched one packaged in the APK.
    $env:WRY_ANDROID_KOTLIN_FILES_OUT_DIR = if ($ToolchainOnly) {
        "$root\target\android-check\kotlin"
    } else {
        "$root\android\app\src\main\kotlin\dev\dioxus\main"
    }
    New-Item -ItemType Directory -Force -Path $env:WRY_ANDROID_KOTLIN_FILES_OUT_DIR | Out-Null
    $env:Path = "$bin;$env:Path"
    $abis = if ($Abi -eq 'all') { 'arm64-v8a', 'x86_64' } else { @($Abi) }
    if (!$ToolchainOnly) {
        . "$PSScriptRoot\android-renderer.ps1"
        $renderer = Get-N2kAndroidRendererConfig -Workspace $root -Offline:$Offline
    }
    foreach ($abiName in $abis) {
        $arch = if ($abiName -eq 'arm64-v8a') { 'aarch64' } else { 'x86_64' }
        $triple = "$arch-linux-android"
        $target = $triple.Replace('-', '_')
        $cc = Join-Path $bin ($triple + '30-clang.cmd')
        $cxx = Join-Path $bin ($triple + '30-clang++.cmd')
        Set-Item -Path ("env:CC_" + $target) -Value $cc
        Set-Item -Path ("env:CXX_" + $target) -Value $cxx
        Set-Item -Path ("env:AR_" + $target) -Value "$bin\llvm-ar.exe"
        $prefix = 'env:CARGO_TARGET_' + $target.ToUpperInvariant()
        Set-Item -Path ($prefix + '_LINKER') -Value "$bin\clang.exe"
        $flags = "-C link-arg=--target=" + $triple + '30 -C link-arg=-Wl,-z,max-page-size=16384 -C link-arg=-Wl,--export-dynamic -C link-arg=-landroid -C link-arg=-llog -C link-arg=-lc++abi'
        Set-Item -Path ($prefix + '_RUSTFLAGS') -Value $flags
        if ($ToolchainOnly) { continue }
        $build = @('build', '--locked', '--config', $renderer, '-p', 'n2k', '--lib', '--target', $triple, '--jobs', '7', '--target-dir', "$root\target")
        $profile = 'debug'
        if ($Variant -ne 'debug') { $build += '--release'; $profile = 'release' }
        if ($Offline) { $build += '--offline' }
        & cargo @build
        if ($LASTEXITCODE -ne 0) { throw "Cargo build failed ($triple)." }
        $dest = "$root\android\app\src\main\jniLibs\$abiName"
        New-Item -ItemType Directory -Force -Path $dest | Out-Null
        Copy-Item -LiteralPath "$root\target\$triple\$profile\libn2k_app.so" -Destination "$dest\libn2k.so" -Force
    }
    if ($ToolchainOnly -or $NativeOnly) { return }
    $gradle = "$root\android\gradlew.bat"
    if (!(Test-Path -LiteralPath $gradle)) {
        $gradle = (Get-Command gradle.bat -ErrorAction Stop).Source
    }
    $task = ':app:assemble' + $Variant.Substring(0, 1).ToUpperInvariant() + $Variant.Substring(1)
    $gradleArgs = @('-p', "$root\android", $task, ('-Pn2kAbis=' + ($abis -join ',')), '--console=plain')
    if ($Offline) { $gradleArgs += '--offline' }
    & $gradle @gradleArgs
    if ($LASTEXITCODE -ne 0) { throw 'Gradle build failed.' }
    $output = "$root\android\app\build\outputs\apk\$Variant"
    $metadata = Get-Content -LiteralPath "$output\output-metadata.json" -Raw -Encoding UTF8 | ConvertFrom-Json
    if ($metadata.variantName -ne $Variant -or $metadata.elements.Count -ne 1) {
        throw "Expected a single $Variant APK in $output."
    }
    $apk = $metadata.elements[0].outputFile
    if (!$apk -or [IO.Path]::GetFileName($apk) -ne $apk -or $apk -notlike '*.apk') {
        throw "Invalid APK filename in $output\output-metadata.json."
    }
    $version = $metadata.elements[0].versionName
    if (!$version -or $version -notmatch '^[0-9A-Za-z][0-9A-Za-z._+-]*$') {
        throw "Invalid versionName in $output\output-metadata.json."
    }
    $abiSuffix = if ($Abi -eq 'all') { '' } else { "-$Abi" }
    New-Item -ItemType Directory -Force -Path "$root\dist" | Out-Null
    $file = "$root\dist\n2k-$version$abiSuffix-$Variant.apk"
    Copy-Item -LiteralPath "$output\$apk" -Destination $file -Force
    Write-Output $file
} finally {
    Pop-Location
}

[CmdletBinding()]
param([switch]$Offline, [switch]$Versioned, [switch]$Installer,
    [ValidateSet('x64','arm64')][string]$Arch = 'x64')
$ErrorActionPreference = 'Stop'
$root = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
Push-Location $root
try {
    . "$PSScriptRoot\toolchain.ps1"
    Initialize-N2kBuildTools
    $build = @('build', '--release', '--locked', '-p', 'n2k', '--bin', 'n2k', '--target-dir', "$root\target")
    $binary = "$root\target\release\n2k.exe"
    if ($Installer) {
        $nsis = (Get-Command makensis.exe -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1).Source
        if (!$nsis) {
            $nsis = "${env:ProgramFiles(x86)}\NSIS\makensis.exe", "$env:ProgramFiles\NSIS\makensis.exe" |
                Where-Object { Test-Path -LiteralPath $_ -PathType Leaf } | Select-Object -First 1
        }
        if (!$nsis) { throw 'Install NSIS 3 or add makensis.exe to PATH.' }
        # Match the installer architecture even when Cargo has a different default target.
        $target = if ($Arch -eq 'arm64') { 'aarch64-pc-windows-msvc' } else { 'x86_64-pc-windows-msvc' }
        $build += @('--target', $target)
        $binary = "$root\target\$target\release\n2k.exe"
    }
    if ($Offline) { $build += '--offline' }
    & cargo @build
    if ($LASTEXITCODE -ne 0) { throw 'Windows build failed.' }
    New-Item -ItemType Directory -Force -Path "$root\dist" | Out-Null
    $name = "n2k.exe"
    if ($Versioned) {
        $package = (& cargo metadata --offline --locked --no-deps --format-version 1 | ConvertFrom-Json).packages |
            Where-Object { $_.name -eq 'n2k' }
        if ($LASTEXITCODE -or !$package -or $package.version -notmatch '^\d+\.\d+\.\d+$') { throw 'Invalid application version.' }
        $name = "n2k-$($package.version).exe"
    }
    $exe = Join-Path "$root\dist" $name
    Copy-Item -LiteralPath $binary -Destination $exe -Force
    Write-Output $exe
    if ($Installer) {
        $image = [IO.File]::ReadAllBytes($exe)
        $machine = [BitConverter]::ToUInt16($image, [BitConverter]::ToInt32($image, 60) + 4)
        $expected = if ($Arch -eq 'arm64') { 0xaa64 } else { 0x8664 }
        if ($machine -ne $expected) { throw "Unexpected PE architecture for $Arch" }
        & $nsis /WX /V2 /INPUTCHARSET UTF8 "/DARCH=$Arch" "/DAPP_EXE=$name" "$PSScriptRoot\N2K.nsi"
        if ($LASTEXITCODE -ne 0) { throw 'NSIS installer build failed.' }
        $version = (Get-Item -LiteralPath $exe).VersionInfo.FileVersion
        $setup = Get-Item -LiteralPath "$root\dist\N2K-$version-Windows-$Arch-Setup.exe"
        Write-Output $setup.FullName
    }
} finally {
    Pop-Location
}

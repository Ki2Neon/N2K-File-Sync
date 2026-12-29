[CmdletBinding()]
param([switch]$Offline, [switch]$Versioned)
$ErrorActionPreference = 'Stop'
$root = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
Push-Location $root
try {
    . "$PSScriptRoot\toolchain.ps1"
    Initialize-N2kBuildTools
    $build = @('build', '--release', '--locked', '-p', 'n2k', '--bin', 'n2k', '--target-dir', "$root\target")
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
    Copy-Item -LiteralPath "$root\target\release\n2k.exe" -Destination $exe -Force
    Write-Output $exe
} finally {
    Pop-Location
}

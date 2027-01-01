[CmdletBinding()]
param([Parameter(Mandatory)][ValidateSet('x64','arm64')][string]$Arch)
$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_ENVIRONMENT -ne 'github-hosted') {
    throw 'Installer smoke tests require a disposable GitHub-hosted Windows runner.'
}
$root = Join-Path $env:LOCALAPPDATA 'Programs\N2K'
$arp = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\N2K'
$shortcut = Join-Path ([Environment]::GetFolderPath('Programs')) 'N2K.lnk'
foreach ($path in ($root, $arp, $shortcut)) {
    if (Test-Path -LiteralPath $path) { throw 'Refusing to modify an existing installation.' }
}
$dist = (Resolve-Path -LiteralPath "$PSScriptRoot\..\dist").Path
$version = (Get-Item -LiteralPath "$dist\n2k.exe").VersionInfo.FileVersion
$installer = "$dist\N2K-$version-Windows-$Arch-Setup.exe"
$exe = "$root\n2k.exe"
$uninstaller = "$root\Uninstall.exe"
$sentinel = "$root\unmanaged.txt"

function Invoke-N2kSilentInstallTest([string]$Program) {
    $p = Start-Process -FilePath $Program -ArgumentList '/S' -WindowStyle Hidden -Wait -PassThru
    if ($p.ExitCode -ne 0) { throw "$Program exited with $($p.ExitCode)" }
}

foreach ($pass in 1..2) {
    Invoke-N2kSilentInstallTest $installer
    if ((Get-FileHash -LiteralPath $exe).Hash -ne (Get-FileHash -LiteralPath "$dist\n2k.exe").Hash) {
        throw 'Installed binary mismatch.'
    }
    $registration = Get-ItemProperty -LiteralPath $arp
    if ($registration.DisplayVersion -ne $version -or $registration.InstallLocation -ne $root) {
        throw 'Uninstall registration mismatch.'
    }
    foreach ($path in ($shortcut, $uninstaller, "$root\N2K-fish.ico")) {
        if (!(Test-Path -LiteralPath $path -PathType Leaf)) { throw "Missing $path" }
    }
    if ($pass -eq 1) { Set-Content -LiteralPath $sentinel -Value 'preserve' }
}
Invoke-N2kSilentInstallTest $uninstaller
foreach ($path in ($exe, $shortcut, $arp, $uninstaller, "$root\N2K-fish.ico")) {
    if (Test-Path -LiteralPath $path) { throw "Uninstall left $path" }
}
if ((Get-Content -LiteralPath $sentinel) -ne 'preserve') { throw 'Unmanaged file was modified.' }

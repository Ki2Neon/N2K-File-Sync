[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidatePattern('^emulator-\d+$')][string]$Serial
)
$ErrorActionPreference = 'Stop'
$workspace = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
Push-Location $workspace
try {
    . "$workspace\scripts\android.ps1" -Abi x86_64 -ToolchainOnly
    $adb = Join-Path $env:ANDROID_HOME 'platform-tools\adb.exe'
    function Invoke-N2kAdb {
        & $adb -s $Serial @args
        if ($LASTEXITCODE -ne 0) { throw "Emulator test failed on $Serial." }
    }
    if ((Invoke-N2kAdb shell getprop ro.product.cpu.abi).Trim() -ne 'x86_64') {
        throw 'Select a running x86_64 Android emulator.'
    }
    $buildArgs = @('test', '--no-run', '--locked', '--target', 'x86_64-linux-android',
        '--target-dir', "$workspace\target", '--message-format=json-render-diagnostics')
    $messages = & cargo @buildArgs -p n2k-sync -p n2k-secure -p n2k-usb
    if ($LASTEXITCODE -ne 0) { throw 'Android test build failed.' }
    $messages += & cargo @buildArgs --lib -p n2k
    if ($LASTEXITCODE -ne 0) { throw 'Android app test build failed.' }
    $artifacts = @($messages | ForEach-Object { ConvertFrom-Json -InputObject $_ } |
        Where-Object { $_.reason -eq 'compiler-artifact' -and $_.profile.test -and $_.executable })
    if ($artifacts.Count -lt 6 -or 'n2k_app' -notin $artifacts.target.name) {
        throw 'Missing native test executables.'
    }
    $scratch = '/data/local/tmp/n2k-' + [guid]::NewGuid().ToString('N')
    Invoke-N2kAdb shell mkdir -m 700 $scratch
    try {
        foreach ($artifact in $artifacts) {
            $testName = $artifact.target.name
            if ($testName -notmatch '^\w+$') { throw 'Invalid test target name.' }
            $binary = "$scratch/$testName"
            Write-Output "Testing $testName on $Serial"
            Invoke-N2kAdb push $artifact.executable $binary
            try {
                Invoke-N2kAdb shell chmod 700 $binary
                # adb shell can default to 000. Use the app's private permissions
                # so test state directories and lock files aren't world-writable.
                Invoke-N2kAdb shell "umask 077 && TMPDIR=$scratch $binary --test-threads=2"
                if ($testName -eq 'e2e') {
                    # Shared storage forbids symlinks. Test link protection on internal storage above.
                    Write-Output 'Testing shared storage'
                    Invoke-N2kAdb shell "umask 077 && TMPDIR=$scratch N2K_TEST_DATA_DIR=/sdcard/Download $binary --test-threads=2 --skip linked_directory_is_not_exported"
                }
            } finally {
                Invoke-N2kAdb shell unlink $binary
            }
        }
    } finally {
        Invoke-N2kAdb shell rmdir $scratch
    }
} finally {
    Pop-Location
}

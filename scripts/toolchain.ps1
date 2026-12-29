# Use the current environment first. Visual Studio ships CMake and Ninja
# outside PATH in a default C++ desktop installation.
function Initialize-N2kBuildTools {
    param([switch]$Gradle)
    $vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
    if (Test-Path -LiteralPath $vswhere) {
        $vs = & $vswhere -products '*' -latest -requires Microsoft.VisualStudio.Component.VC.CMake.Project -property installationPath
        if ($vs) {
            $cmakeDir = "$vs\Common7\IDE\CommonExtensions\Microsoft\CMake"
            if (!(Get-Command cmake.exe -ErrorAction SilentlyContinue)) {
                $env:Path = "$cmakeDir\CMake\bin;$env:Path"
            }
            if (!(Get-Command ninja.exe -ErrorAction SilentlyContinue)) {
                $env:Path = "$cmakeDir\Ninja;$env:Path"
            }
            $llvm = "$vs\VC\Tools\Llvm\x64\bin"
            if (!$env:LIBCLANG_PATH -and (Test-Path -LiteralPath "$llvm\libclang.dll")) {
                $env:LIBCLANG_PATH = $llvm
            }
        }
    }
    if (!$Gradle -or $env:JAVA_HOME) { return }
    # Android Studio's project-local GRADLE_LOCAL_JAVA_HOME. Only read a
    # literal path, never evaluate the properties file as a shell script.
    $properties = "$PSScriptRoot\..\android\.gradle\config.properties"
    if (Test-Path -LiteralPath $properties) {
        foreach ($line in Get-Content -LiteralPath $properties -Encoding UTF8) {
            if ($line -match '^\s*java\.home\s*=\s*(.+)$') {
                $jdk = $Matches[1].Trim().Replace('\:', ':').Replace('\\', '\')
                if ([IO.Path]::IsPathRooted($jdk) -and (Test-Path -LiteralPath "$jdk\bin\javac.exe")) {
                    $env:JAVA_HOME = $jdk
                    return
                }
            }
        }
    }
    if (!(Get-Command java.exe -ErrorAction SilentlyContinue)) {
        $jbr = "$env:ProgramFiles\Android\Android Studio\jbr"
        if (!(Test-Path -LiteralPath "$jbr\bin\javac.exe")) {
            throw 'Set JAVA_HOME to a JDK 17 installation or configure java.home in android/.gradle/config.properties.'
        }
        $env:JAVA_HOME = $jbr
    }
}

<#
.SYNOPSIS
  Build vitals-java natively on Windows with JDK 27 alone (javac + jar, no WSL2).
.DESCRIPTION
  Usage:
    .\build.ps1            build\vitals-java.jar, build\vitals-java.cmd, build\vitals-java.aot
    .\build.ps1 test       build, then run all unit tests (tests\)
    .\build.ps1 noaot      build without the AOT cache training run
#>
[CmdletBinding()]
param(
    [Parameter(Position = 0, ValueFromRemainingArguments = $true)]
    [string[]]$ArgsRest
)

$ErrorActionPreference = 'Stop'

$Here = Split-Path -Parent $MyInvocation.MyCommand.Path
Push-Location $Here
try {
    $Mode = if ($ArgsRest -and $ArgsRest.Count -gt 0) { $ArgsRest[0] } else { '' }
    $TestFilters = if ($ArgsRest -and $ArgsRest.Count -gt 1) { $ArgsRest[1..($ArgsRest.Count - 1)] } else { @() }

    # Locate JDK 27
    $JdkHome = $env:JAVA_HOME
    if (-not $JdkHome -or -not (Test-Path (Join-Path $JdkHome 'bin\javac.exe'))) {
        $cand = Join-Path $env:LOCALAPPDATA 'bedside-toolchains\jdk'
        if (Test-Path (Join-Path $cand 'bin\javac.exe')) {
            $JdkHome = $cand
        } else {
            $javacCmd = Get-Command javac.exe -ErrorAction SilentlyContinue
            if ($javacCmd) {
                $JdkHome = Split-Path -Parent (Split-Path -Parent $javacCmd.Source)
            }
        }
    }
    if (-not $JdkHome -or -not (Test-Path (Join-Path $JdkHome 'bin\javac.exe'))) {
        throw "JDK 27 not found. Dot-source tools\shootout\win-env.ps1 or set JAVA_HOME."
    }

    $Javac = Join-Path $JdkHome 'bin\javac.exe'
    $Jar   = Join-Path $JdkHome 'bin\jar.exe'
    $Java  = Join-Path $JdkHome 'bin\java.exe'

    $B = Join-Path $Here 'build'
    $Classes = Join-Path $B 'classes'
    New-Item -ItemType Directory -Force -Path $B | Out-Null
    if (Test-Path $Classes) { Remove-Item -Recurse -Force $Classes }
    New-Item -ItemType Directory -Force -Path $Classes | Out-Null

    $SrcFiles = Get-ChildItem -Path (Join-Path $Here 'src') -Recurse -Filter '*.java' |
                Sort-Object FullName | ForEach-Object { $_.FullName }
    $prevEap = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    & $Javac --release 27 -encoding UTF-8 '-Xlint:all,-serial,-this-escape,-restricted' -Xmaxwarns 1000 -d $Classes @SrcFiles
    $rc = $LASTEXITCODE
    $ErrorActionPreference = $prevEap
    if ($rc -ne 0) { exit $rc }

    $Manifest = Join-Path $B 'manifest.txt'
    Set-Content -Path $Manifest -Encoding Ascii -Value @(
        'Main-Class: vitals.Main',
        'Enable-Native-Access: ALL-UNNAMED'
    )

    $JarFile = Join-Path $B 'vitals-java.jar'
    & $Jar --create --file $JarFile --manifest $Manifest -C $Classes .
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    $CommonFlags = '-XX:+UseSerialGC -Xss512k -XX:-UsePerfData -Xmx256m -XX:MaxMetaspaceSize=64m'
    $C1Flags     = '-XX:TieredStopAtLevel=1 -XX:CICompilerCount=1 -XX:ReservedCodeCacheSize=16m'

    # Native Windows launcher (cmd.exe, no WSL2, no PowerShell startup overhead)
    $Launcher = Join-Path $B 'vitals-java.cmd'
    $LauncherText = @"
@echo off
setlocal EnableExtensions
set "D=%~dp0"
set "JAVA_TOOL_OPTIONS="
set "JDK_JAVA_OPTIONS="
set "_JAVA_OPTIONS="

set "JAVA_EXE=$Java"
if defined JAVA_HOME if exist "%JAVA_HOME%\bin\java.exe" set "JAVA_EXE=%JAVA_HOME%\bin\java.exe"
if not exist "%JAVA_EXE%" set "JAVA_EXE=java.exe"

set "COMMON=$CommonFlags"
set "C1ONLY=$C1Flags"

set "CMD="
set "SKIP="
for %%A in (%*) do call :parse_arg "%%~A"

set "JIT=%C1ONLY%"
if /I "%CMD%"=="export" set "JIT="
if /I "%CMD%"=="summary" set "JIT="
if /I "%CMD%"=="jobs" set "JIT="
if /I "%CMD%"=="import-host-telemetry" set "JIT="
if /I "%CMD%"=="fsck" set "JIT="
if /I "%CMD%"=="status" set "JIT="
if /I "%CMD%"=="show" set "JIT="
if /I "%CMD%"=="tail" set "JIT="

set "JVM_FLAGS=%COMMON% %JIT%"
set "AOT="
if defined VITALS_JAVA_OPTS (
    set "JVM_FLAGS=%VITALS_JAVA_OPTS%"
) else (
    if exist "%D%vitals-java.aot" set "AOT=-XX:AOTCache=%D%vitals-java.aot -Xlog:aot=off -Xlog:cds=off"
)

"%JAVA_EXE%" %JVM_FLAGS% %AOT% --enable-native-access=ALL-UNNAMED -Dsun.stdout.encoding=ISO-8859-1 -jar "%D%vitals-java.jar" %*
exit /b %ERRORLEVEL%

:parse_arg
if defined CMD goto :eof
if defined SKIP (
    set "SKIP="
    goto :eof
)
set "A=%~1"
if "%A%"=="--by" (set "SKIP=1" & goto :eof)
if "%A%"=="--config" (set "SKIP=1" & goto :eof)
if "%A%"=="--data" (set "SKIP=1" & goto :eof)
if "%A%"=="--dump" (set "SKIP=1" & goto :eof)
if "%A%"=="--dump-ansi" (set "SKIP=1" & goto :eof)
if "%A%"=="--host" (set "SKIP=1" & goto :eof)
if "%A%"=="--interval" (set "SKIP=1" & goto :eof)
if "%A%"=="--keys" (set "SKIP=1" & goto :eof)
if "%A%"=="--metrics" (set "SKIP=1" & goto :eof)
if "%A%"=="--since" (set "SKIP=1" & goto :eof)
if "%A%"=="--sleep-ms" (set "SKIP=1" & goto :eof)
if "%A%"=="--socket" (set "SKIP=1" & goto :eof)
if "%A%"=="--step" (set "SKIP=1" & goto :eof)
if "%A%"=="--style" (set "SKIP=1" & goto :eof)
if "%A%"=="--privacy" (set "SKIP=1" & goto :eof)
if "%A%"=="--scroll" (set "SKIP=1" & goto :eof)
if "%A%"=="--until" (set "SKIP=1" & goto :eof)
if "%A%"=="--zoom" (set "SKIP=1" & goto :eof)
if "%A%"=="-n" (set "SKIP=1" & goto :eof)
if "%A:~0,1%"=="-" goto :eof
set "CMD=%A%"
goto :eof
"@
    Set-Content -Path $Launcher -Encoding Ascii -Value $LauncherText

    # Optional AOT cache (JDK 25+, JEP 483/515)
    $AotFile = Join-Path $B 'vitals-java.aot'
    $JsaFile = Join-Path $B 'vitals-java.jsa'
    if (Test-Path $AotFile) { Remove-Item -Force $AotFile }
    if (Test-Path $JsaFile) { Remove-Item -Force $JsaFile }

    if ($Mode -ne 'noaot' -and $Mode -ne '-noaot') {
        $TmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("vitals-java-aot-" + [System.Guid]::NewGuid().ToString('N'))
        New-Item -ItemType Directory -Force -Path $TmpDir | Out-Null
        try {
            $AotArgs = @()
            $AotArgs += ($CommonFlags -split ' ')
            $AotArgs += ($C1Flags -split ' ')
            $AotArgs += @(
                "-XX:AOTCacheOutput=$AotFile",
                '-Xlog:aot=off', '-Xlog:cds=off',
                '--enable-native-access=ALL-UNNAMED',
                '-Dsun.stdout.encoding=ISO-8859-1',
                '-jar', $JarFile,
                '--dump', '120x40',
                '--data', (Join-Path $TmpDir 'd'),
                '--socket', "\\.\pipe\vitals-java-aot-$PID"
            )
            & $Java @AotArgs *> $null
        } catch {
            # AOT training is best-effort
        } finally {
            Remove-Item -Recurse -Force $TmpDir -ErrorAction SilentlyContinue
        }
    }

    if ($Mode -eq 'test' -or $Mode -eq '-test') {
        $TestClasses = Join-Path $B 'test-classes'
        if (Test-Path $TestClasses) { Remove-Item -Recurse -Force $TestClasses }
        New-Item -ItemType Directory -Force -Path $TestClasses | Out-Null
        $TestFiles = Get-ChildItem -Path (Join-Path $Here 'tests') -Recurse -Filter '*.java' |
                     Sort-Object FullName | ForEach-Object { $_.FullName }
        $prevEap = $ErrorActionPreference
        $ErrorActionPreference = 'Continue'
        & $Javac --release 27 -encoding UTF-8 -cp $Classes -d $TestClasses @TestFiles
        $rc = $LASTEXITCODE
        $ErrorActionPreference = $prevEap
        if ($rc -ne 0) { exit $rc }
        $ErrorActionPreference = 'Continue'
        & $Java --enable-native-access=ALL-UNNAMED -ea -cp "$Classes;$TestClasses" vitals.TestMain @TestFilters
        $rc = $LASTEXITCODE
        $ErrorActionPreference = $prevEap
        exit $rc
    }
} finally {
    Pop-Location
}

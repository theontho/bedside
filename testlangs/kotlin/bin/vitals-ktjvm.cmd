@echo off
setlocal EnableExtensions EnableDelayedExpansion
rem vitals-ktjvm.cmd: native Windows launcher for Kotlin/JVM build (JDK 27).
rem Finds vitals-ktjvm.jar (and optional vitals-ktjvm.aot) in ..\lib or ..\build\ktjvm.

set "D=%~dp0"
set "JAR="
if exist "%D%..\lib\vitals-ktjvm.jar" set "JAR=%D%..\lib\vitals-ktjvm.jar"
if not defined JAR if exist "%D%..\build\ktjvm\vitals-ktjvm.jar" set "JAR=%D%..\build\ktjvm\vitals-ktjvm.jar"
if not defined JAR (
    echo vitals-ktjvm: jar not found >&2
    exit /b 1
)

rem Clear JVM option env vars that print "Picked up ..." on stderr.
set "JAVA_TOOL_OPTIONS="
set "JDK_JAVA_OPTIONS="
set "_JAVA_OPTIONS="

rem Detect subcommand (first positional arg not belonging to a value option).
set "CMD="
set "SKIP="
for %%A in (%*) do (
    if defined SKIP (
        set "SKIP="
    ) else if not defined CMD (
        set "ARG=%%~A"
        set "ISVAL="
        for %%O in (--by --config --data --dump --dump-ansi --host --interval --keys --listen --metrics --since --sleep-ms --socket --step --style --privacy --scroll --until --zoom -n --from --out --seed) do (
            if "!ARG!"=="%%O" set "ISVAL=1"
        )
        if defined ISVAL (
            set "SKIP=1"
        ) else if "!ARG:~0,1!"=="-" (
            rem flag
        ) else (
            set "CMD=!ARG!"
        )
    )
)

set "FLAGS=-XX:+UseSerialGC -Xss512k -XX:TieredStopAtLevel=1 -XX:CICompilerCount=1 -XX:-UsePerfData -Xmx256m -XX:MaxMetaspaceSize=64m -XX:ReservedCodeCacheSize=16m"
for %%C in (export summary jobs import-host-telemetry fsck status show tail) do (
    if /I "!CMD!"=="%%C" set "FLAGS=-XX:+UseSerialGC -Xss512k -XX:-UsePerfData -Xmx256m -XX:MaxMetaspaceSize=64m -XX:ReservedCodeCacheSize=16m"
)

set "AOT="
if not defined VITALS_KTJVM_OPTS (
    set "AOTFILE=!JAR:~0,-4!.aot"
    if exist "!AOTFILE!" set "AOT=-XX:AOTCache=!AOTFILE! -Xlog:aot=off -Xlog:cds=off"
) else (
    set "FLAGS=%VITALS_KTJVM_OPTS%"
)

set "JAVA=java"
if defined JAVA_HOME if exist "%JAVA_HOME%\bin\java.exe" set "JAVA=%JAVA_HOME%\bin\java.exe"

"%JAVA%" %FLAGS% %AOT% --enable-native-access=ALL-UNNAMED -jar "%JAR%" %*
exit /b %ERRORLEVEL%

param(
    [ValidateSet("release", "test", "clean")]
    [string]$Target = "release",
    [string]$CC = ""
)

$ErrorActionPreference = "Stop"
$Root = Split-Path -Parent $MyInvocation.MyCommand.Path
$RepoRoot = Split-Path -Parent (Split-Path -Parent $Root)
$WinEnv = Join-Path $RepoRoot "tools\shootout\win-env.ps1"
if (Test-Path $WinEnv) {
    . $WinEnv
}

$BuildDir = Join-Path $Root "build"
if ($Target -eq "clean") {
    if (Test-Path $BuildDir) { Remove-Item -Recurse -Force $BuildDir }
    exit 0
}

$CcExe = $null
$CcArgs = @()
if ($CC) {
    $parts = $CC -split "\s+"
    $CcExe = $parts[0]
    if ($parts.Length -gt 1) { $CcArgs = $parts[1..($parts.Length - 1)] }
} elseif (Get-Command zig -ErrorAction SilentlyContinue) {
    $CcExe = "zig"
    $CcArgs = @("cc")
} elseif (Get-Command gcc -ErrorAction SilentlyContinue) {
    $CcExe = "gcc"
} elseif (Get-Command clang -ErrorAction SilentlyContinue) {
    $CcExe = "clang"
} else {
    throw "No native Windows C compiler found (zig, gcc, or clang)."
}

$Warn = @(
    "-Wall", "-Wextra", "-Werror", "-Wshadow", "-Wpointer-arith",
    "-Wstrict-prototypes", "-Wmissing-prototypes", "-Wno-unused-parameter"
)
$Base = @("-std=c17", "-I$Root\src") + $Warn
$LdLibs = @("-lws2_32", "-liphlpapi", "-lpsapi", "-lpowrprof", "-lntdll", "-lm", "-lpthread")

$SrcFiles = Get-ChildItem (Join-Path $Root "src") -Filter "*.c" | Sort-Object Name

function Compile-Obj($srcFile, $objFile, $extraFlags) {
    $need = -not (Test-Path $objFile)
    if (-not $need) {
        $objTime = (Get-Item $objFile).LastWriteTimeUtc
        if ($srcFile.LastWriteTimeUtc -gt $objTime) { $need = $true }
        if (-not $need) {
            foreach ($h in $Headers) {
                if ($h.LastWriteTimeUtc -gt $objTime) { $need = $true; break }
            }
        }
    }
    if ($need) {
        $args = $CcArgs + $Base + $extraFlags + @("-c", "-o", $objFile, $srcFile.FullName)
        & $CcExe @args
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    }
}

$Headers = Get-ChildItem (Join-Path $Root "src") -Filter "*.h"

if ($Target -eq "release") {
    $ObjDir = Join-Path $BuildDir "obj"
    New-Item -ItemType Directory -Force -Path $ObjDir | Out-Null
    $Flags = @("-O2", "-g0")
    $Objs = @()
    foreach ($f in $SrcFiles) {
        $obj = Join-Path $ObjDir ($f.BaseName + ".o")
        Compile-Obj $f $obj $Flags
        $Objs += $obj
    }
    $OutExe = Join-Path $BuildDir "vitals-c.exe"
    $linkNeed = -not (Test-Path $OutExe)
    if (-not $linkNeed) {
        $exeTime = (Get-Item $OutExe).LastWriteTimeUtc
        foreach ($o in $Objs) {
            if ((Get-Item $o).LastWriteTimeUtc -gt $exeTime) { $linkNeed = $true; break }
        }
    }
    if ($linkNeed) {
        $args = $CcArgs + $Flags + @("-o", $OutExe) + $Objs + $LdLibs
        & $CcExe @args
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    }
    Write-Host "Built $OutExe"
} elseif ($Target -eq "test") {
    $ObjDir = Join-Path $BuildDir "test-obj"
    New-Item -ItemType Directory -Force -Path $ObjDir | Out-Null
    $Flags = @("-O1", "-g")
    $Objs = @()
    foreach ($f in $SrcFiles) {
        if ($f.Name -eq "main.c") { continue }
        $obj = Join-Path $ObjDir ($f.BaseName + ".o")
        Compile-Obj $f $obj $Flags
        $Objs += $obj
    }
    $TestFiles = Get-ChildItem (Join-Path $Root "tests") -Filter "*.c" | Sort-Object Name
    $TestHeaders = Get-ChildItem (Join-Path $Root "tests") -Filter "*.h"
    $Headers = $Headers + $TestHeaders
    foreach ($f in $TestFiles) {
        $obj = Join-Path $ObjDir ("test_" + $f.BaseName + ".o")
        Compile-Obj $f $obj $Flags
        $Objs += $obj
    }
    $OutExe = Join-Path $BuildDir "unit-tests.exe"
    $args = $CcArgs + $Flags + @("-o", $OutExe) + $Objs + $LdLibs
    & $CcExe @args
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    & $OutExe
    exit $LASTEXITCODE
}

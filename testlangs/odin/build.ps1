param(
    [ValidateSet("release", "debug", "test", "clean")]
    [string]$Target = "release",
    [string]$TestNames = ""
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

if (-not (Get-Command odin -ErrorAction SilentlyContinue)) {
    throw "No native Windows Odin compiler found on PATH (check tools\shootout\win-env.ps1)."
}

New-Item -ItemType Directory -Force -Path $BuildDir | Out-Null

function Get-OdinLinkArgs {
    # Use native MSVC/Windows SDK when installed; otherwise fall back to
    # Odin's bundled lld-link + MinGW-w64 import libraries + CRT.
    $winKits = Join-Path ${env:ProgramFiles(x86)} "Windows Kits\10\Lib"
    if ($winKits -and (Test-Path $winKits) -and (Get-ChildItem $winKits -Directory -ErrorAction SilentlyContinue)) {
        return @()
    }

    $gccCmd = Get-Command gcc -ErrorAction SilentlyContinue
    if (-not $gccCmd) {
        throw "Windows SDK not found and gcc (MinGW-w64) is not on PATH."
    }
    $mingwBin = Split-Path -Parent $gccCmd.Source
    $mingwRoot = Split-Path -Parent $mingwBin
    $mingwLib = Join-Path $mingwRoot "x86_64-w64-mingw32\lib"
    $gccLibDir = Get-ChildItem (Join-Path $mingwRoot "lib\gcc\x86_64-w64-mingw32") -Directory | Select-Object -First 1 -ExpandProperty FullName
    if (-not (Test-Path $mingwLib) -or -not $gccLibDir) {
        throw "MinGW-w64 library directories not found under $mingwRoot."
    }

    $winLibs = Join-Path $BuildDir "winlibs"
    New-Item -ItemType Directory -Force -Path $winLibs | Out-Null

    $libMap = @{
        "kernel32"        = "libkernel32.a"
        "bcrypt"          = "libbcrypt.a"
        "ntdll"           = "libntdll.a"
        "iphlpapi"        = "libiphlpapi.a"
        "ws2_32"          = "libws2_32.a"
        "powrprof"        = "libpowrprof.a"
        "advapi32"        = "libadvapi32.a"
        "libucrt"         = "libucrt.a"
        "synchronization" = "libsynchronization.a"
        "user32"          = "libuser32.a"
        "shell32"         = "libshell32.a"
        "ole32"           = "libole32.a"
        "winmm"           = "libwinmm.a"
    }
    foreach ($kv in $libMap.GetEnumerator()) {
        $dst = Join-Path $winLibs "$($kv.Key).lib"
        if (-not (Test-Path $dst)) {
            $src = Join-Path $mingwLib $kv.Value
            if (Test-Path $src) {
                Copy-Item $src $dst -Force
            }
        }
    }

    $fltObj = Join-Path $winLibs "fltused.obj"
    if (-not (Test-Path $fltObj)) {
        $fltC = Join-Path $winLibs "fltused.c"
        Set-Content -Path $fltC -Value "int _fltused = 0;" -Encoding ascii
        & gcc -c $fltC -o $fltObj
        if ($LASTEXITCODE -ne 0) { throw "Failed to compile fltused.obj" }
    }

    $crt2u = Join-Path $mingwLib "crt2u.o"
    $libmingw32 = Join-Path $mingwLib "libmingw32.a"
    $libmingwex = Join-Path $mingwLib "libmingwex.a"
    $libucrt = Join-Path $mingwLib "libucrt.a"
    $libgcc = Join-Path $gccLibDir "libgcc.a"

    $extra = "/LIBPATH:`"$winLibs`" /NODEFAULTLIB:libcmt /NODEFAULTLIB:libvcruntime /NODEFAULTLIB:oldnames /ALTERNATENAME:__chkstk=___chkstk_ms /ENTRY:mainCRTStartup `"$fltObj`" `"$crt2u`" `"$libmingw32`" `"$libmingwex`" `"$libucrt`" `"$libgcc`""
    return @("-ignore-vs-search", "-linker:lld", "-extra-linker-flags:$extra")
}

$linkArgs = Get-OdinLinkArgs

Push-Location $Root
try {
    switch ($Target) {
        "release" {
            & odin build src "-out:build\vitals-odin.exe" -o:speed @linkArgs
            if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
            Write-Host "Built $(Join-Path $BuildDir 'vitals-odin.exe')"
        }
        "debug" {
            & odin build src "-out:build\vitals-odin.exe" -debug @linkArgs
            if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
            Write-Host "Built $(Join-Path $BuildDir 'vitals-odin.exe') (debug)"
        }
        "test" {
            $testArgs = @("test", "src", "-out:build\tests.exe") + $linkArgs
            if ($TestNames -ne "") {
                $testArgs += "-define:ODIN_TEST_NAMES=$TestNames"
            }
            & odin @testArgs
            exit $LASTEXITCODE
        }
    }
} finally {
    Pop-Location
}

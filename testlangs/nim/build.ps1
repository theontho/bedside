param(
    [ValidateSet("release", "debug", "test", "danger", "clean")]
    [string]$Target = "release",
    [string]$MM = "orc",
    [int]$Jobs = 4,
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

if (-not (Get-Command nim -ErrorAction SilentlyContinue)) {
    throw "Native Windows 'nim' compiler not found on PATH."
}

New-Item -ItemType Directory -Force -Path $BuildDir | Out-Null
$CacheRoot = Join-Path $BuildDir "cache"

$CcFlags = @()
if ($CC -eq "zig" -or ((-not $CC) -and -not (Get-Command gcc -ErrorAction SilentlyContinue) -and (Get-Command zig -ErrorAction SilentlyContinue))) {
    $ZigWrap = Join-Path $BuildDir "zigcc.cmd"
    Set-Content -Path $ZigWrap -Value "@zig cc %*" -Encoding Ascii
    $CcFlags = @("--cc:clang", "--clang.exe:$ZigWrap", "--clang.linkerexe:$ZigWrap")
} elseif ($CC -eq "gcc" -or (Get-Command gcc -ErrorAction SilentlyContinue)) {
    $CcFlags = @("--cc:gcc")
} elseif ($CC) {
    $CcFlags = @("--cc:$CC")
}

$Common = @("c", "--hints:off", "--parallelBuild:$Jobs", "--mm:$MM") + $CcFlags

function Invoke-Nim([string[]]$NimArgs) {
    & nim @NimArgs
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
}

Push-Location $Root
try {
    switch ($Target) {
        "release" {
            $OutExe = Join-Path $BuildDir "vitals-nim.exe"
            $Cache = Join-Path $CacheRoot "release"
            Invoke-Nim ($Common + @("-d:release", "--nimcache:$Cache", "-o:$OutExe", "src/vitals.nim"))
            Write-Host "Built $OutExe"
        }
        "debug" {
            $OutExe = Join-Path $BuildDir "vitals-nim-debug.exe"
            $Cache = Join-Path $CacheRoot "debug"
            Invoke-Nim ($Common + @("--debugger:native", "--nimcache:$Cache", "-o:$OutExe", "src/vitals.nim"))
            Write-Host "Built $OutExe"
        }
        "danger" {
            $OutExe = Join-Path $BuildDir "vitals-nim-danger.exe"
            $Cache = Join-Path $CacheRoot "danger"
            Invoke-Nim ($Common + @("-d:danger", "--nimcache:$Cache", "-o:$OutExe", "src/vitals.nim"))
            Write-Host "Built $OutExe"
        }
        "test" {
            $Tests = Get-ChildItem (Join-Path $Root "tests") -Filter "test_*.nim" | Sort-Object Name
            foreach ($t in $Tests) {
                $n = $t.BaseName
                $OutExe = Join-Path $BuildDir "$n.exe"
                $Cache = Join-Path $CacheRoot $n
                Write-Host "=== Running $n ==="
                Invoke-Nim ($Common + @("--nimcache:$Cache", "-o:$OutExe", "-r", $t.FullName))
            }
        }
    }
} finally {
    Pop-Location
}

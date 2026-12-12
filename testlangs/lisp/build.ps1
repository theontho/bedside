param(
    [ValidateSet("release", "test", "check", "clean")]
    [string]$Target = "release",
    [string]$Filter = ""
)

$ErrorActionPreference = "Stop"
$Root = Split-Path -Parent $MyInvocation.MyCommand.Path
$RepoRoot = Split-Path -Parent (Split-Path -Parent $Root)
$WinEnv = Join-Path $RepoRoot "tools\shootout\win-env.ps1"
if (Test-Path $WinEnv) {
    . $WinEnv
}

$BuildDir = if ($env:BUILD_DIR) { $env:BUILD_DIR } else { Join-Path $Root "build" }
$Dyn = if ($env:DYN) { $env:DYN } else { "1024" }
$Sbcl = if ($env:SBCL) { $env:SBCL } else { "sbcl" }

if ($Target -eq "clean") {
    if (Test-Path $BuildDir) { Remove-Item -Recurse -Force $BuildDir }
    exit 0
}

New-Item -ItemType Directory -Force -Path $BuildDir | Out-Null
$OutExe = (Join-Path $BuildDir "vitals-lisp.exe") -replace '\\', '/'
$BuildLisp = Join-Path $Root "build.lisp"

function Invoke-Sbcl([string]$EvalForm) {
    $CmdFile = Join-Path $BuildDir "_cmd.lisp"
    [System.IO.File]::WriteAllText($CmdFile, $EvalForm + "`n", (New-Object System.Text.UTF8Encoding $false))
    & $Sbcl --dynamic-space-size $Dyn --noinform --non-interactive --no-sysinit --no-userinit `
        --load $BuildLisp --load $CmdFile
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
}

Push-Location $Root
try {
    switch ($Target) {
        "release" {
            Invoke-Sbcl "(if (vitals-build:build :strict t) (vitals-build:save `"$OutExe`") (sb-ext:exit :code 1))"
            Write-Host "Built $OutExe"
        }
        "check" {
            Invoke-Sbcl "(sb-ext:exit :code (if (vitals-build:build :strict t) 0 1))"
        }
        "test" {
            $flt = if ($Filter) { "`"$Filter`"" } else { "nil" }
            Invoke-Sbcl "(progn (unless (vitals-build:build :strict t) (format t `"~&build problems (see above)~%`") (sb-ext:exit :code 1)) (sb-ext:exit :code (if (vitals-build:run-tests $flt) 0 1)))"
        }
    }
} finally {
    Pop-Location
}

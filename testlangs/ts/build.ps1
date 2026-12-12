# Build vitals-ts natively on Windows using Bun.
#   .\build.ps1
$ErrorActionPreference = 'Stop'
Push-Location $PSScriptRoot
try {
    $Bun = if ($env:BUN) { $env:BUN } else { 'bun' }
    New-Item -ItemType Directory -Force -Path dist | Out-Null
    & $Bun build --compile --minify --target=bun-windows-x64 src/main.ts --outfile dist/vitals-ts.exe
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
} finally {
    Pop-Location
}

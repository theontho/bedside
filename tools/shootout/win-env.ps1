<#
.SYNOPSIS
  Configure PATH and environment variables for native Windows (x86_64) user-level toolchains.
.DESCRIPTION
  Dot-source this script from PowerShell:
    . .\tools\shootout\win-env.ps1
  Pass -Check to print verified tool versions.
  All toolchains are installed user-level without WSL2 or admin/UAC privileges.
#>
param(
    [switch]$Check
)

$BedsideToolchainRoot = Join-Path $env:LOCALAPPDATA 'bedside-toolchains'
$env:BEDSIDE_TOOLCHAINS_ROOT = $BedsideToolchainRoot

$env:CARGO_HOME  = Join-Path $env:USERPROFILE '.cargo'
$env:RUSTUP_HOME = Join-Path $env:USERPROFILE '.rustup'
$env:DOTNET_ROOT = Join-Path $env:USERPROFILE '.dotnet'
$env:GOROOT      = Join-Path $BedsideToolchainRoot 'go'
$env:JAVA_HOME   = Join-Path $BedsideToolchainRoot 'jdk'
$env:SBCL_HOME   = Join-Path $BedsideToolchainRoot 'sbcl\PFiles\Steel Bank Common Lisp'

$ToolchainBinDirs = @(
    (Join-Path $BedsideToolchainRoot 'zig'),
    (Join-Path $env:CARGO_HOME 'bin'),
    (Join-Path $BedsideToolchainRoot 'mingw64\bin'),
    (Join-Path $env:GOROOT 'bin'),
    (Join-Path $env:USERPROFILE '.bun\bin'),
    (Join-Path $BedsideToolchainRoot 'odin'),
    (Join-Path $BedsideToolchainRoot 'nim\bin'),
    $env:DOTNET_ROOT,
    (Join-Path $env:JAVA_HOME 'bin'),
    $env:SBCL_HOME
)

$existingPathEntries = @()
if ($env:PATH) {
    $existingPathEntries = $env:PATH -split ';' | Where-Object { $_ -ne '' }
}

$newEntries = @()
foreach ($dir in $ToolchainBinDirs) {
    if (Test-Path $dir) {
        $alreadyPresent = $false
        foreach ($e in $existingPathEntries) {
            if ($e.TrimEnd('\') -ieq $dir.TrimEnd('\')) {
                $alreadyPresent = $true
                break
            }
        }
        if (-not $alreadyPresent) {
            $newEntries += $dir
        }
    }
}

if ($newEntries.Count -gt 0) {
    $env:PATH = ($newEntries -join ';') + ';' + $env:PATH
}

if ($Check) {
    Write-Output ('zig:     ' + (& zig version))
    Write-Output ('zig cc:  ' + ((& zig cc --version) | Select-Object -First 1))
    Write-Output ('zig c++: ' + ((& zig c++ --version) | Select-Object -First 1))
    Write-Output ('rustc:   ' + (& rustc --version))
    Write-Output ('cargo:   ' + (& cargo --version))
    Write-Output ('gcc:     ' + ((& gcc --version) | Select-Object -First 1))
    Write-Output ('go:      ' + (& go version))
    Write-Output ('bun:     ' + (& bun --version))
    Write-Output ('odin:    ' + (& odin version))
    Write-Output ('nim:     ' + ((& nim --version) | Select-Object -First 1))
    Write-Output ('dotnet:  ' + (& dotnet --version))
    Write-Output ('java:    ' + ((& java --version) | Select-Object -First 1))
    Write-Output ('javac:   ' + (& javac --version))
    Write-Output ('sbcl:    ' + (& sbcl --version))
    Write-Output ('python:  ' + (& python --version))
}

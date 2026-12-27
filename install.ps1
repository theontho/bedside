<#
.SYNOPSIS
    Install bedside on Windows from a GitHub Release archive or a local source checkout.

.DESCRIPTION
    Downloads the latest (or specified) release zip for this Windows architecture
    (x86_64-pc-windows-msvc or aarch64-pc-windows-msvc), verifies its SHA-256
    checksum against SHA256SUMS, and installs bedside.exe into PREFIX\bin
    (default: %LOCALAPPDATA%\bedside\bin). Adds PREFIX\bin to the User PATH
    unless -NoPath is set.

    With -FromSource, builds from a local git checkout with
    `cargo build --release --locked` (matching ./install.sh). Add -Fast to use
    Cargo's `release-fast` thin-LTO profile (~3x faster for local dev deploys,
    installing from target\release-fast\).

    With -Service, installs and starts the daemon via `bedside.exe service enable`
    (per-user Task Scheduler task by default, or add -System from an elevated
    Administrator shell for a headless native Windows Service).

.PARAMETER Version
    Release version to install (e.g. "0.4.0", "v0.4.0", or "latest"). Default: "latest".

.PARAMETER Prefix
    Installation prefix directory. bedside.exe is installed to PREFIX\bin\bedside.exe.
    Default: "$env:LOCALAPPDATA\bedside".

.PARAMETER Lite
    Install the daemon-only bedside-lite build instead of the full build.

.PARAMETER FromSource
    Build from the local source checkout via cargo instead of downloading a release zip.

.PARAMETER Fast
    With -FromSource, build with `cargo build --profile release-fast --locked`
    instead of fat-LTO `--release` (~3x faster for local dev deploys).

.PARAMETER Service
    After installing, run `bedside.exe service enable` (or `--system` with -System).

.PARAMETER System
    With -Service, register and start the headless Windows Service (LocalSystem,
    runs at boot before login; requires an elevated Administrator shell).

.PARAMETER Helper
    Register and start the optional read-only LocalSystem PerfLib V2 helper
    service (`bedside-helper`) so per-user S4U/SSH daemons can read Energy Meter
    power rails, ACPI thermal zones, and Actual Frequency (requires an elevated
    Administrator shell; installs under Program Files by default).

.PARAMETER PawnIO
    With -Helper, opt into read-only x64 CPU power via a separately installed
    kernel driver. Read INSTALL.md first. Never installs drivers or modules.

.PARAMETER NoPath
    Do not add PREFIX\bin to the User PATH environment variable.

.PARAMETER Help
    Show this usage summary and exit.

.EXAMPLE
    .\install.ps1
    .\install.ps1 -Service
    .\install.ps1 -Version 0.4.0 -Lite -Service -System
    .\install.ps1 -FromSource -Service
    .\install.ps1 -FromSource -Fast -Service
#>
[CmdletBinding()]
param(
    [string]$Version = "latest",
    [string]$Prefix = "",
    [switch]$Lite,
    [switch]$FromSource,
    [switch]$Fast,
    [switch]$Service,
    [switch]$System,
    [switch]$Helper,
    [switch]$PawnIO,
    [switch]$NoPath,
    [switch]$Help
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

if ($Help) {
    if ($MyInvocation.MyCommand.Path) {
        Get-Help $MyInvocation.MyCommand.Path -Detailed
    } else {
        Write-Host "usage: install.ps1 [-Version VERSION] [-Prefix DIR] [-Lite] [-FromSource [-Fast]] [-Service [-System]] [-Helper [-PawnIO]] [-NoPath] [-Help]"
    }
    exit 0
}

if ($Fast -and -not $FromSource) {
    throw "-Fast requires -FromSource (use: .\install.ps1 -FromSource -Fast)"
}

if ($System -and -not $Service) {
    throw "-System requires -Service (use: .\install.ps1 -Service -System)"
}

if ($PawnIO -and -not $Helper) {
    throw "-PawnIO requires -Helper"
}
$NeedsElevation = $System -or $Helper

# -System / -Helper write to Program Files, the Machine PATH and the service
# manager: say so before the download or the build, not after it.
if ($NeedsElevation) {
    $principal = New-Object System.Security.Principal.WindowsPrincipal([System.Security.Principal.WindowsIdentity]::GetCurrent())
    if (-not $principal.IsInRole([System.Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw "-System and -Helper need an elevated shell: right-click PowerShell or Terminal, 'Run as administrator', and run install.ps1 again."
    }
}

$Repo = "theontho/bedside"
$Headers = @{ "User-Agent" = "bedside-installer" }
$WebParams = @{ Headers = $Headers }
if ($PSVersionTable.PSVersion.Major -lt 6) {
    $WebParams["UseBasicParsing"] = $true
}

# Ensure TLS 1.2 is enabled on Windows PowerShell 5.1.
try {
    $tls12 = [System.Net.SecurityProtocolType]::Tls12
    if (([System.Net.ServicePointManager]::SecurityProtocol -band $tls12) -eq 0) {
        [System.Net.ServicePointManager]::SecurityProtocol = [System.Net.ServicePointManager]::SecurityProtocol -bor $tls12
    }
} catch {
    # PowerShell 7+ / .NET Core manages TLS automatically.
}

function Get-BedsideTarget {
    $arch = $null
    try {
        $arch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()
    } catch {
        $arch = $env:PROCESSOR_ARCHITEW6432
        if (-not $arch) { $arch = $env:PROCESSOR_ARCHITECTURE }
    }
    switch -Regex ($arch) {
        '^(X64|AMD64)$' { return "x86_64-pc-windows-msvc" }
        '^Arm64$'       { return "aarch64-pc-windows-msvc" }
        default         { throw "Unsupported Windows architecture: $arch (supported: x86_64, aarch64)" }
    }
}

function Resolve-BedsideVersion {
    param([string]$Requested)
    if (-not $Requested -or $Requested -eq "latest") {
        $release = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" @WebParams
        if (-not $release.tag_name) {
            throw "Could not determine latest release tag from GitHub"
        }
        return ($release.tag_name -replace '^v', '')
    }
    return ($Requested -replace '^v', '')
}

function Assert-Sha256Match {
    param(
        [string]$FilePath,
        [string]$SumsPath,
        [string]$FileName
    )
    $expected = $null
    foreach ($line in (Get-Content -Path $SumsPath)) {
        if ($line -match '^\s*([0-9a-fA-F]{64})\s+\*?(.+?)\s*$') {
            if ($Matches[2] -eq $FileName) {
                $expected = $Matches[1].ToLowerInvariant()
                break
            }
        }
    }
    if (-not $expected) {
        throw "No SHA-256 entry for $FileName in SHA256SUMS"
    }
    $actual = (Get-FileHash -Path $FilePath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actual -ne $expected) {
        throw "SHA-256 mismatch for ${FileName}: expected $expected, got $actual"
    }
}

function Add-ToPath {
    param(
        [string]$Dir,
        [ValidateSet("User", "Machine")]
        [string]$Scope = "User"
    )
    $norm = $Dir.Trim().TrimEnd('\')
    # The registry value as it is stored: [Environment]::GetEnvironmentVariable
    # expands it, and writing that back would freeze every %VARIABLE% in it.
    if ($Scope -eq "Machine") {
        $key = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey("SYSTEM\CurrentControlSet\Control\Session Manager\Environment", $true)
    } else {
        $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey("Environment")
    }
    if (-not $key) { throw "Cannot open the registry key of the $Scope PATH" }
    try {
        $current = [string]$key.GetValue("Path", "", [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        $entries = @($current -split ';' | Where-Object { $_ -and $_.Trim() -ne "" })
        $exists = $false
        foreach ($entry in $entries) {
            $expanded = [Environment]::ExpandEnvironmentVariables($entry)
            if ($expanded.Trim().TrimEnd('\').Equals($norm, [System.StringComparison]::OrdinalIgnoreCase)) {
                $exists = $true
                break
            }
        }
        if (-not $exists) {
            $updated = ($entries + $Dir) -join ';'
            $key.SetValue("Path", $updated, [Microsoft.Win32.RegistryValueKind]::ExpandString)
        }
    } finally {
        $key.Close()
    }
    if (-not $exists) {
        # A registry write tells nobody. Setting and removing a variable
        # through [Environment] broadcasts the change, so that terminals
        # started from now on see the new PATH.
        $dummy = "BEDSIDE_INSTALL_" + [System.Guid]::NewGuid().ToString("N")
        [Environment]::SetEnvironmentVariable($dummy, "1", "User")
        [Environment]::SetEnvironmentVariable($dummy, [NullString]::Value, "User")
        Write-Host "added $Dir to $Scope PATH (new terminals pick it up)"
    }
    # Also add to the current session PATH so `bedside` works immediately.
    $sessionEntries = @($env:Path -split ';' | Where-Object { $_ -and $_.Trim() -ne "" })
    $inSession = $false
    foreach ($entry in $sessionEntries) {
        if ($entry.Trim().TrimEnd('\').Equals($norm, [System.StringComparison]::OrdinalIgnoreCase)) {
            $inSession = $true
            break
        }
    }
    if (-not $inSession) {
        $env:Path = if ($env:Path) { "$Dir;$env:Path" } else { $Dir }
    }
}

function Assert-SafeSystemPrefix {
    param([string]$PathToCheck)
    $full = [System.IO.Path]::GetFullPath($PathToCheck).TrimEnd('\')
    $unsafeRoots = @(
        $env:USERPROFILE,
        $env:LOCALAPPDATA,
        $env:APPDATA,
        $env:TEMP,
        $env:TMP
    ) | Where-Object { $_ -and $_.Trim() -ne "" }
    foreach ($root in $unsafeRoots) {
        $nr = [System.IO.Path]::GetFullPath($root).TrimEnd('\')
        if ($full.Equals($nr, [System.StringComparison]::OrdinalIgnoreCase) -or
            $full.StartsWith("$nr\", [System.StringComparison]::OrdinalIgnoreCase)) {
            throw "Refusing to install a LocalSystem service under user-writable path '$full'. Use a machine-wide path such as 'C:\Program Files\bedside'."
        }
    }
    if ($full -match '(?i)^[A-Z]:\\Users(\\|$)') {
        throw "Refusing to install a LocalSystem service under user profile directory '$full'. Use a machine-wide path such as 'C:\Program Files\bedside'."
    }
}

function Stop-NamedWinService {
    param([string]$Name)
    $ErrorActionPreference = "Continue"
    $q = & sc.exe query $Name 2>&1
    $wasRunning = ($LASTEXITCODE -eq 0) -and (($q -join "`n") -match 'RUNNING|START_PENDING')
    if ($wasRunning) {
        & sc.exe stop $Name *> $null
        for ($i = 0; $i -lt 25; $i++) {
            $q2 = & sc.exe query $Name 2>&1
            if ($LASTEXITCODE -ne 0 -or ($q2 -join "`n") -match 'STOPPED') {
                break
            }
            Start-Sleep -Milliseconds 200
        }
    }
    return $wasRunning
}

function Stop-RunningServiceIfNeeded {
    param([switch]$UseSystem, [switch]$UseService, [switch]$UseHelper)
    $ErrorActionPreference = "Continue"
    $restartedHelper = $false
    $restartedTask = $false
    if ($UseSystem) {
        $null = Stop-NamedWinService -Name "bedside"
        $restartedHelper = Stop-NamedWinService -Name "bedside-helper"
    } else {
        $tq = & schtasks.exe /Query /TN bedside /FO LIST 2>&1
        $taskWasRunning = ($LASTEXITCODE -eq 0) -and (($tq -join "`n") -match 'Status:\s+Running')
        if ($UseService -or $taskWasRunning) {
            & schtasks.exe /End /TN bedside *> $null
            Start-Sleep -Milliseconds 300
            $restartedTask = $taskWasRunning
        }
        if ($UseHelper) {
            $restartedHelper = Stop-NamedWinService -Name "bedside-helper"
        }
    }
    return @{ Helper = $restartedHelper; Task = $restartedTask }
}

if (-not $Prefix) {
    if ($NeedsElevation) {
        $progFiles = $env:ProgramFiles
        if (-not $progFiles) {
            $progFiles = "C:\Program Files"
        }
        $Prefix = Join-Path $progFiles "bedside"
    } else {
        $localAppData = $env:LOCALAPPDATA
        if (-not $localAppData) {
            $localAppData = Join-Path $env:USERPROFILE "AppData\Local"
        }
        $Prefix = Join-Path $localAppData "bedside"
    }
} elseif ($NeedsElevation) {
    Assert-SafeSystemPrefix -PathToCheck $Prefix
}

$BinDir = Join-Path $Prefix "bin"
$DestExe = Join-Path $BinDir "bedside.exe"

$TempDir = $null
try {
    if ($FromSource) {
        $repoRoot = $PSScriptRoot
        if (-not $repoRoot -or -not (Test-Path (Join-Path $repoRoot "Cargo.toml"))) {
            $repoRoot = (Get-Location).Path
        }
        if (-not (Test-Path (Join-Path $repoRoot "Cargo.toml"))) {
            throw "-FromSource requires running from a bedside checkout containing Cargo.toml"
        }
        if ($Fast) {
            $cargoArgs = @("build", "--profile", "release-fast", "--locked")
            $profileDir = "release-fast"
        } else {
            $cargoArgs = @("build", "--release", "--locked")
            $profileDir = "release"
        }
        if ($Lite) {
            $cargoArgs += @("--no-default-features", "--features", "storage,net")
        }
        Push-Location $repoRoot
        try {
            & cargo @cargoArgs
            if ($LASTEXITCODE -ne 0) {
                throw "cargo build failed with exit code $LASTEXITCODE"
            }
        } finally {
            Pop-Location
        }
        $targetDir = $env:CARGO_TARGET_DIR
        if (-not $targetDir) {
            $outDir = Join-Path (Join-Path $repoRoot "target") $profileDir
        } elseif ([System.IO.Path]::IsPathRooted($targetDir)) {
            $outDir = Join-Path $targetDir $profileDir
        } else {
            $outDir = Join-Path (Join-Path $repoRoot $targetDir) $profileDir
        }
        $SourceExe = Join-Path $outDir "bedside.exe"
        if (-not (Test-Path $SourceExe)) {
            throw "Expected built binary at $SourceExe"
        }
    } else {
        $target = Get-BedsideTarget
        $ver = Resolve-BedsideVersion -Requested $Version
        $pkg = if ($Lite) { "bedside-lite" } else { "bedside" }
        $stem = "$pkg-$ver-$target"
        $zipName = "$stem.zip"
        $baseUrl = "https://github.com/$Repo/releases/download/v$ver"

        $TempDir = Join-Path ([System.IO.Path]::GetTempPath()) ("bedside-install-" + [System.Guid]::NewGuid().ToString("N"))
        New-Item -ItemType Directory -Path $TempDir -Force | Out-Null

        $zipPath = Join-Path $TempDir $zipName
        $sumsPath = Join-Path $TempDir "SHA256SUMS"
        $extractDir = Join-Path $TempDir "extract"

        Write-Host "downloading $zipName..."
        Invoke-WebRequest -Uri "$baseUrl/$zipName" -OutFile $zipPath @WebParams
        Invoke-WebRequest -Uri "$baseUrl/SHA256SUMS" -OutFile $sumsPath @WebParams

        Assert-Sha256Match -FilePath $zipPath -SumsPath $sumsPath -FileName $zipName
        Write-Host "verified SHA-256 for $zipName"

        Expand-Archive -Path $zipPath -DestinationPath $extractDir -Force
        $SourceExe = Join-Path (Join-Path $extractDir $stem) "bedside.exe"
        if (-not (Test-Path $SourceExe)) {
            $SourceExe = Join-Path $extractDir "bedside.exe"
        }
        if (-not (Test-Path $SourceExe)) {
            throw "bedside.exe was not found inside $zipName"
        }
    }

    New-Item -ItemType Directory -Path $BinDir -Force | Out-Null

    $stopped = @{ Helper = $false; Task = $false }
    if (($Service -or $Helper) -and (Test-Path $DestExe)) {
        $stopped = Stop-RunningServiceIfNeeded -UseSystem:$System -UseService:$Service -UseHelper:$Helper
    }

    $stagedExe = "$DestExe.new"
    Copy-Item -Path $SourceExe -Destination $stagedExe -Force
    try {
        Move-Item -Path $stagedExe -Destination $DestExe -Force
    } catch {
        $reason = $_.Exception.Message
        Remove-Item -Path $stagedExe -Force -ErrorAction SilentlyContinue
        # Path is empty for a process this user may not query: count it
        $running = @(Get-Process -Name bedside -ErrorAction SilentlyContinue | Where-Object { -not $_.Path -or $_.Path -eq $DestExe })
        if ($running.Count -gt 0) {
            throw "Could not replace ${DestExe}: bedside is running (pid $($running.Id -join ', ')). Close its windows, stop the daemon ('bedside service disable' or 'bedside service disable --system') and re-run install.ps1. Details: $reason"
        }
        throw "Could not replace ${DestExe}: $reason"
    }
    Write-Host "installed $DestExe"

    if (-not $NoPath) {
        $pathScope = if ($NeedsElevation) { "Machine" } else { "User" }
        Add-ToPath -Dir $BinDir -Scope $pathScope
    }

    & $DestExe --version
    if ($LASTEXITCODE -ne 0) {
        throw "$DestExe --version failed with exit code $LASTEXITCODE"
    }

    if ($Service) {
        $svcArgs = @("service", "enable")
        if ($System) {
            $svcArgs += "--system"
        }
        & $DestExe @svcArgs
        if ($LASTEXITCODE -ne 0) {
            throw "$DestExe $($svcArgs -join ' ') failed with exit code $LASTEXITCODE"
        }
    } elseif ($stopped.Task) {
        $prevEap = $ErrorActionPreference
        $ErrorActionPreference = "Continue"
        try { & schtasks.exe /Run /TN bedside *> $null } finally { $ErrorActionPreference = $prevEap }
    }
    if ($Helper) {
        $helperArgs = @("service", "enable", "--helper")
        if ($PawnIO) { $helperArgs += "--pawnio" }
        & $DestExe @helperArgs
        if ($LASTEXITCODE -ne 0) {
            throw "$DestExe service enable --helper failed with exit code $LASTEXITCODE"
        }
    } elseif ($stopped.Helper) {
        $prevEap = $ErrorActionPreference
        $ErrorActionPreference = "Continue"
        try { & sc.exe start bedside-helper *> $null } finally { $ErrorActionPreference = $prevEap }
    }
} finally {
    if ($TempDir -and (Test-Path $TempDir)) {
        Remove-Item -Path $TempDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}

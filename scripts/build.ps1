<#
.SYNOPSIS
  Cached, cross-platform-consistent build helper for NestHub on Windows.

.EXAMPLES
  .\scripts\build.ps1
  .\scripts\build.ps1 -Release
  .\scripts\build.ps1 -Release -Small
  .\scripts\build.ps1 -Test
  .\scripts\build.ps1 -Release -LowMem
  .\scripts\build.ps1 -ManifestPath extensions\my-ext\Cargo.toml -Release
#>
[CmdletBinding()]
param(
    [switch]$Release,
    [switch]$Small,
    [switch]$Test,
    [switch]$LowMem,
    [switch]$NativeCpu,
    [switch]$Locked,
    [string]$ManifestPath = "",
    [string]$Target = "",
    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]]$ExtraArgs
)

$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path -Parent $PSScriptRoot

# Add default Rust user install to PATH if present.
if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    $cargoBin = if ($env:CARGO_HOME) { Join-Path $env:CARGO_HOME "bin" } else { Join-Path $HOME ".cargo\bin" }
    if (Test-Path (Join-Path $cargoBin "cargo.exe")) {
        $env:Path = "$cargoBin;$env:Path"
    }
}
if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    throw "cargo was not found on PATH. Install Rust from https://rustup.rs/ first."
}

# Share the root target/ cache when building an extension manifest unless overridden.
if ($ManifestPath -and -not $env:CARGO_TARGET_DIR) {
    $env:CARGO_TARGET_DIR = Join-Path $RepoRoot "target"
}

# Auto-enable sccache if installed and RUSTC_WRAPPER is not already set.
$sccache = Get-Command sccache -ErrorAction SilentlyContinue
if ($sccache -and -not $env:RUSTC_WRAPPER) {
    $env:RUSTC_WRAPPER = $sccache.Source
    if (-not $env:SCCACHE_CACHE_SIZE) { $env:SCCACHE_CACHE_SIZE = "10G" }
    Write-Host "[build] Cache: sccache ($($sccache.Source))"
} elseif ($env:RUSTC_WRAPPER) {
    Write-Host "[build] Cache: RUSTC_WRAPPER=$($env:RUSTC_WRAPPER)"
} else {
    Write-Host "[build] Cache: target/ only (install sccache for cross-build caching)"
}

if ($LowMem) {
    $env:CARGO_BUILD_JOBS = "1"
    $env:CARGO_INCREMENTAL = "0"
    Write-Host "[build] Mode: low-memory (CARGO_BUILD_JOBS=1, CARGO_INCREMENTAL=0)"
}

if ($NativeCpu) {
    $existing = if ($env:RUSTFLAGS) { "$($env:RUSTFLAGS) " } else { "" }
    $env:RUSTFLAGS = "${existing}-C target-cpu=native"
    Write-Host "[build] CPU tuning: -C target-cpu=native (non-portable binary)"
}

$cmd = if ($Test) { "test" } else { "build" }
$argsList = @($cmd)

if ($ManifestPath) {
    $argsList += @("--manifest-path", $ManifestPath)
} else {
    $argsList += @("--manifest-path", (Join-Path $RepoRoot "Cargo.toml"))
}

if ($Small) {
    $argsList += @("--profile", "release-small")
} elseif ($Release) {
    $argsList += "--release"
}

if ($Target) {
    $argsList += @("--target", $Target)
}
if ($Locked) {
    $argsList += "--locked"
}
if ($ExtraArgs) {
    $argsList += $ExtraArgs
}

Write-Host "[build] Running: cargo $($argsList -join ' ')"
$sw = [System.Diagnostics.Stopwatch]::StartNew()
& cargo @argsList
$exitCode = $LASTEXITCODE
$sw.Stop()

if ($exitCode -ne 0) {
    exit $exitCode
}

Write-Host ("[build] Finished in {0:N2}s" -f $sw.Elapsed.TotalSeconds)
if ($sccache) {
    & $sccache.Source --show-stats | Select-String -Pattern "Compile requests|Cache hits|Cache misses|Cache size" | ForEach-Object {
        Write-Host "[sccache] $($_.Line.Trim())"
    }
}

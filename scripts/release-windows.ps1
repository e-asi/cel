<#
.SYNOPSIS
  Build and package the cel Windows x64 release archive (.zip + .sha256).

.DESCRIPTION
  Produces a portable Windows x64 distribution containing:
    - cel.exe, cel-noded.exe
    - lib/std/src/*.cer & lib/<feature>/cbin/*.ccm (two-tier official libraries)
    - examples/http-service/{main.cer,service.conf}
    - README.md, BUILD-INFO.json, THIRD-PARTY-NOTICES.txt, SHA256SUMS.txt

  Prerequisites (Windows build host):
    1. Rust toolchain (rustup) with target x86_64-pc-windows-msvc
    2. Visual Studio 2022 Build Tools ("Desktop development with C++" + Windows 10/11 SDK)
    3. PowerShell 5.1+

.EXAMPLE
  .\scripts\release-windows.ps1
  .\scripts\release-windows.ps1 -Clean -OutputDirectory dist
  .\scripts\release-windows.ps1 -Offline -SkipTests
#>
param(
    [string]$OutputDirectory = 'target/release-dist',
    [string]$TargetTriple = 'x86_64-pc-windows-msvc',
    [switch]$Clean,
    [switch]$Offline,
    [switch]$SkipTests,
    [switch]$SkipNotices
)

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'windows-candidate-notices.ps1')

function Require-Command([string]$Name, [string]$Hint) {
    if (-not (Get-Command $Name -ErrorAction SilentlyContinue)) {
        throw "Missing required tool '$Name'. $Hint"
    }
}

Require-Command 'rustc' 'Install Rust via https://rustup.rs/ (MSVC toolchain).'
Require-Command 'cargo' 'Install Rust via https://rustup.rs/ (MSVC toolchain).'

$installedTargets = & rustup target list --installed 2>$null
if ($LASTEXITCODE -eq 0 -and $installedTargets -notcontains $TargetTriple) {
    throw "Rust target '$TargetTriple' is not installed. Run: rustup target add $TargetTriple"
}

$root = Split-Path -Parent $PSScriptRoot
$output = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutputDirectory)
$packages = @('cel', 'cel-noded')
$packageArgs = @($packages | ForEach-Object { '-p'; $_ })

$workspaceManifest = Get-Content -LiteralPath (Join-Path $root 'Cargo.toml') -Raw
if ($workspaceManifest -notmatch '(?m)^version = "(?<version>\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?)"\s*$') {
    throw 'Could not determine workspace version from Cargo.toml'
}
$version = $Matches.version
$archLabel = if ($TargetTriple -like 'aarch64-*') { 'arm64' } else { 'x64' }
$packageName = "cel-$version-windows-$archLabel"
$staging = Join-Path $output $packageName
$archive = Join-Path $output "$packageName.zip"
$checksum = "$archive.sha256"
$buildDir = Join-Path $output 'build'

if ($Clean) {
    foreach ($p in @($staging, $archive, $checksum)) {
        if (Test-Path -LiteralPath $p) {
            Remove-Item -LiteralPath $p -Recurse -Force
        }
    }
} else {
    foreach ($p in @($staging, $archive, $checksum)) {
        if (Test-Path -LiteralPath $p) {
            throw "Release output already exists: $p (pass -Clean to overwrite)."
        }
    }
}

New-Item -ItemType Directory -Path $output -Force | Out-Null

Push-Location -LiteralPath $root
try {
    Write-Host "==> Building $packageName ($TargetTriple)..."
    $cargoArgs = @('build') + $packageArgs + @('--release', '--target', $TargetTriple, '--locked', '--target-dir', $buildDir)
    if ($Offline) { $cargoArgs += '--offline' }
    & cargo @cargoArgs
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build failed with exit code $LASTEXITCODE"
    }

    $release = Join-Path $buildDir "$TargetTriple/release"
    $serviceDir = Join-Path $staging 'examples/http-service'
    $stdSrcDir = Join-Path $staging 'lib/std/src'
    New-Item -ItemType Directory -Path $serviceDir, $stdSrcDir -Force | Out-Null

    foreach ($exe in @('cel.exe', 'cel-noded.exe')) {
        $binary = Join-Path $release $exe
        $reported = (& $binary --version).Trim()
        $expected = "$([IO.Path]::GetFileNameWithoutExtension($exe)) $version"
        if ($LASTEXITCODE -ne 0 -or $reported -ne $expected) {
            throw "Unexpected --version output from ${exe}: got '$reported', expected '$expected'"
        }
        Copy-Item -LiteralPath $binary -Destination $staging
    }

    Copy-Item -Path 'stdlib/std/*.cer' -Destination $stdSrcDir
    Copy-Item -LiteralPath 'stdlib/README.md' -Destination (Join-Path $staging 'lib/README.md')

    foreach ($feature in Get-ChildItem -LiteralPath 'stdlib' -Directory) {
        if ($feature.Name -eq 'std') { continue }
        $featStage = Join-Path $staging "lib/$($feature.Name)"
        $featSrc = Join-Path $featStage 'src'
        $featCbin = Join-Path $featStage 'cbin'
        New-Item -ItemType Directory -Path $featSrc, $featCbin -Force | Out-Null
        if (Test-Path -LiteralPath (Join-Path $feature.FullName 'src')) {
            Copy-Item -Path (Join-Path $feature.FullName 'src/*') -Destination $featSrc -Recurse -Force
        } else {
            Copy-Item -Path (Join-Path $feature.FullName '*.cer') -Destination $featSrc -Force
        }
        & (Join-Path $staging 'cel.exe') compile $featStage --deterministic -o $featCbin
        if ($LASTEXITCODE -ne 0) {
            throw "Failed to precompile official feature library '$($feature.Name)'"
        }
    }
    Copy-Item -LiteralPath 'examples/http-service/main.cer', 'examples/http-service/service.conf' -Destination $serviceDir
    Copy-Item -LiteralPath 'docs/deployment/发布打包指南.md' -Destination (Join-Path $staging 'README.md')

    if (-not $SkipTests) {
        Write-Host "==> Running stdlib smoke tests with packaged cel.exe..."
        & (Join-Path $staging 'cel.exe') test tests/stdlib
        if ($LASTEXITCODE -ne 0) {
            throw "Packaged cel.exe failed stdlib tests (exit code $LASTEXITCODE)"
        }
    }

    if (-not $SkipNotices) {
        Write-Host "==> Collecting third-party license notices..."
        Copy-CandidateNotices -Destination $staging -TargetTriple $TargetTriple -Packages $packages
    }

    $rustVersion = (& rustc -Vv)
    if ($LASTEXITCODE -ne 0) { throw 'Cannot record rustc -Vv' }
    $cargoVersion = (& cargo --version).Trim()
    if ($LASTEXITCODE -ne 0) { throw 'Cannot record cargo --version' }

    [ordered]@{
        version = $version
        target = $TargetTriple
        profile = 'release'
        cargo = $cargoVersion
        rustc = @($rustVersion)
        cargoLockSha256 = (Get-FileHash -LiteralPath 'Cargo.lock' -Algorithm SHA256).Hash.ToLowerInvariant()
    } | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $staging 'BUILD-INFO.json') -Encoding UTF8

    $hashes = Get-ChildItem -LiteralPath $staging -Recurse -File | Sort-Object FullName | ForEach-Object {
        $hash = (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
        $relative = $_.FullName.Substring($staging.Length + 1).Replace('\', '/')
        "$hash  $relative"
    }
    Set-Content -LiteralPath (Join-Path $staging 'SHA256SUMS.txt') -Value $hashes -Encoding ascii

    Write-Host "==> Compressing $archive..."
    # ZIP DOS timestamps require year >= 1980; clamp epoch-0 crate license files.
    $minZipTime = [DateTime]::SpecifyKind([DateTime]'1980-01-02T00:00:00', [DateTimeKind]::Utc)
    $nowUtc = [DateTime]::UtcNow
    Get-ChildItem -LiteralPath $staging -Recurse | ForEach-Object {
        if ($_.LastWriteTimeUtc -lt $minZipTime) { $_.LastWriteTimeUtc = $nowUtc }
    }
    Compress-Archive -LiteralPath $staging -DestinationPath $archive
    $zipHash = (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash.ToLowerInvariant()
    Set-Content -LiteralPath $checksum -Value "$zipHash  $packageName.zip" -Encoding ascii

    Write-Host "Done:"
    Write-Host "  Archive : $archive"
    Write-Host "  SHA-256 : $checksum ($zipHash)"
} finally {
    Pop-Location
}

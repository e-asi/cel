param(
    [string]$OutputDirectory = 'target/windows-candidate'
)

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'windows-candidate-notices.ps1')
$root = Split-Path -Parent $PSScriptRoot
$output = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutputDirectory)
$targetTriple = 'x86_64-pc-windows-msvc'
$packages = @('cel', 'cel-noded')
$packageArgs = @($packages | ForEach-Object { '-p'; $_ })
$workspaceManifest = Get-Content -LiteralPath (Join-Path $root 'Cargo.toml') -Raw
if ($workspaceManifest -notmatch '(?m)^version = "(?<version>\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?)"\s*$') {
    throw 'Could not determine the workspace distribution version'
}
$version = $Matches.version
$packageName = "cel-$version-windows-x64"
$staging = Join-Path $output $packageName
$archive = Join-Path $output "$packageName.zip"
$checksum = "$archive.sha256"
$build = Join-Path $output 'build'

foreach ($path in @($staging, $archive, $checksum)) {
    if (Test-Path -LiteralPath $path) {
        throw "Candidate output already exists: $path. Pick a fresh output directory."
    }
}

Push-Location -LiteralPath $root
try {
    cargo build @packageArgs --release --target $targetTriple --locked --offline --target-dir $build
    if ($LASTEXITCODE -ne 0) {
        throw "Candidate build exited with code $LASTEXITCODE"
    }

    $release = Join-Path $build "$targetTriple/release"
    $service = Join-Path $staging 'examples/http-service'
    $stdSrc = Join-Path $staging 'lib/std/src'
    New-Item -ItemType Directory -Path $service, $stdSrc -Force | Out-Null
    foreach ($exe in @('cel.exe', 'cel-noded.exe')) {
        $binary = Join-Path $release $exe
        $reported = & $binary --version
        if ($LASTEXITCODE -ne 0 -or $reported -ne "$([IO.Path]::GetFileNameWithoutExtension($exe)) $version") {
            throw "Candidate binary has an unexpected version: $exe ($reported)"
        }
        Copy-Item -LiteralPath $binary -Destination $staging
    }
    Copy-Item -Path 'stdlib/std/*.cer' -Destination $stdSrc
    Copy-Item -LiteralPath 'examples/http-service/main.cer', 'examples/http-service/service.conf' -Destination $service
    Copy-Item -LiteralPath 'docs/deployment/Windows候选包.md' -Destination (Join-Path $staging 'README.md')
    Copy-CandidateNotices -Destination $staging -TargetTriple $targetTriple -Packages $packages

    $rustVersion = rustc -Vv
    if ($LASTEXITCODE -ne 0) { throw 'Cannot record rustc version' }
    $cargoVersion = cargo --version
    if ($LASTEXITCODE -ne 0) { throw 'Cannot record Cargo version' }
    [ordered]@{
        version = $version
        target = $targetTriple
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
    Compress-Archive -LiteralPath $staging -DestinationPath $archive
    $zipHash = (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash.ToLowerInvariant()
    Set-Content -LiteralPath $checksum -Value "$zipHash  $packageName.zip" -Encoding ascii
    Write-Output $archive
} finally {
    Pop-Location
}

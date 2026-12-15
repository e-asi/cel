$ErrorActionPreference = 'Stop'
Push-Location (Split-Path -Parent (Split-Path -Parent $PSScriptRoot))
try {
    # Manual compiler gate. This checks Rust compiler crates and textual MIR emission;
    # it does not claim full VM execution acceptance.
    $packages = @(
        'celc', 'celc-lexer', 'celc-parser', 'celc-hir',
        'celc-effects', 'celc-ownership', 'celc-project',
        'celc-mir', 'celc-continuation',
        'celc-async-mir',
        'celc-actor', 'celc-compat', 'celc-packager'
    )
    $testArgs = @('test', '--locked', '--no-fail-fast')
    foreach ($package in $packages) { $testArgs += @('-p', $package) }
    & cargo @testArgs
    if ($LASTEXITCODE -ne 0) { throw 'Compiler regression tests failed' }

    & cargo build --locked -p celc
    if ($LASTEXITCODE -ne 0) { throw 'Compiler build failed' }

    # cargo locates the executable even when CARGO_TARGET_DIR is configured.
    $metadataJson = & cargo metadata --locked --no-deps --format-version 1
    if ($LASTEXITCODE -ne 0) { throw 'Cannot locate compiler artifacts' }
    $metadata = $metadataJson | ConvertFrom-Json
    $compiler = Join-Path $metadata.target_directory 'debug/celc.exe'
    $output = Join-Path $metadata.target_directory 'compiler-smoke'
    New-Item -ItemType Directory -Force -Path $output | Out-Null

    $sources = @(Get-ChildItem examples/tagged-native, examples/mixed-native,
        examples/hello, examples/generic-scalar -Filter '*.cer' -File |
        Sort-Object FullName)
    foreach ($source in $sources) {
        $name = $source.Directory.Name + '-' + $source.BaseName + '.mir'
        & $compiler emit-mir $source.FullName (Join-Path $output $name)
        if ($LASTEXITCODE -ne 0) { throw "MIR emission failed: $($source.FullName)" }
    }
    foreach ($project in @('module-project', 'tagged-project', 'mixed-project')) {
        & $compiler emit-project-mir (Join-Path examples $project) app.main (Join-Path $output "$project.mir")
        if ($LASTEXITCODE -ne 0) { throw "Project MIR emission failed: $project" }
    }
    Write-Output "Compiler smoke passed: $($sources.Count) sources and 3 module projects; MIR in $output"
}
finally {
    Pop-Location
}

#Requires -Version 5.1
param(
    [switch]$Full,
    [switch]$OrderedAndActorSet,
    [switch]$ActorSetOnly,
    [switch]$RequireFaster,
    [ValidateRange(1,[long]::MaxValue)][long[]]$Counts = $(if ($Full) { 100000,1000000,10000000 } else { 1024 }),
    [ValidateRange(1,64)][int[]]$Actors = @(1,8),
    [ValidateRange(1,[long]::MaxValue)][long]$ManagedCount = $(if ($Full) { 100000 } else { 1024 }),
    [ValidateRange(1,[int]::MaxValue)][int]$HotCount = $(if ($Full) { 20000 } else { 1024 }),
    [ValidateRange(1,20)][int]$Trials = $(if ($Full) { 3 } else { 1 }),
    [string]$ResultsRoot = 'artifacts/performance'
)
$ErrorActionPreference = 'Stop'
$isWin = $IsWindows -or $env:OS -eq 'Windows_NT'
$exe = if ($isWin) { '.exe' } else { '' }
if ($RequireFaster) { $ActorSetOnly = $true }

function Invoke-Ets($mode, $kind, $count, $workers) {
    $start = [Diagnostics.ProcessStartInfo]::new($erl)
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    $start.RedirectStandardOutput = $start.RedirectStandardInput = $start.RedirectStandardError = $true
    $argItems = @('+S',"${workers}:$workers",'-noshell','-pa',$beam,'-s','ets_compare','main','-extra',$mode,$kind,$count,$workers)
    if ($PSVersionTable.PSVersion.Major -ge 7) {
        foreach ($arg in $argItems) { $start.ArgumentList.Add([string]$arg) }
    } else {
        $start.Arguments = ($argItems | ForEach-Object {
            $s = [string]$_
            if ($s -match '[\s"]') { '"' + ($s -replace '"', '\"') + '"' } else { $s }
        }) -join ' '
    }
    $child = [Diagnostics.Process]::Start($start)
    try {
        $errors = $child.StandardError.ReadToEndAsync()
        $samples = [ordered]@{}
        $stages = @(while ($true) {
            $readTask = $child.StandardOutput.ReadLineAsync()
            if (-not $readTask.Wait([TimeSpan]::FromMinutes(20))) {
                throw "ETS $mode/$kind timed out"
            }
            $line = $readTask.Result
            if ($null -eq $line) { break }
            if ($line -match '^memory (base|full) (\d+) (\d+)$') {
                $stage, $beamPid, $tableBytes = $Matches[1], [int]$Matches[2], [long]$Matches[3]
                $process = [Diagnostics.Process]::GetProcessById($beamPid)
                try { $samples[$stage] = $process.WorkingSet64 } finally { $process.Dispose() }
                $samples["${stage}_ets_bytes"] = $tableBytes
                $child.StandardInput.WriteLine('ok')
                $child.StandardInput.Flush()
            } else {
                $line | ConvertFrom-Json
            }
        })
        $child.WaitForExit()
        if ($child.ExitCode) { throw "ETS $mode/$kind failed: $($errors.GetAwaiter().GetResult())" }
        return @{stages=$stages; memory=$samples}
    } finally {
        if (!$child.HasExited) {
            try {
                if ($PSVersionTable.PSVersion.Major -ge 7) { $child.Kill($true) } else { $child.Kill() }
            } catch {}
        }
        $child.Dispose()
    }
}

function Invoke-cel($mode, $kind, $count, $workers) {
    $memory = [ordered]@{}
    switch ($mode) {
        native {
            $lines = @(& "$examples/table_scale$exe" $kind --count $count --actors $workers | ConvertFrom-Json)
            if ($LASTEXITCODE -or $lines[-1].phase -ne 'Drop') { throw "cel native $kind failed" }
            $memory.base = $lines[0].baseline_rss
            $memory.full = $lines[1].rss
            $stages = $lines[1..5]
        }
        managed {
            if ($kind -eq 'cache-plain') { $kind = 'cache' }
            $stages = @(& "$examples/managed_table_crud$exe" $kind --count $count --actors $workers | ConvertFrom-Json)
            if ($LASTEXITCODE) { throw "cel managed $kind failed" }
            $memory.base = $stages[0].baseline_rss
            $memory.full = $stages[0].rss
        }
        batch {
            $line = & "$examples/managed_table_scale$exe" --count $count | ConvertFrom-Json
            if ($LASTEXITCODE -or $line.rows -ne $count) { throw 'cel batch failed' }
            $memory.base = $line.baseline_rss
            $memory.full = $line.full_rss
            $stages = @(@{phase='Insert'; mops=$count / $line.put_seconds / 1e6})
        }
        hot {
            $stages = @(& "$examples/ets_table_bench$exe" --hot-bag $count --json | ConvertFrom-Json)
            if ($LASTEXITCODE) { throw 'cel hot bag failed' }
        }
        ops {
            $stages = @(& "$examples/ets_table_bench$exe" --paired-ops $count | ConvertFrom-Json)
            if ($LASTEXITCODE) { throw 'cel ETS operation checks failed' }
        }
    }
    return @{stages=$stages; memory=$memory}
}

function Measure-Case($mode, $kind, $count, $workers, $trial, $order) {
    $paired = $withEts -and $kind -notin 'cache','zset'
    $runtimes = if (!$paired) { 'cel' } elseif ($order % 2) { 'erlang','cel' } else { 'cel','erlang' }
    foreach ($runtime in $runtimes) {
        $data = if ($runtime -eq 'cel') {
            Invoke-cel $mode $kind $count $workers
        } else {
            $etsKind = if ($kind -eq 'cache-plain') { 'set' } else { $kind }
            Invoke-Ets $mode $etsKind $count $workers
        }
        $expected = switch ($mode) {
            hot {'Delete'}
            batch {'Insert'}
            ops {'Counter,Scan,OrderedWalk,BagLookup,DuplicateInsert'}
            default {'Insert,Read,Update,Verify,Delete'}
        }
        if (($data.stages.phase -join ',') -ne $expected -or
            @($data.stages | Where-Object { [double]::IsNaN([double]$_.mops) -or [double]::IsInfinity([double]$_.mops) -or [double]$_.mops -le 0 }).Count) {
            throw "Invalid phases for $mode/$kind/$runtime"
        }
        if ($mode -notin 'hot','ops' -and ($data.memory.base -le 0 -or $data.memory.full -le 0)) {
            throw "Missing process working set for $mode/$kind/$runtime"
        }
        $label = if ($mode -eq 'ops') { 'mixed' } else { $kind }
        [ordered]@{trial=$trial; mode=$mode; table=$label; rows=$count; actors=$workers; runtime=$runtime; memory=$data.memory; stages=$data.stages} |
            ConvertTo-Json -Compress -Depth 5 | Add-Content -LiteralPath $raw
    }
}

function Median($values) {
    $sorted = @($values | Sort-Object)
    if (!$sorted.Count) { return $null }
    return ($sorted[[int][math]::Floor(($sorted.Count-1)/2)] + $sorted[[int][math]::Floor($sorted.Count/2)]) / 2
}

$oldTmp, $oldTemp, $oldDump = $env:TMP, $env:TEMP, $env:ERL_CRASH_DUMP
Push-Location (Join-Path $PSScriptRoot '../..')
try {
    $erl = (Get-Command erl -ErrorAction SilentlyContinue).Source
    $erlc = (Get-Command erlc -ErrorAction SilentlyContinue).Source
    $withEts = $false
    $version = $null
    $target = [IO.Path]::GetFullPath((Join-Path (Get-Location).Path 'target'))
    $env:TMP = $env:TEMP = (New-Item -ItemType Directory "$target/tmp" -Force).FullName
    $examples = Join-Path $target 'release/examples'
    $runId = [guid]::NewGuid().ToString('N')
    $run = (New-Item -ItemType Directory -Path "$ResultsRoot/ets-$runId" -Force).FullName
    $env:ERL_CRASH_DUMP = "$run/erl_crash.dump"
    if ($erl -and $erlc) {
        $version = & $erl +S 1 -noshell -eval 'io:put_chars(erlang:system_info(system_version)), halt().'
        if ($LASTEXITCODE) { throw 'Cannot identify Erlang runtime' }
        $withEts = $version -match 'OTP (\d+)' -and [int]$Matches[1] -ge 27
    }
    if ($withEts) {
        $beam = (New-Item -ItemType Directory "$target/ets-compare/$runId" -Force).FullName
        & $erlc -Werror -o $beam "$PSScriptRoot/erlang/ets_compare.erl"
        if ($LASTEXITCODE) { throw 'Erlang compiler failed' }
    } elseif ($ActorSetOnly) {
        throw '-ActorSetOnly requires Erlang/OTP 27+ with erl and erlc for the ETS comparison.'
    } else {
        Write-Host 'Erlang/OTP 27+ with erl and erlc is required for ETS samples. Running cel workloads only.'
    }
    $extraExamples = @(
        if (!$ActorSetOnly) { '--example','table_scale' }
        if (!$ActorSetOnly -and !$OrderedAndActorSet) {
            '-p','cel-table','--example','managed_table_scale','--example','ets_table_bench','--example','redis_table_bench'
        }
    )
    cargo build --locked --release --target-dir $target -p cel-eval --example managed_table_crud @extraExamples
    if ($LASTEXITCODE) { throw 'Cargo build failed' }
    $cpu = if ($isWin) { $env:PROCESSOR_IDENTIFIER } else { [Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString() }
    if ($isWin) {
        $processor = Get-CimInstance Win32_Processor -ErrorAction SilentlyContinue | Select-Object -First 1 -ExpandProperty Name
        if ($processor) { $cpu = $processor.Trim() }
        elseif ($env:PROCESSOR_IDENTIFIER) { $cpu = $env:PROCESSOR_IDENTIFIER }
    }
    [ordered]@{utc=[datetime]::UtcNow.ToString('o'); erlang=$version; rust=(rustc -V); os=[Environment]::OSVersion.VersionString;
        cpu=$cpu;
        managed_exe_sha256=(Get-FileHash -LiteralPath "$examples/managed_table_crud$exe" -Algorithm SHA256).Hash;
        ets_source_sha256=(Get-FileHash -LiteralPath "$PSScriptRoot/erlang/ets_compare.erl" -Algorithm SHA256).Hash;
        with_ets=$withEts; actor_set_only=[bool]$ActorSetOnly; ordered_and_actor_set=[bool]$OrderedAndActorSet; counts=$Counts; actors=$Actors; managed_count=$ManagedCount; hot_count=$HotCount; trials=$Trials} |
        ConvertTo-Json | Set-Content -LiteralPath "$run/environment.json"
    $raw = "$run/samples.jsonl"
    Write-Host "Results: $run"
    $nativeTables = if ($OrderedAndActorSet) { 'ordered' } else { 'set','ordered','bag','duplicate','typed','cache-plain','cache','zset' }
    $nativeCounts = if (!$ActorSetOnly) { @($Counts) } else { @() }
    $managedTables = if ($ActorSetOnly -or $OrderedAndActorSet) { 'set' } else { 'set','ordered','bag','duplicate','cache-plain','zset' }
    for ($trial = 1; $trial -le $Trials; $trial++) {
        $order = $trial
        foreach ($count in $nativeCounts) {
            Write-Host "Trial $trial/$Trials, native tables, $count rows"
            foreach ($kind in $nativeTables) {
                foreach ($workers in $Actors) {
                    Measure-Case native $kind $count $workers $trial ($order++)
                }
            }
        }
        foreach ($kind in $managedTables) {
            foreach ($workers in $Actors) {
                Measure-Case managed $kind $ManagedCount $workers $trial ($order++)
            }
        }
        if ($ActorSetOnly -or $OrderedAndActorSet) { continue }
        Measure-Case batch set ($Counts | Measure-Object -Maximum).Maximum 1 $trial ($order++)
        Measure-Case hot bag $HotCount 1 $trial ($order++)
        Measure-Case ops set $ManagedCount 1 $trial ($order++)
        & "$examples/redis_table_bench$exe" > "$run/redis-standalone-$trial.txt"
        if ($LASTEXITCODE) { throw 'cel Redis microbenchmark failed' }
    }
    $samples = @(Get-Content -LiteralPath $raw | ForEach-Object { $_ | ConvertFrom-Json })
    $summary = foreach ($group in ($samples | Group-Object mode,table,rows,actors)) {
        $first = $group.Group[0]
        foreach ($phase in $first.stages.phase) {
            $row = [ordered]@{mode=$first.mode;table=$first.table;rows=$first.rows;actors=$first.actors;phase=$phase;trials=$Trials}
            if ($first.mode -eq 'ops') {
                $row.table = switch ($phase) {
                    OrderedWalk {'ordered'}
                    BagLookup {'bag'}
                    DuplicateInsert {'duplicate'}
                    default {'set'}
                }
            }
            foreach ($runtime in 'cel','erlang') {
                $runs = @($group.Group | Where-Object runtime -eq $runtime)
                $row["${runtime}_mops"] = Median @($runs | ForEach-Object { ($_.stages | Where-Object phase -eq $phase).mops })
                $row["${runtime}_full_delta_mib"] = Median @($runs | Where-Object {$_.memory.full} | ForEach-Object { ($_.memory.full-$_.memory.base)/1MB })
            }
            $row.ratio_cel_to_ets = if ($row.erlang_mops) { $row.cel_mops / $row.erlang_mops }
            [pscustomobject]$row
        }
    }
    $summary | Export-Csv -NoTypeInformation -LiteralPath "$run/comparison.csv"
    Write-Output $run
    if ($RequireFaster) {
        $misses = @($summary | Where-Object {
            $_.phase -in 'Insert','Read','Update' -and $_.ratio_cel_to_ets -le 1
        })
        if ($misses.Count) {
            $details = ($misses | ForEach-Object {
                '{0} actor(s) {1} {2:P1} of ETS' -f $_.actors,$_.phase,$_.ratio_cel_to_ets
            }) -join ', '
            throw "Managed Set throughput target missed ($details). Results: $run/comparison.csv"
        }
    }
} finally {
    $env:TMP, $env:TEMP, $env:ERL_CRASH_DUMP = $oldTmp, $oldTemp, $oldDump
    Pop-Location
}

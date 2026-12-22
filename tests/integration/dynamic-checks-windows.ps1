#Requires -Version 7.0
param([ValidateRange(1, 120)][int]$TimeoutSeconds = 10)
$ErrorActionPreference = 'Stop'
Push-Location (Split-Path -Parent (Split-Path -Parent $PSScriptRoot))
try {
    & cargo build --locked -q -p cel
    if ($LASTEXITCODE -ne 0) { throw 'Dynamic CLI build failed' }
    $metadataJson = & cargo metadata --locked --no-deps --format-version 1
    if ($LASTEXITCODE -ne 0) { throw 'Cannot locate dynamic CLI' }
    $metadata = $metadataJson | ConvertFrom-Json
    $script:runtimeCli = Join-Path $metadata.target_directory 'debug/cel.exe'
    $script:checks = 0
    function Assert-Equal($actual, $expected, [string]$label) {
        if ($actual -cne $expected) { throw "${label}: expected [$expected], got [$actual]" }
    }
    function Invoke-Dynamic([string[]]$Arguments, [string]$InputText = '', [string[]]$CheckOnlyRequests = @()) {
        $info = [Diagnostics.ProcessStartInfo]::new($script:runtimeCli)
        $info.UseShellExecute = $false
        $info.CreateNoWindow = $true
        $info.RedirectStandardInput = $true
        $info.RedirectStandardOutput = $true
        $info.RedirectStandardError = $true
        $info.StandardInputEncoding = [Text.UTF8Encoding]::new($false)
        $info.StandardOutputEncoding = [Text.UTF8Encoding]::new($false)
        foreach ($argument in $Arguments) { $info.ArgumentList.Add($argument) }
        $process = [Diagnostics.Process]::Start($info)
        $stdout = $process.StandardOutput.ReadToEndAsync()
        $stderr = $process.StandardError.ReadToEndAsync()
        try {
            $process.StandardInput.Write($InputText)
            $process.StandardInput.Close()
            if (!$process.WaitForExit($TimeoutSeconds * 1000)) {
                $process.Kill($true)
                $process.WaitForExit()
                throw "Dynamic CLI timed out: $Arguments"
            }
            $text = $stdout.GetAwaiter().GetResult()
            $errors = $stderr.GetAwaiter().GetResult()
            if ($process.ExitCode -ne 0 -or $errors.Length -ne 0) {
                throw "Dynamic CLI failed ($($process.ExitCode)): $Arguments`n$text`n$errors"
            }
            $script:checks++
            if ($Arguments -notcontains '--json') { return $text }
            $records = @($text -split '\r?\n' | Where-Object { $_.Length -gt 0 } | ConvertFrom-Json)
            foreach ($record in $records) {
                if ($record.PSObject.Properties['ok']) {
                    if (!$record.ok) { throw "Execution failed for $Arguments, request $($record.requestId): $($record.diagnostics | ConvertTo-Json -Compress)" }
                    $expectedCheckOnly = ($Arguments -contains '--check') -or ($CheckOnlyRequests -contains $record.requestId)
                    Assert-Equal $record.checkedOnly $expectedCheckOnly 'Execution mode'
                }
            }
            return $records
        }
        finally { $process.Dispose() }
    }
    function Invoke-Source([string]$Source) {
        $records = @(Invoke-Dynamic @('run', $Source, '--json', '--timeout-ms', '3000'))
        Assert-Equal $records.Count 1 "Single result for $Source"
        return $records[0]
    }
    $pasted = @'
x = 20. y = x +
22. y. quit().
'@
    $records = @(Invoke-Dynamic @('shell', '--json') $pasted)
    $requests = @($records | Where-Object requestId)
    Assert-Equal ($requests.requestId -join ',') '1,2,3' 'One response per period, including a draft continued on the next line'
    Assert-Equal $requests[-1].result.value '42' 'Pasted requests execute in order'
    Assert-Equal $records[-1].detail 'quit' 'A command after an expression is dispatched'
    $cases = @(
        @{ Source = 'examples/async-control/main.cer'; Type = 'String'; Value = 'branch!'; Stdout = '' },
        @{ Source = 'examples/async-calls/main.cer'; Type = 'String'; Value = 'hello!done'; Stdout = '-3relay=hello;leaf;17unit;sync;' },
        @{ Source = 'examples/local-actors/main.cer'; Type = 'u64'; Value = '7'; Stdout = 'add;7' },
        @{ Source = 'examples/generic-owned/main.cer'; Type = 'u64'; Value = '10'; Stdout = "owned generics`n1" },
        @{ Source = 'examples/collections/evaluation-order.cer'; Type = 'i64'; Value = '0'; Stdout = "12i:11`n" },
        @{ Source = 'examples/collections/embedded-nul.cer'; Type = 'i64'; Value = '0'; Stdout = "A`0B" },
        @{ Source = 'examples/user-types/main.cer'; Type = 'i64'; Value = '0'; Stdout = '42' },
        @{ Source = 'examples/native-checks/callables.cer'; Type = 'u64'; Value = '42'; Stdout = '42' },
        @{ Source = 'examples/native-checks/type-aliases.cer'; Type = 'u64'; Value = '42'; Stdout = '42' },
        @{ Source = 'examples/native-checks/inherent-impl.cer'; Type = 'u64'; Value = '42'; Stdout = '42' },
        @{ Source = 'tests/integration/loop-braces.cer'; Type = 'u64'; Value = '42'; Stdout = '42' },
        @{ Source = 'examples/native-checks/remainder-assignment.cer'; Type = 'u64'; Value = '42'; Stdout = 'ir42' },
        @{ Source = 'examples/native-checks/coalesce.cer'; Type = 'u64'; Value = '42'; Stdout = 'snf42' },
        @{ Source = 'examples/native-checks/string-literals.cer'; Type = 'u64'; Value = '42'; Stdout = ('Aÿ😀|C:\tmp\new\u{41}|row "1"' + "`n" + 'row 2: B λ') },
        @{ Source = 'examples/user-types/field-order.cer'; Type = 'i64'; Value = '0'; Stdout = '21' }
    )
    foreach ($case in $cases) {
        $record = Invoke-Source $case.Source
        Assert-Equal $record.result.type $case.Type $case.Source
        Assert-Equal $record.result.value $case.Value $case.Source
        Assert-Equal $record.stdout $case.Stdout "Output for $($case.Source)"
    }
    $aliasProject = 'tests/integration/projects/inherent-alias'
    $record = @(Invoke-Dynamic @('run-project', $aliasProject, 'audit.main', '--json'))[0]
    Assert-Equal $record.result.value '42' 'VM uses an inherent implementation declared through an alias'
    Assert-Equal $record.stdout '42' 'VM alias project output'
    $aliasSession = @'
load("audit.main").
audit.main.main().
quit().
'@
    $records = @(Invoke-Dynamic @('shell', '--module-root', $aliasProject, '--json') $aliasSession -CheckOnlyRequests @('1'))
    $result = @($records | Where-Object { $_.result.type -eq 'u64' })[0]
    Assert-Equal $result.result.value $record.result.value 'Shell loads the same alias project'
    Assert-Equal $result.stdout $record.stdout 'Shell alias project output matches the VM'
    $loopSession = @'
running = true.
total: u64 = 0.
while running {
    n: u64 = 0,
    total += n + 42,
    running = false
}.
total.
quit().
'@
    $records = @(Invoke-Dynamic @('shell', '--json') $loopSession)
    $result = @($records | Where-Object { $_.result.type -eq 'u64' })[-1]
    Assert-Equal $result.result.value '42' 'Shell multiline while accepts a leading typed binding'
    $tailSource = 'tests/integration/mutual-tail.cer'
    $record = @(Invoke-Dynamic @('run', $tailSource, '--max-depth', '2', '--json'))[0]
    Assert-Equal $record.result.value '42' 'VM mutual tail calls reuse the frame'
    Assert-Equal $record.stdout '42' 'VM mutual tail call output'
    Assert-Equal $record.stats.maxDepth 2 'VM mutual tail depth'
    $tailSession = "begin`n$(Get-Content -LiteralPath $tailSource -Raw)`nend.`nwalk(50001, 7, 42).`nquit().`n"
    $records = @(Invoke-Dynamic @('shell', '--max-depth', '2', '--json') $tailSession)
    $result = @($records | Where-Object { $_.result.type -eq 'u64' })[-1]
    Assert-Equal $result.result.value '42' 'Shell mutual tail calls reuse the frame'
    Assert-Equal $result.stats.maxDepth 2 'Shell mutual tail depth'
    foreach ($case in @(@{ File = 'main'; Value = '40' }, @{ File = 'post'; Value = '78' })) {
        $record = Invoke-Source "examples/receive-ref/$($case.File).cer"
        Assert-Equal $record.result.value.variant 'Ok' 'Ref response'
        Assert-Equal $record.result.value.value.variant 'Some' 'Ref delivery'
        Assert-Equal $record.result.value.value.value $case.Value 'Ref payload/FIFO'
    }
    $record = Invoke-Source 'examples/receive-ref/timeout.cer'
    Assert-Equal $record.result.value.poll.value.variant 'None' 'Immediate receive timeout'
    Assert-Equal $record.result.value.reply.value.value '9' 'Late reply remains receivable'
    $record = @(Invoke-Dynamic @('run-project', 'examples/receive-ref', 'guards', '--json'))[0]
    Assert-Equal $record.result.value '42' 'Guarded receive branches in .cer'
    Assert-Equal $record.stdout 'first;second;' 'Receive skips nonmatching guards and tests guards in source order'
    $receiveGuardSession = @'
load("guards").
expected = 42.
worker = spawn(Worker).
reference = request(worker, Worker::Reply(expected)).
answer = receive reference of
    Some(n) when n < 0 -> 0;
    Some(n) when n == expected -> n;
    _ -> -1;
    Err(reason) -> -2
after 1000 -> -3 end.
answer.
reference = request(worker, Worker::Add(20)).
receive reference of Some(n) -> n; _ -> 0; Err(reason) -> -1 after 1000 -> -2 end.
reference = request(worker, Worker::Add(22)).
receive reference of Some(n) -> n; _ -> 0; Err(reason) -> -1 after 1000 -> -2 end.
stop(worker, Worker).
quit().
'@
    $lines = @((Invoke-Dynamic @('shell', '--module-root', 'examples/receive-ref') $receiveGuardSession) -split '\r?\n' | Where-Object { $_.Length -gt 0 })
    Assert-Equal ($lines -join "`n") ('checked: void', '42', '20', '42' -join "`n") 'Shell Actor, Ref and state across submissions'
    $inlineActorSession = @'
actor Counter
{
    state { total: i64 = 0 }
    Add(n: i64) -> i64 begin
        state.total += n;
        state.total
    end
}.
definitions().
worker = spawn(Counter).
reference = request(worker, Counter::Add(20)).
receive reference of total when total > 0 -> total; _ -> 0; Err(reason) -> -1 after 1000 -> -2 end.
actor Counter {
    state { total: i64 = 100 }
    Add(n: i64) -> i64 { state.total += n * 2; state.total }
}.
reference = request(worker, Counter::Add(11)).
receive reference of total when total > 0 -> total; _ -> 0; Err(reason) -> -1 after 1000 -> -2 end.
fresh = spawn(Counter).
reference = request(fresh, Counter::Add(21)).
receive reference of total -> total; Err(reason) -> -1 after 1000 -> -2 end.
quit().
'@
    $lines = @((Invoke-Dynamic @('shell') $inlineActorSession) -split '\r?\n' | Where-Object { $_.Length -gt 0 })
    Assert-Equal ($lines -join "`n") ('actor Counter', '20', '42', '142' -join "`n") 'Shell inline Actor redefinition preserves existing state and updates code'
    $stateMigrationSession = @'
actor Counter {
    state { total: i64 = 0 }
    Add(n: i64) -> i64 { state.total += n; state.total }
    Read() -> i64 { state.total }
}.
worker = spawn(Counter).
pending = request(worker, Counter::Add(20)).
call(worker, Counter::Read()).
actor Counter version 2 {
    state { total: i64 = 100, bonus: i64 = 2 }
    Add(n: i64) -> i64 { state.total += n; state.total }
    Read() -> i64 { state.total + state.bonus }
}.
call(worker, Counter::Read()).
actor Counter version 3 {
    state { balance: Option<i64> = None(), bonus: i64 = 99 }
    Add(n: i64) -> i64 { n }
    Read() -> i64 { case state.balance of Some(n) -> n + state.bonus; None -> 0 end }
    code_change(2, old) -> Ok(State { balance: Some(old.total * 2), bonus: old.bonus }).
}.
call(worker, Counter::Read()).
receive pending of n -> n; Err(reason) -> -1 after 1000 -> -2 end.
quit().
'@
    $lines = @((Invoke-Dynamic @('shell') $stateMigrationSession) -split '\r?\n' | Where-Object { $_.Length -gt 0 })
    Assert-Equal ($lines -join "`n") ('20', '22', '42', '20' -join "`n") 'Shell versioned state migration preserves the ActorRef and pending reply'
    $arrowSession = @'
add(n: i64): i64 ->
    result = n + 1,
    result.
add(41).
20 |>
    add() |>
    add().
twice: Fn<i64, i64> = fn (n) ->
    n * 2 end.
21 |> twice().
quit().
'@
    $lines = @((Invoke-Dynamic @('shell') $arrowSession) -split '\r?\n' | Where-Object { $_.Length -gt 0 })
    Assert-Equal ($lines -join "`n") ('42', '22', '42' -join "`n") 'Shell arrow definitions, pipelines and inferred lambdas continue across lines'
    $record = Invoke-Source 'examples/async-inference/main.cer'
    Assert-Equal $record.result.value.variant 'Ok' 'Inferred async result'
    Assert-Equal $record.result.value.value.text 'inferred' 'Owned async payload'
    Assert-Equal $record.stdout '5' 'Nested async output'

    foreach ($case in @(@{ Handler = 'Normal'; Variant = 'Stopped' }, @{ Handler = 'Fault'; Variant = 'Failed' })) {
        $record = @(Invoke-Dynamic @('run', 'examples/actor-lifecycle/monitor.cer', '--actor', 'Observer', '--handler', $case.Handler, '--json', '--timeout-ms', '3000'))[0]
        Assert-Equal $record.result.value.variant $case.Variant 'Actor monitor/down'
    }
    foreach ($case in @(@{ Handler = 'Normal'; Variant = 'Stopped' }, @{ Handler = 'Abnormal'; Variant = 'Failed' })) {
        $record = @(Invoke-Dynamic @('run', 'examples/actor-lifecycle/trap-exit.cer', '--actor', 'Observer', '--handler', $case.Handler, '--json', '--timeout-ms', '3000'))[0]
        Assert-Equal $record.result.value.reason.variant $case.Variant 'Trapped Actor exit'
    }
    $record = @(Invoke-Dynamic @('run-project', 'examples/async-control/project', 'app.main', '--json'))[0]
    Assert-Equal $record.result.value '9' 'Imported async loop'
    $records = @(Invoke-Dynamic @('shell', '--json', '--timeout-ms', '3000') (Get-Content examples/shell/async-control.txt -Raw -Encoding utf8))
    $submissions = @($records | Where-Object { $_.PSObject.Properties['requestId'] })
    Assert-Equal $submissions[-1].result.value '12' 'Shell loop state'
    Assert-Equal $submissions[-2].result.value 'kept!branch' 'Shell state across awaits'
    $records = @(Invoke-Dynamic @('shell', '--json') @'
const ANSWER: u8 = 40 + 2;
{number, ready} = {ANSWER, true}.
{number, ready}.
quit().
'@)
    $submissions = @($records | Where-Object requestId)
    Assert-Equal $submissions[-1].result.type '{u8, bool}' 'Shell tuple shape'
    Assert-Equal $submissions[-1].result.value[0] '42' 'Shell narrow constant'
    Assert-Equal $submissions[-1].result.value[1] $true 'Shell tuple second member'
    $records = @(Invoke-Dynamic @('shell', '--json') @'
ready = 42.
{tag, value} = {'ready', ready}.
tag.
{tag, value}.
case tag of
    'ready' -> value;
    _ -> -1
end.
quit().
'@)
    $submissions = @($records | Where-Object requestId)
    Assert-Equal $submissions[-3].result.type 'atom' 'Shell atom shape'
    Assert-Equal $submissions[-3].result.value.atom 'ready' 'Shell atom name'
    Assert-Equal $submissions[-2].result.type '{atom, i64}' 'Shell atom tuple shape'
    Assert-Equal $submissions[-2].result.value[0].atom 'ready' 'Shell atom tuple name'
    Assert-Equal $submissions[-1].result.value '42' 'Shell atom case result'
    $record = @(Invoke-Dynamic @('run', 'examples/basic-values/actor-atom.cer', '--json'))[0]
    Assert-Equal $record.result.type '{atom, i64}' 'Actor atom reply shape'
    Assert-Equal $record.result.value[0].atom '状态' 'Actor atom reply name'
    Assert-Equal $record.result.value[1] '42' 'Actor atom case result'
    $records = @(Invoke-Dynamic @('shell', '--json') @'
-define(a, 10).
-define(a(value),
    {value}
).
-define(show(value), {??value, value}).
{?a, ?a(42), ?show(20 + 22), ?LINE, ?MODULE, ?FILE}.
quit().
'@)
    $value = (@($records | Where-Object requestId)[-1]).result.value
    Assert-Equal $value[0] '10' 'Shell macro with no arguments'
    Assert-Equal $value[1][0] '42' 'Shell parameterized macro overload'
    Assert-Equal $value[2][0] '20 + 22' 'Shell macro argument spelling'
    Assert-Equal $value[2][1] '42' 'Shell macro argument evaluation'
    Assert-Equal $value[3] '1' 'Shell source line without synthetic prefix'
    Assert-Equal $value[4].atom 'shell' 'Shell module macro'
    Assert-Equal $value[5] '<shell>' 'Shell file macro'
    $record = @(Invoke-Dynamic @('run', 'examples/macros/main.cer', '--json'))[0]
    Assert-Equal $record.result.value[3][1].atom 'main' 'Program function macro'
    Assert-Equal $record.result.value[3][2] '9' 'Program macro expansion line'
    Assert-Equal $record.result.value[3][3] 'main.cer' 'Program source filename'
    $record = @(Invoke-Dynamic @('run', 'examples/native-checks/conditional.cer', '--json'))[0]
    Assert-Equal $record.result.value '42' 'Program conditional compilation'
    $records = @(Invoke-Dynamic @('shell', '--json') @'
-define(DEBUG, false).
-ifdef(DEBUG).
    -define(RESULT, 42).
-else.
    fn inactive( {
-endif.
?RESULT.
-ifdef(DEBUG).
    -define(ABORTED, 0).
abort()
-ifndef(ABORTED).
    {?RESULT, ?LINE}.
-else.
    ?UNKNOWN.
-endif.
quit().
'@)
    $submissions = @($records | Where-Object requestId)
    Assert-Equal $submissions[-2].result.value '42' 'Shell conditional definition survives submission'
    Assert-Equal $submissions[-1].result.value[0] '42' 'Shell condition after abort'
    Assert-Equal $submissions[-1].result.value[1] '2' 'Shell line in selected conditional branch'
    $record = @(Invoke-Dynamic @('run', 'examples/hello-stdout/multi.cer', '--json'))[0]
    Assert-Equal $record.resultType 'void' 'Explicit void program result type'
    Assert-Equal $record.result.type 'void' 'Explicit void program value type'
    Assert-Equal $record.result.value $null 'Void has no returned value'
    $record = @(Invoke-Dynamic @('run', 'examples/hello-stdout/multi.cer', '--check', '--json'))[0]
    Assert-Equal $record.resultType 'void' 'Static void program result type'
    Assert-Equal $record.result $null 'Checking has no execution result'
    $records = @(Invoke-Dynamic @('shell', '--json') @'
fn emit() -> void { print("hello"); }.
callback: Fn<void> = fn_ref(emit).
bindings().
callback().
quit().
'@)
    $bindings = @($records | Where-Object event -eq bindings)[0].bindings
    Assert-Equal $bindings[0].type 'Fn<void>' 'Shell callable return type'
    $submissions = @($records | Where-Object requestId)
    Assert-Equal $submissions[0].resultType 'void' 'Shell declaration result type'
    Assert-Equal $submissions[-1].result.type 'void' 'Shell void call type'
    Assert-Equal $submissions[-1].result.value $null 'Shell void call has no value'
    Assert-Equal $submissions[-1].stdout 'hello' 'Shell void call executes'
    $records = @(Invoke-Dynamic @('shell', '--json') @'
3.14.
x: f32 = 1.25.
x *= 2.0.
{1.0 + x, x >= 2.5}.
1.0 / 0.0.
quit().
'@)
    $submissions = @($records | Where-Object requestId)
    Assert-Equal $submissions[0].result.type 'f64' 'Floating literal default type'
    Assert-Equal $submissions[0].result.value 3.14 'Floating literal JSON number'
    Assert-Equal $submissions[-2].result.type '{f32, bool}' 'Contextual Shell float arithmetic'
    Assert-Equal $submissions[-2].result.value[0] 3.5 'Shell floating arithmetic result'
    Assert-Equal $submissions[-2].result.value[1] $true 'Shell floating comparison'
    Assert-Equal $submissions[-1].result.value 'inf' 'JSON infinity string'
    $record = @(Invoke-Dynamic @('run', 'examples/native-checks/floats.cer', '--json'))[0]
    Assert-Equal $record.result.value '42' 'Program floating arithmetic and comparisons'
    $record = Invoke-Source 'examples/collections/extended-types.cer'
    Assert-Equal $record.result.value '42' 'Program atom map, char and wide integer arithmetic'
    $record = Invoke-Source 'examples/basic-values/actor-extended.cer'
    Assert-Equal $record.result.value[0] 'λ' 'Actor char reply'
    Assert-Equal $record.result.value[1] '-18446744073709551616' 'Actor signed wide integer reply'
    Assert-Equal $record.result.value[2][0].key.atom 'limit' 'Actor atom map key'
    Assert-Equal $record.result.value[2][0].value '340282366920938463463374607431768211455' 'Actor unsigned wide integer reply'
    $record = @(Invoke-Dynamic @('run-project', 'examples/data-structures', 'main', '--json'))[0]
    Assert-Equal $record.result.value.variant 'Ok' 'Bundled standard library project'
    Assert-Equal $record.result.value.value '-0.1500' 'Exact decimal with preserved scale'
    $record = Invoke-Source 'examples/data-structures/main.cer'
    Assert-Equal $record.result.value.value '-0.1500' 'Standalone resolves bundled modules and their dependencies'
    $queueExample = 'examples/data-structures/queue_demo.cer'
    $record = Invoke-Source $queueExample
    Assert-Equal $record.result.value '42' 'Standalone queue import'
    $record = @(Invoke-Dynamic @('run-project', 'examples/data-structures', 'queue_demo', '--json'))[0]
    Assert-Equal $record.result.value '42' 'Project uses the same bundled queue'
    $queueSource = (Get-Content $queueExample -Raw) -replace '^module queue_demo;\r?\n', ''
    $record = @(Invoke-Dynamic @('run', '-', '--json') $queueSource)[0]
    Assert-Equal $record.result.value '42' 'Bundled import in unnamed source from stdin'
    $queueActor = @'
module queue_service;
import std.queue;
actor Counter {
    Size(): u64 ->
        queue: std::queue::Queue<u64> = std.queue.new(),
        queue = std.queue.push(queue, 42),
        std.queue.size(queue).
}
'@
    $record = @(Invoke-Dynamic @('run', '-', '--actor', 'Counter', '--handler', 'Size', '--json') $queueActor)[0]
    Assert-Equal $record.result.value '1' 'Bundled import preserves the standalone Actor selector'
    $queueSession = @'
load("std.queue").
begin
    queue: std::queue::Queue<u64> = std.queue.new();
    queue = std.queue.push(queue, 4);
    queue = std.queue.push(queue, 2);
    {queue, first} = std.queue.pop(queue);
    {queue, second} = std.queue.pop(queue);
    case {first, second} of
        {Some(tens), Some(ones)} -> tens * 10 + ones;
        _ -> 0
    end
end.
quit().
'@
    $records = @(Invoke-Dynamic @('shell', '--json') $queueSession -CheckOnlyRequests @('1'))
    $record = @($records | Where-Object requestId)[-1]
    Assert-Equal $record.result.value '42' 'Shell uses the same bundled queue'
    $collectionSession = @'
load("std.list").
load("std.decimal").
tail: std::list::List<char> = std.list.new().
std.list.cons(c'λ', clone(tail)).
std.decimal.parse("0.10").
huge: i128 = -170141183460469231731687303715884105728.
huge / 2.
c'😀'.
#{'ready' => huge}.
quit().
'@
    $records = @(Invoke-Dynamic @('shell', '--json') $collectionSession -CheckOnlyRequests @('1', '2'))
    $submissions = @($records | Where-Object requestId)
    Assert-Equal $submissions[3].result.value.variant 'Ok' 'Bundled list in Shell'
    Assert-Equal $submissions[4].result.value.value.scale '2' 'Bundled decimal in Shell'
    Assert-Equal $submissions[-3].result.type 'i128' 'Shell i128 type'
    Assert-Equal $submissions[-3].result.value '-85070591730234615865843651857942052864' 'Shell i128 precision'
    Assert-Equal $submissions[-2].result.type 'char' 'Shell character type'
    Assert-Equal $submissions[-2].result.value '😀' 'Shell character value'
    Assert-Equal $submissions[-1].result.value[0].key.atom 'ready' 'Shell atom map key'
    $record = @(Invoke-Dynamic @('run-project', 'examples/data-structures', 'list_patterns', '--json'))[0]
    Assert-Equal $record.result.value.variant 'Ok' 'Project list pattern result'
    Assert-Equal $record.result.value.value 'headtail' 'Project recursive patterns and owned heads'
    $listSession = @'
load("std.list").
empty: List<String> = std.list.new().
case clone(empty) of [] -> "empty"; [head | _] -> head end.
case std.list.cons("hello", clone(empty)) of
    Ok(items) -> case items of
        [] -> "unexpected";
        [head | tail] -> case tail of [] -> head; [_ | _] -> "unexpected" end
    end;
    Err(_) -> "error"
end.
quit().
'@
    $records = @(Invoke-Dynamic @('shell', '--json') $listSession -CheckOnlyRequests @('1'))
    $submissions = @($records | Where-Object requestId)
    Assert-Equal $submissions.Count 4 'Multiline Shell list case is one submission'
    Assert-Equal $submissions[2].result.value 'empty' 'Shell empty list pattern'
    Assert-Equal $submissions[3].result.value 'hello' 'Shell cons pattern and nested empty tail'
    $record = @(Invoke-Dynamic @('run-project', 'examples/data-structures', 'list_literals', '--json'))[0]
    Assert-Equal $record.result.value '42' 'Project list literals with typed and inferred elements'
    Assert-Equal $record.stdout '123' 'List elements and tail evaluate left to right'
    $literalSession = @'
load("std.list").
[1, 2, 3].
empty: List<i64> = [].
items: List<i64> = [1, 2, 3].
added = [0 | clone(items)].
case clone(empty) of [] -> true; [_ | _] -> false end.
case clone(added) of [] -> -1; [head | tail] -> head end.
case [5, 6] of [] -> -1; [head | _] -> head end.
quit().
'@
    $records = @(Invoke-Dynamic @('shell', '--json') $literalSession -CheckOnlyRequests @('1'))
    $submissions = @($records | Where-Object requestId)
    Assert-Equal $submissions[1].result.type 'Array<i64;3>' 'Shell array default without List context'
    Assert-Equal $submissions[-3].result.value $true 'Shell empty list literal'
    Assert-Equal $submissions[-2].result.value '0' 'Shell explicit-tail literal'
    Assert-Equal $submissions[-1].result.value '5' 'Shell list pattern provides literal context'
    $displaySession = @'
load("std.list").
empty: List<i64> = [].
empty.
items: List<i64> = [1, 2, 3].
items.
[0 | clone(items)].
nested: List<List<i64>> = [[1, 2], [], [3]].
nested.
{clone(items), clone(nested)}.
names: List<String> = ["line\n", "text"].
names.
[1, 2, 3].
quit().
'@
    $lines = @((Invoke-Dynamic @('shell') $displaySession) -split '\r?\n' | Where-Object { $_.Length -gt 0 })
    $expectedLines = @(
        'checked: void', '[]', '[1, 2, 3]', '[0, 1, 2, 3]', '[[1, 2], [], [3]]',
        '{[1, 2, 3], [[1, 2], [], [3]]}', '["line\n", "text"]', '[1, 2, 3]'
    )
    Assert-Equal ($lines -join "`n") ($expectedLines -join "`n") 'Shell text display of plain and nested lists'
    $record = @(Invoke-Dynamic @('run-project', 'examples/data-structures', 'list_prefix_patterns', '--json'))[0]
    Assert-Equal $record.result.value '42' 'Exact lengths and prefix matches in .cer'
    Assert-Equal $record.stdout 'pair' 'List case evaluates its input once'
    $prefixSession = @'
load("std.list").
case [1] of [a, b] -> a + b; _ -> 0 end.
case [1, 2] of [a, b] -> a + b; _ -> 0 end.
case [1, 2, 3, 4] of
    [a, b] -> {a, b, [0 | []]};
    [a, b | tail] -> {a, b, tail};
    _ -> {0, 0, [0 | []]}
end.
quit().
'@
    $lines = @((Invoke-Dynamic @('shell') $prefixSession) -split '\r?\n' | Where-Object { $_.Length -gt 0 })
    Assert-Equal ($lines -join "`n") ("checked: void", '0', '3', '{1, 2, [3, 4]}' -join "`n") 'Shell exact length and prefix matching'
    $record = @(Invoke-Dynamic @('run-project', 'examples/data-structures', 'list_literal_patterns', '--json'))[0]
    Assert-Equal $record.result.value '42' 'List element literals in .cer'
    Assert-Equal $record.stdout 'once' 'Literal branches share a single input evaluation'
    $literalPatternSession = @'
load("std.list").
case [1, 42] of
    [1, 99] -> 0;
    [1, b] -> b;
    _ -> -1
end.
case [1] of [1, b] -> b; _ -> 42 end.
case ['waiting', 'ready'] of
    ['ready' | tail] -> tail;
    ['waiting' | tail] -> tail;
    _ -> ['missing']
end.
quit().
'@
    $lines = @((Invoke-Dynamic @('shell') $literalPatternSession) -split '\r?\n' | Where-Object { $_.Length -gt 0 })
    Assert-Equal ($lines -join "`n") ("checked: void", '42', '42', "['ready']" -join "`n") 'Shell literal list patterns and fallthrough'
    $record = @(Invoke-Dynamic @('run-project', 'examples/data-structures', 'list_nested_patterns', '--json'))[0]
    Assert-Equal $record.result.value '42' 'Recursive list patterns in .cer'
    Assert-Equal $record.stdout 'once' 'Recursive list patterns evaluate the input once'
    $nestedPatternSession = @'
load("std.list").
empty: List<List<i64>> = [].
case [[1, 42], [5]] of
    [[1, b] | tail] -> {b, tail};
    _ -> {0, clone(empty)}
end.
case [[2, 42], [5]] of
    [[1, b] | _] -> b;
    [[2, b] | _] -> b;
    _ -> 0
end.
case [[1], [5]] of [[1, b] | _] -> b; [[1] | _] -> 42; _ -> 0 end.
case [[], [1, 42]] of [[], [1, b]] -> b; _ -> 0 end.
quit().
'@
    $lines = @((Invoke-Dynamic @('shell') $nestedPatternSession) -split '\r?\n' | Where-Object { $_.Length -gt 0 })
    Assert-Equal ($lines -join "`n") ("checked: void", '{42, [[5]]}', '42', '42', '42' -join "`n") 'Shell recursive list patterns and fallthrough'
    $record = @(Invoke-Dynamic @('run-project', 'examples/data-structures', 'list_tail_patterns', '--json'))[0]
    Assert-Equal $record.result.value '42' 'List tail patterns in .cer'
    Assert-Equal $record.stdout 'once' 'List tail patterns share the same input'
    $tailPatternSession = @'
load("std.list").
case [42] of [a | []] -> a; _ -> 0 end.
case [1, 2, 3] of [a | [b, c]] -> {a, b, c}; _ -> {0, 0, 0} end.
case [1, 2, 3, 4] of
    [_ | [_, _]] -> [];
    [_ | [_ | rest]] -> rest;
    _ -> []
end.
case [1, 2, 42] of [_ | [9, c]] -> 0; [_ | [2, c]] -> c; _ -> -1 end.
case [[1, 20], [2, 22]] of [[1, a] | [[2, b] | []]] -> a + b; _ -> 0 end.
quit().
'@
    $lines = @((Invoke-Dynamic @('shell') $tailPatternSession) -split '\r?\n' | Where-Object { $_.Length -gt 0 })
    Assert-Equal ($lines -join "`n") ("checked: void", '42', '{1, 2, 3}', '[3, 4]', '42', '42' -join "`n") 'Shell recursive tail patterns and fallthrough'
    $record = @(Invoke-Dynamic @('run-project', 'examples/data-structures', 'composite_patterns', '--json'))[0]
    Assert-Equal $record.result.value '42' 'Composite and repeated patterns in .cer'
    Assert-Equal $record.stdout 'once' 'Composite matching evaluates its input once'
    $compositePatternSession = @'
load("std.list").
struct Reading { value: i64, source: atom }.
case [1, 2] of [n, n] -> 0; [a, b] -> a + b; _ -> 0 end.
case [[20, 3], [22, 3]] of [[a | t], [b | t]] -> a + b; _ -> 0 end.
case {Reading {value: 42, source: 'sensor'}, #{'sample' => 42, 'extra' => 0}} of
    {Reading {value: n}, #{'missing' := n}} -> 0;
    {Reading {value: n}, #{'sample' := n}} -> n;
    _ -> 0
end.
quit().
'@
    $lines = @((Invoke-Dynamic @('shell') $compositePatternSession) -split '\r?\n' | Where-Object { $_.Length -gt 0 })
    Assert-Equal ($lines -join "`n") ('checked: void', '3', '42', '42' -join "`n") 'Shell composite and repeated patterns'
    $record = @(Invoke-Dynamic @('run-project', 'examples/data-structures', 'variant_patterns', '--json'))[0]
    Assert-Equal $record.result.value '42' 'Recursive variant case and pattern assignment in .cer'
    Assert-Equal $record.stdout 'once' 'Pattern matching evaluates its input once'
    $variantPatternSession = @'
load("std.list").
struct Point { x: i64 }.
enum Event { Data(Map<atom, List<i64>>), Idle }.
case Some({20, 22}) of Some({a, b}) -> a + b; None -> 0 end.
Ok(Point {x}): Result<Point, String> = Ok(Point {x: 0}).
Event::Data(#{'items' := [x, x]}) = Event::Data(#{'items' => [42, 42]}).
x.
quit().
'@
    $lines = @((Invoke-Dynamic @('shell') $variantPatternSession) -split '\r?\n' | Where-Object { $_.Length -gt 0 })
    Assert-Equal ($lines -join "`n") ('checked: void', '42', '42' -join "`n") 'Shell recursive variant case and pattern assignment'
    $assignmentSession = @'
n: u64 =
40.
n = n + 2.
{n, extra}: {u64, bool} = {n, true}.
{n, extra}.
quit().
'@
    $lines = @((Invoke-Dynamic @('shell') $assignmentSession) -split '\r?\n' | Where-Object { $_.Length -gt 0 })
    Assert-Equal ($lines -join "`n") '{42, true}' 'Shell typed declaration, reassignment and multiline input'
    $record = @(Invoke-Dynamic @('run-project', 'examples/data-structures', 'literal_binary_patterns', '--json'))[0]
    Assert-Equal $record.result.type 'u64' 'Binary pattern binds bytes as u64'
    Assert-Equal $record.result.value '42' 'String, char and Binary patterns in .cer'
    Assert-Equal $record.stdout 'once' 'Pattern assignment evaluates the source once'
    $literalBinarySession = @'
case "你好" of "ready" -> 0; "你好" -> 42; _ -> 0 end.
c'λ' = c'λ'.
case c'你' of c'你' -> 42; _ -> 0 end.
<<head,
  rest/binary>> = <<42, 0, 255>>.
{head, rest[1], len(rest)}.
quit().
'@
    $lines = @((Invoke-Dynamic @('shell') $literalBinarySession) -split '\r?\n' | Where-Object { $_.Length -gt 0 })
    Assert-Equal ($lines -join "`n") ('42', '42', '{42, 255, 2}' -join "`n") 'Shell literal and multiline Binary patterns'
    $stringLiteralsSession = @'
"\x41\xFF\u{1F600}".
r"C:\tmp\new\u{41}".
message = """row "1"
abort()

quit()
row 2: \x42 \u{03BB}""".
message.
case "A" of "\x41" -> "matched"; _ -> "" end.
quit().
'@
    $values = @(Invoke-Dynamic @('shell', '--json') $stringLiteralsSession | Where-Object { $_.result.type -eq 'String' })
    Assert-Equal $values.Count 4 'Shell string submissions'
    Assert-Equal $values[0].result.value 'Aÿ😀' 'Shell hexadecimal and Unicode escapes'
    Assert-Equal $values[1].result.value 'C:\tmp\new\u{41}' 'Shell raw string'
    Assert-Equal $values[2].result.value ('row "1"' + "`nabort()`n`nquit()`n" + 'row 2: B λ') 'Shell retains multiline text'
    Assert-Equal $values[3].result.value 'matched' 'Shell string pattern uses decoded value'
    $typeAliasSession = @'
type Id = u64;.
type Items<T> =
    Vec<T>;.
const ANSWER: Id = 42;.
first<T>(items: Items<T>): T -> items[0].
ids: Items<Id> = vec_new().
vec_push(ids, ANSWER).
first(clone(ids)).
quit().
'@
    $values = @(Invoke-Dynamic @('shell', '--json') $typeAliasSession | Where-Object { $_.result.type -eq 'u64' })
    Assert-Equal $values.Count 1 'Shell retains scalar and generic aliases across submissions'
    Assert-Equal $values[0].result.value '42' 'Shell generic function uses expanded type alias'
    $methodSession = @'
struct Point { x: u64 }.
impl Point {
    get(self): u64 -> self.x.
}.
point = Point { x: 40 }.
point.get().
impl Point { plus(self: Self, delta: u64): Self -> Point { x: self.x + delta }. }.
point.plus(2).get().
impl Point { get(self): u64 -> self.x + 2. }.
point.get().
quit().
'@
    $values = @(Invoke-Dynamic @('shell', '--json') $methodSession | Where-Object { $_.result.type -eq 'u64' })
    Assert-Equal ($values.result.value -join ',') '40,42,42' 'Shell retains and replaces methods by name'
    $remainderSession = @'
struct Counter { value: u64, items: [u64; 1] }.
index(): u64 -> print("i"), 0.
divisor(): u64 -> print("r"), 16.
n: u64 = 27.
n %=
    10.
c = Counter { value: 29, items: [30] }.
c.value %= 8.
c.items[index()] %= divisor().
n + c.value + c.items[0].
quit().
'@
    $records = @(Invoke-Dynamic @('shell', '--json') $remainderSession)
    Assert-Equal (($records | Where-Object { $_.result.type -eq 'u64' }).result.value -join ',') '26' 'Shell remainder assignments persist'
    Assert-Equal ($records.stdout -join '') 'ir' 'Shell index and RHS evaluate once in order'
    $coalesceSession = @'
-define(trace(value, fallback), {??fallback, value??fallback}).
fallback(): u64 -> print("f"), 42.
empty: Option<u64> = None.
present: Option<u64> = Some(42).
?trace(present, fallback()).
result: u64 = empty ??
    None() ?? fallback().
result.
quit().
'@
    $records = @(Invoke-Dynamic @('shell', '--json') $coalesceSession)
    $tuple = @($records | Where-Object { $_.result.type -eq '{String, u64}' })[0]
    Assert-Equal ($tuple.result.value -join ',') 'fallback ( ),42' 'Shell macro distinguishes both spellings'
    Assert-Equal (($records | Where-Object { $_.result.type -eq 'u64' }).result.value -join ',') '42' 'Shell coalescing continues across lines'
    Assert-Equal ($records.stdout -join '') 'f' 'Shell evaluates only the selected fallback'
    $coalesceReturnSession = @'
-define(trace_return(fallback), {return ?? fallback, ??fallback, return??fallback}).
choose(return: Option<i64>): i64 -> {first, source, last} = ?trace_return(6 * 7), assert(str_eq(source, "6 * 7")), assert(first == last), last.
choose(None).
choose(Some(20)).
return: Option<i64> = Some(21).
return ?? 42.
quit().
'@
    $records = @(Invoke-Dynamic @('shell', '--json') $coalesceReturnSession)
    Assert-Equal (($records | Where-Object { $_.result.type -eq 'i64' }).result.value -join ',') '42,20,21' 'Shell coalesces a variable named return while preserving stringification'
    $selectSession = @'
first(): u64 -> print("first"), 42.
later(): u64 -> std::time::sleep_ms(1000), print("late"), 0.
select(first(), later()).
quit().
'@
    $records = @(Invoke-Dynamic @('shell', '--json') $selectSession)
    Assert-Equal (($records | Where-Object { $_.result.type -eq 'u64' }).result.value -join ',') '42' 'Shell direct select returns the first task result'
    Assert-Equal ($records.stdout -join '') 'first' 'Shell direct select cancels the pending task'
    $record = @(Invoke-Dynamic @('run-project', 'examples/data-structures', 'sequence_patterns', '--json'))[0]
    Assert-Equal $record.result.type 'u64' 'Bracket patterns preserve array and Vec element types'
    Assert-Equal $record.result.value '42' 'Array, Vec and Slice patterns in .cer'
    Assert-Equal $record.stdout 'once' 'Bracket assignment evaluates its source once'
    $sequencePatternSession = @'
case [20, 22] of [a, b] -> a + b end.
xs: [i64; 2] = [20, 22].
[head | rest] = xs.
[last] = rest.
vector: Vec<i64> = vec_from(xs).
case clone(vector) of [] -> 0; [a, b] -> a + b; [a | _] -> a end.
[] = rest[1..].
[ignored | suffix] = clone(vector).
{head, last, suffix[0]}.
quit().
'@
    $lines = @((Invoke-Dynamic @('shell') $sequencePatternSession) -split '\r?\n' | Where-Object { $_.Length -gt 0 })
    Assert-Equal ($lines -join "`n") ('42', '42', '{20, 22, 22}' -join "`n") 'Shell Array, Vec and Slice patterns'
    $record = @(Invoke-Dynamic @('run-project', 'examples/data-structures', 'case_guards', '--json'))[0]
    Assert-Equal $record.result.value '42' 'Case guards in .cer'
    Assert-Equal $record.stdout 'once' 'Guard fallthrough evaluates the case input once'
    $caseGuardSession = @'
case [-1, 42] of
    [head | rest] when head > 0 -> head;
    [head | rest] when head < 0 andalso len(rest) == 1 -> rest[0];
    _ -> 0
end.
case Some(42) of Some(n) when n < 0 -> 0; _ when false -> 0; Some(n) -> n; None -> 0 end.
quit().
'@
    $lines = @((Invoke-Dynamic @('shell') $caseGuardSession) -split '\r?\n' | Where-Object { $_.Length -gt 0 })
    Assert-Equal ($lines -join "`n") ('42', '42' -join "`n") 'Shell multiline case guards and guarded wildcard'
    $records = @(Invoke-Dynamic @('run-project', 'examples/basic-values', 'main', '--json'))
    Assert-Equal $records[0].result.type 'u16' 'Project narrow return type'
    Assert-Equal $records[0].result.value '42' 'Project imports a constant and destructures a tuple'
    $inputText = "Add(5)`nGet()`nDelayed(2)`nGet()`nQuit()`n"
    $records = @(Invoke-Dynamic @('serve', 'examples/resident-service/main.cer', '--actor', 'Counter', '--json', '--timeout-ms', '3000') $inputText)
    $replies = @($records | Where-Object { $_.PSObject.Properties['requestId'] })
    Assert-Equal $replies.Count 5 'Resident replies'
    Assert-Equal ($replies[0..3].result.value -join ',') '5,5,7,7' 'Resident state and timer'
    Assert-Equal $replies[-1].result.type 'void' 'Resident void handler report'
    Assert-Equal $records[-1].reason 'actor_stopped' 'Explicit Actor shutdown'
    $record = @(Invoke-Dynamic @('serve', 'examples/resident-service/main.cer', '--actor', 'Counter', '--check', '--request', 'Quit()', '--json'))[0]
    Assert-Equal $record.requestTypes[0] 'void' 'Resident void request type'
    $global:LASTEXITCODE = 0
    Write-Output "Dynamic gate passed: $script:checks processes; values, output, Ref FIFO, timers, lifecycle, Shell and resident state"
}
finally { Pop-Location }

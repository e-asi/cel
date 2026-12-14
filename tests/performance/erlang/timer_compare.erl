-module(timer_compare).
-export([main/0]).

read_process_kb(Prefix) ->
    case os:type() of
        {win32, _} ->
            Property = case Prefix of
                "VmRSS:" -> "$p.WorkingSet64";
                "VmHWM:" -> "$p.PeakWorkingSet64"
            end,
            [Bytes] = windows_process_values(Property),
            Bytes div 1024;
        _ -> read_proc_kb(Prefix)
    end.

windows_process_values(Expression) ->
    Pid = list_to_integer(os:getpid()),
    Shell = case os:find_executable("pwsh") of
        false -> "powershell";
        _ -> "pwsh"
    end,
    Command = io_lib:format("~s -NoLogo -NoProfile -NonInteractive -Command \"$p = [Diagnostics.Process]::GetProcessById(~B); ~s\"", [Shell, Pid, Expression]),
    Output = os:cmd(lists:flatten(Command)),
    [list_to_integer(Value) || Value <- string:tokens(Output, " \r\n\t")].

read_proc_kb(Prefix) ->
    {ok, Bin} = file:read_file("/proc/self/status"),
    Lines = binary:split(Bin, <<"\n">>, [global]),
    PrefixBin = list_to_binary(Prefix),
    case [L || L <- Lines, binary:match(L, PrefixBin) =:= {0, byte_size(PrefixBin)}] of
        [Line | _] ->
            Rest = binary:part(Line, byte_size(PrefixBin), byte_size(Line) - byte_size(PrefixBin)),
            [NumBin | _] = [T || T <- binary:split(Rest, [<<" ">>, <<"\t">>], [global]), T =/= <<>>],
            binary_to_integer(NumBin);
        [] -> 0
    end.

read_cpu_ticks() ->
    case os:type() of
        {win32, _} ->
            [User, System] = windows_process_values("$p.UserProcessorTime.Ticks; $p.PrivilegedProcessorTime.Ticks"),
            {User, System};
        _ -> read_proc_cpu_ticks()
    end.

read_proc_cpu_ticks() ->
    {ok, Bin} = file:read_file("/proc/self/stat"),
    Str = binary_to_list(Bin),
    Pos = string:rchr(Str, $)),
    Rest = string:substr(Str, Pos + 2),
    Fields = string:tokens(Rest, " "),
    Utime = list_to_integer(lists:nth(12, Fields)),
    Stime = list_to_integer(lists:nth(13, Fields)),
    {Utime, Stime}.

main() ->
    [ModeArg, CountArg] = init:get_plain_arguments(),
    Count = list_to_integer(CountArg),
    Scheds = erlang:system_info(schedulers_online),
    ClkTck = case os:type() of {win32, _} -> 10000000.0; _ -> 100.0 end,
    case ModeArg of
        "long" ->
            RssBefore = read_process_kb("VmRSS:"),
            MemBefore = erlang:memory(total),
            T0 = os:perf_counter(nanosecond),
            Self = self(),
            schedule_const(Count, 3600000, Self),
            SchedMs = (os:perf_counter(nanosecond) - T0) / 1.0e6,
            RssAfter = read_process_kb("VmRSS:"),
            MemAfter = erlang:memory(total),
            RssDeltaKb = max(0, RssAfter - RssBefore),
            BytesPerTimer = (RssDeltaKb * 1024.0) / Count,
            BeamBytesPerTimer = max(0, MemAfter - MemBefore) / Count,
            io:format("{\"runtime\":\"erlang\",\"mode\":\"long_1h\",\"count\":~B,\"workers\":~B,\"schedule_ms\":~.2f,\"rss_before_mb\":~.2f,\"rss_after_mb\":~.2f,\"rss_delta_mb\":~.2f,\"bytes_per_timer\":~.1f,\"beam_mem_delta_mb\":~.2f,\"beam_bytes_per_timer\":~.1f}~n",
                      [Count, Scheds, SchedMs, RssBefore / 1024.0, RssAfter / 1024.0, RssDeltaKb / 1024.0, BytesPerTimer, (MemAfter - MemBefore) / 1048576.0, BeamBytesPerTimer]);
        "zero" ->
            Parent = self(),
            PerWorker = Count div Scheds,
            Rem = Count rem Scheds,
            {U0, S0} = read_cpu_ticks(),
            T0 = os:perf_counter(nanosecond),
            Workers = [begin
                N = PerWorker + (if W =:= 1 -> Rem; true -> 0 end),
                spawn_link(fun() ->
                    schedule_const(N, 0, self()),
                    Parent ! {sched_done, self()},
                    recv_n(N),
                    Parent ! {done, self()}
                end)
            end || W <- lists:seq(1, Scheds)],
            [receive {sched_done, P} -> ok end || P <- Workers],
            SchedMs = (os:perf_counter(nanosecond) - T0) / 1.0e6,
            [receive {done, P} -> ok end || P <- Workers],
            TotalMs = (os:perf_counter(nanosecond) - T0) / 1.0e6,
            {U1, S1} = read_cpu_ticks(),
            UserMs = (U1 - U0) / ClkTck * 1000.0,
            SysMs = (S1 - S0) / ClkTck * 1000.0,
            CpuMs = UserMs + SysMs,
            CpuPct = CpuMs / TotalMs * 100.0,
            HwmMb = read_process_kb("VmHWM:") / 1024.0,
            io:format("{\"runtime\":\"erlang\",\"mode\":\"zero_0ms\",\"count\":~B,\"workers\":~B,\"schedule_ms\":~.2f,\"total_response_ms\":~.2f,\"timers_per_sec\":~B,\"cpu_user_ms\":~.1f,\"cpu_sys_ms\":~.1f,\"cpu_total_ms\":~.1f,\"avg_cpu_pct\":~.1f,\"rss_peak_mb\":~.2f}~n",
                      [Count, Scheds, SchedMs, TotalMs, round(Count / (TotalMs / 1000.0)), UserMs, SysMs, CpuMs, CpuPct, HwmMb]);
        "spread" ->
            Parent = self(),
            PerWorker = Count div Scheds,
            Rem = Count rem Scheds,
            {U0, S0} = read_cpu_ticks(),
            T0 = os:perf_counter(nanosecond),
            Workers = [begin
                N = PerWorker + (if W =:= 1 -> Rem; true -> 0 end),
                Offset = (W - 1) * PerWorker,
                spawn_link(fun() ->
                    schedule_spread(0, N, Offset, self()),
                    Parent ! {sched_done, self()},
                    recv_n(N),
                    Parent ! {done, self()}
                end)
            end || W <- lists:seq(1, Scheds)],
            [receive {sched_done, P} -> ok end || P <- Workers],
            SchedMs = (os:perf_counter(nanosecond) - T0) / 1.0e6,
            [receive {done, P} -> ok end || P <- Workers],
            TotalMs = (os:perf_counter(nanosecond) - T0) / 1.0e6,
            {U1, S1} = read_cpu_ticks(),
            UserMs = (U1 - U0) / ClkTck * 1000.0,
            SysMs = (S1 - S0) / ClkTck * 1000.0,
            CpuMs = UserMs + SysMs,
            CpuPct = CpuMs / TotalMs * 100.0,
            HwmMb = read_process_kb("VmHWM:") / 1024.0,
            io:format("{\"runtime\":\"erlang\",\"mode\":\"spread_1s_10s\",\"count\":~B,\"workers\":~B,\"schedule_ms\":~.2f,\"total_wall_ms\":~.2f,\"cpu_user_ms\":~.1f,\"cpu_sys_ms\":~.1f,\"cpu_total_ms\":~.1f,\"avg_cpu_pct\":~.1f,\"rss_peak_mb\":~.2f}~n",
                      [Count, Scheds, SchedMs, TotalMs, UserMs, SysMs, CpuMs, CpuPct, HwmMb])
    end,
    erlang:halt(0).

schedule_const(0, _Delay, _Pid) -> ok;
schedule_const(N, Delay, Pid) ->
    erlang:send_after(Delay, Pid, t),
    schedule_const(N - 1, Delay, Pid).

schedule_spread(I, N, _Offset, _Pid) when I >= N -> ok;
schedule_spread(I, N, Offset, Pid) ->
    Delay = 1000 + ((I + Offset) rem 9001),
    erlang:send_after(Delay, Pid, t),
    schedule_spread(I + 1, N, Offset, Pid).

recv_n(0) -> ok;
recv_n(N) ->
    receive t -> recv_n(N - 1) end.

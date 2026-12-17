-module(tcp_steady_erl).
-export([main/0, main/1]).

payload() ->
    <<"cel-steady-tcp-echo-benchmark-payload-0123456789-abcdefghijklm!\n">>.

verify_and_digest(Data, Payload) ->
    case Data =:= Payload of
        true ->
            <<Head:32/little-unsigned-integer, _:56/binary, Tail:32/little-unsigned-integer>> = Data,
            Head + Tail;
        false ->
            error(echo_payload_mismatch)
    end.

echo_loop(Sock) ->
    case gen_tcp:recv(Sock, 0) of
        {ok, Data} ->
            case gen_tcp:send(Sock, Data) of
                ok -> echo_loop(Sock);
                {error, _} -> gen_tcp:close(Sock)
            end;
        {error, _} ->
            gen_tcp:close(Sock)
    end.

accept_loop(LSock, 0) ->
    gen_tcp:close(LSock);
accept_loop(LSock, Rem) ->
    {ok, Sock} = gen_tcp:accept(LSock),
    ok = inet:setopts(Sock, [{nodelay, true}]),
    Pid = spawn(fun() ->
        receive start -> echo_loop(Sock) end
    end),
    ok = gen_tcp:controlling_process(Sock, Pid),
    Pid ! start,
    accept_loop(LSock, Rem - 1).

start_server(ExpectedConns) ->
    {ok, LSock} = gen_tcp:listen(0, [binary, {packet, 0}, {active, false}, {nodelay, true}, {reuseaddr, true}, {backlog, 256}]),
    {ok, Port} = inet:port(LSock),
    spawn(fun() -> accept_loop(LSock, ExpectedConns) end),
    Port.

ping_loop(_Sock, _Payload, 0, Acc) ->
    Acc;
ping_loop(Sock, Payload, N, Acc) ->
    ok = gen_tcp:send(Sock, Payload),
    {ok, Data} = gen_tcp:recv(Sock, 64),
    D = verify_and_digest(Data, Payload),
    ping_loop(Sock, Payload, N - 1, Acc + D).

median(List) ->
    Sorted = lists:sort(List),
    lists:nth((length(Sorted) div 2) + 1, Sorted).

bench_rtt(Iters, Reps) ->
    Port = start_server(1),
    {ok, Sock} = gen_tcp:connect({127,0,0,1}, Port, [binary, {packet, 0}, {active, false}, {nodelay, true}]),
    P = payload(),
    _ = ping_loop(Sock, P, 1000, 0),
    {Samples, Checksum} = lists:foldl(fun(_, {Acc, _}) ->
        T0 = erlang:monotonic_time(nanosecond),
        Sum = ping_loop(Sock, P, Iters, 0),
        T1 = erlang:monotonic_time(nanosecond),
        {[(T1 - T0) / 1.0e6 | Acc], Sum}
    end, {[], 0}, lists:seq(1, Reps)),
    gen_tcp:close(Sock),
    Med = median(Samples),
    io:format("{\"lang\":\"erlang\",\"kernel\":\"tcp_rtt_1conn\",\"n\":~p,\"median_ms\":~.4f,\"checksum\":~p}~n", [Iters, Med, Checksum]).

run_conc_round(Sockets, P, ItersPerConn) ->
    Self = self(),
    T0 = erlang:monotonic_time(nanosecond),
    lists:foreach(fun(Sock) ->
        spawn(fun() ->
            Sum = ping_loop(Sock, P, ItersPerConn, 0),
            Self ! {done, Sum}
        end)
    end, Sockets),
    Total = lists:foldl(fun(_, Acc) ->
        receive {done, S} -> Acc + S end
    end, 0, Sockets),
    T1 = erlang:monotonic_time(nanosecond),
    {(T1 - T0) / 1.0e6, Total}.

bench_conc(Conns, ItersPerConn, Reps) ->
    Port = start_server(Conns),
    Sockets = [begin
        {ok, S} = gen_tcp:connect({127,0,0,1}, Port, [binary, {packet, 0}, {active, false}, {nodelay, true}]),
        S
    end || _ <- lists:seq(1, Conns)],
    P = payload(),
    _ = run_conc_round(Sockets, P, ItersPerConn),
    {Samples, Checksum} = lists:foldl(fun(_, {Acc, _}) ->
        {Ms, Sum} = run_conc_round(Sockets, P, ItersPerConn),
        {[Ms | Acc], Sum}
    end, {[], 0}, lists:seq(1, Reps)),
    lists:foreach(fun(S) -> gen_tcp:close(S) end, Sockets),
    Med = median(Samples),
    io:format("{\"lang\":\"erlang\",\"kernel\":\"tcp_conc_64conn\",\"n\":~p,\"median_ms\":~.4f,\"checksum\":~p}~n", [Conns * ItersPerConn, Med, Checksum]).

main() ->
    main(init:get_plain_arguments()).

main(Args) ->
    Quick = lists:member("--quick", Args) orelse lists:member(quick, Args),
    {Reps, RttIters, ConcIters} = case Quick of
        true -> {3, 5000, 250};
        false -> {5, 20000, 1000}
    end,
    bench_rtt(RttIters, Reps),
    bench_conc(64, ConcIters, Reps),
    halt(0).

-module(extended_bench).
-export([main/0, main/1]).

mix(Total, Value) -> (Total * 33 + Value) rem 1000000007.

fp_matmul_hash(N, Seed) ->
    Size = N * N,
    {AList, BList} = build_mats(0, Size, Seed, 0.25, 0.5, [], []),
    A = list_to_tuple(lists:reverse(AList)),
    B = list_to_tuple(lists:reverse(BList)),
    matmul_r(0, N, A, B, 0).

build_mats(I, Size, _Seed, _Va, _Vb, AccA, AccB) when I =:= Size -> {AccA, AccB};
build_mats(I, Size, Seed, Va0, Vb0, AccA, AccB) ->
    Va1 = case (I + Seed) rem 2 of 0 -> Va0 + 0.125; _ -> Va0 + 0.25 end,
    Va2 = case Va1 >= 8.0 of true -> Va1 - 8.0; false -> Va1 end,
    Vb1 = case (I + Seed) rem 3 of 0 -> Vb0 + 0.25; _ -> Vb0 + 0.125 end,
    Vb2 = case Vb1 >= 8.0 of true -> Vb1 - 8.0; false -> Vb1 end,
    build_mats(I + 1, Size, Seed, Va2, Vb2, [Va2 | AccA], [Vb2 | AccB]).

matmul_r(R, N, _A, _B, Hits) when R =:= N -> Hits;
matmul_r(R, N, A, B, Hits) ->
    Hits1 = matmul_c(R, 0, N, A, B, Hits),
    matmul_r(R + 1, N, A, B, Hits1).

matmul_c(_R, C, N, _A, _B, Hits) when C =:= N -> Hits;
matmul_c(R, C, N, A, B, Hits) ->
    Sum = matmul_k(R * N, C, 0, N, A, B, 0.0),
    Hits1 = case Sum > 300.0 of true -> Hits + 1; false -> Hits end,
    matmul_c(R, C + 1, N, A, B, Hits1).

matmul_k(_RowOff, _Col, K, N, _A, _B, Sum) when K =:= N -> Sum;
matmul_k(RowOff, Col, K, N, A, B, Sum) ->
    Av = element(RowOff + K + 1, A),
    Bv = element(K * N + Col + 1, B),
    matmul_k(RowOff, Col, K + 1, N, A, B, Sum + Av * Bv).

resp_parser(N, Seed) ->
    Frame = <<"*3\r\n$3\r\nSET\r\n$5\r\nkey01\r\n$8\r\nvalue123\r\n">>,
    resp_loop(N, Frame, Seed rem 1000000007).

resp_loop(0, _Frame, Total) -> Total;
resp_loop(I, Frame, Total) ->
    <<"*", Rest0/binary>> = Frame,
    {Argc, Rest1} = parse_int(Rest0, 0),
    Total1 = parse_args(Argc, Rest1, Total),
    resp_loop(I - 1, Frame, Total1).

parse_int(<<"\r\n", Rest/binary>>, Acc) -> {Acc, Rest};
parse_int(<<D, Rest/binary>>, Acc) -> parse_int(Rest, Acc * 10 + (D - $0)).

parse_args(0, _Rest, Total) -> Total;
parse_args(K, <<"$", Rest0/binary>>, Total) ->
    {BLen, Rest1} = parse_int(Rest0, 0),
    <<Payload:BLen/binary, "\r\n", Rest2/binary>> = Rest1,
    Total1 = mix_bin(Payload, Total),
    parse_args(K - 1, Rest2, Total1).

mix_bin(<<>>, Total) -> Total;
mix_bin(<<B, Rest/binary>>, Total) -> mix_bin(Rest, mix(Total, B)).

large_map_cow_iter(N, Seed) ->
    M0 = maps:from_list([{I, (I * 13 + Seed) rem 65521} || I <- lists:seq(0, N - 1)]),
    Snap = M0,
    M1 = lists:foldl(
        fun(J, Acc) ->
            K = (J * 29 + Seed) rem N,
            Prev = maps:get(K, Acc, 0),
            Acc#{K => (Prev + J + 7) rem 65521}
        end,
        M0,
        lists:seq(0, N - 1)
    ),
    lists:foldl(
        fun(Q, Total) ->
            V1 = maps:get(Q, Snap, 0),
            V2 = maps:get(Q, M1, 0),
            mix(Total, (V1 + V2) rem 65521)
        end,
        0,
        lists:seq(0, N - 1)
    ).

large_binary_chunk_concat(N, Seed) ->
    Bin = iolist_to_binary([
        <<((I + Seed) band 255), ((I * 3 + Seed) band 255), ((I * 7 + Seed) band 255), ((I * 11 + Seed) band 255)>>
        || I <- lists:seq(0, N - 1)
    ]),
    mix_bin(Bin, byte_size(Bin)).

codecs_zlib_roundtrip(N, Seed) ->
    Raw = binary:copy(<<"cel-zlib-bench-payload-0123456789-abcdef-0123456789-abcdef-0123456789-abcdef-">>, 16),
    lists:foldl(
        fun(_, Total) ->
            Z = zlib:compress(Raw),
            UZ = zlib:uncompress(Z),
            mix(Total, erlang:crc32(UZ))
        end,
        Seed rem 1000000007,
        lists:seq(1, N)
    ).

codecs_crypto_sha256(N, Seed) ->
    Key = <<"cel-bench-hmac-secret-key-2026">>,
    Msg = <<"cel-crypto-bench-message-payload-0123456789-abcdefghijklmnopqrstuvwxyz">>,
    lists:foldl(
        fun(_, Total) ->
            <<D0, _/binary>> = crypto:hash(sha256, Msg),
            <<M0, _/binary>> = crypto:mac(hmac, sha256, Key, Msg),
            mix(Total, D0 + M0)
        end,
        Seed rem 1000000007,
        lists:seq(1, N)
    ).

codecs_re_match(N, Seed) ->
    Subj = <<"2026-12-16T01:23:45Z INFO http_server req_id=987654 status=200 latency_ms=12">>,
    {ok, MP} = re:compile(<<"[0-9]+">>),
    lists:foldl(
        fun(_, Total) ->
            Rep = re:replace(Subj, MP, <<"N">>, [global, {return, binary}]),
            mix(Total, byte_size(Rep))
        end,
        Seed rem 1000000007,
        lists:seq(1, N)
    ).


json_decode_compat(Bin) ->
    case erlang:function_exported(json, decode, 1) of
        true -> erlang:apply(json, decode, [Bin]);
        false ->
            {Val, Rest} = j_val(j_ws(Bin)),
            <<>> = j_ws(Rest),
            Val
    end.

j_ws(<<C, R/binary>>) when C =:= $\s; C =:= $\t; C =:= $\n; C =:= $\r -> j_ws(R);
j_ws(B) -> B.

j_val(<<$", R/binary>>) -> j_str(R, 0, R, []);
j_val(<<${, R0/binary>>) ->
    case j_ws(R0) of
        <<$}, R1/binary>> -> {#{}, R1};
        R1 -> j_obj(R1, #{})
    end;
j_val(<<$[, R0/binary>>) ->
    case j_ws(R0) of
        <<$], R1/binary>> -> {[], R1};
        R1 -> j_arr(R1, [])
    end;
j_val(<<"true", R/binary>>) -> {true, R};
j_val(<<"false", R/binary>>) -> {false, R};
j_val(<<"null", R/binary>>) -> {null, R};
j_val(B) -> j_num(B, 0, false).

j_str(<<$", R/binary>>, Len, Orig, []) ->
    {binary:part(Orig, 0, Len), R};
j_str(<<$", R/binary>>, Len, Orig, Parts) ->
    Tail = binary:part(Orig, 0, Len),
    {iolist_to_binary(lists:reverse([Tail | Parts])), R};
j_str(<<$\\, E, R/binary>>, Len, Orig, Parts) ->
    Esc = case E of
        $n -> $\n; $r -> $\r; $t -> $\t; $b -> $\b; $f -> $\f;
        $" -> $"; $\\ -> $\\; $/ -> $/; _ -> E
    end,
    Chunk = binary:part(Orig, 0, Len),
    j_str(R, 0, R, [Esc, Chunk | Parts]);
j_str(<<_, R/binary>>, Len, Orig, Parts) ->
    j_str(R, Len + 1, Orig, Parts).

j_num(B, Len, IsFloat) ->
    case B of
        <<_:Len/binary, C, _/binary>> when (C >= $0 andalso C =< $9) orelse C =:= $- orelse C =:= $+ ->
            j_num(B, Len + 1, IsFloat);
        <<_:Len/binary, C, _/binary>> when C =:= $. orelse C =:= $e orelse C =:= $E ->
            j_num(B, Len + 1, true);
        <<NumBin:Len/binary, Rest/binary>> ->
            Val = case IsFloat of
                true -> binary_to_float(NumBin);
                false -> binary_to_integer(NumBin)
            end,
            {Val, Rest}
    end.

j_obj(B0, Acc) ->
    <<$", R0/binary>> = j_ws(B0),
    {K, R1} = j_str(R0, 0, R0, []),
    <<$:, R2/binary>> = j_ws(R1),
    {V, R3} = j_val(j_ws(R2)),
    Acc1 = Acc#{K => V},
    case j_ws(R3) of
        <<$,, R4/binary>> -> j_obj(R4, Acc1);
        <<$}, R4/binary>> -> {Acc1, R4}
    end.

j_arr(B0, Acc) ->
    {V, R1} = j_val(j_ws(B0)),
    case j_ws(R1) of
        <<$,, R2/binary>> -> j_arr(R2, [V | Acc]);
        <<$], R2/binary>> -> {lists:reverse([V | Acc]), R2}
    end.

codecs_json_parse(N, Seed) ->
    Payload = <<"{\"service\":\"cel-gateway\",\"ok\":true,\"status\":200,\"tags\":[\"actor\",\"jit\",\"ets\"],\"metrics\":{\"p50\":12,\"p99\":48,\"qps\":125000}}">>,
    lists:foldl(
        fun(_, Total) ->
            Doc = json_decode_compat(Payload),
            Ks = maps:keys(Doc),
            Hit = case is_list(Ks) of true -> 1; false -> 0 end,
            mix(Total, Hit)
        end,
        Seed rem 1000000007,
        lists:seq(1, N)
    ).

%% Actor Ring: NumActors processes passing a token Hops times (counts up 0 -> Hops for non-zero checksum)
actor_ring(NumActors, Hops) ->
    Self = self(),
    First = lists:foldl(
        fun(_, Next) -> spawn_link(fun() -> ring_node(Next, Hops) end) end,
        Self,
        lists:seq(1, NumActors - 1)
    ),
    First ! {token, 0},
    ring_master(First, Hops).

ring_master(First, Target) ->
    receive
        {token, Target} -> First ! stop, Target;
        {token, H} -> First ! {token, H + 1}, ring_master(First, Target);
        {done, V} -> V
    end.

ring_node(Next, Target) ->
    receive
        {token, Target} -> Next ! {done, Target};
        {token, H} -> Next ! {token, H + 1}, ring_node(Next, Target);
        {done, V} -> Next ! {done, V};
        stop -> Next ! stop
    end.

%% Actor Mesh / Broadcast: K actors each sending M messages to all K actors
actor_mesh(K, Rounds) ->
    Self = self(),
    Pids = [spawn_link(fun() -> mesh_node(Self, K * Rounds, 0) end) || _ <- lists:seq(1, K)],
    lists:foreach(
        fun(P) ->
            spawn_link(fun() ->
                lists:foreach(fun(R) -> lists:foreach(fun(T) -> T ! {msg, R} end, Pids) end, lists:seq(1, Rounds))
            end),
            _ = P
        end,
        Pids
    ),
    lists:foldl(fun(_, Acc) -> receive {mesh_done, S} -> Acc + S end end, 0, Pids).

mesh_node(Parent, 0, Sum) -> Parent ! {mesh_done, Sum};
mesh_node(Parent, Rem, Sum) ->
    receive {msg, V} -> mesh_node(Parent, Rem - 1, Sum + V) end.

bench(Name, N, Reps, Fun) ->
    _ = Fun(),
    Times = [begin
        T0 = erlang:monotonic_time(microsecond),
        Res = Fun(),
        T1 = erlang:monotonic_time(microsecond),
        {(T1 - T0) / 1000.0, Res}
    end || _ <- lists:seq(1, Reps)],
    Sorted = lists:sort([T || {T, _} <- Times]),
    Med = lists:nth((length(Sorted) div 2) + 1, Sorted),
    {_, Checksum} = hd(Times),
    io:format("{\"lang\":\"erlang\",\"kernel\":\"~s\",\"n\":~p,\"median_ms\":~.4f,\"checksum\":~p}~n",
              [Name, N, Med, Checksum]).

main() -> main([]).

main(Args) ->
    Quick = lists:member(quick, Args) orelse lists:member("quick", Args),
    Reps = case Quick of true -> 3; false -> 5 end,
    {MatN, RespN, MapN, BinN, ZlibN, CrypN, ReN, RingHops, MeshRounds} =
        case Quick of
            true -> {24, 2000, 2048, 4096, 50, 500, 500, 50000, 200};
            false -> {48, 10000, 8192, 32768, 200, 2000, 2000, 200000, 500}
        end,
    bench("fp_matmul_hash", MatN, Reps, fun() -> fp_matmul_hash(MatN, 7) end),
    bench("resp_parser", RespN, Reps, fun() -> resp_parser(RespN, 7) end),
    bench("large_map_cow_iter", MapN, Reps, fun() -> large_map_cow_iter(MapN, 7) end),
    bench("large_binary_chunk_concat", BinN, Reps, fun() -> large_binary_chunk_concat(BinN, 7) end),
    bench("codecs_zlib_roundtrip", ZlibN, Reps, fun() -> codecs_zlib_roundtrip(ZlibN, 7) end),
    bench("codecs_crypto_sha256", CrypN, Reps, fun() -> codecs_crypto_sha256(CrypN, 7) end),
    bench("codecs_re_match", ReN, Reps, fun() -> codecs_re_match(ReN, 7) end),
    bench("codecs_json_parse", ReN, Reps, fun() -> codecs_json_parse(ReN, 7) end),
    bench("actor_ring_1000", RingHops, Reps, fun() -> actor_ring(1000, RingHops) end),
    bench("actor_mesh_32", 32 * 32 * MeshRounds, Reps, fun() -> actor_mesh(32, MeshRounds) end),
    halt(0).

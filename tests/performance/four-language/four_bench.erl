-module(four_bench).
-export([main/0]).

item(I, Seed) -> (I * 73 + Seed * 29 + (I rem 13) * 11) rem 257.
mix(Total, Value) -> (Total * 33 + Value) rem 1000000007.

kernel("integer_branch") -> fun integer_branch/2;
kernel("float_accumulate") -> fun(N, Seed) -> floating(0, N, Seed, 0.0, 0) end;
kernel("insertion_sort") -> fun insertion_sort/2;
kernel("binary_search") -> fun binary_search/2;
kernel("filter_map") -> fun filter_map/2;
kernel("indexed_update") -> fun indexed_update/2;
kernel("map_updates") -> fun map_updates/2;
kernel("text_search") -> fun text_search/2;
kernel("records_result") -> fun records_result/2;
kernel("binary_roundtrip") -> fun binary_roundtrip/2;
kernel("recursion") -> fun recursion/2;
kernel("alloc_churn") -> fun alloc_churn/2;
kernel("list_recursion") -> fun list_recursion/2;
kernel("owned_recursion") -> fun list_recursion/2;
kernel("bitmix") -> fun bitmix/2;
kernel("ok_path") -> fun ok_path/2;
kernel("error_path") -> fun error_path/2;
kernel("binary_match") -> fun binary_match/2;
kernel("binary_construct") -> fun binary_construct/2;
kernel("binary_append_byte") -> fun binary_append_byte/2;
kernel("binary_append_chunk") -> fun binary_append_chunk/2;
kernel(Name) -> scalar_kernel(Name).

-include("scalar_kernels.hrl").
-include("binary_kernels.hrl").

integer_branch(N, Seed) -> integer_branch(N, Seed, 0).
integer_branch(0, _, Total) -> Total;
integer_branch(N, Previous, Total) ->
    X = (Previous * 48271 + 1) rem 65521,
    Value = case X rem 4 of 0 -> X; 1 -> 2 * X + 1; 2 -> X div 3; _ -> X + 7 end,
    integer_branch(N - 1, X, Total + Value).

floating(N, N, _, _, Hits) -> Hits;
floating(I, N, Seed, X, Hits) ->
    Next = case (I + Seed) rem 3 of 0 -> X + 1.25; _ -> X * 0.5 + 0.75 end,
    Hit = case Next > 2.0 of true -> 1; false -> 0 end,
    floating(I + 1, N, Seed, Next, Hits + Hit).

insertion_sort(N, Seed) ->
    Descending = lists:foldl(fun(I, Acc) -> insert(item(I, Seed), Acc) end, [], lists:seq(0, N - 1)),
    lists:foldl(fun(X, Total) -> mix(Total, X) end, 0, lists:reverse(Descending)).
insert(X, [First | Rest]) when X < First -> [First | insert(X, Rest)];
insert(X, Rest) -> [X | Rest].

binary_search(N, Seed) ->
    Values = list_to_tuple([Seed + I * 2 || I <- lists:seq(0, N - 1)]),
    lists:foldl(fun(I, Total) ->
        Needle = Seed + (I * 37 + Seed) rem (2 * N + 5),
        Lo = lower_bound(Values, Needle, 0, N),
        Hit = case Lo < N andalso element(Lo + 1, Values) =:= Needle of
            true -> Lo + 1; false -> 0
        end,
        mix(Total, Hit)
    end, 0, lists:seq(0, N - 1)).
lower_bound(_, _, Lo, Lo) -> Lo;
lower_bound(Values, Needle, Lo, Hi) ->
    Mid = Lo + (Hi - Lo) div 2,
    case element(Mid + 1, Values) < Needle of
        true -> lower_bound(Values, Needle, Mid + 1, Hi);
        false -> lower_bound(Values, Needle, Lo, Mid)
    end.

filter_map(N, Seed) ->
    Input = [item(I, Seed) || I <- lists:seq(0, N - 1)],
    Output = [X * 3 + 1 || X <- Input, X rem 3 =:= 0],
    lists:foldl(fun(X, Total) -> mix(Total, X) end, 0, Output).

map_updates(N, Seed) ->
    Key = fun(I) -> (I * 73 + Seed) rem 65521 end,
    First = lists:foldl(fun(I, Acc) -> maps:put(Key(I), I + Seed, Acc) end, #{}, lists:seq(0, N - 1)),
    Updated = lists:foldl(fun(I, Acc) -> maps:put(Key(I), I + 2 * Seed, Acc) end, First, lists:seq(0, N - 1, 3)),
    Survivors = lists:foldl(fun(I, Acc) -> maps:remove(Key(I), Acc) end, Updated, lists:seq(0, N - 1, 2)),
    lists:foldl(fun(I, Total) -> mix(Total, maps:get(Key(I), Survivors, 0)) end, map_size(Survivors), lists:seq(0, N - 1)).

indexed_update(N, Seed) ->
    Indices = lists:seq(0, N - 1),
    Values = array:from_list([item(I, Seed) || I <- Indices]),
    Updated = lists:foldl(fun(I, Acc) ->
        Index = (I * 73 + Seed) rem N,
        array:set(Index, array:get(Index, Acc) + Seed rem 17 + 1, Acc)
    end, Values, Indices),
    array:foldl(fun(_, Value, Total) -> mix(Total, Value) end, 0, Updated).

text_search(N, Seed) ->
    Text = text_search(0, N, Seed, <<>>),
    At = case binary:match(Text, <<"tag!">>) of {I, _} -> I + 1; nomatch -> 0 end,
    Miss = case binary:match(Text, <<"missing">>) of nomatch -> 0; _ -> 1000000 end,
    mix(byte_size(Text), At + Miss).
text_search(N, N, _, Text) -> Text;
text_search(I, N, Seed, Text) ->
    Piece = case (I + Seed) rem 7 of 0 -> <<"xyz:tag!">>; _ -> <<"abc|def,">> end,
    text_search(I + 1, N, Seed, <<Text/binary, Piece/binary>>).

-record(row, {x, y, enabled}).
normalize(#row{x = X, y = Y, enabled = true}) -> {ok, X + Y};
normalize(#row{y = Y}) -> {error, Y + 1}.

records_result(N, Seed) ->
    Rows = [#row{x = item(I, Seed), y = I rem 19, enabled = (I + Seed) rem 5 =/= 0}
            || I <- lists:seq(0, N - 1)],
    lists:foldl(fun(Row, Total) ->
        Value = case normalize(Row) of {ok, X} -> X; {error, Reason} -> 1024 + Reason end,
        mix(Total, Value)
    end, 0, Rows).

binary_roundtrip(N, Seed) ->
    Data = <<<<((I * 521 + Seed * 29) rem 65536):16/big>> || I <- lists:seq(0, N - 1)>>,
    decode(Data, 0).
decode(<<X:16/big, Rest/binary>>, Total) -> decode(Rest, mix(Total, X));
decode(<<>>, Total) -> Total.

fib_pure(Value) when Value < 2 -> Value;
fib_pure(Value) -> fib_pure(Value - 1) + fib_pure(Value - 2).

depth_walk(0) -> 0;
depth_walk(Value) -> (Value * 7 + 3) rem 1009 + depth_walk(Value - 1).

recursion(N, Seed) ->
    Rounds = N div 4096 + 1,
    lists:foldl(fun(I, Total) ->
        First = mix(Total, fib_pure(18 + (I + Seed) rem 3)),
        mix(First, depth_walk(90 + I rem 9))
    end, 0, lists:seq(0, Rounds - 1)).

alloc_churn(N, Seed) -> alloc_churn(N, 0, Seed, 0, [], 0).
alloc_churn(N, N, _, Total, Batch, _) -> flush_cells(lists:reverse(Batch), Total);
alloc_churn(N, I, Seed, Total, Batch, Count) ->
    Next = [{I + Seed, (I * 31 + Seed) rem 4096, I rem 97} | Batch],
    case Count + 1 >= 256 of
        true -> alloc_churn(N, I + 1, Seed, flush_cells(lists:reverse(Next), Total), [], 0);
        false -> alloc_churn(N, I + 1, Seed, Total, Next, Count + 1)
    end.

flush_cells([], Total) -> Total;
flush_cells([{A, B, C} | Rest], Total) -> flush_cells(Rest, mix(Total, A + B + C)).

chain_build(0, _) -> [];
chain_build(N, Seed) -> [item(N, Seed) | chain_build(N - 1, Seed)].

chain_sum([]) -> 0;
chain_sum([Value | Rest]) -> Value + chain_sum(Rest).

list_recursion(N, Seed) ->
    Rounds = N div 64 + 1,
    lists:foldl(fun(I, Total) -> mix(Total, chain_sum(chain_build(64, Seed + I))) end,
        0, lists:seq(0, Rounds - 1)).

bitmix(N, Seed) ->
    {Hash, Bytes} = lists:foldl(fun(I, {H, Acc}) ->
        V = (I * 2654435761 + Seed * 40503) rem 65536,
        H1 = ((H bxor V) * 16777619) band 16#FFFFFFFF,
        H2 = ((H1 bsl 7) bor (H1 bsr 25)) band 16#FFFFFFFF,
        %% Prepend low then high so the final reverse yields high, low per word.
        {H2, [V band 255, V bsr 8 | Acc]}
    end, {2166136261, []}, lists:seq(0, N - 1)),
    Data = list_to_binary(lists:reverse(Bytes)),
    byte_mix(Data, mix(byte_size(Data), Hash)).

byte_mix(<<>>, Total) -> Total;
byte_mix(<<Byte, Rest/binary>>, Total) -> byte_mix(Rest, mix(Total, Byte * 31 + (Total bsr 3))).

validate(Value, true) -> {ok, (Value * 3 + 1) rem 1000003};
validate(Value, false) -> {error, (Value * 3 + 2) rem 1000003}.

ok_path(N, Seed) ->
    lists:foldl(fun(I, Total) ->
        case validate(item(I, Seed), true) of
            {ok, Value} -> mix(Total, Value);
            {error, Reason} -> mix(Total, 1024 + Reason)
        end
    end, 0, lists:seq(0, N - 1)).

error_path(N, Seed) ->
    lists:foldl(fun(I, Total) ->
        case validate(item(I, Seed), I rem 2 =:= 0) of
            {ok, Value} -> mix(Total, Value);
            {error, Reason} -> mix(Total, 1024 + Reason)
        end
    end, 0, lists:seq(0, N - 1)).

batch(Batch, Batch, _, _, _, Digest) -> Digest;
batch(I, Batch, Run, N, Seed, Digest) ->
    batch(I + 1, Batch, Run, N, Seed, mix(Digest, Run(N, Seed + I rem 23))).

micro(Case, N, Seed, Batch, Warmup, Samples) ->
    Run = kernel(Case),
    lists:foreach(fun(Trial) ->
        Start = os:perf_counter(nanosecond),
        Digest = batch(0, Batch, Run, N, Seed, 0),
        Elapsed = os:perf_counter(nanosecond) - Start,
        io:format("~B,~B,~B,0,0~n", [Trial, Elapsed, Digest])
    end, lists:seq(0, Warmup + Samples - 1)).

process_case("startup") -> 42;
process_case("startup_medium") -> 42;
process_case("startup_large") -> 42;
process_case("file_pipeline") ->
    Output = iolist_to_binary([begin
        {ok, Input} = file:read_file("input-" ++ integer_to_list(I) ++ ".bin"),
        [Input, <<I, 255>>]
    end || I <- lists:seq(0, 3)]),
    ok = file:write_file("output.bin", Output),
    byte_size(Output);
process_case("worker_fanout") ->
    Parent = self(),
    References = [begin
        Ref = make_ref(),
        spawn_link(fun() -> Parent ! {Ref, integer_branch(4096, Seed)} end),
        Ref
    end || Seed <- lists:seq(37, 40)],
    lists:foldl(fun(Ref, Total) ->
        receive {Ref, Sum} -> mix(Total, Sum) after 5000 -> error(worker_timeout) end
    end, 0, References).

mix_bin(<<>>, Total) -> Total;
mix_bin(<<B, Rest/binary>>, Total) -> mix_bin(Rest, mix(Total, B)).

tcp_echo(Port, Payload) ->
    {ok, Socket} = gen_tcp:connect({127, 0, 0, 1}, Port, [binary, {active, false}], 5000),
    ok = gen_tcp:send(Socket, Payload),
    ok = gen_tcp:shutdown(Socket, write),
    {ok, Payload} = gen_tcp:recv(Socket, byte_size(Payload), 5000),
    {error, closed} = gen_tcp:recv(Socket, 0, 5000),
    mix_bin(Payload, 0).

main() ->
    try
        case init:get_plain_arguments() of
            ["micro", Case, N, Seed, Batch, Warmup, Samples] ->
                micro(Case, list_to_integer(N), list_to_integer(Seed), list_to_integer(Batch), list_to_integer(Warmup), list_to_integer(Samples));
            ["tcp_echo", Port, Payload] -> io:format("~B~n", [tcp_echo(list_to_integer(Port), list_to_binary(Payload))]);
            [Case] -> io:format("~B~n", [process_case(Case)])
        end,
        halt(0)
    catch Class:Reason:Trace ->
        io:format(standard_error, "~p:~p~n~p~n", [Class, Reason, Trace]),
        halt(1)
    end.

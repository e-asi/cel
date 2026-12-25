packet(Word) ->
    Body = <<(Word band 255), 201, 17>>,
    <<202, 3, Word:16/little, Body/binary>>.

decode_packet(<<202, Length, Word:16/little, Body:Length/binary>>) when Length =:= 3 ->
    <<A, B, C>> = Body,
    Word + A * 3 + B * 5 + C * 7;
decode_packet(_) -> 0.

binary_match(N, Seed) ->
    Packets = {packet(Seed), <<203, 3, 0, 0, 1, 201, 17>>,
               packet(Seed + 1), <<202, 4, 0, 0, 1, 201, 17>>},
    binary_match(0, N, Seed, Packets, 0).
binary_match(N, N, _, _, Total) -> Total;
binary_match(I, N, Seed, Packets, Total) ->
    Input = element(((I + Seed) band 3) + 1, Packets),
    binary_match(I + 1, N, Seed, Packets, Total + decode_packet(Input)).

digest_bytes(Data) -> decode_bytes(Data, byte_size(Data)).
decode_bytes(<<Byte, Rest/binary>>, Total) -> decode_bytes(Rest, mix(Total, Byte));
decode_bytes(<<>>, Total) -> Total.

binary_construct(N, Seed) -> binary_construct(0, N, Seed, 0).
binary_construct(N, N, _, Total) -> Total;
binary_construct(I, N, Seed, Total) ->
    Data = packet((I * 257 + Seed) band 65535),
    binary_construct(I + 1, N, Seed, mix(Total, digest_bytes(Data))).

binary_append_byte(N, Seed) -> digest_bytes(append_byte(0, N, Seed, <<>>)).
append_byte(N, N, _, Data) -> Data;
append_byte(I, N, Seed, Data) ->
    Byte = (I + Seed) band 255,
    append_byte(I + 1, N, Seed, <<Data/binary, Byte>>).

binary_append_chunk(N, Seed) -> digest_bytes(append_chunk(0, N, Seed, <<>>)).
append_chunk(N, N, _, Data) -> Data;
append_chunk(I, N, Seed, Data) ->
    Word = (I * 257 + Seed) band 65535,
    Other = Word bxor 65535,
    append_chunk(I + 1, N, Seed, <<Data/binary, Word:16/little, Other:16/big>>).

bitfield_packet(Word24) ->
    Body = <<(Word24 band 255), 201, 17>>,
    <<13:4, 3:4, Word24:24/little, Body/binary>>.

decode_bitfield_packet(<<13:4, Length:4, Word24:24/little, Body:Length/binary>>) when Length =:= 3 ->
    <<A, B, C>> = Body,
    Word24 + A * 3 + B * 5 + C * 7;
decode_bitfield_packet(_) -> 0.

bitfield_match(N, Seed) ->
    W0 = (Seed * 257) band 16777215,
    W1 = ((Seed + 1) * 257) band 16777215,
    Packets = {bitfield_packet(W0), <<227, 0, 0, 0, 1, 201, 17>>,
               bitfield_packet(W1), <<212, 0, 0, 0, 1, 201, 17>>},
    bitfield_match(0, N, Seed, Packets, 0).
bitfield_match(N, N, _, _, Total) -> Total;
bitfield_match(I, N, Seed, Packets, Total) ->
    Input = element(((I + Seed) band 3) + 1, Packets),
    bitfield_match(I + 1, N, Seed, Packets, Total + decode_bitfield_packet(Input)).

bitfield_construct(N, Seed) -> bitfield_construct(0, N, Seed, 0).
bitfield_construct(N, N, _, Total) -> Total;
bitfield_construct(I, N, Seed, Total) ->
    Data = bitfield_packet((I * 65793 + Seed) band 16777215),
    bitfield_construct(I + 1, N, Seed, mix(Total, digest_bytes(Data))).

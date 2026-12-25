'use strict';

function buildWorkloads(counts) {
    const definitions = { cel: [], otp: [] };
    const cases = [];
    function add(name, cel, otp, expected, setup = {}) {
        cases.push({ name, expected });
        definitions.cel.push(`fn ${name}(n: i64, seed: i64) -> i64 {
    ${setup.cel ?? ''}
    x = seed;
    acc: i64 = 0;
    i: i64 = 0;
    while i < n {
        x = (x * 5 + 1) band 65535,
        slot = x bsr 5,
        acc += ${cel},
        i += 1
    }
    return acc;
}`);
        const argument = setup.otpValues ? `, ${setup.otpValues}` : '';
        const binding = setup.otpValues ? ', Values' : '';
        const unused = setup.otpValues ? ', _Values' : '';
        definitions.otp.push(`${name}(N, Seed) -> ${name}(N, Seed, 0${argument}).
${name}(0, _X, Acc${unused}) -> Acc;
${name}(N, X0, Acc${binding}) ->
    X = (X0 * 5 + 1) band 65535,
    Slot = X bsr 5,
    ${name}(N - 1, X, Acc + (${otp})${binding}).`);
    }

    for (const count of counts) {
        for (const [layout, stride] of [['dense', 1], ['sparse', 101]]) {
            const dispatch = `${layout}_${count}`;
            const keys = Array.from({ length: count }, (_, index) => index * stride);
            // Non-affine values leave the dispatch result observable even for dense keys.
            const values = keys.map((_, index) => (index * index * 17 + 23) % 997 + 1);
            definitions.cel.push(keys.map((key, index) => {
                const head = index === 0 ? `${dispatch}(${key}: i64): i64` : `${dispatch}(${key})`;
                return `${head} -> ${values[index]};`;
            }).join('\n') + `\n${dispatch}(_) -> 0.`);
            definitions.otp.push(keys.map((key, index) => `${dispatch}(${key}) -> ${values[index]};`).join('\n') + `\n${dispatch}(_) -> 0.`);
            for (const [mix, celOffset, otpOffset, misses] of [
                ['hit', '0', '0', () => false],
                ['miss', `${count * stride}`, `${count * stride}`, () => true],
                ['mixed', `(x bsr 15) * ${count * stride}`, `(X bsr 15) * ${count * stride}`, x => (x >> 15) !== 0],
            ]) {
                const mask = count - 1;
                add(`${dispatch}_${mix}`, `${dispatch}((slot band ${mask}) * ${stride} + ${celOffset})`,
                    `${dispatch}((Slot band ${mask}) * ${stride} + ${otpOffset})`,
                    (x, slot) => misses(x) ? 0 : values[slot & mask]);
            }
            if (layout === 'sparse') {
                const mask = count - 1;
                const span = (count - 1) * stride;
                add(`${dispatch}_hole`, `${dispatch}(((slot band ${mask}) * ${stride}) % ${span} + 1)`,
                    `${dispatch}(((Slot band ${mask}) * ${stride}) rem ${span} + 1)`, () => 0);
            }
        }
    }

    definitions.cel.push(`guarded(0: i64, a: i64, b: i64): i64 when a < b -> a + 1;
guarded(0, a, b) when a == b -> b + 2;
guarded(1, a, b) when a >= b -> a + b + 3;
guarded(_, _, _) -> 1.

fn guarded_case(tag: i64, a: i64, b: i64) -> i64 {
    return case {tag, a, b} of
        {0, x, y} when x < y -> x + 1;
        {0, x, y} when x == y -> y + 2;
        {1, x, y} when x >= y -> x + y + 3;
        _ -> 1
    end;
}`);
    definitions.otp.push(`guarded(0, A, B) when A < B -> A + 1;
guarded(0, A, B) when A =:= B -> B + 2;
guarded(1, A, B) when A >= B -> A + B + 3;
guarded(_, _, _) -> 1.

guarded_case(Tag, A, B) ->
    case {Tag, A, B} of
        {0, X, Y} when X < Y -> X + 1;
        {0, X, Y} when X =:= Y -> Y + 2;
        {1, X, Y} when X >= Y -> X + Y + 3;
        _ -> 1
    end.`);
    const guardResult = (tag, a, b) => {
        if (tag === 0 && a < b) return a + 1;
        if (tag === 0 && a === b) return b + 2;
        if (tag === 1 && a >= b) return a + b + 3;
        return 1;
    };
    for (const entry of ['guarded', 'guarded_case']) {
        add(`${entry}_hit`, `${entry}(0, slot band 15, 16)`, `${entry}(0, Slot band 15, 16)`,
            (_, slot) => guardResult(0, slot & 15, 16));
        add(`${entry}_guard_false`, `${entry}(0, (slot band 15) + 1, 0)`, `${entry}(0, (Slot band 15) + 1, 0)`,
            (_, slot) => guardResult(0, (slot & 15) + 1, 0));
        add(`${entry}_mixed`, `${entry}(slot band 3, (slot bsr 2) band 7, (x bsr 11) band 7)`,
            `${entry}(Slot band 3, (Slot bsr 2) band 7, (X bsr 11) band 7)`,
            (x, slot) => guardResult(slot & 3, (slot >> 2) & 7, (x >> 11) & 7));
    }

    const routes = ['GET', 'POST', 'PUT', 'DELETE'];
    const misses = ['GETX', 'POSTX', 'PATCH', 'DELET'];
    definitions.cel.push(`fn route(value: String) -> i64 {
    return case value of ${routes.map((value, i) => `"${value}" -> ${i + 2};`).join(' ')} _ -> 1 end;
}`);
    definitions.otp.push(`route(Value) ->
    case Value of ${routes.map((value, i) => `<<"${value}">> -> ${i + 2};`).join(' ')} _ -> 1 end.`);
    for (const [mix, words] of [['hit', routes], ['miss', misses], ['mixed', [routes[0], misses[1], routes[2], misses[3]]]]) {
        const branch = words.map((word, i) => `${i === 3 ? '_' : i} -> "${word}"`).join('; ');
        const setup = { otpValues: `{${words.map(word => `<<"${word}">>`).join(', ')}}` };
        add(`string_${mix}`, `route(case slot band 3 of ${branch} end)`, 'route(element((Slot band 3) + 1, Values))',
            (_, slot) => routes.indexOf(words[slot & 3]) + 2, setup);
    }

    definitions.cel.push(`fn prefix(value: List<i64>) -> i64 {
    return case value of [a, b, c | _] -> a + 2 * b + 3 * c; [a, b | _] -> a + 2 * b; [a] -> a; [] -> 0 end;
}
fn nested(value: Option<{i64, List<i64>}>) -> i64 {
    return case value of Some({1, [a, b | _]}) -> a + b; Some({2, [a | _]}) -> a * 2; _ -> 0 end;
}`);
    definitions.otp.push(`prefix(Value) ->
    case Value of [A, B, C | _] -> A + 2 * B + 3 * C; [A, B | _] -> A + 2 * B; [A] -> A; [] -> 0 end.
nested(Value) ->
    case Value of {some, {1, [A, B | _]}} -> A + B; {some, {2, [A | _]}} -> A * 2; _ -> 0 end.`);
    const lists = `base = seed band 7;
    empty: List<i64> = [];
    one: List<i64> = [7 + base];
    two: List<i64> = [3 + base, 5 + base];
    four: List<i64> = [2 + base, 3 + base, 5 + base, 7 + base];`;
    const beamList = values => `[${values.map(value => `${value} + (Seed band 7)`).join(', ')}]`;
    const one = beamList([7]);
    const two = beamList([3, 5]);
    const four = beamList([2, 3, 5, 7]);
    add('list_prefix', 'prefix(case slot band 3 of 0 -> empty; 1 -> one; 2 -> two; _ -> four end)',
        'prefix(element((Slot band 3) + 1, Values))', (_, slot, seed) => {
            const base = seed & 7;
            return [0, 7 + base, 13 + 3 * base, 23 + 6 * base][slot & 3];
        }, { cel: lists, otpValues: `{[], ${one}, ${two}, ${four}}` });
    add('nested_destructure', 'nested(case slot band 3 of 0 -> missing; 1 -> short; 2 -> pair; _ -> tagged end)',
        'nested(element((Slot band 3) + 1, Values))', (_, slot, seed) => {
            const base = seed & 7;
            return [0, 0, 8 + 2 * base, 4 + 2 * base][slot & 3];
        }, {
            cel: `${lists}
    missing: Option<{i64, List<i64>}> = None;
    short: Option<{i64, List<i64>}> = Some({1, one});
    pair: Option<{i64, List<i64>}> = Some({1, two});
    tagged: Option<{i64, List<i64>}> = Some({2, four});`,
            otpValues: `{none, {some, {1, ${one}}}, {some, {1, ${two}}}, {some, {2, ${four}}}}`,
        });


    // Paired Binary vs Scheme A Bitfield / Signed 12+24-bit / UTF-8 vs UTF-16 pattern dispatch
    definitions.cel.push(`fn match_byte_tlv(pkt: Binary) -> i64 {
    return case pkt of
        <<202, blen, word:16/big, body:blen/binary, rest/binary>> when blen == 3 ->
            ((word + body[0] * 3 + body[2] * 5 + len(rest)) as? i64) ?? 0;
        _ -> 0
    end;
}
fn match_bitfield_tlv(pkt: Binary) -> i64 {
    return case pkt of
        <<1:1, 5:3, blen:4, word:16/big, body:blen/binary, rest/binary>> when blen == 3 ->
            ((word + body[0] * 3 + body[2] * 5 + len(rest)) as? i64) ?? 0;
        _ -> 0
    end;
}
fn match_signed_aligned(pkt: Binary) -> i64 {
    return case pkt of
        <<7, delta:32/little-signed, trl>> -> delta + (((trl) as? i64) ?? 0);
        _ -> 0
    end;
}
fn match_signed_bitfield(pkt: Binary) -> i64 {
    return case pkt of
        <<7:4, s12:12/big-signed, s24:24/little-signed, trl>> -> s12 + s24 + (((trl) as? i64) ?? 0);
        _ -> 0
    end;
}
fn match_utf8_head(pkt: Binary) -> i64 {
    return case pkt of
        <<"OK"/utf8, cp/utf8, tail:2/binary>> -> ((cp + tail[0]) as? i64) ?? 0;
        _ -> 0
    end;
}
fn match_utf16_head(pkt: Binary) -> i64 {
    return case pkt of
        <<"OK"/utf16-little, cp/utf16-little, tail:2/binary>> -> ((cp + tail[0]) as? i64) ?? 0;
        _ -> 0
    end;
}`);

    definitions.otp.push(`match_byte_tlv(Pkt) ->
    case Pkt of
        <<202, Blen, Word:16/big, Body:Blen/binary, Rest/binary>> when Blen =:= 3 ->
            <<B0, _, B2>> = Body,
            Word + B0 * 3 + B2 * 5 + byte_size(Rest);
        _ -> 0
    end.
match_bitfield_tlv(Pkt) ->
    case Pkt of
        <<1:1, 5:3, Blen:4, Word:16/big, Body:Blen/binary, Rest/binary>> when Blen =:= 3 ->
            <<B0, _, B2>> = Body,
            Word + B0 * 3 + B2 * 5 + byte_size(Rest);
        _ -> 0
    end.
match_signed_aligned(Pkt) ->
    case Pkt of
        <<7, Delta:32/little-signed, Trl>> -> Delta + Trl;
        _ -> 0
    end.
match_signed_bitfield(Pkt) ->
    case Pkt of
        <<7:4, S12:12/big-signed, S24:24/little-signed, Trl>> -> S12 + S24 + Trl;
        _ -> 0
    end.
match_utf8_head(Pkt) ->
    case Pkt of
        <<"OK"/utf8, Cp/utf8, T0, _>> -> Cp + T0;
        _ -> 0
    end.
match_utf16_head(Pkt) ->
    case Pkt of
        <<"OK"/utf16-little, Cp/utf16-little, T0, _>> -> Cp + T0;
        _ -> 0
    end.`);

    const byteTlvSetup = `w0: u64 = ((seed band 255) as? u64) ?? 0;
    p0: Binary = <<202, 3, (w0 + 256):16/big, w0, 11, 19, 99>>;
    p1: Binary = <<203, 3, 256:16/big, 1, 11, 19, 99>>;
    p2: Binary = <<202, 3, (w0 + 512):16/big, (w0 + 1), 11, 23, 99>>;
    p3: Binary = <<202, 6, 256:16/big, 1, 11, 19, 99>>;`;
    const otpByteTlv = `{<<202, 3, ((Seed band 255) + 256):16/big, (Seed band 255), 11, 19, 99>>, <<203, 3, 256:16/big, 1, 11, 19, 99>>, <<202, 3, ((Seed band 255) + 512):16/big, ((Seed band 255) + 1), 11, 23, 99>>, <<202, 6, 256:16/big, 1, 11, 19, 99>>}`;
    add('binary_byte_tlv',
        'match_byte_tlv(case slot band 3 of 0 -> p0; 1 -> p1; 2 -> p2; _ -> p3 end)',
        'match_byte_tlv(element((Slot band 3) + 1, Values))',
        (_, slot, seed) => {
            const w0 = seed & 255;
            return [(w0 + 256) + w0 * 3 + 19 * 5 + 1, 0, (w0 + 512) + (w0 + 1) * 3 + 23 * 5 + 1, 0][slot & 3];
        },
        { cel: byteTlvSetup, otpValues: otpByteTlv });

    const bitfieldTlvSetup = `w0: u64 = ((seed band 255) as? u64) ?? 0;
    p0: Binary = <<1:1, 5:3, 3:4, (w0 + 256):16/big, w0, 11, 19, 99>>;
    p1: Binary = <<1:1, 6:3, 3:4, 256:16/big, 1, 11, 19, 99>>;
    p2: Binary = <<1:1, 5:3, 3:4, (w0 + 512):16/big, (w0 + 1), 11, 23, 99>>;
    p3: Binary = <<1:1, 5:3, 6:4, 256:16/big, 1, 11, 19, 99>>;`;
    const otpBitfieldTlv = `{<<1:1, 5:3, 3:4, ((Seed band 255) + 256):16/big, (Seed band 255), 11, 19, 99>>, <<1:1, 6:3, 3:4, 256:16/big, 1, 11, 19, 99>>, <<1:1, 5:3, 3:4, ((Seed band 255) + 512):16/big, ((Seed band 255) + 1), 11, 23, 99>>, <<1:1, 5:3, 6:4, 256:16/big, 1, 11, 19, 99>>}`;
    add('binary_bitfield_tlv',
        'match_bitfield_tlv(case slot band 3 of 0 -> p0; 1 -> p1; 2 -> p2; _ -> p3 end)',
        'match_bitfield_tlv(element((Slot band 3) + 1, Values))',
        (_, slot, seed) => {
            const w0 = seed & 255;
            return [(w0 + 256) + w0 * 3 + 19 * 5 + 1, 0, (w0 + 512) + (w0 + 1) * 3 + 23 * 5 + 1, 0][slot & 3];
        },
        { cel: bitfieldTlvSetup, otpValues: otpBitfieldTlv });

    const signedAlignedSetup = `b: i64 = seed band 63;
    s0: Binary = <<7, (-101000 - b):32/little-signed, 9>>;
    s1: Binary = <<8, 500:32/little-signed, 9>>;
    s2: Binary = <<7, (50500 + b):32/little-signed, 5>>;
    s3: Binary = <<7, 1, 2>>;`;
    const otpSignedAligned = `{<<7, (-101000 - (Seed band 63)):32/little-signed, 9>>, <<8, 500:32/little-signed, 9>>, <<7, (50500 + (Seed band 63)):32/little-signed, 5>>, <<7, 1, 2>>}`;
    add('binary_signed_aligned',
        'match_signed_aligned(case slot band 3 of 0 -> s0; 1 -> s1; 2 -> s2; _ -> s3 end)',
        'match_signed_aligned(element((Slot band 3) + 1, Values))',
        (_, slot, seed) => {
            const b = seed & 63;
            return [-101000 - b + 9, 0, 50500 + b + 5, 0][slot & 3];
        },
        { cel: signedAlignedSetup, otpValues: otpSignedAligned });

    const signedBitfieldSetup = `b: i64 = seed band 63;
    s0: Binary = <<7:4, (-1000 - b):12/big-signed, (-100000):24/little-signed, 9>>;
    s1: Binary = <<8:4, 500:12/big-signed, 100:24/little-signed, 9>>;
    s2: Binary = <<7:4, (500 + b):12/big-signed, 50000:24/little-signed, 5>>;
    s3: Binary = <<7, 1, 2>>;`;
    const otpSignedBitfield = `{<<7:4, (-1000 - (Seed band 63)):12/big-signed, (-100000):24/little-signed, 9>>, <<8:4, 500:12/big-signed, 100:24/little-signed, 9>>, <<7:4, (500 + (Seed band 63)):12/big-signed, 50000:24/little-signed, 5>>, <<7, 1, 2>>}`;
    add('binary_signed_bitfield',
        'match_signed_bitfield(case slot band 3 of 0 -> s0; 1 -> s1; 2 -> s2; _ -> s3 end)',
        'match_signed_bitfield(element((Slot band 3) + 1, Values))',
        (_, slot, seed) => {
            const b = seed & 63;
            return [-101000 - b + 9, 0, 50500 + b + 5, 0][slot & 3];
        },
        { cel: signedBitfieldSetup, otpValues: otpSignedBitfield });

    const utf8Setup = `t: u64 = ((seed band 31) as? u64) ?? 0;
    u0: Binary = <<"OK"/utf8, 955/utf8, t, 1>>;
    u1: Binary = <<"OK"/utf8, 0xFF, 0xFE, t, 1>>;
    u2: Binary = <<"OK"/utf8, 128640/utf8, (t + 3), 1>>;
    u3: Binary = <<"NO"/utf8, 65/utf8, t, 1>>;`;
    const otpUtf8 = `{<<"OK"/utf8, 955/utf8, (Seed band 31), 1>>, <<"OK"/utf8, 255, 254, (Seed band 31), 1>>, <<"OK"/utf8, 128640/utf8, ((Seed band 31) + 3), 1>>, <<"NO"/utf8, 65/utf8, (Seed band 31), 1>>}`;
    add('binary_utf8_match',
        'match_utf8_head(case slot band 3 of 0 -> u0; 1 -> u1; 2 -> u2; _ -> u3 end)',
        'match_utf8_head(element((Slot band 3) + 1, Values))',
        (_, slot, seed) => {
            const t = seed & 31;
            return [955 + t, 0, 128640 + t + 3, 0][slot & 3];
        },
        { cel: utf8Setup, otpValues: otpUtf8 });

    const utf16Setup = `t: u64 = ((seed band 31) as? u64) ?? 0;
    u0: Binary = <<"OK"/utf16-little, 20013/utf16-little, t, 1>>;
    u1: Binary = <<"OK"/utf16-little, 0x00, 0xD8, t, 1>>;
    u2: Binary = <<"OK"/utf16-little, 128640/utf16-little, (t + 3), 1>>;
    u3: Binary = <<"NO"/utf16-little, 65/utf16-little, t, 1>>;`;
    const otpUtf16 = `{<<"OK"/utf16-little, 20013/utf16-little, (Seed band 31), 1>>, <<"OK"/utf16-little, 0, 216, (Seed band 31), 1>>, <<"OK"/utf16-little, 128640/utf16-little, ((Seed band 31) + 3), 1>>, <<"NO"/utf16-little, 65/utf16-little, (Seed band 31), 1>>}`;
    add('binary_utf16_match',
        'match_utf16_head(case slot band 3 of 0 -> u0; 1 -> u1; 2 -> u2; _ -> u3 end)',
        'match_utf16_head(element((Slot band 3) + 1, Values))',
        (_, slot, seed) => {
            const t = seed & 31;
            return [20013 + t, 0, 128640 + t + 3, 0][slot & 3];
        },
        { cel: utf16Setup, otpValues: otpUtf16 });

    return { definitions, cases };
}

module.exports = { buildWorkloads };

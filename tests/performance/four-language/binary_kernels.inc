using Bytes = std::vector<std::uint8_t>;

static Bytes packet(std::uint16_t word) {
    const auto low = static_cast<std::uint8_t>(word);
    const auto high = static_cast<std::uint8_t>(word >> 8);
    return {202, 3, low, high, low, 201, 17};
}

static Word decode_packet(const Bytes& data) {
    // Observe a materialized packet before matching, as in the Rust fixture.
    const std::uint8_t* volatile input = data.data();
    const auto* bytes = input;
    if (data.size() != 7 || bytes[0] != 202 || bytes[1] != 3) return 0;
    return Word(bytes[2]) + Word(bytes[3]) * 256
        + Word(bytes[4]) * 3 + Word(bytes[5]) * 5 + Word(bytes[6]) * 7;
}

static Word binary_match(Word n, Word seed) {
    const Bytes packets[] = {packet(seed), {203, 3, 0, 0, 1, 201, 17},
                             packet(seed + 1), {202, 4, 0, 0, 1, 201, 17}};
    Word total = 0;
    for (Word i = 0; i < n; ++i) total += decode_packet(packets[(i + seed) & 3]);
    return total;
}

static Word digest_bytes(const Bytes& data) {
    Word total = data.size();
    const std::uint8_t* volatile input = data.data();
    const auto* bytes = input;
    for (Word i = 0; i < data.size(); ++i) total = mix(total, bytes[i]);
    return total;
}

static Word binary_construct(Word n, Word seed) {
    Word total = 0;
    for (Word i = 0; i < n; ++i) total = mix(total, digest_bytes(packet(i * 257 + seed)));
    return total;
}

static Word binary_append_byte(Word n, Word seed) {
    Bytes data;
    for (Word i = 0; i < n; ++i) data.push_back(static_cast<std::uint8_t>(i + seed));
    return digest_bytes(data);
}

static Word binary_append_chunk(Word n, Word seed) {
    Bytes data;
    for (Word i = 0; i < n; ++i) {
        const auto word = static_cast<std::uint16_t>(i * 257 + seed);
        const auto other = static_cast<std::uint16_t>(~word);
        const std::uint8_t chunk[] = {static_cast<std::uint8_t>(word),
                                      static_cast<std::uint8_t>(word >> 8),
                                      static_cast<std::uint8_t>(other >> 8),
                                      static_cast<std::uint8_t>(other)};
        data.insert(data.end(), chunk, chunk + 4);
    }
    return digest_bytes(data);
}

static Bytes bitfield_packet(std::uint32_t word24) {
    const auto b0 = static_cast<std::uint8_t>(word24 & 0xFFu);
    const auto b1 = static_cast<std::uint8_t>((word24 >> 8) & 0xFFu);
    const auto b2 = static_cast<std::uint8_t>((word24 >> 16) & 0xFFu);
    return {static_cast<std::uint8_t>((13u << 4) | 3u), b0, b1, b2, b0, 201, 17};
}

static Word decode_bitfield_packet(const Bytes& data) {
    const std::uint8_t* volatile input = data.data();
    const auto* bytes = input;
    if (data.size() < 4) return 0;
    const auto magic = bytes[0] >> 4;
    const auto length = static_cast<std::size_t>(bytes[0] & 0x0Fu);
    if (magic != 13 || length != 3 || data.size() != 4 + length) return 0;
    const Word word24 = Word(bytes[1]) | (Word(bytes[2]) << 8) | (Word(bytes[3]) << 16);
    return word24 + Word(bytes[4]) * 3 + Word(bytes[5]) * 5 + Word(bytes[6]) * 7;
}

static Word bitfield_match(Word n, Word seed) {
    const auto w0 = static_cast<std::uint32_t>((seed * 257) & 0xFFFFFFu);
    const auto w1 = static_cast<std::uint32_t>(((seed + 1) * 257) & 0xFFFFFFu);
    const Bytes packets[] = {bitfield_packet(w0), {0xE3, 0, 0, 0, 1, 201, 17},
                             bitfield_packet(w1), {0xD4, 0, 0, 0, 1, 201, 17}};
    Word total = 0;
    for (Word i = 0; i < n; ++i) total += decode_bitfield_packet(packets[(i + seed) & 3]);
    return total;
}

static Word bitfield_construct(Word n, Word seed) {
    Word total = 0;
    for (Word i = 0; i < n; ++i) {
        total = mix(total, digest_bytes(bitfield_packet(static_cast<std::uint32_t>((i * 65793 + seed) & 0xFFFFFFu))));
    }
    return total;
}

#define BINARY_KERNELS(X) X(binary_match) X(binary_construct) X(binary_append_byte) X(binary_append_chunk) X(bitfield_match) X(bitfield_construct)

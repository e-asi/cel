#include <chrono>
#include <cstdint>
#include <fstream>
#include <future>
#include <iostream>
#include <memory>
#include <optional>
#include <stdexcept>
#include <string>
#include <string_view>
#include <unordered_map>
#include <variant>
#include <vector>
#ifdef _WIN32
#include <winsock2.h>
#else
#include <netinet/in.h>
#include <sys/socket.h>
#include <unistd.h>
#endif

using Word = std::uint64_t;

static Word item(Word i, Word seed) { return (i * 73 + seed * 29 + (i % 13) * 11) % 257; }
static Word mix(Word total, Word value) { return (total * 33 + value) % 1000000007; }

static Word integer_branch(Word n, Word seed) {
    Word x = seed, total = 0;
    for (Word i = 0; i < n; ++i) {
        x = (x * 48271 + 1) % 65521;
        switch (x % 4) {
            case 0: total += x; break;
            case 1: total += 2 * x + 1; break;
            case 2: total += x / 3; break;
            default: total += x + 7; break;
        }
    }
    return total;
}

static Word float_accumulate(Word n, Word seed) {
    double x = 0.0;
    Word hits = 0;
    for (Word i = 0; i < n; ++i) {
        x = (i + seed) % 3 == 0 ? x + 1.25 : x * 0.5 + 0.75;
        hits += x > 2.0;
    }
    return hits;
}

static Word insertion_sort(Word n, Word seed) {
    std::vector<Word> sorted;
    for (Word i = 0; i < n; ++i) {
        const auto x = item(i, seed);
        auto pos = sorted.size();
        while (pos > 0 && sorted[pos - 1] > x) --pos;
        sorted.insert(sorted.begin() + pos, x);
    }
    Word total = 0;
    for (auto x : sorted) total = mix(total, x);
    return total;
}

static Word binary_search(Word n, Word seed) {
    std::vector<Word> values;
    for (Word i = 0; i < n; ++i) values.push_back(seed + i * 2);
    Word total = 0;
    for (Word i = 0; i < n; ++i) {
        const auto needle = seed + (i * 37 + seed) % (2 * n + 5);
        Word lo = 0, hi = n;
        while (lo < hi) {
            const auto mid = lo + (hi - lo) / 2;
            if (values[mid] < needle) lo = mid + 1;
            else hi = mid;
        }
        total = mix(total, lo < n && values[lo] == needle ? lo + 1 : 0);
    }
    return total;
}

static Word filter_map(Word n, Word seed) {
    std::vector<Word> input, output;
    for (Word i = 0; i < n; ++i) input.push_back(item(i, seed));
    for (auto x : input) if (x % 3 == 0) output.push_back(x * 3 + 1);
    Word total = 0;
    for (auto x : output) total = mix(total, x);
    return total;
}

static Word map_updates(Word n, Word seed) {
    const auto key = [seed](Word i) { return (i * 73 + seed) % 65521; };
    std::unordered_map<Word, Word> entries;
    for (Word i = 0; i < n; ++i) entries[key(i)] = i + seed;
    for (Word i = 0; i < n; i += 3) entries[key(i)] = i + 2 * seed;
    for (Word i = 0; i < n; i += 2) entries.erase(key(i));
    Word total = entries.size();
    for (Word i = 0; i < n; ++i) {
        const auto found = entries.find(key(i));
        total = mix(total, found == entries.end() ? 0 : found->second);
    }
    return total;
}

static Word indexed_update(Word n, Word seed) {
    std::vector<Word> values;
    for (Word i = 0; i < n; ++i) values.push_back(item(i, seed));
    for (Word i = 0; i < n; ++i) values[(i * 73 + seed) % n] += seed % 17 + 1;
    Word total = 0;
    for (auto value : values) total = mix(total, value);
    return total;
}

static Word text_search(Word n, Word seed) {
    std::string text;
    for (Word i = 0; i < n; ++i) text += (i + seed) % 7 == 0 ? "xyz:tag!" : "abc|def,";
    const auto found = text.find("tag!");
    const auto at = found == std::string::npos ? 0 : found + 1;
    return mix(text.size(), at + 1000000 * (text.find("missing") != std::string::npos));
}

struct Record { Word x, y; bool enabled; };
struct Failure { Word value; };

static std::variant<Word, Failure> normalize(Record row) {
    if (row.enabled) return row.x + row.y;
    return Failure{row.y + 1};
}

static Word records_result(Word n, Word seed) {
    std::vector<Record> rows;
    for (Word i = 0; i < n; ++i) rows.push_back({item(i, seed), i % 19, (i + seed) % 5 != 0});
    Word total = 0;
    for (auto row : rows) {
        const auto result = normalize(row);
        const auto success = std::get_if<Word>(&result);
        total = mix(total, success ? *success : 1024 + std::get<Failure>(result).value);
    }
    return total;
}

static Word binary_roundtrip(Word n, Word seed) {
    std::vector<std::uint8_t> data;
    for (Word i = 0; i < n; ++i) {
        const auto x = (i * 521 + seed * 29) % 65536;
        data.push_back(static_cast<std::uint8_t>(x / 256));
        data.push_back(static_cast<std::uint8_t>(x % 256));
    }
    Word total = 0;
    for (Word i = 0; i < n; ++i) total = mix(total, data[2 * i] * 256 + data[2 * i + 1]);
    return total;
}

static Word fib_pure(Word value) {
    return value < 2 ? value : fib_pure(value - 1) + fib_pure(value - 2);
}

static Word depth_walk(Word value) {
    return value == 0 ? 0 : (value * 7 + 3) % 1009 + depth_walk(value - 1);
}

static Word recursion(Word n, Word seed) {
    const Word rounds = n / 4096 + 1;
    Word total = 0;
    for (Word i = 0; i < rounds; ++i) {
        total = mix(total, fib_pure(18 + (i + seed) % 3));
        total = mix(total, depth_walk(90 + i % 9));
    }
    return total;
}

struct Cell { Word a, b, c; };

static Word alloc_churn(Word n, Word seed) {
    Word total = 0;
    std::vector<Cell> batch;
    for (Word i = 0; i < n; ++i) {
        batch.push_back({i + seed, (i * 31 + seed) % 4096, i % 97});
        if (batch.size() >= 256) {
            for (const auto &cell : batch) total = mix(total, cell.a + cell.b + cell.c);
            batch = std::vector<Cell>{};
        }
    }
    for (const auto &cell : batch) total = mix(total, cell.a + cell.b + cell.c);
    return total;
}

struct ChainNode { Word value; std::unique_ptr<ChainNode> next; };

static std::unique_ptr<ChainNode> chain_build(Word n, Word seed) {
    if (n == 0) return nullptr;
    auto node = std::make_unique<ChainNode>();
    node->value = item(n, seed);
    node->next = chain_build(n - 1, seed);
    return node;
}

static Word chain_sum(const ChainNode *node) {
    return node ? node->value + chain_sum(node->next.get()) : 0;
}

static Word list_recursion(Word n, Word seed) {
    const Word rounds = n / 64 + 1;
    Word total = 0;
    for (Word i = 0; i < rounds; ++i) {
        const auto chain = chain_build(64, seed + i);
        total = mix(total, chain_sum(chain.get()));
    }
    return total;
}

static Word bitmix(Word n, Word seed) {
    constexpr Word mask = 0xFFFFFFFFull;
    Word hash = 2166136261ull;
    std::vector<std::uint8_t> data;
    data.reserve(static_cast<std::size_t>(n) * 2);
    for (Word i = 0; i < n; ++i) {
        const Word value = (i * 2654435761ull + seed * 40503ull) % 65536;
        data.push_back(static_cast<std::uint8_t>(value >> 8));
        data.push_back(static_cast<std::uint8_t>(value & 255));
        hash = (hash ^ value) * 16777619ull;
        hash &= mask;
        hash = ((hash << 7) | (hash >> 25)) & mask;
    }
    Word total = mix(data.size(), hash);
    for (const auto byte : data) total = mix(total, byte * 31 + (total >> 3));
    return total;
}

struct Sample { Word value; bool ok; };

static std::variant<Word, Failure> validate(Sample sample) {
    if (sample.ok) return (sample.value * 3 + 1) % 1000003;
    return Failure{(sample.value * 3 + 2) % 1000003};
}

static Word ok_path(Word n, Word seed) {
    Word total = 0;
    for (Word i = 0; i < n; ++i) {
        const auto result = validate({item(i, seed), true});
        const auto success = std::get_if<Word>(&result);
        total = mix(total, success ? *success : 1024 + std::get<Failure>(result).value);
    }
    return total;
}

static Word error_path(Word n, Word seed) {
    Word total = 0;
    for (Word i = 0; i < n; ++i) {
        const auto result = validate({item(i, seed), i % 2 == 0});
        const auto success = std::get_if<Word>(&result);
        total = mix(total, success ? *success : 1024 + std::get<Failure>(result).value);
    }
    return total;
}

static Word process_case(std::string_view name) {
    if (name == "startup") return 42;
    if (name == "startup_medium") return 42;
    if (name == "startup_large") return 42;
    if (name == "file_pipeline") {
        std::vector<char> output;
        for (int i = 0; i < 4; ++i) {
            std::ifstream file("input-" + std::to_string(i) + ".bin", std::ios::binary | std::ios::ate);
            const auto length = file.tellg();
            if (length < 0) throw std::runtime_error("input length failed");
            const auto start = output.size();
            output.resize(start + static_cast<std::size_t>(length));
            file.seekg(0);
            if (!file.read(output.data() + start, length)) throw std::runtime_error("input read failed");
            output.push_back(static_cast<char>(i));
            output.push_back(static_cast<char>(255));
        }
        std::ofstream file("output.bin", std::ios::binary);
        file.write(output.data(), output.size());
        file.close();
        if (!file) throw std::runtime_error("output write failed");
        return output.size();
    }
    if (name == "worker_fanout") {
        std::vector<std::future<Word>> workers;
        for (Word seed = 37; seed < 41; ++seed)
            workers.push_back(std::async(std::launch::async, [seed] { return integer_branch(4096, seed); }));
        Word total = 0;
        for (auto &worker : workers) total = mix(total, worker.get());
        return total;
    }
    throw std::runtime_error("unknown process case");
}

static Word tcp_echo(const char *port, std::string_view payload) {
#ifdef _WIN32
    WSADATA wsa{};
    if (WSAStartup(MAKEWORD(2, 2), &wsa)) throw std::runtime_error("Winsock initialization failed");
    constexpr auto invalid = INVALID_SOCKET;
    constexpr int write_end = SD_SEND;
#else
    constexpr auto invalid = -1;
    constexpr int write_end = SHUT_WR;
#endif
    const auto socket = ::socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
    if (socket == invalid) throw std::runtime_error("socket failed");
    sockaddr_in address{};
    address.sin_family = AF_INET;
    address.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    address.sin_port = htons(static_cast<std::uint16_t>(std::stoul(port)));
    if (connect(socket, reinterpret_cast<sockaddr *>(&address), sizeof(address))) throw std::runtime_error("connect failed");
    std::size_t sent = 0;
    while (sent < payload.size()) {
        const auto count = send(socket, payload.data() + sent, static_cast<int>(payload.size() - sent), 0);
        if (count <= 0) throw std::runtime_error("send failed");
        sent += count;
    }
    if (shutdown(socket, write_end)) throw std::runtime_error("shutdown failed");
    std::string reply;
    char buffer[64];
    for (;;) {
        const auto count = recv(socket, buffer, sizeof(buffer), 0);
        if (count < 0) throw std::runtime_error("receive failed");
        if (count == 0) break;
        reply.append(buffer, count);
        if (reply.size() > payload.size()) throw std::runtime_error("echo too long");
    }
#ifdef _WIN32
    closesocket(socket);
    WSACleanup();
#else
    close(socket);
#endif
    if (reply != payload) throw std::runtime_error("incorrect echo");
    Word digest = 0;
    for (unsigned char c : reply) digest = mix(digest, c);
    return digest;
}

static Word owned_recursion(Word n, Word seed) { return list_recursion(n, seed); }

#include "scalar_kernels.inc"
#ifndef CEL_AOT_BENCH
#include "binary_kernels.inc"
#endif

#define BENCHMARK_KERNELS(X) \
    X(integer_branch) X(float_accumulate) X(insertion_sort) X(binary_search) X(filter_map) \
    X(indexed_update) X(map_updates) X(text_search) X(records_result) X(binary_roundtrip) \
    X(recursion) X(alloc_churn) X(list_recursion) X(owned_recursion) X(bitmix) X(ok_path) X(error_path)

#ifdef CEL_AOT_BENCH
#define DECLARE(name) extern "C" Word cel_##name(Word, Word);
BENCHMARK_KERNELS(DECLARE)
SCALAR_KERNELS(DECLARE)
#undef DECLARE
#define KERNEL_ENTRY(name) {#name, cel_##name},
#else
#define KERNEL_ENTRY(name) {#name, name},
#endif

int main(int argc, char **argv) {
    if (argc == 4 && std::string_view(argv[1]) == "tcp_echo") {
        std::cout << tcp_echo(argv[2], argv[3]) << '\n';
        return 0;
    }
    if (argc == 2) {
        std::cout << process_case(argv[1]) << '\n';
        return 0;
    }
    if (argc != 8 || std::string_view(argv[1]) != "micro") return 2;
    using Kernel = Word (*)(Word, Word);
    const std::unordered_map<std::string_view, Kernel> kernels{
        BENCHMARK_KERNELS(KERNEL_ENTRY)
        SCALAR_KERNELS(KERNEL_ENTRY)
#ifndef CEL_AOT_BENCH
        BINARY_KERNELS(KERNEL_ENTRY)
#endif
    };
    const auto kernel = kernels.at(argv[2]);
    const auto n = std::stoull(argv[3]), seed = std::stoull(argv[4]), batch = std::stoull(argv[5]);
    const auto warmup = std::stoull(argv[6]), samples = std::stoull(argv[7]);
    for (Word trial = 0; trial < warmup + samples; ++trial) {
        Word digest = 0;
        const auto start = std::chrono::steady_clock::now();
        for (Word invocation = 0; invocation < batch; ++invocation) {
            // Every invocation observes a runtime input and contributes to the checked digest.
            const volatile Word input_seed = seed + invocation % 23;
            digest = mix(digest, kernel(n, input_seed));
        }
        const auto elapsed = std::chrono::duration_cast<std::chrono::nanoseconds>(std::chrono::steady_clock::now() - start).count();
        std::cout << trial << ',' << elapsed << ',' << digest << ",0,0\n";
    }
}

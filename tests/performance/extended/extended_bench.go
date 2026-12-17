package main

import (
	"bytes"
	"compress/zlib"
	"crypto/hmac"
	"crypto/sha256"
	"encoding/json"
	"fmt"
	"hash/crc32"
	"io"
	"os"
	"regexp"
	"sort"
	"strconv"
	"time"
)

const mod = 1_000_000_007

func mix(total, value uint64) uint64 {
	return (total*33 + value) % mod
}

func fpMatmulHash(n, seed uint64) uint64 {
	nu := int(n)
	size := nu * nu
	a := make([]float64, size)
	b := make([]float64, size)
	va := 0.25
	vb := 0.5
	for i := 0; i < size; i++ {
		if (uint64(i)+seed)%2 == 0 {
			va += 0.125
		} else {
			va += 0.25
		}
		if va >= 8.0 {
			va -= 8.0
		}
		if (uint64(i)+seed)%3 == 0 {
			vb += 0.25
		} else {
			vb += 0.125
		}
		if vb >= 8.0 {
			vb -= 8.0
		}
		a[i] = va
		b[i] = vb
	}
	var hits uint64
	for r := 0; r < nu; r++ {
		rowOff := r * nu
		for c := 0; c < nu; c++ {
			sum := 0.0
			for k := 0; k < nu; k++ {
				sum += a[rowOff+k] * b[k*nu+c]
			}
			if sum > 300.0 {
				hits++
			}
		}
	}
	return hits
}

func respParser(n, seed uint64) uint64 {
	frame := []byte("*3\r\n$3\r\nSET\r\n$5\r\nkey01\r\n$8\r\nvalue123\r\n")
	flen := len(frame)
	total := seed % mod
	for iter := uint64(0); iter < n; iter++ {
		pos := 0
		if pos < flen && frame[pos] == '*' {
			pos++
			var argc uint64
			for pos < flen && frame[pos] != '\r' {
				argc = argc*10 + uint64(frame[pos]-'0')
				pos++
			}
			pos += 2
			for a := uint64(0); a < argc; a++ {
				if pos < flen && frame[pos] == '$' {
					pos++
					blen := 0
					for pos < flen && frame[pos] != '\r' {
						blen = blen*10 + int(frame[pos]-'0')
						pos++
					}
					pos += 2
					for j := 0; j < blen; j++ {
						if pos < flen {
							total = mix(total, uint64(frame[pos]))
							pos++
						}
					}
					pos += 2
				}
			}
		}
	}
	return total
}

func largeMapCowIter(n, seed uint64) uint64 {
	m := make(map[uint64]uint64, n)
	for i := uint64(0); i < n; i++ {
		m[i] = (i*13 + seed) % 65521
	}
	snap := make(map[uint64]uint64, len(m))
	for k, v := range m {
		snap[k] = v
	}
	for j := uint64(0); j < n; j++ {
		k := (j*29 + seed) % n
		prev := m[k]
		m[k] = (prev + j + 7) % 65521
	}
	var total uint64
	for q := uint64(0); q < n; q++ {
		v1 := snap[q]
		v2 := m[q]
		total = mix(total, (v1+v2)%65521)
	}
	return total
}

func largeBinaryChunkConcat(n, seed uint64) uint64 {
	buf := make([]byte, 0, n*4)
	for i := uint64(0); i < n; i++ {
		buf = append(buf,
			byte((i+seed)&255),
			byte((i*3+seed)&255),
			byte((i*7+seed)&255),
			byte((i*11+seed)&255),
		)
	}
	total := uint64(len(buf))
	for _, b := range buf {
		total = mix(total, uint64(b))
	}
	return total
}

func codecsZlibRoundtrip(n, seed uint64) uint64 {
	raw := bytes.Repeat([]byte("cel-zlib-bench-payload-0123456789-abcdef-0123456789-abcdef-0123456789-abcdef-"), 16)
	total := seed % mod
	var compBuf bytes.Buffer
	var decompBuf bytes.Buffer
	zw := zlib.NewWriter(&compBuf)
	var zr io.ReadCloser
	for i := uint64(0); i < n; i++ {
		compBuf.Reset()
		zw.Reset(&compBuf)
		_, _ = zw.Write(raw)
		_ = zw.Close()

		rdr := bytes.NewReader(compBuf.Bytes())
		var err error
		if zr == nil {
			zr, err = zlib.NewReader(rdr)
		} else {
			err = zr.(zlib.Resetter).Reset(rdr, nil)
		}
		if err != nil {
			panic(err)
		}
		decompBuf.Reset()
		_, _ = io.Copy(&decompBuf, zr)
		_ = zr.Close()
		total = mix(total, uint64(crc32.ChecksumIEEE(decompBuf.Bytes())))
	}
	return total
}

func codecsCryptoSha256(n, seed uint64) uint64 {
	key := []byte("cel-bench-hmac-secret-key-2026")
	msg := []byte("cel-crypto-bench-message-payload-0123456789-abcdefghijklmnopqrstuvwxyz")
	total := seed % mod
	for i := uint64(0); i < n; i++ {
		d := sha256.Sum256(msg)
		mac := hmac.New(sha256.New, key)
		_, _ = mac.Write(msg)
		m := mac.Sum(nil)
		total = mix(total, uint64(d[0])+uint64(m[0]))
	}
	return total
}

func codecsReMatch(n, seed uint64) uint64 {
	subj := []byte("2026-12-16T01:23:45Z INFO http_server req_id=987654 status=200 latency_ms=12")
	re := regexp.MustCompile(`[0-9]+`)
	repl := []byte("N")
	total := seed % mod
	for i := uint64(0); i < n; i++ {
		out := re.ReplaceAll(subj, repl)
		total = mix(total, uint64(len(out)))
	}
	return total
}

func codecsJsonParse(n, seed uint64) uint64 {
	payload := []byte(`{"service":"cel-gateway","ok":true,"status":200,"tags":["actor","jit","ets"],"metrics":{"p50":12,"p99":48,"qps":125000}}`)
	total := seed % mod
	for i := uint64(0); i < n; i++ {
		var doc map[string]any
		if err := json.Unmarshal(payload, &doc); err != nil {
			panic(err)
		}
		var hit uint64
		if len(doc) > 0 {
			hit = 1
		}
		total = mix(total, hit)
	}
	return total
}

// Actor Ring: NumActors goroutines passing a token Hops times
func actorRing(numActors int, hops uint64) uint64 {
	chans := make([]chan int64, numActors)
	for i := 0; i < numActors; i++ {
		chans[i] = make(chan int64, 1)
	}
	done := make(chan uint64, 1)
	for i := 1; i < numActors; i++ {
		in := chans[i]
		out := chans[(i+1)%numActors]
		go func() {
			for v := range in {
				if v < 0 {
					out <- v
					return
				}
				if v == 0 {
					done <- 0
					return
				}
				out <- v - 1
			}
		}()
	}
	// Master owns chans[0] and sends to chans[1]
	chans[1] <- int64(hops)
	for {
		select {
		case res := <-done:
			// Tear down ring goroutines cleanly
			for i := 1; i < numActors; i++ {
				close(chans[i])
			}
			return res
		case v := <-chans[0]:
			if v == 0 {
				for i := 1; i < numActors; i++ {
					close(chans[i])
				}
				return 0
			}
			chans[1] <- v - 1
		}
	}
}

// Actor Mesh: K receiver goroutines + K sender goroutines each sending Rounds messages to all K receivers
func actorMesh(k int, rounds uint64) uint64 {
	inboxes := make([]chan uint64, k)
	for i := 0; i < k; i++ {
		inboxes[i] = make(chan uint64, 256)
	}
	done := make(chan uint64, k)
	totalExpected := uint64(k) * rounds
	for i := 0; i < k; i++ {
		ch := inboxes[i]
		go func() {
			var sum uint64
			for rem := totalExpected; rem > 0; rem-- {
				sum += <-ch
			}
			done <- sum
		}()
	}
	for s := 0; s < k; s++ {
		go func() {
			for r := uint64(1); r <= rounds; r++ {
				for t := 0; t < k; t++ {
					inboxes[t] <- r
				}
			}
		}()
	}
	var acc uint64
	for i := 0; i < k; i++ {
		acc += <-done
	}
	return acc
}

var sink uint64

func bench(name string, n uint64, reps int, fn func() uint64) {
	sink ^= fn()
	times := make([]float64, reps)
	var checksum uint64
	for i := 0; i < reps; i++ {
		t0 := time.Now()
		checksum = fn()
		times[i] = float64(time.Since(t0).Nanoseconds()) / 1e6
		sink ^= checksum
	}
	sort.Float64s(times)
	med := times[len(times)/2]
	fmt.Printf("{\"lang\":\"go\",\"kernel\":\"%s\",\"n\":%d,\"median_ms\":%.4f,\"checksum\":%d}\n", name, n, med, checksum)
}

func main() {
	reps := 5
	quick := false
	for _, arg := range os.Args[1:] {
		if arg == "--quick" || arg == "quick" {
			quick = true
		} else if v, err := strconv.Atoi(arg); err == nil && v > 0 {
			reps = v
		}
	}
	matN, respN, mapN, binN := uint64(48), uint64(10000), uint64(8192), uint64(32768)
	zlibN, crypN, reN := uint64(200), uint64(2000), uint64(2000)
	ringHops, meshRounds := uint64(200000), uint64(500)
	if quick {
		matN, respN, mapN, binN = 24, 2000, 2048, 4096
		zlibN, crypN, reN = 50, 500, 500
		ringHops, meshRounds = 50000, 200
	}
	bench("fp_matmul_hash", matN, reps, func() uint64 { return fpMatmulHash(matN, 7) })
	bench("resp_parser", respN, reps, func() uint64 { return respParser(respN, 7) })
	bench("large_map_cow_iter", mapN, reps, func() uint64 { return largeMapCowIter(mapN, 7) })
	bench("large_binary_chunk_concat", binN, reps, func() uint64 { return largeBinaryChunkConcat(binN, 7) })
	bench("codecs_zlib_roundtrip", zlibN, reps, func() uint64 { return codecsZlibRoundtrip(zlibN, 7) })
	bench("codecs_crypto_sha256", crypN, reps, func() uint64 { return codecsCryptoSha256(crypN, 7) })
	bench("codecs_re_match", reN, reps, func() uint64 { return codecsReMatch(reN, 7) })
	bench("codecs_json_parse", reN, reps, func() uint64 { return codecsJsonParse(reN, 7) })
	bench("actor_ring_1000", ringHops, reps, func() uint64 { return actorRing(1000, ringHops) })
	bench("actor_mesh_32", 32*32*meshRounds, reps, func() uint64 { return actorMesh(32, meshRounds) })
}

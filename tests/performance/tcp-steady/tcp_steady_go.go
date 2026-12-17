package main

import (
	"bytes"
	"encoding/binary"
	"fmt"
	"io"
	"net"
	"os"
	"sort"
	"sync"
	"sync/atomic"
	"time"
)

var payload = []byte("cel-steady-tcp-echo-benchmark-payload-0123456789-abcdefghijklm!\n")

func verifyAndDigest(buf []byte) uint64 {
	if !bytes.Equal(buf, payload) {
		panic("echo payload mismatch")
	}
	head := uint64(binary.LittleEndian.Uint32(buf[0:4]))
	tail := uint64(binary.LittleEndian.Uint32(buf[60:64]))
	return head + tail
}

func startEchoServer(expectedConns int) (string, *sync.WaitGroup) {
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		panic(err)
	}
	var wg sync.WaitGroup
	wg.Add(1)
	go func() {
		defer wg.Done()
		defer ln.Close()
		var connWg sync.WaitGroup
		for i := 0; i < expectedConns; i++ {
			c, err := ln.Accept()
			if err != nil {
				panic(err)
			}
			if tc, ok := c.(*net.TCPConn); ok {
				_ = tc.SetNoDelay(true)
			}
			connWg.Add(1)
			go func(conn net.Conn) {
				defer connWg.Done()
				defer conn.Close()
				var buf [64]byte
				for {
					n, err := conn.Read(buf[:])
					if n > 0 {
						if _, werr := conn.Write(buf[:n]); werr != nil {
							return
						}
					}
					if err != nil {
						return
					}
				}
			}(c)
		}
		connWg.Wait()
	}()
	return ln.Addr().String(), &wg
}

func median(v []float64) float64 {
	sort.Float64s(v)
	return v[len(v)/2]
}

func benchRTT(iters, reps int) {
	addr, serverWg := startEchoServer(1)
	conn, err := net.Dial("tcp", addr)
	if err != nil {
		panic(err)
	}
	if tc, ok := conn.(*net.TCPConn); ok {
		_ = tc.SetNoDelay(true)
	}
	var buf [64]byte

	for i := 0; i < 1000; i++ {
		if _, err := conn.Write(payload); err != nil {
			panic(err)
		}
		if _, err := io.ReadFull(conn, buf[:]); err != nil {
			panic(err)
		}
		_ = verifyAndDigest(buf[:])
	}

	samples := make([]float64, 0, reps)
	var checksum uint64
	for r := 0; r < reps; r++ {
		var total uint64
		t0 := time.Now()
		for i := 0; i < iters; i++ {
			if _, err := conn.Write(payload); err != nil {
				panic(err)
			}
			if _, err := io.ReadFull(conn, buf[:]); err != nil {
				panic(err)
			}
			total += verifyAndDigest(buf[:])
		}
		samples = append(samples, float64(time.Since(t0).Nanoseconds())/1e6)
		checksum = total
	}
	_ = conn.Close()
	serverWg.Wait()
	fmt.Printf("{\"lang\":\"go\",\"kernel\":\"tcp_rtt_1conn\",\"n\":%d,\"median_ms\":%.4f,\"checksum\":%d}\n",
		iters, median(samples), checksum)
}

func benchConcurrent(conns, itersPerConn, reps int) {
	addr, serverWg := startEchoServer(conns)
	clients := make([]net.Conn, conns)
	for i := 0; i < conns; i++ {
		c, err := net.Dial("tcp", addr)
		if err != nil {
			panic(err)
		}
		if tc, ok := c.(*net.TCPConn); ok {
			_ = tc.SetNoDelay(true)
		}
		clients[i] = c
	}

	runRound := func() (float64, uint64) {
		var total atomic.Uint64
		var wg sync.WaitGroup
		wg.Add(conns)
		t0 := time.Now()
		for i := 0; i < conns; i++ {
			go func(conn net.Conn) {
				defer wg.Done()
				var buf [64]byte
				var local uint64
				for j := 0; j < itersPerConn; j++ {
					if _, err := conn.Write(payload); err != nil {
						panic(err)
					}
					if _, err := io.ReadFull(conn, buf[:]); err != nil {
						panic(err)
					}
					local += verifyAndDigest(buf[:])
				}
				total.Add(local)
			}(clients[i])
		}
		wg.Wait()
		return float64(time.Since(t0).Nanoseconds()) / 1e6, total.Load()
	}

	// Warmup
	_, _ = runRound()

	samples := make([]float64, 0, reps)
	var checksum uint64
	for r := 0; r < reps; r++ {
		ms, sum := runRound()
		samples = append(samples, ms)
		checksum = sum
	}
	for _, c := range clients {
		_ = c.Close()
	}
	serverWg.Wait()
	fmt.Printf("{\"lang\":\"go\",\"kernel\":\"tcp_conc_64conn\",\"n\":%d,\"median_ms\":%.4f,\"checksum\":%d}\n",
		conns*itersPerConn, median(samples), checksum)
}

func main() {
	quick := false
	for _, a := range os.Args[1:] {
		if a == "--quick" {
			quick = true
		}
	}
	reps := 5
	rttIters := 20000
	concIters := 1000
	if quick {
		reps = 3
		rttIters = 5000
		concIters = 250
	}
	benchRTT(rttIters, reps)
	benchConcurrent(64, concIters, reps)
}

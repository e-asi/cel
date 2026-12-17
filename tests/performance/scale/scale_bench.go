package main

import (
	"encoding/binary"
	"fmt"
	"hash/fnv"
	"os"
	"regexp"
	"runtime"
	"container/heap"
	"sort"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"
)

func readRSSBytes() uint64 {
	if data, err := os.ReadFile("/proc/self/statm"); err == nil {
		fields := strings.Fields(string(data))
		if len(fields) >= 2 {
			if pages, err := strconv.ParseUint(fields[1], 10, 64); err == nil {
				return pages * uint64(os.Getpagesize())
			}
		}
	}
	var ms runtime.MemStats
	runtime.ReadMemStats(&ms)
	return ms.Sys
}

func percentileNs(sorted []uint64, num, den int) uint64 {
	if len(sorted) == 0 {
		return 0
	}
	idx := ((len(sorted) - 1) * num) / den
	return sorted[idx]
}

func emitJSONL(scenario string, workers int, ops uint64, elapsedMs float64, p50Ns, p99Ns, rssBytes uint64, slopeRatio, rssReclaimRatio *float64) {
	mops := 0.0
	if elapsedMs > 0 {
		mops = float64(ops) / (elapsedMs * 1000.0)
	}
	slopeStr := "null"
	if slopeRatio != nil {
		slopeStr = fmt.Sprintf("%.4f", *slopeRatio)
	}
	reclaimStr := "null"
	if rssReclaimRatio != nil {
		reclaimStr = fmt.Sprintf("%.4f", *rssReclaimRatio)
	}
	fmt.Printf(
		"{\"scenario\":\"%s\",\"backend\":\"go\",\"workers\":%d,\"ops\":%d,\"elapsed_ms\":%.3f,\"p50_ns\":%d,\"p99_ns\":%d,\"mops\":%.4f,\"rss_bytes\":%d,\"working_set_bytes\":%d,\"slope_ratio\":%s,\"rss_reclaim_ratio\":%s}\n",
		scenario, workers, ops, elapsedMs, p50Ns, p99Ns, mops, rssBytes, rssBytes, slopeStr, reclaimStr,
	)
}

func benchActorDirectoryCumulativeSpawn(quick bool, workers int) {
	waves, perWave := 35, 10_000
	if quick {
		waves, perWave = 27, 10_000
	}
	type shard struct {
		mu sync.Mutex
		m  map[uint64]chan struct{}
	}
	var shards [16]shard
	for i := range shards {
		shards[i].m = make(map[uint64]chan struct{}, perWave/16+16)
	}
	waveNs := make([]uint64, 0, waves)
	var nextID uint64 = 1
	totalStart := time.Now()
	for w := 0; w < waves; w++ {
		wStart := time.Now()
		ids := make([]uint64, 0, perWave)
		var wg sync.WaitGroup
		wg.Add(perWave)
		for i := 0; i < perWave; i++ {
			id := nextID
			nextID++
			stop := make(chan struct{})
			s := &shards[id&15]
			s.mu.Lock()
			s.m[id] = stop
			s.mu.Unlock()
			go func(ch chan struct{}) {
				defer wg.Done()
				<-ch
			}(stop)
			ids = append(ids, id)
		}
		for _, id := range ids {
			s := &shards[id&15]
			s.mu.Lock()
			ch := s.m[id]
			delete(s.m, id)
			s.mu.Unlock()
			close(ch)
		}
		wg.Wait()
		waveNs = append(waveNs, uint64(time.Since(wStart).Nanoseconds()))
	}
	elapsedMs := float64(time.Since(totalStart).Nanoseconds()) / 1e6
	first := float64(max(waveNs[0], 1))
	last := float64(max(waveNs[len(waveNs)-1], 1))
	slope := last / first
	perOp := make([]uint64, len(waveNs))
	for i, ns := range waveNs {
		perOp[i] = ns / uint64(perWave)
	}
	sort.Slice(perOp, func(i, j int) bool { return perOp[i] < perOp[j] })
	emitJSONL("actor_directory_cumulative_spawn", workers, uint64(waves*perWave), elapsedMs,
		percentileNs(perOp, 50, 100), percentileNs(perOp, 99, 100), readRSSBytes(), &slope, nil)
}

func benchActorMassExitReap(quick bool, workers int) {
	count := 20_000
	if quick {
		count = 4_000
	}
	stops := make([]chan struct{}, count)
	var wg sync.WaitGroup
	wg.Add(count)
	for i := 0; i < count; i++ {
		ch := make(chan struct{})
		stops[i] = ch
		go func(c chan struct{}) {
			defer wg.Done()
			<-c
		}(ch)
	}
	samples := make([]uint64, 0, count/64+1)
	start := time.Now()
	for i := 0; i < count; i += 64 {
		end := min(i+64, count)
		cStart := time.Now()
		for j := i; j < end; j++ {
			close(stops[j])
		}
		samples = append(samples, uint64(time.Since(cStart).Nanoseconds())/uint64(end-i))
	}
	wg.Wait()
	elapsedMs := float64(time.Since(start).Nanoseconds()) / 1e6
	sort.Slice(samples, func(i, j int) bool { return samples[i] < samples[j] })
	emitJSONL("actor_mass_exit_reap_no_pg", workers, uint64(count), elapsedMs,
		percentileNs(samples, 50, 100), percentileNs(samples, 99, 100), readRSSBytes(), nil, nil)

	// With process-group (pg) registration & O(groups_joined) retire on exit.
	const pgGroups = 64
	var pgMu sync.Mutex
	groups := make([]map[int]struct{}, pgGroups)
	for g := 0; g < pgGroups; g++ {
		groups[g] = make(map[int]struct{}, count/pgGroups+1)
	}
	memberGroup := make([]int, count)
	stopsPG := make([]chan struct{}, count)
	var wgPG sync.WaitGroup
	wgPG.Add(count)
	for i := 0; i < count; i++ {
		g := i % pgGroups
		memberGroup[i] = g
		groups[g][i] = struct{}{}
		ch := make(chan struct{})
		stopsPG[i] = ch
		go func(id int, c chan struct{}) {
			defer func() {
				pgMu.Lock()
				delete(groups[memberGroup[id]], id)
				pgMu.Unlock()
				wgPG.Done()
			}()
			<-c
		}(i, ch)
	}
	samplesPG := make([]uint64, 0, count/64+1)
	startPG := time.Now()
	for i := 0; i < count; i += 64 {
		end := min(i+64, count)
		cStart := time.Now()
		for j := i; j < end; j++ {
			close(stopsPG[j])
		}
		samplesPG = append(samplesPG, uint64(time.Since(cStart).Nanoseconds())/uint64(end-i))
	}
	wgPG.Wait()
	elapsedPGMs := float64(time.Since(startPG).Nanoseconds()) / 1e6
	sort.Slice(samplesPG, func(i, j int) bool { return samplesPG[i] < samplesPG[j] })
	emitJSONL("actor_mass_exit_reap_with_pg", workers, uint64(count), elapsedPGMs,
		percentileNs(samplesPG, 50, 100), percentileNs(samplesPG, 99, 100), readRSSBytes(), nil, nil)
}

func benchActorIdleReclaimRSS(quick bool, workers int) {
	count := 8_000
	if quick {
		count = 1_000
	}
	bufs := make([][]byte, count)
	for i := 0; i < count; i++ {
		bufs[i] = make([]byte, 4096)
		bufs[i][0] = byte(i)
	}
	rssBefore := readRSSBytes()
	start := time.Now()
	pageNs := make([]uint64, 0, count/64+1)
	for i := 0; i < count; i += 64 {
		pStart := time.Now()
		end := min(i+64, count)
		for j := i; j < end; j++ {
			bufs[j] = nil
		}
		pageNs = append(pageNs, uint64(time.Since(pStart).Nanoseconds()))
	}
	runtime.GC()
	elapsedMs := float64(time.Since(start).Nanoseconds()) / 1e6
	rssAfter := readRSSBytes()
	reclaim := 0.0
	if rssBefore > 0 && rssBefore >= rssAfter {
		reclaim = float64(rssBefore-rssAfter) / float64(rssBefore)
	}
	sort.Slice(pageNs, func(i, j int) bool { return pageNs[i] < pageNs[j] })
	emitJSONL("actor_idle_reclaim_rss", workers, uint64(count), elapsedMs,
		percentileNs(pageNs, 50, 100), percentileNs(pageNs, 99, 100), rssAfter, nil, &reclaim)
}

func benchContainerOrderedMapCowSlope(quick bool) {
	sizes := []int{2048, 4096, 8192, 16384}
	if quick {
		sizes = []int{2048, 4096, 8192}
	}
	const insertsPerSize = 40
	perSizeNs := make([]uint64, 0, len(sizes))
	allSamples := make([]uint64, 0, len(sizes)*insertsPerSize)
	totalStart := time.Now()
	for _, n := range sizes {
		base := make(map[uint64]uint64, n)
		for i := 0; i < n; i++ {
			base[uint64(i)] = uint64(i * 3)
		}
		// Persistent immutable snapshot semantics in Go requires cloning the map before mutating.
		cloned := make(map[uint64]uint64, len(base)+insertsPerSize)
		sizeSamples := make([]uint64, 0, insertsPerSize)
		for j := 0; j < insertsPerSize; j++ {
			t0 := time.Now()
			if j == 0 {
				for k, v := range base {
					cloned[k] = v
				}
			}
			cloned[uint64(n+j)] = uint64(j)
			dt := uint64(time.Since(t0).Nanoseconds())
			sizeSamples = append(sizeSamples, dt)
			allSamples = append(allSamples, dt)
		}
		sort.Slice(sizeSamples, func(i, j int) bool { return sizeSamples[i] < sizeSamples[j] })
		perSizeNs = append(perSizeNs, percentileNs(sizeSamples, 50, 100))
		if len(base) != n || len(cloned) != n+insertsPerSize {
			panic("cow map invariant mismatch")
		}
	}
	elapsedMs := float64(time.Since(totalStart).Nanoseconds()) / 1e6
	first := float64(max(perSizeNs[0], 1))
	last := float64(max(perSizeNs[len(perSizeNs)-1], 1))
	slope := last / first
	sort.Slice(allSamples, func(i, j int) bool { return allSamples[i] < allSamples[j] })
	emitJSONL("container_ordered_map_cow_slope", 1, uint64(len(sizes)*insertsPerSize), elapsedMs,
		percentileNs(allSamples, 50, 100), percentileNs(allSamples, 99, 100), readRSSBytes(), &slope, nil)
}

func benchTableScaleExt(quick bool, workers int) {
	// 1) CacheTable concurrent byte-scaled eviction
	{
		opsPerThread := 10_000
		if quick {
			opsPerThread = 2_000
		}
		type entry struct {
			k uint64
			v []byte
		}
		type shard struct {
			mu    sync.Mutex
			m     map[uint64]int
			ring  []entry
			bytes int
		}
		const maxShardBytes = (256 * 1024) / 16
		var shards [16]shard
		for i := range shards {
			shards[i].m = make(map[uint64]int, 256)
		}
		start := time.Now()
		var wg sync.WaitGroup
		latSlices := make([][]uint64, workers)
		wg.Add(workers)
		for t := 0; t < workers; t++ {
			go func(tid int) {
				defer wg.Done()
				local := make([]uint64, 0, opsPerThread/16)
				small := make([]byte, 64)
				large := make([]byte, 4096)
				for i := 0; i < opsPerThread; i++ {
					k := (uint64(tid) << 32) | uint64(i)
					val := small
					if i%16 == 0 {
						val = large
					}
					t0 := time.Now()
					s := &shards[(k^(k>>16))&15]
					s.mu.Lock()
					for s.bytes+len(val) > maxShardBytes && len(s.ring) > 0 {
						old := s.ring[0]
						s.ring = s.ring[1:]
						delete(s.m, old.k)
						s.bytes -= len(old.v)
					}
					cp := append([]byte(nil), val...)
					s.ring = append(s.ring, entry{k: k, v: cp})
					s.m[k] = len(s.ring) - 1
					s.bytes += len(cp)
					s.mu.Unlock()
					if i%16 == 0 {
						local = append(local, uint64(time.Since(t0).Nanoseconds()))
					}
				}
				latSlices[tid] = local
			}(t)
		}
		wg.Wait()
		elapsedMs := float64(time.Since(start).Nanoseconds()) / 1e6
		var all []uint64
		for _, s := range latSlices {
			all = append(all, s...)
		}
		sort.Slice(all, func(i, j int) bool { return all[i] < all[j] })
		emitJSONL("table_cache_byte_eviction", workers, uint64(workers*opsPerThread), elapsedMs,
			percentileNs(all, 50, 100), percentileNs(all, 99, 100), readRSSBytes(), nil, nil)
	}

	// 2) OrderedSet 4-table interleaved walks
	{
		rowsPerTable := 4_000
		if quick {
			rowsPerTable = 1_000
		}
		type ordTable struct {
			mu   sync.RWMutex
			keys [][8]byte
		}
		tables := make([]*ordTable, 4)
		for ti := 0; ti < 4; ti++ {
			tbl := &ordTable{keys: make([][8]byte, rowsPerTable)}
			for i := 0; i < rowsPerTable; i++ {
				binary.BigEndian.PutUint64(tbl.keys[i][:], uint64(ti*100_000+i))
			}
			tables[ti] = tbl
		}
		start := time.Now()
		var wg sync.WaitGroup
		latSlices := make([][]uint64, workers)
		wg.Add(workers)
		for t := 0; t < workers; t++ {
			go func(tid int) {
				defer wg.Done()
				var cursors [4]int
				local := make([]uint64, 0, rowsPerTable/8)
				for step := 0; step < rowsPerTable; step++ {
					t0 := time.Now()
					for ti := 0; ti < 4; ti++ {
						tables[ti].mu.RLock()
						idx := cursors[ti]
						if idx < len(tables[ti].keys) {
							_ = tables[ti].keys[idx]
							cursors[ti] = idx + 1
						}
						tables[ti].mu.RUnlock()
					}
					if step%8 == 0 {
						local = append(local, uint64(time.Since(t0).Nanoseconds())/4)
					}
				}
				latSlices[tid] = local
			}(t)
		}
		wg.Wait()
		elapsedMs := float64(time.Since(start).Nanoseconds()) / 1e6
		var all []uint64
		for _, s := range latSlices {
			all = append(all, s...)
		}
		sort.Slice(all, func(i, j int) bool { return all[i] < all[j] })
		emitJSONL("table_ordered_set_4slot_walk", workers, uint64(workers*rowsPerTable*4), elapsedMs,
			percentileNs(all, 50, 100), percentileNs(all, 99, 100), readRSSBytes(), nil, nil)
	}

	// 3) DuplicateBag hot-key indexed delete_object
	{
		nItems := 20_000
		if quick {
			nItems = 4_000
		}
		distinct := nItems / 4
		items := make([]string, 0, nItems)
		idx := make(map[string][]int, distinct)
		for i := 0; i < nItems; i++ {
			v := fmt.Sprintf("obj-%05d", i%distinct)
			pos := len(items)
			items = append(items, v)
			idx[v] = append(idx[v], pos)
		}
		samples := make([]uint64, 0, distinct)
		start := time.Now()
		for i := 0; i < distinct; i++ {
			v := fmt.Sprintf("obj-%05d", i)
			t0 := time.Now()
			positions := idx[v]
			delete(idx, v)
			if len(positions) != 4 {
				panic("expected 4 copies")
			}
			// swap-remove in strictly descending index order
			sort.Ints(positions)
			for j := len(positions) - 1; j >= 0; j-- {
				p := positions[j]
				last := len(items) - 1
				if p != last {
					moved := items[last]
					items[p] = moved
					if list, ok := idx[moved]; ok {
						for k := range list {
							if list[k] == last {
								list[k] = p
								break
							}
						}
					}
				}
				items = items[:last]
			}
			samples = append(samples, uint64(time.Since(t0).Nanoseconds()))
		}
		elapsedMs := float64(time.Since(start).Nanoseconds()) / 1e6
		sort.Slice(samples, func(i, j int) bool { return samples[i] < samples[j] })
		emitJSONL("table_duplicate_bag_hot_delete", 1, uint64(distinct), elapsedMs,
			percentileNs(samples, 50, 100), percentileNs(samples, 99, 100), readRSSBytes(), nil, nil)
	}
}

func benchRegexShardedLRUConcurrency(quick bool, workers int) {
	distinctPatterns, rounds := 1024, 8
	if quick {
		distinctPatterns, rounds = 640, 2
	}
	type pair struct{ pat, subj string }
	patterns := make([]pair, distinctPatterns)
	for i := 0; i < distinctPatterns; i++ {
		patterns[i] = pair{
			pat:  fmt.Sprintf(`^req_%d_([0-9]+)$`, i),
			subj: fmt.Sprintf("req_%d_12345", i),
		}
	}
	const (
		totalCap  = 2048
		numShards = 16
		shardCap  = totalCap / numShards
	)
	type reEntry struct {
		key string
		re  *regexp.Regexp
		ref atomic.Bool
	}
	type shard struct {
		mu   sync.RWMutex
		m    map[string]int
		list []reEntry
		hand int
	}
	var shards [numShards]shard
	for i := range shards {
		shards[i].m = make(map[string]int, shardCap)
		shards[i].list = make([]reEntry, 0, shardCap)
	}
	getOrCompile := func(pat string) *regexp.Regexp {
		h := fnv.New32a()
		_, _ = h.Write([]byte(pat))
		s := &shards[h.Sum32()&(numShards-1)]
		s.mu.RLock()
		if idx, ok := s.m[pat]; ok {
			e := &s.list[idx]
			if !e.ref.Load() {
				e.ref.Store(true)
			}
			re := e.re
			s.mu.RUnlock()
			return re
		}
		s.mu.RUnlock()
		compiled := regexp.MustCompile(pat)
		s.mu.Lock()
		if idx, ok := s.m[pat]; ok {
			s.list[idx].ref.Store(true)
			re := s.list[idx].re
			s.mu.Unlock()
			return re
		}
		for len(s.list) >= shardCap {
			if s.hand >= len(s.list) {
				s.hand = 0
			}
			if s.list[s.hand].ref.Swap(false) {
				s.hand++
				continue
			}
			evicted := s.hand
			last := len(s.list) - 1
			delete(s.m, s.list[evicted].key)
			if evicted < last {
				moved := &s.list[last]
				s.list[evicted].key = moved.key
				s.list[evicted].re = moved.re
				s.list[evicted].ref.Store(moved.ref.Load())
				s.m[moved.key] = evicted
			}
			s.list = s.list[:last]
		}
		s.m[pat] = len(s.list)
		s.list = append(s.list, reEntry{key: pat, re: compiled})
		s.list[len(s.list)-1].ref.Store(true)
		s.mu.Unlock()
		return compiled
	}
	start := time.Now()
	var wg sync.WaitGroup
	latSlices := make([][]uint64, workers)
	wg.Add(workers)
	for t := 0; t < workers; t++ {
		go func(tid int) {
			defer wg.Done()
			local := make([]uint64, 0, distinctPatterns*rounds/8)
			for r := 0; r < rounds; r++ {
				for i := 0; i < distinctPatterns; i++ {
					p := patterns[(i+tid*97+r*13)%distinctPatterns]
					t0 := time.Now()
					re := getOrCompile(p.pat)
					loc := re.FindStringIndex(p.subj)
					if len(loc) != 2 {
						panic("regex mismatch")
					}
					if i%8 == 0 {
						local = append(local, uint64(time.Since(t0).Nanoseconds()))
					}
				}
			}
			latSlices[tid] = local
		}(t)
	}
	wg.Wait()
	elapsedMs := float64(time.Since(start).Nanoseconds()) / 1e6
	var all []uint64
	for _, s := range latSlices {
		all = append(all, s...)
	}
	sort.Slice(all, func(i, j int) bool { return all[i] < all[j] })
	emitJSONL("regex_sharded_lru_concurrency", workers, uint64(workers*distinctPatterns*rounds), elapsedMs,
		percentileNs(all, 50, 100), percentileNs(all, 99, 100), readRSSBytes(), nil, nil)
}


type timerItem struct {
	deadline time.Time
	id       uint64
}
type timerHeap []timerItem

func (h timerHeap) Len() int           { return len(h) }
func (h timerHeap) Less(i, j int) bool { return h[i].deadline.Before(h[j].deadline) }
func (h timerHeap) Swap(i, j int)      { h[i], h[j] = h[j], h[i] }
func (h *timerHeap) Push(x any)        { *h = append(*h, x.(timerItem)) }
func (h *timerHeap) Pop() any {
	old := *h
	n := len(old)
	item := old[n-1]
	*h = old[:n-1]
	return item
}

func benchTimerWheelLongHorizonAndShrink(quick bool) {
	burst := 100000
	if quick {
		burst = 20000
	}
	var h timerHeap
	heap.Init(&h)
	origin := time.Now()

	start := time.Now()
	latencies := make([]uint64, 0, burst/8+16)
	for i := 0; i < burst; i++ {
		var delay time.Duration
		switch i % 100 {
		case 0:
			delay = 72 * time.Hour
		case 1:
			delay = 24 * time.Hour
		case 2:
			delay = 6 * time.Hour
		default:
			delay = time.Duration(10+(i%2000)) * time.Millisecond
		}
		t0 := time.Now()
		heap.Push(&h, timerItem{deadline: origin.Add(delay), id: uint64(i)})
		if i%8 == 0 {
			latencies = append(latencies, uint64(time.Since(t0).Nanoseconds()))
		}
	}
	rssPeak := readRSSBytes()
	fired := 0
	horizon := origin.Add(73 * time.Hour)
	for h.Len() > 0 && !h[0].deadline.After(horizon) {
		_ = heap.Pop(&h)
		fired++
	}
	if fired != burst {
		panic("timer burst mismatch")
	}
	h = nil
	runtime.GC()
	elapsedMs := float64(time.Since(start).Nanoseconds()) / 1e6
	rssAfter := readRSSBytes()
	var reclaim *float64
	if rssPeak > 0 {
		r := 0.0
		if rssPeak >= rssAfter {
			r = float64(rssPeak-rssAfter) / float64(rssPeak)
		}
		reclaim = &r
	}
	sort.Slice(latencies, func(i, j int) bool { return latencies[i] < latencies[j] })
	emitJSONL("timer_wheel_long_horizon_and_shrink", 1, uint64(burst*2), elapsedMs,
		percentileNs(latencies, 50, 100), percentileNs(latencies, 99, 100), rssAfter, nil, reclaim)
}

func main() {
	quick := false
	workers := 4
	args := os.Args[1:]
	for i := 0; i < len(args); i++ {
		switch args[i] {
		case "--quick":
			quick = true
		case "--workers":
			if i+1 < len(args) {
				i++
				if v, err := strconv.Atoi(args[i]); err == nil && v > 0 {
					workers = v
				}
			}
		}
	}
	runtime.GOMAXPROCS(workers)
	benchActorDirectoryCumulativeSpawn(quick, workers)
	benchActorMassExitReap(quick, workers)
	benchActorIdleReclaimRSS(quick, workers)
	benchContainerOrderedMapCowSlope(quick)
	benchTableScaleExt(quick, workers)
	benchRegexShardedLRUConcurrency(quick, workers)
	benchTimerWheelLongHorizonAndShrink(quick)
}

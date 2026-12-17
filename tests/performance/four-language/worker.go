package main

import (
	"bytes"
	"encoding/binary"
	"fmt"
	"io"
	"net"
	"os"
	"strconv"
	"sync"
	"time"
)

const mod = 1_000_000_007

var benchSink uint64

func item(i, seed uint64) uint64 {
	return (i*73 + seed*29 + (i%13)*11) % 257
}

func mix(total, value uint64) uint64 {
	return (total*33 + value) % mod
}

func b2u(b bool) uint64 {
	if b {
		return 1
	}
	return 0
}

func integerBranch(n, seed uint64) uint64 {
	x := seed
	var total uint64
	for i := uint64(0); i < n; i++ {
		x = (x*48271 + 1) % 65521
		switch x % 4 {
		case 0:
			total += x
		case 1:
			total += 2*x + 1
		case 2:
			total += x / 3
		default:
			total += x + 7
		}
	}
	return total
}

func floatAccumulate(n, seed uint64) uint64 {
	x := 0.0
	var hits uint64
	for i := uint64(0); i < n; i++ {
		if (i+seed)%3 == 0 {
			x = x + 1.25
		} else {
			x = x*0.5 + 0.75
		}
		if x > 2.0 {
			hits++
		}
	}
	return hits
}

func insertionSort(n, seed uint64) uint64 {
	sorted := make([]uint64, 0, n)
	for i := uint64(0); i < n; i++ {
		x := item(i, seed)
		pos := len(sorted)
		for pos > 0 && sorted[pos-1] > x {
			pos--
		}
		sorted = append(sorted, 0)
		copy(sorted[pos+1:], sorted[pos:])
		sorted[pos] = x
	}
	var total uint64
	for _, v := range sorted {
		total = mix(total, v)
	}
	return total
}

func binarySearch(n, seed uint64) uint64 {
	values := make([]uint64, n)
	for i := uint64(0); i < n; i++ {
		values[i] = seed + i*2
	}
	var total uint64
	for i := uint64(0); i < n; i++ {
		needle := seed + (i*37+seed)%(2*n+5)
		lo, hi := 0, len(values)
		for lo < hi {
			mid := lo + (hi-lo)/2
			if values[mid] < needle {
				lo = mid + 1
			} else {
				hi = mid
			}
		}
		var hit uint64
		if lo < len(values) && values[lo] == needle {
			hit = uint64(lo) + 1
		}
		total = mix(total, hit)
	}
	return total
}

func filterMap(n, seed uint64) uint64 {
	input := make([]uint64, n)
	for i := uint64(0); i < n; i++ {
		input[i] = item(i, seed)
	}
	output := make([]uint64, 0, n/3+1)
	for _, x := range input {
		if x%3 == 0 {
			output = append(output, x*3+1)
		}
	}
	var total uint64
	for _, x := range output {
		total = mix(total, x)
	}
	return total
}

func mapUpdates(n, seed uint64) uint64 {
	key := func(i uint64) uint64 { return (i*73 + seed) % 65521 }
	entries := make(map[uint64]uint64)
	for i := uint64(0); i < n; i++ {
		entries[key(i)] = i + seed
	}
	for i := uint64(0); i < n; i += 3 {
		entries[key(i)] = i + 2*seed
	}
	for i := uint64(0); i < n; i += 2 {
		delete(entries, key(i))
	}
	total := uint64(len(entries))
	for i := uint64(0); i < n; i++ {
		total = mix(total, entries[key(i)])
	}
	return total
}

func indexedUpdate(n, seed uint64) uint64 {
	values := make([]uint64, n)
	for i := uint64(0); i < n; i++ {
		values[i] = item(i, seed)
	}
	delta := seed%17 + 1
	for i := uint64(0); i < n; i++ {
		idx := (i*73 + seed) % n
		values[idx] += delta
	}
	var total uint64
	for _, v := range values {
		total = mix(total, v)
	}
	return total
}

func textSearch(n, seed uint64) uint64 {
	buf := make([]byte, 0, n*8)
	for i := uint64(0); i < n; i++ {
		if (i+seed)%7 == 0 {
			buf = append(buf, "xyz:tag!"...)
		} else {
			buf = append(buf, "abc|def,"...)
		}
	}
	idx := bytes.Index(buf, []byte("tag!"))
	var at uint64
	if idx >= 0 {
		at = uint64(idx) + 1
	}
	var missing uint64
	if bytes.Contains(buf, []byte("missing")) {
		missing = 1_000_000
	}
	return mix(uint64(len(buf)), at+missing)
}

type record struct {
	x       uint64
	y       uint64
	enabled bool
}

func normalize(entry record) (uint64, bool) {
	if entry.enabled {
		return entry.x + entry.y, true
	}
	return entry.y + 1, false
}

func recordsResult(n, seed uint64) uint64 {
	rows := make([]record, n)
	for i := uint64(0); i < n; i++ {
		rows[i] = record{
			x:       item(i, seed),
			y:       i % 19,
			enabled: (i+seed)%5 != 0,
		}
	}
	var total uint64
	for _, row := range rows {
		v, ok := normalize(row)
		if !ok {
			v = 1024 + v
		}
		total = mix(total, v)
	}
	return total
}

func binaryRoundtrip(n, seed uint64) uint64 {
	data := make([]byte, 0, n*2)
	for i := uint64(0); i < n; i++ {
		val := uint16((i*521 + seed*29) % 65536)
		data = append(data, byte(val>>8), byte(val))
	}
	var total uint64
	for i := 0; i+1 < len(data); i += 2 {
		v := uint64(binary.BigEndian.Uint16(data[i : i+2]))
		total = mix(total, v)
	}
	return total
}

func fibPure(v uint64) uint64 {
	if v < 2 {
		return v
	}
	return fibPure(v-1) + fibPure(v-2)
}

func depthWalk(v uint64) uint64 {
	if v == 0 {
		return 0
	}
	return (v*7+3)%1009 + depthWalk(v-1)
}

func recursion(n, seed uint64) uint64 {
	rounds := n/4096 + 1
	var total uint64
	for i := uint64(0); i < rounds; i++ {
		total = mix(total, fibPure(18+(i+seed)%3))
		total = mix(total, depthWalk(90+i%9))
	}
	return total
}

type cell struct {
	a, b, c uint64
}

func allocChurn(n, seed uint64) uint64 {
	var total uint64
	var batch []cell
	for i := uint64(0); i < n; i++ {
		batch = append(batch, cell{
			a: i + seed,
			b: (i*31 + seed) % 4096,
			c: i % 97,
		})
		if len(batch) >= 256 {
			for _, c := range batch {
				total = mix(total, c.a+c.b+c.c)
			}
			batch = nil
		}
	}
	for _, c := range batch {
		total = mix(total, c.a+c.b+c.c)
	}
	return total
}

type chainNode struct {
	value uint64
	rest  *chainNode
}

func chainBuild(n, seed uint64) *chainNode {
	if n == 0 {
		return nil
	}
	return &chainNode{value: item(n, seed), rest: chainBuild(n-1, seed)}
}

func chainSum(c *chainNode) uint64 {
	if c == nil {
		return 0
	}
	return c.value + chainSum(c.rest)
}

func listRecursion(n, seed uint64) uint64 {
	rounds := n/64 + 1
	var total uint64
	for i := uint64(0); i < rounds; i++ {
		total = mix(total, chainSum(chainBuild(64, seed+i)))
	}
	return total
}

func bitmix(n, seed uint64) uint64 {
	const mask uint64 = 0xFFFF_FFFF
	var hash uint64 = 2_166_136_261
	data := make([]byte, 0, n*2)
	for i := uint64(0); i < n; i++ {
		val := (i*2654435761 + seed*40503) % 65536
		data = append(data, byte(val>>8), byte(val&255))
		hash = (hash ^ val) * 16777619
		hash &= mask
		hash = ((hash << 7) | (hash >> 25)) & mask
	}
	total := mix(uint64(len(data)), hash)
	for _, b := range data {
		total = mix(total, uint64(b)*31+(total>>3))
	}
	return total
}

func validate(value uint64, ok bool) (uint64, bool) {
	if ok {
		return (value*3 + 1) % 1_000_003, true
	}
	return (value*3 + 2) % 1_000_003, false
}

func okPath(n, seed uint64) uint64 {
	var total uint64
	for i := uint64(0); i < n; i++ {
		v, ok := validate(item(i, seed), true)
		if ok {
			total = mix(total, v)
		} else {
			total = mix(total, 1024+v)
		}
	}
	return total
}

func errorPath(n, seed uint64) uint64 {
	var total uint64
	for i := uint64(0); i < n; i++ {
		v, ok := validate(item(i, seed), i%2 == 0)
		if ok {
			total = mix(total, v)
		} else {
			total = mix(total, 1024+v)
		}
	}
	return total
}

// --- Binary kernels ---

func makePacket(word uint16) []byte {
	low := byte(word)
	high := byte(word >> 8)
	return []byte{202, 3, low, high, low, 201, 17}
}

func decodePacket(data []byte) uint64 {
	if len(data) == 7 && data[0] == 202 && data[1] == 3 {
		w := uint64(binary.LittleEndian.Uint16(data[2:4]))
		return w + uint64(data[4])*3 + uint64(data[5])*5 + uint64(data[6])*7
	}
	return 0
}

func binaryMatch(n, seed uint64) uint64 {
	packets := [4][]byte{
		makePacket(uint16(seed)),
		{203, 3, 0, 0, 1, 201, 17},
		makePacket(uint16(seed + 1)),
		{202, 4, 0, 0, 1, 201, 17},
	}
	var sum uint64
	for i := uint64(0); i < n; i++ {
		sum += decodePacket(packets[(i+seed)&3])
	}
	return sum
}

func digestBytes(data []byte) uint64 {
	sum := uint64(len(data))
	for _, b := range data {
		sum = mix(sum, uint64(b))
	}
	return sum
}

func binaryConstruct(n, seed uint64) uint64 {
	var sum uint64
	for i := uint64(0); i < n; i++ {
		data := makePacket(uint16(i*257 + seed))
		sum = mix(sum, digestBytes(data))
	}
	return sum
}

func binaryAppendByte(n, seed uint64) uint64 {
	var data []byte
	for i := uint64(0); i < n; i++ {
		data = append(data, byte(i+seed))
	}
	return digestBytes(data)
}

func binaryAppendChunk(n, seed uint64) uint64 {
	var data []byte
	for i := uint64(0); i < n; i++ {
		word := uint16(i*257 + seed)
		low := byte(word)
		high := byte(word >> 8)
		inv := ^word
		otherHigh := byte(inv >> 8)
		otherLow := byte(inv)
		data = append(data, low, high, otherHigh, otherLow)
	}
	return digestBytes(data)
}

// --- Scalar & branch kernels ---

func opIntAdd(n, seed uint64) uint64 {
	state, total := seed&65535, uint64(0)
	for i := uint64(0); i < n; i++ {
		state = (state*5 + 1) & 65535
		x, y := state, ((i+seed)&63)+1
		total += x + y
	}
	return total
}

func opIntSub(n, seed uint64) uint64 {
	state, total := seed&65535, uint64(0)
	for i := uint64(0); i < n; i++ {
		state = (state*5 + 1) & 65535
		x, y := state, ((i+seed)&63)+1
		total += (x | 65536) - y
	}
	return total
}

func opIntMul(n, seed uint64) uint64 {
	state, total := seed&65535, uint64(0)
	for i := uint64(0); i < n; i++ {
		state = (state*5 + 1) & 65535
		x, y := state, ((i+seed)&63)+1
		total += x * y
	}
	return total
}

func opIntDiv(n, seed uint64) uint64 {
	state, total := seed&65535, uint64(0)
	for i := uint64(0); i < n; i++ {
		state = (state*5 + 1) & 65535
		x, y := state, ((i+seed)&63)+1
		total += x / y
	}
	return total
}

func opIntRem(n, seed uint64) uint64 {
	state, total := seed&65535, uint64(0)
	for i := uint64(0); i < n; i++ {
		state = (state*5 + 1) & 65535
		x, y := state, ((i+seed)&63)+1
		total += x % y
	}
	return total
}

func opBitAnd(n, seed uint64) uint64 {
	state, total := seed&65535, uint64(0)
	for i := uint64(0); i < n; i++ {
		state = (state*5 + 1) & 65535
		x, y := state, ((i+seed)&63)+1
		total += x & y
	}
	return total
}

func opBitOr(n, seed uint64) uint64 {
	state, total := seed&65535, uint64(0)
	for i := uint64(0); i < n; i++ {
		state = (state*5 + 1) & 65535
		x, y := state, ((i+seed)&63)+1
		total += x | y
	}
	return total
}

func opBitXor(n, seed uint64) uint64 {
	state, total := seed&65535, uint64(0)
	for i := uint64(0); i < n; i++ {
		state = (state*5 + 1) & 65535
		x, y := state, ((i+seed)&63)+1
		total += x ^ y
	}
	return total
}

func opBitNot(n, seed uint64) uint64 {
	state, total := seed&65535, uint64(0)
	for i := uint64(0); i < n; i++ {
		state = (state*5 + 1) & 65535
		x := state
		total += (^x) & 65535
	}
	return total
}

func opShiftLeft(n, seed uint64) uint64 {
	state, total := seed&65535, uint64(0)
	for i := uint64(0); i < n; i++ {
		state = (state*5 + 1) & 65535
		x, y := state, ((i+seed)&63)+1
		total += x << (y & 7)
	}
	return total
}

func opShiftRight(n, seed uint64) uint64 {
	state, total := seed&65535, uint64(0)
	for i := uint64(0); i < n; i++ {
		state = (state*5 + 1) & 65535
		x, y := state, ((i+seed)&63)+1
		total += x >> (y & 7)
	}
	return total
}

func opCompareEq(n, seed uint64) uint64 {
	state, total := seed&65535, uint64(0)
	for i := uint64(0); i < n; i++ {
		state = (state*5 + 1) & 65535
		x, y := state, ((i+seed)&63)+1
		total += b2u((x & 63) == y)
	}
	return total
}

func opCompareNe(n, seed uint64) uint64 {
	state, total := seed&65535, uint64(0)
	for i := uint64(0); i < n; i++ {
		state = (state*5 + 1) & 65535
		x, y := state, ((i+seed)&63)+1
		total += b2u((x & 63) != y)
	}
	return total
}

func opCompareLt(n, seed uint64) uint64 {
	state, total := seed&65535, uint64(0)
	for i := uint64(0); i < n; i++ {
		state = (state*5 + 1) & 65535
		x, y := state, ((i+seed)&63)+1
		total += b2u((x & 63) < y)
	}
	return total
}

func opCompareLe(n, seed uint64) uint64 {
	state, total := seed&65535, uint64(0)
	for i := uint64(0); i < n; i++ {
		state = (state*5 + 1) & 65535
		x, y := state, ((i+seed)&63)+1
		total += b2u((x & 63) <= y)
	}
	return total
}

func opCompareGt(n, seed uint64) uint64 {
	state, total := seed&65535, uint64(0)
	for i := uint64(0); i < n; i++ {
		state = (state*5 + 1) & 65535
		x, y := state, ((i+seed)&63)+1
		total += b2u((x & 63) > y)
	}
	return total
}

func opCompareGe(n, seed uint64) uint64 {
	state, total := seed&65535, uint64(0)
	for i := uint64(0); i < n; i++ {
		state = (state*5 + 1) & 65535
		x, y := state, ((i+seed)&63)+1
		total += b2u((x & 63) >= y)
	}
	return total
}

func opLogicAnd(n, seed uint64) uint64 {
	state, total := seed&65535, uint64(0)
	for i := uint64(0); i < n; i++ {
		state = (state*5 + 1) & 65535
		x, y := state, ((i+seed)&63)+1
		total += b2u((x&1) == 0 && (y&2) != 0)
	}
	return total
}

func opLogicOr(n, seed uint64) uint64 {
	state, total := seed&65535, uint64(0)
	for i := uint64(0); i < n; i++ {
		state = (state*5 + 1) & 65535
		x, y := state, ((i+seed)&63)+1
		total += b2u((x&1) == 0 || (y&2) != 0)
	}
	return total
}

func opLogicNot(n, seed uint64) uint64 {
	state, total := seed&65535, uint64(0)
	for i := uint64(0); i < n; i++ {
		state = (state*5 + 1) & 65535
		x := state
		total += b2u(!((x & 1) == 0))
	}
	return total
}

func branchIfPredictable(n, seed uint64) uint64 {
	state, total := seed&65535, uint64(0)
	for i := uint64(0); i < n; i++ {
		state = (state*5 + 1) & 65535
		x, y := state, ((i+seed)&63)+1
		if (x & 255) != 0 {
			total += x + y
		} else {
			total += x ^ y
		}
	}
	return total
}

func branchIfAlternating(n, seed uint64) uint64 {
	state, total := seed&65535, uint64(0)
	for i := uint64(0); i < n; i++ {
		state = (state*5 + 1) & 65535
		x, y := state, ((i+seed)&63)+1
		if (i & 1) == 0 {
			total += x + y
		} else {
			total += x ^ y
		}
	}
	return total
}

func branchIfMixed(n, seed uint64) uint64 {
	state, total := seed&65535, uint64(0)
	for i := uint64(0); i < n; i++ {
		state = (state*5 + 1) & 65535
		x, y := state, ((i+seed)&63)+1
		if (x & 32768) == 0 {
			total += x + y
		} else {
			total += x ^ y
		}
	}
	return total
}

func branchCaseLiteral(n, seed uint64) uint64 {
	state, total := seed&65535, uint64(0)
	for i := uint64(0); i < n; i++ {
		state = (state*5 + 1) & 65535
		x, y := state, ((i+seed)&63)+1
		switch x >> 14 {
		case 0:
			total += x + y
		case 1:
			total += x ^ y
		case 2:
			total += x | y
		default:
			total += x & y
		}
	}
	return total
}

func branchCaseGuard(n, seed uint64) uint64 {
	state, total := seed&65535, uint64(0)
	for i := uint64(0); i < n; i++ {
		state = (state*5 + 1) & 65535
		x, y := state, ((i+seed)&63)+1
		if (x & 63) < y {
			total += x + y
		} else {
			total += x ^ y
		}
	}
	return total
}

func branchIfChain(n, seed uint64) uint64 {
	state, total := seed&65535, uint64(0)
	for i := uint64(0); i < n; i++ {
		state = (state*5 + 1) & 65535
		x, y := state, ((i+seed)&63)+1
		if x < 16384 {
			total += x + y
		} else if x < 32768 {
			total += x ^ y
		} else if x < 49152 {
			total += x | y
		} else {
			total += x & y
		}
	}
	return total
}

func branchMatchOption(n, seed uint64) uint64 {
	state, total := seed&65535, uint64(0)
	for i := uint64(0); i < n; i++ {
		state = (state*5 + 1) & 65535
		x, y := state, ((i+seed)&63)+1
		if (x & 1) == 0 {
			total += x + y
		} else {
			total += y
		}
	}
	return total
}

func opFloatAdd(n, seed uint64) uint64 {
	x, total := 0.0, uint64(0)
	for i := uint64(0); i < n; i++ {
		x += 0.25
		if x == 8.0 {
			x = 0.0
		}
		y := 2.0
		if ((i + seed) & 1) == 0 {
			y = 0.5
		}
		total += b2u((x + y) > 2.5)
	}
	return total
}

func opFloatSub(n, seed uint64) uint64 {
	x, total := 0.0, uint64(0)
	for i := uint64(0); i < n; i++ {
		x += 0.25
		if x == 8.0 {
			x = 0.0
		}
		y := 2.0
		if ((i + seed) & 1) == 0 {
			y = 0.5
		}
		total += b2u((x - y) > 2.5)
	}
	return total
}

func opFloatMul(n, seed uint64) uint64 {
	x, total := 0.0, uint64(0)
	for i := uint64(0); i < n; i++ {
		x += 0.25
		if x == 8.0 {
			x = 0.0
		}
		y := 2.0
		if ((i + seed) & 1) == 0 {
			y = 0.5
		}
		total += b2u((x * y) > 2.5)
	}
	return total
}

func opFloatDiv(n, seed uint64) uint64 {
	x, total := 0.0, uint64(0)
	for i := uint64(0); i < n; i++ {
		x += 0.25
		if x == 8.0 {
			x = 0.0
		}
		y := 2.0
		if ((i + seed) & 1) == 0 {
			y = 0.5
		}
		total += b2u((x / y) > 2.5)
	}
	return total
}

func opFloatNeg(n, seed uint64) uint64 {
	x, total := 0.0, uint64(0)
	for i := uint64(0); i < n; i++ {
		x += 0.25
		if x == 8.0 {
			x = 0.0
		}
		total += b2u((-x) > -2.5)
	}
	return total
}

func opFloatCompare(n, seed uint64) uint64 {
	x, total := 0.0, uint64(0)
	for i := uint64(0); i < n; i++ {
		x += 0.25
		if x == 8.0 {
			x = 0.0
		}
		y := 2.0
		if ((i + seed) & 1) == 0 {
			y = 0.5
		}
		total += b2u(x > y)
	}
	return total
}

var kernels = map[string]func(uint64, uint64) uint64{
	"integer_branch":        integerBranch,
	"float_accumulate":      floatAccumulate,
	"insertion_sort":        insertionSort,
	"binary_search":         binarySearch,
	"filter_map":            filterMap,
	"indexed_update":        indexedUpdate,
	"map_updates":           mapUpdates,
	"text_search":           textSearch,
	"records_result":        recordsResult,
	"binary_roundtrip":      binaryRoundtrip,
	"recursion":             recursion,
	"alloc_churn":           allocChurn,
	"list_recursion":        listRecursion,
	"owned_recursion":       listRecursion,
	"bitmix":                bitmix,
	"ok_path":               okPath,
	"error_path":            errorPath,
	"binary_match":          binaryMatch,
	"binary_construct":      binaryConstruct,
	"binary_append_byte":    binaryAppendByte,
	"binary_append_chunk":   binaryAppendChunk,
	"op_int_add":            opIntAdd,
	"op_int_sub":            opIntSub,
	"op_int_mul":            opIntMul,
	"op_int_div":            opIntDiv,
	"op_int_rem":            opIntRem,
	"op_bit_and":            opBitAnd,
	"op_bit_or":             opBitOr,
	"op_bit_xor":            opBitXor,
	"op_bit_not":            opBitNot,
	"op_shift_left":         opShiftLeft,
	"op_shift_right":        opShiftRight,
	"op_compare_eq":         opCompareEq,
	"op_compare_ne":         opCompareNe,
	"op_compare_lt":         opCompareLt,
	"op_compare_le":         opCompareLe,
	"op_compare_gt":         opCompareGt,
	"op_compare_ge":         opCompareGe,
	"op_logic_and":          opLogicAnd,
	"op_logic_or":           opLogicOr,
	"op_logic_not":          opLogicNot,
	"branch_if_predictable": branchIfPredictable,
	"branch_if_alternating": branchIfAlternating,
	"branch_if_mixed":       branchIfMixed,
	"branch_case_literal":   branchCaseLiteral,
	"branch_case_guard":     branchCaseGuard,
	"branch_if_chain":       branchIfChain,
	"branch_match_option":   branchMatchOption,
	"branch_multi_clause":   branchCaseLiteral,
	"op_float_add":          opFloatAdd,
	"op_float_sub":          opFloatSub,
	"op_float_mul":          opFloatMul,
	"op_float_div":          opFloatDiv,
	"op_float_neg":          opFloatNeg,
	"op_float_compare":      opFloatCompare,
}

func mustU64(s string) uint64 {
	v, err := strconv.ParseUint(s, 10, 64)
	if err != nil {
		panic(err)
	}
	return v
}

func runProcessCase(name string) uint64 {
	switch name {
	case "startup", "startup_medium", "startup_large":
		return 42
	case "file_pipeline":
		var out []byte
		for idx := byte(0); idx < 4; idx++ {
			b, err := os.ReadFile(fmt.Sprintf("input-%d.bin", idx))
			if err != nil {
				panic(err)
			}
			out = append(out, b...)
			out = append(out, idx, 255)
		}
		if err := os.WriteFile("output.bin", out, 0o644); err != nil {
			panic(err)
		}
		return uint64(len(out))
	case "worker_fanout":
		var results [4]uint64
		var wg sync.WaitGroup
		wg.Add(4)
		for idx := 0; idx < 4; idx++ {
			seed := uint64(37 + idx)
			go func(i int, s uint64) {
				defer wg.Done()
				results[i] = integerBranch(4096, s)
			}(idx, seed)
		}
		wg.Wait()
		var total uint64
		for _, r := range results {
			total = mix(total, r)
		}
		return total
	default:
		panic("unknown process case: " + name)
	}
}

func runTCPEcho(port, payloadStr string) uint64 {
	payload := []byte(payloadStr)
	conn, err := net.DialTimeout("tcp", "127.0.0.1:"+port, 5*time.Second)
	if err != nil {
		panic(err)
	}
	defer conn.Close()
	_ = conn.SetDeadline(time.Now().Add(5 * time.Second))
	if _, err := conn.Write(payload); err != nil {
		panic(err)
	}
	if tc, ok := conn.(*net.TCPConn); ok {
		if err := tc.CloseWrite(); err != nil {
			panic(err)
		}
	}
	reply, err := io.ReadAll(io.LimitReader(conn, 1025))
	if err != nil {
		panic(err)
	}
	if !bytes.Equal(reply, payload) {
		panic("tcp echo mismatch")
	}
	var digest uint64
	for _, b := range reply {
		digest = mix(digest, uint64(b))
	}
	return digest
}

func main() {
	args := os.Args[1:]
	if len(args) == 0 {
		panic("missing command")
	}
	switch args[0] {
	case "micro":
		if len(args) != 7 {
			panic("expected micro CASE SIZE SEED BATCH WARMUP SAMPLES")
		}
		fn, ok := kernels[args[1]]
		if !ok {
			panic("unknown kernel: " + args[1])
		}
		n := mustU64(args[2])
		seed := mustU64(args[3])
		batch := mustU64(args[4])
		warmup := mustU64(args[5])
		samples := mustU64(args[6])
		for trial := uint64(0); trial < warmup+samples; trial++ {
			var digest uint64
			start := time.Now()
			for inv := uint64(0); inv < batch; inv++ {
				res := fn(n, seed+inv%23)
				benchSink = res
				digest = (digest*33 + res) % mod
			}
			elapsed := time.Since(start).Nanoseconds()
			if elapsed <= 0 {
				elapsed = 1
			}
			fmt.Printf("%d,%d,%d,0,0\n", trial, elapsed, digest)
		}
	case "tcp_echo":
		fmt.Println(runTCPEcho(args[1], args[2]))
	default:
		fmt.Println(runProcessCase(args[0]))
	}
}

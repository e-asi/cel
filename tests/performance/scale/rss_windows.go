//go:build windows

package main

import (
	"syscall"
	"unsafe"
)

type processMemoryCounters struct {
	cb                         uint32
	pageFaultCount             uint32
	peakWorkingSetSize         uintptr
	workingSetSize             uintptr
	quotaPeakPagedPoolUsage    uintptr
	quotaPagedPoolUsage        uintptr
	quotaPeakNonPagedPoolUsage uintptr
	quotaNonPagedPoolUsage     uintptr
	pagefileUsage              uintptr
	peakPagefileUsage          uintptr
}

var (
	modKernel32               = syscall.NewLazyDLL("kernel32.dll")
	procGetCurrentProcess     = modKernel32.NewProc("GetCurrentProcess")
	procK32GetProcessMemInfo  = modKernel32.NewProc("K32GetProcessMemoryInfo")
)

func readRSSBytes() uint64 {
	handle, _, _ := procGetCurrentProcess.Call()
	var counters processMemoryCounters
	counters.cb = uint32(unsafe.Sizeof(counters))
	r1, _, _ := procK32GetProcessMemInfo.Call(
		handle,
		uintptr(unsafe.Pointer(&counters)),
		uintptr(counters.cb),
	)
	if r1 != 0 {
		return uint64(counters.workingSetSize)
	}
	return 0
}

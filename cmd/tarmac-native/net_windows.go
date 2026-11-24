//go:build windows

package main

import (
	"unsafe"

	"golang.org/x/sys/windows"
)

var (
	modIphlpapi     = windows.NewLazySystemDLL("iphlpapi.dll")
	procGetIfTable2 = modIphlpapi.NewProc("GetIfTable2")
)

// MIB_IF_TABLE2 matches netioapi.h (NumEntries followed by 8-byte aligned MIB_IF_ROW2 entries).
type mibIfTable2 struct {
	NumEntries uint32
	Table      [1]windows.MibIfRow2
}

func (windowsSystem) net() (netCounters, error) {
	var table *mibIfTable2
	r0, _, _ := procGetIfTable2.Call(uintptr(unsafe.Pointer(&table)))
	if r0 != 0 {
		return netCounters{}, windows.Errno(r0)
	}
	if table == nil {
		return netCounters{}, nil
	}
	defer windows.FreeMibTable(unsafe.Pointer(table))
	rows := unsafe.Slice(&table.Table[0], table.NumEntries)
	var total netCounters
	for i := range rows {
		row := &rows[i]
		item := netInterface{
			Hardware:    row.InterfaceAndOperStatusFlags&flagHardwareInterface != 0,
			Filter:      row.InterfaceAndOperStatusFlags&flagFilterInterface != 0,
			Type:        row.Type,
			Alias:       windows.UTF16ToString(row.Alias[:]),
			Description: windows.UTF16ToString(row.Description[:]),
			InOctets:    row.InOctets,
			OutOctets:   row.OutOctets,
		}
		if !isPhysicalNet(item) {
			continue
		}
		total.Rx += item.InOctets
		total.Tx += item.OutOctets
	}
	return total, nil
}

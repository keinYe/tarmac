package main

import "strings"

const (
	ifTypeSoftwareLoopback = 24
	ifTypeTunnel           = 131
	flagHardwareInterface  = 1 << 0
	flagFilterInterface    = 1 << 1
)

type netCounters struct {
	Rx uint64 `json:"rx"`
	Tx uint64 `json:"tx"`
}

type netInterface struct {
	Hardware    bool
	Filter      bool
	Type        uint32
	Alias       string
	Description string
	InOctets    uint64
	OutOctets   uint64
}

var virtualNetKeywords = []string{
	"vethernet",
	"loopback",
	"hyper-v virtual",
	"wsl",
	"wireguard",
	"tailscale",
	"zerotier",
	"tap-windows",
	"wintun",
	"vmware",
	"virtualbox",
	"vboxnet",
	"npcap",
	"teredo",
	"isatap",
}

// isPhysicalNet keeps hardware interfaces and excludes NDIS filter layers, loopback,
// tunnels, and known virtual adapters so traffic is not double-counted.
func isPhysicalNet(item netInterface) bool {
	if !item.Hardware || item.Filter {
		return false
	}
	if item.Type == ifTypeSoftwareLoopback || item.Type == ifTypeTunnel {
		return false
	}
	alias := strings.ToLower(item.Alias)
	desc := strings.ToLower(item.Description)
	for _, kw := range virtualNetKeywords {
		if strings.Contains(alias, kw) || strings.Contains(desc, kw) {
			return false
		}
	}
	return true
}

func sumNetInterfaces(items []netInterface) netCounters {
	var total netCounters
	for _, item := range items {
		if !isPhysicalNet(item) {
			continue
		}
		total.Rx += item.InOctets
		total.Tx += item.OutOctets
	}
	return total
}

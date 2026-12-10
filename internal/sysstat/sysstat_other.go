//go:build !linux

package sysstat

type Stats struct {
	CPU       float64
	Mem       float64
	DiskFree  int64
	DiskTotal int64
	UpBps     int64
	DownBps   int64
}

type Collector struct{}

func (c *Collector) Sample() Stats { return Stats{} }

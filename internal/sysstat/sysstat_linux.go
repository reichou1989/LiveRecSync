//go:build linux

package sysstat

import (
	"os"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"time"
)

type Stats struct {
	CPU       float64
	Mem       float64
	DiskFree  int64
	DiskTotal int64
	UpBps     int64
	DownBps   int64
}

type Collector struct {
	mu         sync.Mutex
	prevTotal  uint64
	prevIdle   uint64
	prevRx     uint64
	prevTx     uint64
	prevAt     time.Time
}

func (c *Collector) Sample() Stats {
	c.mu.Lock()
	defer c.mu.Unlock()
	var s Stats

	if b, err := os.ReadFile("/proc/stat"); err == nil {
		lines := strings.SplitN(string(b), "\n", 2)
		f := strings.Fields(lines[0])
		if len(f) >= 5 {
			var total, idle uint64
			for i, v := range f[1:] {
				n, _ := strconv.ParseUint(v, 10, 64)
				total += n
				if i == 3 {
					idle = n
				}
			}
			if c.prevTotal > 0 && total > c.prevTotal {
				dt := total - c.prevTotal
				di := idle - c.prevIdle
				if dt > 0 {
					s.CPU = float64(dt-di) * 100 / float64(dt)
				}
			}
			c.prevTotal, c.prevIdle = total, idle
		}
	}

	if b, err := os.ReadFile("/proc/meminfo"); err == nil {
		var total, avail uint64
		for _, line := range strings.Split(string(b), "\n") {
			f := strings.Fields(line)
			if len(f) < 2 {
				continue
			}
			v, _ := strconv.ParseUint(f[1], 10, 64)
			switch f[0] {
			case "MemTotal:":
				total = v
			case "MemAvailable:":
				avail = v
			}
		}
		if total > 0 {
			s.Mem = float64(total-avail) * 100 / float64(total)
		}
	}

	if b, err := os.ReadFile("/proc/net/dev"); err == nil {
		var rx, tx uint64
		for _, line := range strings.Split(string(b), "\n") {
			i := strings.Index(line, ":")
			if i < 0 {
				continue
			}
			f := strings.Fields(line[i+1:])
			if len(f) < 9 {
				continue
			}
			r, _ := strconv.ParseUint(f[0], 10, 64)
			t, _ := strconv.ParseUint(f[8], 10, 64)
			rx += r
			tx += t
		}
		now := time.Now()
		if !c.prevAt.IsZero() {
			sec := now.Sub(c.prevAt).Seconds()
			if sec > 0.5 {
				s.DownBps = int64(float64(rx-c.prevRx) / sec)
				s.UpBps = int64(float64(tx-c.prevTx) / sec)
			}
		}
		c.prevRx, c.prevTx, c.prevAt = rx, tx, now
	}

	var st syscall.Statfs_t
	if err := syscall.Statfs("/opt/liverecsync", &st); err == nil {
		s.DiskFree = int64(st.Bavail) * int64(st.Bsize)
		s.DiskTotal = int64(st.Blocks) * int64(st.Bsize)
	}
	return s
}

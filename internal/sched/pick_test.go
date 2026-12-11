package sched

import (
	"net"
	"testing"
	"time"

	"liverecsync/internal/vpslink"
)

func TestPickVPSDataChannelPolicy(t *testing.T) {
	link := vpslink.New(nil, nil, nil, nil, "", nil, "", nil)
	c1, c2 := net.Pipe()
	defer c1.Close()
	defer c2.Close()
	link.OnReady(1, c1)

	now := time.Now()
	cases := []struct {
		name  string
		state TunnelState
		ok    bool
		want  bool
	}{
		{
			name:  "data ok",
			state: TunnelState{DiskFree: 50 << 30, DiskTotal: 100 << 30, DataOK: true, DataKnown: true, DataOKAt: now},
			ok:    true,
			want:  true,
		},
		{
			name:  "data down 1 min, disk 50% free",
			state: TunnelState{DiskFree: 50 << 30, DiskTotal: 100 << 30, DataOK: false, DataKnown: true, DataOKAt: now.Add(-time.Minute)},
			ok:    true,
			want:  true,
		},
		{
			name:  "data down 6 min",
			state: TunnelState{DiskFree: 50 << 30, DiskTotal: 100 << 30, DataOK: false, DataKnown: true, DataOKAt: now.Add(-6 * time.Minute)},
			ok:    true,
			want:  false,
		},
		{
			name:  "data down 1 min, disk 20% free",
			state: TunnelState{DiskFree: 20 << 30, DiskTotal: 100 << 30, DataOK: false, DataKnown: true, DataOKAt: now.Add(-time.Minute)},
			ok:    true,
			want:  false,
		},
		{
			name:  "data ok, disk 20% free",
			state: TunnelState{DiskFree: 20 << 30, DiskTotal: 100 << 30, DataOK: true, DataKnown: true, DataOKAt: now},
			ok:    true,
			want:  true,
		},
		{
			name:  "old agent without data health",
			state: TunnelState{DiskFree: 20 << 30, DiskTotal: 100 << 30},
			ok:    true,
			want:  true,
		},
		{
			name:  "disk below 2GB",
			state: TunnelState{DiskFree: 1 << 30, DiskTotal: 100 << 30, DataOK: true, DataKnown: true, DataOKAt: now},
			ok:    true,
			want:  false,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			s := &Scheduler{
				Link:   link,
				remote: map[int64]assignment{},
				TunnelStats: func(int64) (TunnelState, bool) {
					return tc.state, tc.ok
				},
			}
			got, ok := s.pickVPS()
			if (got != 0) != tc.want {
				t.Fatalf("pickVPS() = %d,%v, want picked=%v", got, ok, tc.want)
			}
		})
	}
}

// Package sched watches rooms and starts/stops local recordings.
package sched

import (
	"context"
	"math/rand"
	"sync"
	"time"

	"liverecsync/internal/cred"
	"liverecsync/internal/model"
	"liverecsync/internal/recorder"
	"liverecsync/internal/resolve"
	"liverecsync/internal/store"
)

type Scheduler struct {
	Store     *store.Store
	Cred      *cred.Provider
	Resolver  *resolve.Resolver
	Rec       *recorder.Manager
	Settings  func() model.Settings
	YtdlpPath func() string
	Logf      func(string, ...any)

	mu           sync.Mutex
	next         map[int64]time.Time
	fails        map[int64]int
	notLiveSince map[int64]time.Time
	live         map[int64]liveEntry
}

type liveEntry struct {
	live bool
	at   time.Time
}

type LiveState struct {
	Live  bool
	At    time.Time
	Known bool
}

func New(st *store.Store, cp *cred.Provider, res *resolve.Resolver, rec *recorder.Manager, settings func() model.Settings, ytdlp func() string, logf func(string, ...any)) *Scheduler {
	if logf == nil {
		logf = func(string, ...any) {}
	}
	return &Scheduler{
		Store: st, Cred: cp, Resolver: res, Rec: rec, Settings: settings, YtdlpPath: ytdlp, Logf: logf,
		next: map[int64]time.Time{}, fails: map[int64]int{}, notLiveSince: map[int64]time.Time{}, live: map[int64]liveEntry{},
	}
}

func (s *Scheduler) Run(ctx context.Context) {
	t := time.NewTicker(time.Second)
	defer t.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case <-t.C:
			s.tick()
		}
	}
}

func (s *Scheduler) tick() {
	settings := s.Settings()
	rooms, err := s.Store.Rooms()
	if err != nil {
		return
	}
	now := time.Now()
	for _, r := range rooms {
		if !r.Enabled {
			continue
		}
		if !s.due(r.ID, now) {
			continue
		}
		s.check(r, settings)
		s.schedule(r.ID, settings)
	}
}

func (s *Scheduler) due(roomID int64, now time.Time) bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	t, ok := s.next[roomID]
	return !ok || now.After(t)
}

func (s *Scheduler) schedule(roomID int64, settings model.Settings) {
	sec := settings.CheckSeconds
	if sec < 30 {
		sec = 60
	}
	jitter := time.Duration(rand.Intn(5000)) * time.Millisecond
	s.mu.Lock()
	s.next[roomID] = time.Now().Add(time.Duration(sec)*time.Second + jitter)
	s.mu.Unlock()
}

func (s *Scheduler) Live(roomID int64) LiveState {
	s.mu.Lock()
	defer s.mu.Unlock()
	e, ok := s.live[roomID]
	return LiveState{Live: e.live, At: e.at, Known: ok}
}

func (s *Scheduler) check(r model.Room, settings model.Settings) {
	res := s.resolveFor(r.Platform, r.URL)
	s.mu.Lock()
	s.live[r.ID] = liveEntry{live: res.Live, at: time.Now()}
	s.mu.Unlock()
	if r.AnchorName != "" && res.Anchor != "" && res.Anchor != r.AnchorName {
		rr := r
		rr.AnchorName = res.Anchor
		_ = s.Store.UpdateRoom(rr)
	}

	recording := s.Rec.IsRecording(r.ID)
	if recording {
		if res.Live {
			s.mu.Lock()
			delete(s.notLiveSince, r.ID)
			s.mu.Unlock()
			return
		}
		s.mu.Lock()
		since, ok := s.notLiveSince[r.ID]
		if !ok {
			since = time.Now()
			s.notLiveSince[r.ID] = since
		}
		s.mu.Unlock()
		gap := settings.GapMinutes
		if gap < 1 {
			gap = 10
		}
		if time.Since(since) > time.Duration(gap)*time.Minute {
			s.Logf("room %d not live for %d min, stopping", r.ID, gap)
			_ = s.Rec.Stop(r.ID)
			s.mu.Lock()
			delete(s.notLiveSince, r.ID)
			s.mu.Unlock()
		}
		return
	}

	if res.Error != "" {
		s.mu.Lock()
		s.fails[r.ID]++
		fails := s.fails[r.ID]
		s.mu.Unlock()
		if fails == 1 || fails%5 == 0 {
			s.Logf("room %d resolve error (%d): %s", r.ID, fails, res.Error)
			s.Store.LogEvent("warn", "record", "解析失败："+res.Error, r.ID)
		}
		if fails >= settings.PauseFailures {
			s.Store.LogEvent("error", "record", "连续失败达到上限，已暂停监控", r.ID)
		}
		return
	}
	if !res.Live {
		return
	}
	ua := ""
	if v, ok := res.Headers["User-Agent"]; ok {
		ua = v
	}
	rec, err := s.Rec.Start(r, res.StreamURL, res.Headers, ua, settings.SegmentMinutes)
	if err != nil {
		s.Logf("room %d start failed: %v", r.ID, err)
		s.Store.LogEvent("warn", "record", "开始录制失败："+err.Error(), r.ID)
		return
	}
	s.mu.Lock()
	s.fails[r.ID] = 0
	s.mu.Unlock()
	s.Store.LogEvent("info", "record", "开始录制", r.ID)
	_ = rec
}

func (s *Scheduler) resolveFor(platformID, pageURL string) *resolve.Result {
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()
	r := *s.Resolver
	if p := s.YtdlpPath(); p != "" {
		r.Ytdlp = p
	}
	return s.Cred.CachedResolve(ctx, &r, platformID, pageURL)
}

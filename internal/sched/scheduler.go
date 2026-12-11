// Package sched watches rooms and starts/stops local recordings.
package sched

import (
	"context"
	"fmt"
	"math/rand"
	"sync"
	"time"

	"liverecsync/internal/cred"
	"liverecsync/internal/model"
	"liverecsync/internal/protocol"
	"liverecsync/internal/recorder"
	"liverecsync/internal/resolve"
	"liverecsync/internal/store"
	"liverecsync/internal/vpslink"
)

type Scheduler struct {
	Store       *store.Store
	Cred        *cred.Provider
	Resolver    *resolve.Resolver
	Rec         *recorder.Manager
	Link        *vpslink.Link
	TunnelStats func(vpsID int64) (TunnelState, bool)
	Settings    func() model.Settings
	YtdlpPath   func() string
	Logf        func(string, ...any)

	mu           sync.Mutex
	next         map[int64]time.Time
	fails        map[int64]int
	notLiveSince map[int64]time.Time
	live         map[int64]liveEntry
	remote       map[int64]assignment
	resumeGrace  map[int64]time.Time
}

// TunnelState is the health snapshot of one remote host used for dispatch.
type TunnelState struct {
	DiskFree  int64
	DiskTotal int64
	DataOK    bool
	DataKnown bool
	DataOKAt  time.Time
}

type assignment struct {
	vpsID        int64
	taskID       int64
	roomID       int64
	anchor       string
	platform     string
	started      time.Time
	offlineSince time.Time
}

type AssignmentInfo struct {
	RoomID    int64  `json:"room_id"`
	VPSID     int64  `json:"vps_id"`
	TaskID    int64  `json:"task_id"`
	Anchor    string `json:"anchor"`
	Platform  string `json:"platform"`
	StartedAt int64  `json:"started_at"`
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

func New(st *store.Store, cp *cred.Provider, res *resolve.Resolver, rec *recorder.Manager, link *vpslink.Link, settings func() model.Settings, ytdlp func() string, logf func(string, ...any)) *Scheduler {
	if logf == nil {
		logf = func(string, ...any) {}
	}
	return &Scheduler{
		Store: st, Cred: cp, Resolver: res, Rec: rec, Link: link, Settings: settings, YtdlpPath: ytdlp, Logf: logf,
		next: map[int64]time.Time{}, fails: map[int64]int{}, notLiveSince: map[int64]time.Time{}, live: map[int64]liveEntry{},
		remote: map[int64]assignment{}, resumeGrace: map[int64]time.Time{},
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
	if res.Anchor != "" && res.Anchor != r.AnchorName {
		rr := r
		rr.AnchorName = res.Anchor
		_ = s.Store.UpdateRoom(rr)
		r.AnchorName = res.Anchor
	}

	if r.Mode == "remote" {
		s.checkRemote(r, res, settings)
		return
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

// ---------- remote rooms ----------

func (s *Scheduler) checkRemote(r model.Room, res *resolve.Result, settings model.Settings) {
	s.mu.Lock()
	a, assigned := s.remote[r.ID]
	s.mu.Unlock()

	if assigned {
		if !s.Link.IsOnline(a.vpsID) {
			// 控制通道断开不等于任务结束：给重连留窗口，超过 20 分钟才关闭会话。
			s.mu.Lock()
			if a.offlineSince.IsZero() {
				a.offlineSince = time.Now()
				s.remote[r.ID] = a
				s.Logf("room %d: VPS %d offline, waiting for reconnect", r.ID, a.vpsID)
				s.Store.LogEvent("warn", "vps", "远程主机断联，等待重连", r.ID)
			}
			s.mu.Unlock()
			if time.Since(a.offlineSince) > 20*time.Minute {
				s.stopRemote(r.ID, a, "VPS 断联超过 20 分钟")
			}
			return
		}
		s.mu.Lock()
		if !a.offlineSince.IsZero() {
			a.offlineSince = time.Time{}
			s.remote[r.ID] = a
		}
		s.mu.Unlock()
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
			s.stopRemote(r.ID, a, "直播间已结束")
		}
		return
	}

	if !res.Live || res.Error != "" {
		return
	}
	// NAS 重启后，若存在未关闭的远程会话，先等主机重新上报任务（90 秒）
	if sess, err := s.Store.OpenRemoteSession(r.ID); err == nil && sess != nil {
		s.mu.Lock()
		since, ok := s.resumeGrace[r.ID]
		if !ok {
			since = time.Now()
			s.resumeGrace[r.ID] = since
		}
		s.mu.Unlock()
		if time.Since(since) < 90*time.Second {
			return
		}
		s.Link.CloseSession(sess.ID, "断联后未能恢复任务")
		s.mu.Lock()
		delete(s.resumeGrace, r.ID)
		s.mu.Unlock()
		s.Store.LogEvent("warn", "vps", "远程任务未能恢复，已关闭会话", r.ID)
	}
	vpsID, ok := s.pickVPS()
	if !ok {
		// 没有空闲的远程主机：尝试用更高优先级替换一个低优先级的远程任务
		if !s.tryReplace(r, res) {
			return
		}
		vpsID, ok = s.pickVPS()
		if !ok {
			return
		}
	}
	ua := ""
	if v, ok := res.Headers["User-Agent"]; ok {
		ua = v
	}
	sessionID, err := s.Store.AddSession(r.ID, r.Platform, r.AnchorName, "remote")
	if err != nil {
		s.Logf("remote session: %v", err)
		return
	}
	task := protocol.TaskAssign{
		TaskID: sessionID, SessionID: sessionID, RoomKey: r.RoomID, Platform: r.Platform,
		AnchorName: r.AnchorName, URL: r.URL, Headers: res.Headers, UA: ua, SliceSeconds: 60,
	}
	s.Link.RegisterTask(task)
	send := task
	send.URL = res.StreamURL
	if err := s.Link.Send(vpsID, protocol.TypeTaskAssign, send); err != nil {
		s.Link.UnregisterTask(task.TaskID)
		_ = s.Store.CloseSession(sessionID, 0, "派发失败："+err.Error())
		s.Logf("assign room %d: %v", r.ID, err)
		return
	}
	s.mu.Lock()
	s.remote[r.ID] = assignment{vpsID: vpsID, taskID: sessionID, roomID: r.ID, anchor: r.AnchorName, platform: r.Platform, started: time.Now()}
	s.mu.Unlock()
	s.Store.LogEvent("info", "vps", "已派发到 VPS", r.ID)
}

func (s *Scheduler) stopRemote(roomID int64, a assignment, reason string) {
	_ = s.Link.Send(a.vpsID, protocol.TypeTaskStop, protocol.TaskStop{TaskID: a.taskID, Reason: reason})
	s.Link.UnregisterTask(a.taskID)
	s.Link.CloseSession(a.taskID, reason)
	s.mu.Lock()
	delete(s.remote, roomID)
	delete(s.notLiveSince, roomID)
	s.mu.Unlock()
	s.Store.LogEvent("info", "vps", "停止远程录制："+reason, roomID)
}

// OnTaskFailed is called by the link when the agent reports a failed task.
func (s *Scheduler) OnTaskFailed(taskID int64) {
	s.mu.Lock()
	var roomID int64
	var a assignment
	for rid, as := range s.remote {
		if as.taskID == taskID {
			roomID, a = rid, as
			break
		}
	}
	s.mu.Unlock()
	if roomID != 0 {
		s.stopRemote(roomID, a, "VPS 任务失败")
	}
}

// Assignments returns the current remote recording tasks.
func (s *Scheduler) Assignments() []AssignmentInfo {
	s.mu.Lock()
	defer s.mu.Unlock()
	out := make([]AssignmentInfo, 0, len(s.remote))
	for _, a := range s.remote {
		out = append(out, AssignmentInfo{
			RoomID: a.roomID, VPSID: a.vpsID, TaskID: a.taskID,
			Anchor: a.anchor, Platform: a.platform, StartedAt: a.started.Unix(),
		})
	}
	return out
}

// RemoteOf reports whether a room is being recorded by a remote host.
func (s *Scheduler) RemoteOf(roomID int64) (AssignmentInfo, bool) {
	s.mu.Lock()
	defer s.mu.Unlock()
	a, ok := s.remote[roomID]
	if !ok {
		return AssignmentInfo{}, false
	}
	return AssignmentInfo{RoomID: a.roomID, VPSID: a.vpsID, TaskID: a.taskID, Anchor: a.anchor, Platform: a.platform, StartedAt: a.started.Unix()}, true
}

// StopRemoteByTask stops one remote task by its session/task id.
func (s *Scheduler) StopRemoteByTask(taskID int64) error {
	s.mu.Lock()
	var roomID int64
	var a assignment
	for rid, as := range s.remote {
		if as.taskID == taskID {
			roomID, a = rid, as
			break
		}
	}
	s.mu.Unlock()
	if roomID == 0 {
		return fmt.Errorf("任务不存在")
	}
	s.stopRemote(roomID, a, "用户手动停止")
	return nil
}

const (
	defaultRouteCap = 8
	defaultDiskMin  = int64(2) << 30
)

// pickVPS chooses the online host with the fewest tasks, respecting route and
// disk limits.
func (s *Scheduler) pickVPS() (int64, bool) {
	online := s.Link.Online()
	if len(online) == 0 {
		return 0, false
	}
	counts := map[int64]int{}
	s.mu.Lock()
	for _, a := range s.remote {
		counts[a.vpsID]++
	}
	s.mu.Unlock()

	best := int64(0)
	bestCount := 1 << 30
	for _, id := range online {
		if counts[id] >= defaultRouteCap {
			continue
		}
		if s.TunnelStats != nil {
			if tst, ok := s.TunnelStats(id); ok {
				if tst.DiskTotal > 0 && tst.DiskFree < defaultDiskMin {
					continue
				}
				// 回传通道（UDP）异常时：磁盘剩余 ≤30% 或断开 >5 分钟，停止派发。
				if tst.DataKnown && !tst.DataOK {
					if time.Since(tst.DataOKAt) > 5*time.Minute {
						continue
					}
					if tst.DiskTotal > 0 && float64(tst.DiskFree)/float64(tst.DiskTotal) <= 0.30 {
						continue
					}
				}
			}
		}
		if counts[id] < bestCount {
			best, bestCount = id, counts[id]
		}
	}
	return best, best != 0
}

// tryReplace moves a lower-priority remote room to local recording to free a
// slot for the new room. It returns true when a slot was freed.
func (s *Scheduler) tryReplace(r model.Room, res *resolve.Result) bool {
	type cand struct {
		roomID int64
		prio   int
		a      assignment
	}
	var victims []cand
	s.mu.Lock()
	for rid, a := range s.remote {
		victims = append(victims, cand{roomID: rid, a: a})
	}
	s.mu.Unlock()
	if len(victims) == 0 {
		return false
	}
	var victim *cand
	for i := range victims {
		room, err := s.Store.Room(victims[i].roomID)
		if err != nil {
			continue
		}
		victims[i].prio = room.Priority
		if victim == nil || room.Priority > victim.prio {
			victim = &victims[i]
		}
	}
	if victim == nil || victim.prio <= r.Priority {
		return false
	}
	room, err := s.Store.Room(victim.roomID)
	if err != nil {
		return false
	}
	// 先让 NAS 开始录制被替换的房间，再停掉远程任务
	vres := s.resolveFor(room.Platform, room.URL)
	if vres.Error != "" || !vres.Live {
		return false
	}
	ua := ""
	if v, ok := vres.Headers["User-Agent"]; ok {
		ua = v
	}
	settings := s.Settings()
	if _, err := s.Rec.Start(*room, vres.StreamURL, vres.Headers, ua, settings.SegmentMinutes); err != nil {
		return false
	}
	s.stopRemote(room.ID, victim.a, "被更高优先级任务替换，改由 NAS 录制")
	s.Store.LogEvent("info", "vps", "房间被替换，NAS 接管录制", room.ID)
	return true
}

// OnTaskResumed re-attaches a task that was already running on the host (for
// example after the NAS restarted and lost its in-memory assignments). It
// returns false when the task no longer has an open session, in which case the
// caller should tell the VPS to stop it.
func (s *Scheduler) OnTaskResumed(vpsID, taskID int64) bool {
	sess, err := s.Store.SessionByID(taskID)
	if err != nil || sess == nil || sess.State != "recording" || sess.Mode != "remote" || sess.RoomID == 0 {
		return false
	}
	if _, err := s.Store.Room(sess.RoomID); err != nil {
		return false
	}
	s.mu.Lock()
	if a, ok := s.remote[sess.RoomID]; ok {
		if a.taskID != taskID {
			s.mu.Unlock()
			return false
		}
		a.offlineSince = time.Time{}
		s.remote[sess.RoomID] = a
	} else {
		s.remote[sess.RoomID] = assignment{
			vpsID: vpsID, taskID: taskID, roomID: sess.RoomID,
			anchor: sess.AnchorName, platform: sess.Platform, started: time.Unix(sess.StartedAt, 0),
		}
	}
	delete(s.resumeGrace, sess.RoomID)
	s.mu.Unlock()
	s.Store.LogEvent("info", "vps", "断联恢复：重新接管远程任务", sess.RoomID)
	return true
}

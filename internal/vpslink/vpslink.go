// Package vpslink manages the control connections to VPS agents, receives
// recorded slices and assembles them into MP4 files on the NAS.
package vpslink

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"strconv"
	"strings"
	"sync"
	"time"

	"liverecsync/internal/cred"
	"liverecsync/internal/model"
	"liverecsync/internal/platform"
	"liverecsync/internal/protocol"
	"liverecsync/internal/resolve"
	"liverecsync/internal/store"
)

type Link struct {
	Store         *store.Store
	Cred          *cred.Provider
	Resolver      *resolve.Resolver
	Ytdlp         func() string
	Storage       string
	Settings      func() model.Settings
	FFmpeg        string
	FFprobe       string
	Logf          func(string, ...any)
	OnTaskFailed  func(sessionID int64)
	OnTaskResumed func(vpsID, taskID int64) bool

	mu    sync.Mutex
	conns map[int64]net.Conn
	tasks map[int64]protocol.TaskAssign

	asmMu sync.Mutex
	asm   map[int64]*asmState
}

type asmState struct {
	f        *os.File
	path     string
	dur      float64
	start    time.Time
	platform string
	anchor   string
	roomKey  string
	nextSeq  int
}

func New(st *store.Store, cp *cred.Provider, res *resolve.Resolver, ytdlp func() string, storage string, settings func() model.Settings, ffmpeg string, logf func(string, ...any)) *Link {
	if logf == nil {
		logf = func(string, ...any) {}
	}
	return &Link{
		Store: st, Cred: cp, Resolver: res, Ytdlp: ytdlp, Storage: storage,
		Settings: settings, FFmpeg: ffmpeg, Logf: logf,
		conns: map[int64]net.Conn{}, tasks: map[int64]protocol.TaskAssign{},
		asm: map[int64]*asmState{},
	}
}

// ---------- connection registry ----------

func (l *Link) OnReady(vpsID int64, c net.Conn) {
	l.mu.Lock()
	l.conns[vpsID] = c
	l.mu.Unlock()
}

func (l *Link) OnClose(vpsID int64) {
	l.mu.Lock()
	delete(l.conns, vpsID)
	l.mu.Unlock()
}

func (l *Link) Online() []int64 {
	l.mu.Lock()
	defer l.mu.Unlock()
	out := make([]int64, 0, len(l.conns))
	for id := range l.conns {
		out = append(out, id)
	}
	return out
}

func (l *Link) IsOnline(vpsID int64) bool {
	l.mu.Lock()
	defer l.mu.Unlock()
	return l.conns[vpsID] != nil
}

func (l *Link) Send(vpsID int64, typ byte, v any) error {
	l.mu.Lock()
	c := l.conns[vpsID]
	l.mu.Unlock()
	if c == nil {
		return fmt.Errorf("VPS 不在线")
	}
	return protocol.Write(c, typ, v)
}

func (l *Link) RegisterTask(t protocol.TaskAssign) {
	l.mu.Lock()
	l.tasks[t.TaskID] = t
	l.mu.Unlock()
}

func (l *Link) UnregisterTask(taskID int64) {
	l.mu.Lock()
	delete(l.tasks, taskID)
	l.mu.Unlock()
}

// OnFrame handles control frames coming from a VPS.
func (l *Link) OnFrame(vpsID int64, c net.Conn, typ byte, payload []byte) {
	switch typ {
	case protocol.TypeURLRequest:
		var req protocol.URLRequest
		if json.Unmarshal(payload, &req) != nil {
			return
		}
		l.mu.Lock()
		t, ok := l.tasks[req.TaskID]
		l.mu.Unlock()
		if !ok {
			_ = protocol.Write(c, protocol.TypeURLReply, protocol.URLReply{TaskID: req.TaskID, Error: "任务不存在"})
			return
		}
		go func() {
			reply := l.resolveTask(t)
			_ = protocol.Write(c, protocol.TypeURLReply, reply)
		}()
	case protocol.TypeTaskState:
		var st protocol.TaskState
		if json.Unmarshal(payload, &st) == nil {
			l.Store.LogEvent("info", "vps", "任务状态："+st.State+" "+st.Detail, 0)
			if st.State == "failed" && l.OnTaskFailed != nil {
				l.OnTaskFailed(st.TaskID)
			}
			if st.State == "recording" && l.OnTaskResumed != nil {
				if !l.OnTaskResumed(vpsID, st.TaskID) {
					// 会话已经结束（例如断联超过 20 分钟被关闭），让主机停掉遗留任务。
					_ = protocol.Write(c, protocol.TypeTaskStop, protocol.TaskStop{TaskID: st.TaskID, Reason: "任务已结束"})
				}
			}
		}
	}
}

func (l *Link) resolveTask(t protocol.TaskAssign) protocol.URLReply {
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()
	r := *l.Resolver
	if p := l.Ytdlp(); p != "" {
		r.Ytdlp = p
	}
	res := l.Cred.CachedResolve(ctx, &r, t.Platform, t.URL)
	if res.Error != "" {
		return protocol.URLReply{TaskID: t.TaskID, Error: res.Error}
	}
	ua, _ := res.Headers["User-Agent"]
	return protocol.URLReply{TaskID: t.TaskID, URL: res.StreamURL, Headers: res.Headers, UA: ua}
}

// ---------- slice receiving ----------

func (l *Link) OnData(c net.Conn, typ byte, payload []byte) {
	defer c.Close()
	if typ != protocol.TypeSliceBegin {
		return
	}
	var b protocol.SliceBegin
	if json.Unmarshal(payload, &b) != nil {
		return
	}
	dir := filepath.Join(l.Storage, "LiveTemp", "slices", fmt.Sprint(b.SessionID))
	if err := os.MkdirAll(dir, 0o755); err != nil {
		_ = protocol.Write(c, protocol.TypeSliceAck, protocol.SliceAck{SliceID: b.SliceID, Error: err.Error()})
		return
	}
	final := filepath.Join(dir, fmt.Sprintf("%06d.ts", b.Seq))
	part := final + ".part"
	f, err := os.OpenFile(part, os.O_CREATE|os.O_WRONLY|os.O_TRUNC, 0o644)
	if err != nil {
		_ = protocol.Write(c, protocol.TypeSliceAck, protocol.SliceAck{SliceID: b.SliceID, Error: err.Error()})
		return
	}
	h := sha256.New()
	var written int64
	for {
		typ, chunk, err := protocol.Read(c)
		if err != nil {
			_ = f.Close()
			_ = os.Remove(part)
			return
		}
		switch typ {
		case protocol.TypeSliceChunk:
			if len(chunk) < 8 {
				continue
			}
			data := chunk[8:]
			if _, err := f.Write(data); err != nil {
				_ = f.Close()
				_ = os.Remove(part)
				return
			}
			_, _ = h.Write(data)
			written += int64(len(data))
		case protocol.TypeSliceEnd:
			_ = f.Close()
			var end protocol.SliceEnd
			_ = json.Unmarshal(chunk, &end)
			sum := hex.EncodeToString(h.Sum(nil))
			if end.SHA256 != "" && !strings.EqualFold(end.SHA256, sum) {
				_ = os.Remove(part)
				_ = protocol.Write(c, protocol.TypeSliceAck, protocol.SliceAck{SliceID: b.SliceID, Error: "校验不一致"})
				return
			}
			if err := os.Rename(part, final); err != nil {
				_ = protocol.Write(c, protocol.TypeSliceAck, protocol.SliceAck{SliceID: b.SliceID, Error: err.Error()})
				return
			}
			_ = l.Store.AddSlice(store.SliceRow{
				SessionID: b.SessionID, VPSID: b.VPSID, Seq: b.Seq, Path: final, Size: written,
				SHA256: sum, Duration: b.Duration, FirstPTS: b.FirstPTS, LastPTS: b.LastPTS,
			})
			_ = protocol.Write(c, protocol.TypeSliceAck, protocol.SliceAck{SliceID: b.SliceID, OK: true})
			l.assemble(b)
			return
		default:
			_ = f.Close()
			_ = os.Remove(part)
			return
		}
	}
}

// ---------- assembly ----------

var unsafeName = regexp.MustCompile(`[\\/:*?"<>|\x00-\x1f]+`)

func clean(s string) string {
	s = unsafeName.ReplaceAllString(s, "_")
	if strings.TrimSpace(s) == "" {
		return "room"
	}
	return s
}

func (l *Link) assemble(b protocol.SliceBegin) {
	l.asmMu.Lock()
	defer l.asmMu.Unlock()

	st := l.asm[b.SessionID]
	settings := l.Settings()
	segSec := settings.SegmentMinutes * 60
	if segSec <= 0 {
		segSec = 1800
	}
	if st == nil || b.Seq != st.nextSeq {
		if st != nil {
			l.finalizeLocked(b.SessionID, st)
		}
		dir := filepath.Join(l.Storage, "LiveTemp", "asm")
		_ = os.MkdirAll(dir, 0o755)
		path := filepath.Join(dir, fmt.Sprintf("%d.ts", b.SessionID))
		f, err := os.OpenFile(path, os.O_CREATE|os.O_WRONLY|os.O_TRUNC, 0o644)
		if err != nil {
			l.Logf("assemble open: %v", err)
			return
		}
		st = &asmState{f: f, path: path, start: time.Now(), platform: b.Platform, anchor: b.AnchorName, roomKey: b.RoomKey, nextSeq: b.Seq}
		l.asm[b.SessionID] = st
	}
	slicePath := filepath.Join(l.Storage, "LiveTemp", "slices", fmt.Sprint(b.SessionID), fmt.Sprintf("%06d.ts", b.Seq))
	data, err := os.ReadFile(slicePath)
	if err != nil {
		l.Logf("read slice: %v", err)
		return
	}
	if _, err := st.f.Write(data); err != nil {
		l.Logf("append slice: %v", err)
		return
	}
	st.dur += b.Duration
	st.nextSeq++
	_ = os.Remove(slicePath)
	if st.dur >= float64(segSec) {
		l.finalizeLocked(b.SessionID, st)
	}
}

func (l *Link) finalizeLocked(sessionID int64, st *asmState) {
	_ = st.f.Close()
	delete(l.asm, sessionID)
	if st.dur < 10 {
		_ = os.Remove(st.path)
		return
	}
	end := st.start.Add(time.Duration(st.dur * float64(time.Second)))
	base := clean(fmt.Sprintf("%s-%s", st.anchor, st.roomKey))
	dir := filepath.Join(l.Storage, "LiveVod", clean(platform.Name(st.platform)), base, st.start.Format("2006-01-02"))
	_ = os.MkdirAll(dir, 0o755)
	out := filepath.Join(dir, fmt.Sprintf("%s_%s_%s_%s.mp4", base, st.start.Format("2006-01-02"),
		st.start.Format("15.04"), end.Format("15.04")))
	tmp := out + ".part.mp4"
	args := []string{"-hide_banner", "-nostdin", "-loglevel", "error", "-i", st.path, "-c", "copy", "-movflags", "+faststart", "-y", tmp}
	if err := exec.Command(l.FFmpeg, args...).Run(); err != nil {
		l.Logf("remux: %v", err)
		_ = os.Remove(tmp)
		return
	}
	if err := os.Rename(tmp, out); err != nil {
		return
	}
	fi, err := os.Stat(out)
	if err != nil {
		return
	}
	_, _ = l.Store.AddFile(sessionID, out, st.start.Unix(), end.Unix(), fi.Size(), int(st.dur), "remote")
	_ = os.Remove(st.path)
	l.Logf("assembled %s (%.0fs)", out, st.dur)
}

// CloseSession finalizes the current assembly and marks the session closed.
func (l *Link) CloseSession(sessionID int64, note string) {
	l.asmMu.Lock()
	if st := l.asm[sessionID]; st != nil {
		l.finalizeLocked(sessionID, st)
	}
	l.asmMu.Unlock()
	if f, err := l.Store.LastFileOfSession(sessionID); err == nil && f != nil {
		renamed := strings.TrimSuffix(f.Path, ".mp4")
		if i := strings.LastIndex(renamed, "_"); i > 0 {
			renamed = renamed[:i] + "_end.mp4"
			if renamed != f.Path {
				if os.Rename(f.Path, renamed) == nil {
					_ = l.Store.UpdateFilePath(f.ID, renamed)
				}
			}
		}
	}
	_ = l.Store.CloseSession(sessionID, 0, note)
}

// RecoverAssemblies turns leftover assembly files (from a NAS restart) into
// MP4 files so the recorded part is not lost.
func (l *Link) RecoverAssemblies() {
	dir := filepath.Join(l.Storage, "LiveTemp", "asm")
	ents, err := os.ReadDir(dir)
	if err != nil {
		return
	}
	for _, e := range ents {
		if e.IsDir() || !strings.HasSuffix(e.Name(), ".ts") {
			continue
		}
		idStr := strings.TrimSuffix(e.Name(), ".ts")
		sessionID, err := strconv.ParseInt(idStr, 10, 64)
		if err != nil {
			continue
		}
		path := filepath.Join(dir, e.Name())
		dur := probeDuration(l.FFprobe, path)
		if dur < 10 {
			continue
		}
		sess, err := l.Store.SessionByID(sessionID)
		if err != nil {
			continue
		}
		roomKey := "unknown"
		if sess.RoomID > 0 {
			if room, err := l.Store.Room(sess.RoomID); err == nil {
				roomKey = room.RoomID
			}
		}
		start := time.Unix(sess.StartedAt, 0)
		end := start.Add(time.Duration(dur * float64(time.Second)))
		base := clean(fmt.Sprintf("%s-%s", sess.AnchorName, roomKey))
		outDir := filepath.Join(l.Storage, "LiveVod", clean(platform.Name(sess.Platform)), base, start.Format("2006-01-02"))
		_ = os.MkdirAll(outDir, 0o755)
		out := filepath.Join(outDir, fmt.Sprintf("%s_%s_%s_%s.mp4", base, start.Format("2006-01-02"),
			start.Format("15.04"), end.Format("15.04")))
		tmp := out + ".part.mp4"
		args := []string{"-hide_banner", "-nostdin", "-loglevel", "error", "-i", path, "-c", "copy", "-movflags", "+faststart", "-y", tmp}
		if err := exec.Command(l.FFmpeg, args...).Run(); err != nil {
			l.Logf("recover assembly %s: %v", path, err)
			continue
		}
		if err := os.Rename(tmp, out); err != nil {
			continue
		}
		if fi, err := os.Stat(out); err == nil {
			_, _ = l.Store.AddFile(sessionID, out, start.Unix(), end.Unix(), fi.Size(), int(dur), "remote")
			_ = os.Remove(path)
			l.Logf("recovered %s (%.0fs)", out, dur)
		}
	}
}

func probeDuration(ffprobe, path string) float64 {
	if ffprobe == "" {
		return 0
	}
	out, err := exec.Command(ffprobe, "-v", "error", "-show_entries", "format=duration", "-of", "default=nw=1:nk=1", path).Output()
	if err != nil {
		return 0
	}
	v, err := strconv.ParseFloat(strings.TrimSpace(string(out)), 64)
	if err != nil {
		return 0
	}
	return v
}

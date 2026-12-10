package recorder

import (
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"strconv"
	"strings"
	"sync"
	"time"

	"liverecsync/internal/media"
	"liverecsync/internal/model"
	"liverecsync/internal/platform"
	"liverecsync/internal/store"
)

type Manager struct {
	Store   *store.Store
	Tools   media.Tools
	Storage string
	Logf    func(string, ...any)

	mu    sync.Mutex
	rooms map[int64]*Session
}

type Session struct {
	mgr          *Manager
	Room         model.Room
	ID           int64
	TempDir      string
	ListPath     string
	Started      time.Time
	PlatformName string

	cmd       *exec.Cmd
	logFile   *os.File
	processed map[string]bool
	stopping  bool
	bytes     int64
	done      chan struct{}
	wg        sync.WaitGroup
	failed    int
	mu        sync.Mutex
}

func New(st *store.Store, tools media.Tools, storage string, logf func(string, ...any)) *Manager {
	if logf == nil {
		logf = func(string, ...any) {}
	}
	return &Manager{Store: st, Tools: tools, Storage: storage, Logf: logf, rooms: map[int64]*Session{}}
}

func (m *Manager) IsRecording(roomID int64) bool {
	m.mu.Lock()
	defer m.mu.Unlock()
	_, ok := m.rooms[roomID]
	return ok
}

func (m *Manager) SessionID(roomID int64) int64 {
	m.mu.Lock()
	defer m.mu.Unlock()
	if s, ok := m.rooms[roomID]; ok {
		return s.ID
	}
	return 0
}

func (m *Manager) Start(room model.Room, streamURL string, headers map[string]string, ua string, segmentMinutes int) (*Session, error) {
	if !m.Tools.Available() {
		return nil, fmt.Errorf("没有找到 ffmpeg，无法录制")
	}
	m.mu.Lock()
	if _, ok := m.rooms[room.ID]; ok {
		m.mu.Unlock()
		return nil, fmt.Errorf("这个直播间正在录制")
	}
	m.mu.Unlock()

	if segmentMinutes < 1 {
		segmentMinutes = 30
	}
	id, err := m.Store.AddSession(room.ID, room.Platform, room.AnchorName, room.Mode)
	if err != nil {
		return nil, err
	}
	tmp := filepath.Join(m.Storage, "LiveTemp", "rec", strconv.FormatInt(id, 10))
	if err := os.MkdirAll(tmp, 0o755); err != nil {
		return nil, err
	}
	listPath := filepath.Join(tmp, "segments.csv")
	_ = os.Remove(listPath)

	logFile, err := os.OpenFile(filepath.Join(tmp, "ffmpeg.log"), os.O_CREATE|os.O_WRONLY|os.O_APPEND, 0o644)
	if err != nil {
		return nil, err
	}

	args := []string{
		"-hide_banner", "-nostdin", "-loglevel", "warning",
		"-rw_timeout", "15000000",
	}
	if ua != "" {
		args = append(args, "-user_agent", ua)
	}
	if len(headers) > 0 {
		var b strings.Builder
		for k, v := range headers {
			if strings.EqualFold(k, "User-Agent") {
				continue
			}
			b.WriteString(k)
			b.WriteString(": ")
			b.WriteString(v)
			b.WriteString("\r\n")
		}
		if b.Len() > 0 {
			args = append(args, "-headers", b.String())
		}
	}
	args = append(args,
		"-i", streamURL,
		"-map", "0:v:0", "-map", "0:a?",
		"-c", "copy",
		"-f", "segment",
		"-segment_time", strconv.Itoa(segmentMinutes*60),
		"-segment_format", "mpegts",
		"-reset_timestamps", "1",
		"-segment_list", listPath,
		"-segment_list_type", "csv",
		filepath.Join(tmp, "rec_%03d.ts"),
	)

	cmd := exec.Command(m.Tools.FFmpeg, args...)
	cmd.Stdout = logFile
	cmd.Stderr = logFile
	if err := cmd.Start(); err != nil {
		logFile.Close()
		_ = m.Store.CloseSession(id, 0, "启动 ffmpeg 失败："+err.Error())
		return nil, err
	}

	s := &Session{
		mgr:          m,
		Room:         room,
		ID:           id,
		TempDir:      tmp,
		ListPath:     listPath,
		Started:      time.Now(),
		PlatformName: platform.Name(room.Platform),
		cmd:          cmd,
		logFile:      logFile,
		processed:    map[string]bool{},
		done:         make(chan struct{}),
	}
	m.mu.Lock()
	m.rooms[room.ID] = s
	m.mu.Unlock()
	m.Logf("recording started: room=%d session=%d", room.ID, id)

	go s.run()
	return s, nil
}

func (s *Session) run() {
	exit := make(chan error, 1)
	go func() { exit <- s.cmd.Wait() }()
	ticker := time.NewTicker(time.Second)
	defer ticker.Stop()
	for {
		select {
		case err := <-exit:
			s.finish(err)
			return
		case <-ticker.C:
			s.scanSegments()
		}
	}
}

func (s *Session) scanSegments() {
	data, err := os.ReadFile(s.ListPath)
	if err != nil {
		return
	}
	for _, line := range strings.Split(string(data), "\n") {
		line = strings.TrimSpace(line)
		if line == "" || strings.HasPrefix(line, "#") {
			continue
		}
		parts := strings.Split(line, ",")
		name := strings.TrimSpace(parts[0])
		if name == "" {
			continue
		}
		s.mu.Lock()
		done := s.processed[name]
		if !done {
			s.processed[name] = true
		}
		s.mu.Unlock()
		if done {
			continue
		}
		var start, end float64
		if len(parts) > 1 {
			start, _ = strconv.ParseFloat(strings.TrimSpace(parts[1]), 64)
		}
		if len(parts) > 2 {
			end, _ = strconv.ParseFloat(strings.TrimSpace(parts[2]), 64)
		}
		seg := name
		if !filepath.IsAbs(seg) {
			seg = filepath.Join(s.TempDir, name)
		}
		s.wg.Add(1)
		go func(seg string, start, end float64) {
			defer s.wg.Done()
			s.remux(seg, start, end)
		}(seg, start, end)
	}
}

func (s *Session) remux(seg string, start, end float64) {
	if _, err := os.Stat(seg); err != nil {
		return
	}
	if end <= start {
		end = start + 60
	}
	startAt := s.Started.Add(time.Duration(start * float64(time.Second)))
	endAt := s.Started.Add(time.Duration(end * float64(time.Second)))
	out := outputPath(s.mgr.Storage, s.Room, s.PlatformName, startAt, endAt)

	tmpOut := out + ".part.mp4"
	args := []string{"-hide_banner", "-nostdin", "-loglevel", "error",
		"-i", seg, "-c", "copy", "-movflags", "+faststart", "-y", tmpOut}
	if err := exec.Command(s.cmd.Path, args...).Run(); err != nil {
		s.mgr.Logf("remux failed: %v", err)
		s.mu.Lock()
		s.failed++
		s.mu.Unlock()
		_ = os.Remove(tmpOut)
		return
	}
	if err := os.Rename(tmpOut, out); err != nil {
		s.mgr.Logf("rename failed: %v", err)
		return
	}
	fi, err := os.Stat(out)
	if err != nil {
		return
	}
	dur := int(end - start)
	if _, err := s.mgr.Store.AddFile(s.ID, out, startAt.Unix(), endAt.Unix(), fi.Size(), dur, "local"); err != nil {
		s.mgr.Logf("add file: %v", err)
		return
	}
	_ = os.Remove(seg)
	s.mu.Lock()
	s.bytes += fi.Size()
	s.mu.Unlock()
}

func (s *Session) finish(err error) {
	// 处理完剩余分段并等待所有转封装任务结束
	for i := 0; i < 3; i++ {
		s.scanSegments()
		waitDone := make(chan struct{})
		go func() { s.wg.Wait(); close(waitDone) }()
		select {
		case <-waitDone:
		case <-time.After(20 * time.Second):
		}
	}

	note := ""
	if err != nil && !s.stopping {
		note = "ffmpeg 退出：" + err.Error()
	}
	if f, e := s.mgr.Store.LastFileOfSession(s.ID); e == nil && f != nil {
		if renamed := renameToEnd(f.Path); renamed != f.Path {
			if os.Rename(f.Path, renamed) == nil {
				_ = s.mgr.Store.UpdateFilePath(f.ID, renamed)
			}
		}
	}
	s.mu.Lock()
	bytes := s.bytes
	s.mu.Unlock()
	_ = s.mgr.Store.CloseSession(s.ID, bytes, note)
	s.logFile.Close()
	s.mu.Lock()
	failed := s.failed
	s.mu.Unlock()
	if failed == 0 {
		_ = os.RemoveAll(s.TempDir)
	}
	s.mgr.mu.Lock()
	delete(s.mgr.rooms, s.Room.ID)
	s.mgr.mu.Unlock()
	s.mgr.Logf("recording finished: room=%d session=%d err=%v", s.Room.ID, s.ID, err)
	close(s.done)
}

func (s *Session) Stop() {
	s.stopping = true
	if s.cmd.Process != nil {
		_ = s.cmd.Process.Signal(os.Interrupt)
	}
	select {
	case <-s.done:
	case <-time.After(20 * time.Second):
		if s.cmd.Process != nil {
			_ = s.cmd.Process.Kill()
		}
		select {
		case <-s.done:
		case <-time.After(5 * time.Second):
		}
	}
}

func (m *Manager) Stop(roomID int64) error {
	m.mu.Lock()
	s, ok := m.rooms[roomID]
	m.mu.Unlock()
	if !ok {
		return fmt.Errorf("这个直播间没有在录制")
	}
	s.Stop()
	return nil
}

func (m *Manager) StopAll() {
	m.mu.Lock()
	list := make([]*Session, 0, len(m.rooms))
	for _, s := range m.rooms {
		list = append(list, s)
	}
	m.mu.Unlock()
	for _, s := range list {
		s.Stop()
	}
}

// ---------- helpers ----------

var unsafeName = regexp.MustCompile(`[\\/:*?"<>|\x00-\x1f]+`)

func cleanName(s string) string {
	s = unsafeName.ReplaceAllString(s, "_")
	s = strings.TrimSpace(s)
	if s == "" {
		s = "room"
	}
	return s
}

func baseName(r model.Room) string {
	return cleanName(fmt.Sprintf("%s-%s", r.AnchorName, r.RoomID))
}

func outputPath(storage string, r model.Room, platformName string, startAt, endAt time.Time) string {
	dir := filepath.Join(storage, "LiveVod", cleanName(platformName), baseName(r), startAt.Format("2006-01-02"))
	_ = os.MkdirAll(dir, 0o755)
	name := fmt.Sprintf("%s_%s_%s_%s.mp4", baseName(r), startAt.Format("2006-01-02"),
		startAt.Format("15.04"), endAt.Format("15.04"))
	return filepath.Join(dir, name)
}

func renameToEnd(path string) string {
	base := strings.TrimSuffix(path, ".mp4")
	if i := strings.LastIndex(base, "_"); i > 0 {
		return base[:i] + "_end.mp4"
	}
	return path
}

func (m *Manager) Active() map[int64]int64 {
	m.mu.Lock()
	defer m.mu.Unlock()
	out := make(map[int64]int64, len(m.rooms))
	for roomID, s := range m.rooms {
		out[roomID] = s.ID
	}
	return out
}

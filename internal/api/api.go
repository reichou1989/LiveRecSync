package api

import (
	"bytes"
	"context"
	"crypto/rand"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"io"
	"net"
	"net/http"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"time"

	"liverecsync/internal/cred"
	"liverecsync/internal/deps"
	"liverecsync/internal/media"
	"liverecsync/internal/model"
	"liverecsync/internal/platform"
	"liverecsync/internal/netx"
	"liverecsync/internal/protocol"
	"liverecsync/internal/recorder"
	"liverecsync/internal/resolve"
	"liverecsync/internal/sched"
	"liverecsync/internal/tunnel"
	"liverecsync/internal/vpslink"
	"liverecsync/internal/secret"
	"liverecsync/internal/store"
	"liverecsync/internal/version"
)

type Config struct {
	Version       string
	Arch          string
	OS            string
	AppUser       string
	ProcessUser   string
	ProcessUID    int
	RunUser       string
	Paths         map[string]string
	SocketPath    string
	StorageDir    string
	StorageSource string
	UDPPort       int
	UDPOK         bool
	UDPErr        string
	Dev           bool
	FallbackYtdlp string
	Authorized    []string
	SharePaths    []string
	APIToken      string
	MetaPath      string
}

type Server struct {
	Cfg      Config
	Store    *store.Store
	Box      *secret.Box
	Resolver *resolve.Resolver
	Deps     *deps.Manager
	Rec      *recorder.Manager
	Tools    media.Tools
	Cred     *cred.Provider
	Sched    *sched.Scheduler
	Tunnel   *tunnel.Server
	Link     *vpslink.Link
	Started  time.Time

	hysteriaMu     sync.Mutex
	hysteriaLatest string

	startMu  sync.Mutex
	starting map[int64]bool
	startErr map[int64]string
}

func (s *Server) Routes() *http.ServeMux {
	mux := http.NewServeMux()
	mux.HandleFunc("GET /api/status", s.handleStatus)
	mux.HandleFunc("GET /api/rooms", s.handleRooms)
	mux.HandleFunc("POST /api/rooms", s.handleAddRoom)
	mux.HandleFunc("POST /api/rooms/parse", s.handleParse)
	mux.HandleFunc("PUT /api/rooms/{id}", s.handleUpdateRoom)
	mux.HandleFunc("DELETE /api/rooms/{id}", s.handleDeleteRoom)
	mux.HandleFunc("POST /api/rooms/{id}/check", s.handleCheckRoom)
	mux.HandleFunc("GET /api/settings", s.handleSettings)
	mux.HandleFunc("PUT /api/settings", s.handleSaveSettings)
	mux.HandleFunc("PUT /api/platforms/{id}", s.handlePlatform)
	mux.HandleFunc("GET /api/deps", s.handleDeps)
	mux.HandleFunc("POST /api/deps/ytdlp/install", s.handleInstallYtdlp)
	mux.HandleFunc("POST /api/deps/ytdlp/check", s.handleCheckYtdlp)
	mux.HandleFunc("POST /api/deps/hysteria/check", s.handleCheckHysteria)
	mux.HandleFunc("GET /api/diagnose/auth", s.handleDiagnoseAuth)
	mux.HandleFunc("GET /api/media", s.handleMedia)
	mux.HandleFunc("GET /api/sessions", s.handleSessions)
	mux.HandleFunc("GET /api/files/{id}/download", s.handleFileDownload)
	mux.HandleFunc("POST /api/rooms/{id}/start", s.handleStartRoom)
	mux.HandleFunc("POST /api/rooms/{id}/stop", s.handleStopRoom)
	mux.HandleFunc("POST /api/debug/record", s.handleDebugRecord)
	mux.HandleFunc("POST /api/proxy/test", s.handleProxyTest)
	mux.HandleFunc("POST /api/debug/assign", s.handleDebugAssign)
	mux.HandleFunc("POST /api/debug/stop", s.handleDebugStop)
	mux.HandleFunc("GET /api/remote", s.handleRemoteList)
	mux.HandleFunc("POST /api/remote/stop", s.handleRemoteStop)
	mux.HandleFunc("GET /api/vps", s.handleVPSList)
	mux.HandleFunc("POST /api/vps", s.handleVPSCreate)
	mux.HandleFunc("DELETE /api/vps/{id}", s.handleVPSDelete)
	mux.HandleFunc("POST /api/vps/{id}/token", s.handleVPSToken)
	return mux
}

// ---------- status ----------

func (s *Server) handleStatus(w http.ResponseWriter, r *http.Request) {
	rooms, enabled, _ := s.Store.Counts()
	writeJSON(w, http.StatusOK, map[string]any{
		"app":        "liverecsync",
		"version":    s.Cfg.Version,
		"arch":       s.Cfg.Arch,
		"os":         s.Cfg.OS,
		"pid":        os.Getpid(),
		"started_at": s.Started.Format(time.RFC3339),
		"uptime_sec": int64(time.Since(s.Started).Seconds()),
		"paths":      s.Cfg.Paths,
		"app_user":   s.Cfg.AppUser,
		"proc_user":  s.Cfg.ProcessUser,
		"proc_uid":   s.Cfg.ProcessUID,
		"run_user":   s.Cfg.RunUser,
		"is_admin":   r.Header.Get("X-Trim-Isadmin"),
		"username":   r.Header.Get("X-Trim-Username"),
		"socket":     s.Cfg.SocketPath,
		"udp":        map[string]any{"port": s.Cfg.UDPPort, "ok": s.Cfg.UDPOK, "err": s.Cfg.UDPErr},
		"rooms":      map[string]int{"total": rooms, "enabled": enabled},
		"hysteria":   version.HysteriaCore,
	})
}

// ---------- rooms ----------

type roomOut struct {
	model.Room
	Recording bool   `json:"recording"`
	SessionID int64  `json:"session_id"`
	Live      bool   `json:"live"`
	LiveAt    int64  `json:"live_at"`
	Starting  bool   `json:"starting"`
	StartErr  string `json:"start_error,omitempty"`
	Remote    bool   `json:"remote"`
	RemoteVPS int64  `json:"remote_vps_id,omitempty"`
	TaskID    int64  `json:"task_id,omitempty"`
}

func (s *Server) handleRooms(w http.ResponseWriter, r *http.Request) {
	rooms, err := s.Store.Rooms()
	if err != nil {
		writeError(w, http.StatusInternalServerError, err.Error())
		return
	}
	out := make([]roomOut, 0, len(rooms))
	for _, v := range rooms {
		o := roomOut{Room: v}
		if s.Rec != nil {
			o.Recording = s.Rec.IsRecording(v.ID)
			o.SessionID = s.Rec.SessionID(v.ID)
		}
		if s.Sched != nil {
			st := s.Sched.Live(v.ID)
			o.Live = st.Live
			if st.Known {
				o.LiveAt = st.At.Unix()
			}
			if a, ok := s.Sched.RemoteOf(v.ID); ok {
				o.Remote = true
				o.RemoteVPS = a.VPSID
				o.TaskID = a.TaskID
			}
		}
		s.startMu.Lock()
		o.Starting = s.starting[v.ID]
		o.StartErr = s.startErr[v.ID]
		s.startMu.Unlock()
		out = append(out, o)
	}
	writeJSON(w, http.StatusOK, out)
}

type parseReq struct {
	URL string `json:"url"`
}

func (s *Server) handleParse(w http.ResponseWriter, r *http.Request) {
	var req parseReq
	if err := readJSON(r, &req); err != nil {
		writeError(w, http.StatusBadRequest, "请求格式不正确")
		return
	}
	pid, roomID, normalized, err := platform.Parse(req.URL)
	if err != nil {
		writeError(w, http.StatusBadRequest, err.Error())
		return
	}
	res := s.resolveFor(r.Context(), pid, normalized)
	writeJSON(w, http.StatusOK, map[string]any{
		"platform":   pid,
		"room_id":    roomID,
		"url":        normalized,
		"resolve":    res,
		"platform_name": platform.Name(pid),
	})
}

type addRoomReq struct {
	URL        string `json:"url"`
	Mode       string `json:"mode"`
	Priority   int    `json:"priority"`
	Note       string `json:"note"`
	AnchorName string `json:"anchor_name"`
}

func (s *Server) handleAddRoom(w http.ResponseWriter, r *http.Request) {
	var req addRoomReq
	if err := readJSON(r, &req); err != nil {
		writeError(w, http.StatusBadRequest, "请求格式不正确")
		return
	}
	pid, roomID, normalized, err := platform.Parse(req.URL)
	if err != nil {
		writeError(w, http.StatusBadRequest, err.Error())
		return
	}
	mode := req.Mode
	if mode != "remote" {
		mode = "local"
	}
	priority := req.Priority
	if priority < 1 || priority > 5 {
		priority = 3
	}
	anchor := strings.TrimSpace(req.AnchorName)
	needAnchor := anchor == ""
	if anchor == "" {
		anchor = roomID
	}
	id, err := s.Store.AddRoom(model.Room{
		Platform: pid, RoomID: roomID, AnchorName: anchor, URL: normalized,
		Mode: mode, Priority: priority, Enabled: true, Note: strings.TrimSpace(req.Note),
	})
	if err != nil {
		if strings.Contains(err.Error(), "UNIQUE") {
			writeError(w, http.StatusConflict, "这个直播间已经添加过了")
			return
		}
		writeError(w, http.StatusInternalServerError, err.Error())
		return
	}
	if needAnchor {
		go s.fillAnchor(id, pid, normalized, roomID)
	}
	room, _ := s.Store.Room(id)
	s.Store.LogEvent("info", "room", "添加直播间 "+anchor, id)
	writeJSON(w, http.StatusOK, map[string]any{"room": room})
}

type updateRoomReq struct {
	AnchorName string `json:"anchor_name"`
	Mode       string `json:"mode"`
	Priority   int    `json:"priority"`
	Enabled    *bool  `json:"enabled"`
	Note       string `json:"note"`
}

func (s *Server) handleUpdateRoom(w http.ResponseWriter, r *http.Request) {
	id, err := strconv.ParseInt(r.PathValue("id"), 10, 64)
	if err != nil {
		writeError(w, http.StatusBadRequest, "房间 ID 不正确")
		return
	}
	room, err := s.Store.Room(id)
	if err != nil {
		writeError(w, http.StatusNotFound, "直播间不存在")
		return
	}
	var req updateRoomReq
	if err := readJSON(r, &req); err != nil {
		writeError(w, http.StatusBadRequest, "请求格式不正确")
		return
	}
	if strings.TrimSpace(req.AnchorName) != "" {
		room.AnchorName = strings.TrimSpace(req.AnchorName)
	}
	if req.Mode == "local" || req.Mode == "remote" {
		room.Mode = req.Mode
	}
	if req.Priority >= 1 && req.Priority <= 5 {
		room.Priority = req.Priority
	}
	if req.Enabled != nil {
		room.Enabled = *req.Enabled
	}
	room.Note = strings.TrimSpace(req.Note)
	if err := s.Store.UpdateRoom(*room); err != nil {
		writeError(w, http.StatusInternalServerError, err.Error())
		return
	}
	writeJSON(w, http.StatusOK, room)
}

func (s *Server) handleDeleteRoom(w http.ResponseWriter, r *http.Request) {
	id, err := strconv.ParseInt(r.PathValue("id"), 10, 64)
	if err != nil {
		writeError(w, http.StatusBadRequest, "房间 ID 不正确")
		return
	}
	if err := s.Store.DeleteRoom(id); err != nil {
		writeError(w, http.StatusInternalServerError, err.Error())
		return
	}
	writeJSON(w, http.StatusOK, map[string]bool{"ok": true})
}

func (s *Server) handleCheckRoom(w http.ResponseWriter, r *http.Request) {
	id, err := strconv.ParseInt(r.PathValue("id"), 10, 64)
	if err != nil {
		writeError(w, http.StatusBadRequest, "房间 ID 不正确")
		return
	}
	room, err := s.Store.Room(id)
	if err != nil {
		writeError(w, http.StatusNotFound, "直播间不存在")
		return
	}
	res := s.resolveFor(r.Context(), room.Platform, room.URL)
	if res.Anchor != "" && res.Anchor != room.AnchorName {
		room.AnchorName = res.Anchor
		_ = s.Store.UpdateRoom(*room)
	}
	writeJSON(w, http.StatusOK, map[string]any{"room": room, "resolve": res})
}

// resolveFor runs yt-dlp with the platform's stored cookie and proxy.
func (s *Server) resolveFor(ctx context.Context, platformID, pageURL string) *resolve.Result {
	ctx, cancel := context.WithTimeout(ctx, 60*time.Second)
	defer cancel()
	r := s.resolverWithYtdlp()
	return s.Cred.CachedResolve(ctx, r, platformID, pageURL)
}

// resolverWithYtdlp returns a resolver copy pointing at the managed yt-dlp,
// falling back to a bundled or system binary.
func (s *Server) resolverWithYtdlp() *resolve.Resolver {
	r := *s.Resolver
	if p := s.Deps.Path(); p != "" {
		r.Ytdlp = p
	} else if s.Cfg.FallbackYtdlp != "" {
		r.Ytdlp = s.Cfg.FallbackYtdlp
	}
	return &r
}

// ---------- settings ----------

func (s *Server) handleSettings(w http.ResponseWriter, r *http.Request) {
	settings, err := s.Store.Settings()
	if err != nil {
		writeError(w, http.StatusInternalServerError, err.Error())
		return
	}
	plats, err := s.Store.Platforms()
	if err != nil {
		writeError(w, http.StatusInternalServerError, err.Error())
		return
	}
	hasProxy := false
	if blob, err := s.Store.Proxy(); err == nil && len(blob) > 0 {
		hasProxy = true
	}
	yt := s.Deps.State()
	ytOK, ytVer, ytPath := yt.Installed, yt.Version, yt.Path
	if !ytOK && s.Cfg.FallbackYtdlp != "" {
		if fi, err := os.Stat(s.Cfg.FallbackYtdlp); err == nil && !fi.IsDir() {
			ytOK, ytVer, ytPath = true, "内置/系统", s.Cfg.FallbackYtdlp
		}
	}
	writeJSON(w, http.StatusOK, map[string]any{
		"settings":  settings,
		"platforms": plats,
		"has_proxy": hasProxy,
		"storage":   map[string]any{"dir": s.effectiveStorage(settings), "source": s.storageSource(settings), "authorized": s.Cfg.Authorized},
		"ytdlp":     map[string]any{"ok": ytOK, "version": ytVer, "path": ytPath, "managed": yt.Installed},
	})
}

type saveSettingsReq struct {
	Settings model.Settings `json:"settings"`
	ProxyURL *string        `json:"proxy_url"`
}

func (s *Server) handleSaveSettings(w http.ResponseWriter, r *http.Request) {
	var req saveSettingsReq
	if err := readJSON(r, &req); err != nil {
		writeError(w, http.StatusBadRequest, "请求格式不正确")
		return
	}
	st := req.Settings
	if err := validateSettings(&st); err != nil {
		writeError(w, http.StatusBadRequest, err.Error())
		return
	}
	if err := s.Store.SaveSettings(st); err != nil {
		writeError(w, http.StatusInternalServerError, err.Error())
		return
	}
	if req.ProxyURL != nil {
		blob, err := s.Box.Seal(strings.TrimSpace(*req.ProxyURL))
		if err != nil {
			writeError(w, http.StatusInternalServerError, "保存代理失败")
			return
		}
		if err := s.Store.SetProxy(blob); err != nil {
			writeError(w, http.StatusInternalServerError, err.Error())
			return
		}
	}
	writeJSON(w, http.StatusOK, map[string]bool{"ok": true})
}

type platformReq struct {
	UseProxy *bool   `json:"use_proxy"`
	Cookie   *string `json:"cookie"`
	Username *string `json:"username"`
	Password *string `json:"password"`
}

func (s *Server) handlePlatform(w http.ResponseWriter, r *http.Request) {
	id := r.PathValue("id")
	if _, ok := platform.Get(id); !ok {
		writeError(w, http.StatusNotFound, "平台不存在")
		return
	}
	var req platformReq
	if err := readJSON(r, &req); err != nil {
		writeError(w, http.StatusBadRequest, "请求格式不正确")
		return
	}
	upd := store.PlatformUpdate{}
	if req.UseProxy != nil {
		upd.UseProxy = *req.UseProxy
	} else {
		// keep current value
		states, _ := s.Store.Platforms()
		for _, st := range states {
			if st.ID == id {
				upd.UseProxy = st.UseProxy
			}
		}
	}
	seal := func(p *string) (*[]byte, error) {
		if p == nil {
			return nil, nil
		}
		b, err := s.Box.Seal(strings.TrimSpace(*p))
		if err != nil {
			return nil, err
		}
		return &b, nil
	}
	var err error
	if upd.Cookie, err = seal(req.Cookie); err != nil {
		writeError(w, http.StatusInternalServerError, "加密失败")
		return
	}
	if upd.Username, err = seal(req.Username); err != nil {
		writeError(w, http.StatusInternalServerError, "加密失败")
		return
	}
	if upd.Password, err = seal(req.Password); err != nil {
		writeError(w, http.StatusInternalServerError, "加密失败")
		return
	}
	if err := s.Store.SetPlatform(id, upd); err != nil {
		writeError(w, http.StatusInternalServerError, err.Error())
		return
	}
	if s.Cred != nil {
		s.Cred.Invalidate(id)
	}
	writeJSON(w, http.StatusOK, map[string]bool{"ok": true})
}

// ---------- helpers ----------

func (s *Server) effectiveStorage(st model.Settings) string {
	if strings.TrimSpace(st.StorageDir) != "" {
		return st.StorageDir
	}
	return s.Cfg.StorageDir
}

func (s *Server) storageSource(st model.Settings) string {
	if strings.TrimSpace(st.StorageDir) != "" {
		return "settings"
	}
	return s.Cfg.StorageSource
}

func validateSettings(st *model.Settings) error {
	clamp := func(v *int, lo, hi int) {
		if *v < lo {
			*v = lo
		}
		if *v > hi {
			*v = hi
		}
	}
	clamp(&st.SegmentMinutes, 10, 360)
	clamp(&st.GapMinutes, 1, 60)
	clamp(&st.CheckSeconds, 30, 600)
	clamp(&st.PauseFailures, 3, 50)
	clamp(&st.LogRetention, 1, 365)
	clamp(&st.UDPPort, 1024, 65535)
	clamp(&st.BandwidthMbps, 0, 200)
	st.Line1Host = strings.TrimSpace(st.Line1Host)
	st.Line2Host = strings.TrimSpace(st.Line2Host)
	st.StorageDir = strings.TrimSpace(st.StorageDir)
	if st.StorageDir != "" {
		fi, err := os.Stat(st.StorageDir)
		if err != nil || !fi.IsDir() {
			return fmt.Errorf("存储目录不存在：%s", st.StorageDir)
		}
		probe := filepath.Join(st.StorageDir, ".liverecsync-write-test")
		if err := os.WriteFile(probe, []byte("ok"), 0o644); err != nil {
			return fmt.Errorf("存储目录不可写：%s", st.StorageDir)
		}
		_ = os.Remove(probe)
	}
	return nil
}

// ---------- dependencies ----------

func (s *Server) handleDeps(w http.ResponseWriter, r *http.Request) {
	s.hysteriaMu.Lock()
	latest := s.hysteriaLatest
	s.hysteriaMu.Unlock()
	writeJSON(w, http.StatusOK, map[string]any{
		"ytdlp":           s.Deps.State(),
		"hysteria":        version.HysteriaCore,
		"hysteria_latest": latest,
	})
}

// ---------- diagnostics ----------

func (s *Server) handleDiagnoseAuth(w http.ResponseWriter, r *http.Request) {
	out := map[string]any{
		"api_token_present": s.Cfg.APIToken != "",
		"accessible_paths":  s.Cfg.Authorized,
		"share_paths":       s.Cfg.SharePaths,
		"app_user":          s.Cfg.AppUser,
		"proc_user":         s.Cfg.ProcessUser,
		"proc_uid":          s.Cfg.ProcessUID,
	}
	meta := map[string]any{"path": s.Cfg.MetaPath}
	if s.Cfg.MetaPath != "" {
		if fi, err := os.Stat(s.Cfg.MetaPath); err != nil {
			meta["error"] = err.Error()
		} else if fi.IsDir() {
			ents, _ := os.ReadDir(s.Cfg.MetaPath)
			var names []string
			for _, e := range ents {
				names = append(names, e.Name())
			}
			meta["files"] = names
		} else if fi.Size() < 64<<10 {
			b, _ := os.ReadFile(s.Cfg.MetaPath)
			meta["content"] = string(b)
		}
	}
	out["meta"] = meta
	out["appmeta"] = s.compareAppMeta()
	// The API token is usually a JWT; show its claims (never the signature) so
	// the granted scopes can be checked from the UI.
	if tok := s.Cfg.APIToken; tok != "" {
		parts := strings.Split(tok, ".")
		if len(parts) == 3 {
			if b, err := base64.RawURLEncoding.DecodeString(parts[1]); err == nil {
				var claims any
				if json.Unmarshal(b, &claims) == nil {
					out["token_claims"] = claims
				} else {
					out["token_claims"] = string(b)
				}
			}
		} else if len(tok) > 16 {
			out["token_prefix"] = tok[:8] + "…" + tok[len(tok)-8:]
		}
	}
	for _, req := range []string{"trim.file.getUserAccessibleFolders", "trim.file.getSharedAccessibleFolders"} {
		res, err := s.callOpenAPI(req)
		if err != nil {
			out[req] = map[string]any{"error": err.Error()}
		} else {
			out[req] = res
		}
	}
	writeJSON(w, http.StatusOK, out)
}

// compareAppMeta inspects the installed metadata of our app and a known-good
// reference app (autofilemover) to see how permissions are registered.
func (s *Server) compareAppMeta() map[string]any {
	out := map[string]any{"list": dirNames("/vol1/@appmeta")}
	for _, app := range []string{"liverecsync", "autofilemover"} {
		base := "/vol1/@appmeta/" + app
		info := map[string]any{
			"files":    dirNames(base),
			"contents": readSmallDir(base, 8192, 10),
			"resource": readSmallFile("/var/apps/"+app+"/config/resource", 8192),
			"manifest": readSmallFile("/var/apps/"+app+"/manifest", 16384),
		}
		out[app] = info
	}
	return out
}

func dirNames(path string) any {
	ents, err := os.ReadDir(path)
	if err != nil {
		return map[string]string{"error": err.Error()}
	}
	var names []string
	for _, e := range ents {
		names = append(names, e.Name())
	}
	return names
}

func readSmallDir(path string, max int, limit int) map[string]string {
	out := map[string]string{}
	ents, err := os.ReadDir(path)
	if err != nil {
		out["error"] = err.Error()
		return out
	}
	for i, e := range ents {
		if i >= limit || e.IsDir() {
			break
		}
		if b := readSmallFile(path+"/"+e.Name(), max); b != "" {
			out[e.Name()] = b
		}
	}
	return out
}

func readSmallFile(path string, max int) string {
	fi, err := os.Stat(path)
	if err != nil || fi.IsDir() || fi.Size() > int64(max) {
		return ""
	}
	b, err := os.ReadFile(path)
	if err != nil {
		return ""
	}
	return string(b)
}

func (s *Server) callOpenAPI(reqName string) (map[string]any, error) {
	if s.Cfg.APIToken == "" {
		return nil, fmt.Errorf("没有 TRIM_API_TOKEN")
	}
	payload, _ := json.Marshal(map[string]any{
		"reqId":   fmt.Sprintf("%d", time.Now().UnixNano()),
		"req":     reqName,
		"appName": "liverecsync",
		"data":    map[string]any{},
	})
	tr := &http.Transport{DialContext: func(ctx context.Context, _, _ string) (net.Conn, error) {
		return (&net.Dialer{}).DialContext(ctx, "unix", "/var/run/trim_open_gateway_apiscope.socket")
	}}
	client := &http.Client{Transport: tr, Timeout: 10 * time.Second}
	req, err := http.NewRequestWithContext(context.Background(), http.MethodPost, "http://localhost/api/v1/trimapp", bytes.NewReader(payload))
	if err != nil {
		return nil, err
	}
	req.Header.Set("Authorization", "Bearer "+s.Cfg.APIToken)
	req.Header.Set("Content-Type", "application/json")
	resp, err := client.Do(req)
	if err != nil {
		return nil, err
	}
	defer resp.Body.Close()
	b, _ := io.ReadAll(io.LimitReader(resp.Body, 1<<20))
	out := map[string]any{"http": resp.StatusCode}
	var parsed any
	if json.Unmarshal(b, &parsed) == nil {
		out["body"] = parsed
	} else {
		out["body"] = string(b)
	}
	return out, nil
}


// ---------- local recording ----------

func (s *Server) handleMedia(w http.ResponseWriter, r *http.Request) {
	settings, _ := s.Store.Settings()
	active := map[int64]int64{}
	if s.Rec != nil {
		active = s.Rec.Active()
	}
	writeJSON(w, http.StatusOK, map[string]any{
		"ffmpeg":  s.Tools.FFmpeg,
		"ffprobe": s.Tools.FFprobe,
		"ok":      s.Tools.Available(),
		"version": s.Tools.Version(),
		"storage": s.effectiveStorage(settings),
		"active":  active,
	})
}

type sessionOut struct {
	model.Session
	Files []model.File `json:"files"`
}

func (s *Server) handleSessions(w http.ResponseWriter, r *http.Request) {
	limit, _ := strconv.Atoi(r.URL.Query().Get("limit"))
	sessions, err := s.Store.Sessions(limit)
	if err != nil {
		writeError(w, http.StatusInternalServerError, err.Error())
		return
	}
	out := make([]sessionOut, 0, len(sessions))
	for _, v := range sessions {
		files, _ := s.Store.FilesBySession(v.ID)
		if files == nil {
			files = []model.File{}
		}
		out = append(out, sessionOut{Session: v, Files: files})
	}
	writeJSON(w, http.StatusOK, out)
}

func (s *Server) handleFileDownload(w http.ResponseWriter, r *http.Request) {
	id, err := strconv.ParseInt(r.PathValue("id"), 10, 64)
	if err != nil {
		writeError(w, http.StatusBadRequest, "文件 ID 不正确")
		return
	}
	f, err := s.Store.FileByID(id)
	if err != nil {
		writeError(w, http.StatusNotFound, "文件不存在")
		return
	}
	root := s.Cfg.StorageDir
	if rel, e := filepath.Rel(root, f.Path); e != nil || strings.HasPrefix(rel, "..") {
		writeError(w, http.StatusForbidden, "文件不在存储目录内")
		return
	}
	if _, e := os.Stat(f.Path); e != nil {
		writeError(w, http.StatusNotFound, "文件已被移动或删除")
		return
	}
	w.Header().Set("Content-Type", "video/mp4")
	http.ServeFile(w, r, f.Path)
}

func (s *Server) handleStartRoom(w http.ResponseWriter, r *http.Request) {
	if s.Rec == nil {
		writeError(w, http.StatusServiceUnavailable, "录制模块未启用")
		return
	}
	id, err := strconv.ParseInt(r.PathValue("id"), 10, 64)
	if err != nil {
		writeError(w, http.StatusBadRequest, "房间 ID 不正确")
		return
	}
	room, err := s.Store.Room(id)
	if err != nil {
		writeError(w, http.StatusNotFound, "直播间不存在")
		return
	}
	if s.Rec.IsRecording(id) {
		writeError(w, http.StatusConflict, "这个直播间正在录制")
		return
	}
	s.setStarting(id, true)
	go func(room model.Room) {
		defer s.setStarting(id, false)
		ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
		defer cancel()
		res := s.resolveFor(ctx, room.Platform, room.URL)
		if res.Error != "" {
			s.setStartErr(id, "解析失败："+res.Error)
			s.Store.LogEvent("warn", "record", "开始录制失败："+res.Error, id)
			return
		}
		if !res.Live {
			s.setStartErr(id, "直播间未开播")
			return
		}
		ua := ""
		if v, ok := res.Headers["User-Agent"]; ok {
			ua = v
		}
		settings, _ := s.Store.Settings()
		if _, err := s.Rec.Start(room, res.StreamURL, res.Headers, ua, settings.SegmentMinutes); err != nil {
			s.setStartErr(id, err.Error())
			s.Store.LogEvent("warn", "record", "开始录制失败："+err.Error(), id)
			return
		}
		s.setStartErr(id, "")
		s.Store.LogEvent("info", "record", "开始录制", id)
	}(*room)
	writeJSON(w, http.StatusOK, map[string]any{"ok": true, "starting": true})
}

func (s *Server) handleStopRoom(w http.ResponseWriter, r *http.Request) {
	id, err := strconv.ParseInt(r.PathValue("id"), 10, 64)
	if err != nil {
		writeError(w, http.StatusBadRequest, "房间 ID 不正确")
		return
	}
	if s.Sched != nil {
		if a, ok := s.Sched.RemoteOf(id); ok {
			go func(taskID int64) {
				if err := s.Sched.StopRemoteByTask(taskID); err != nil {
					s.Store.LogEvent("warn", "vps", "停止远程任务失败："+err.Error(), id)
				}
			}(a.TaskID)
			writeJSON(w, http.StatusOK, map[string]bool{"ok": true})
			return
		}
	}
	if s.Rec == nil {
		writeError(w, http.StatusServiceUnavailable, "录制模块未启用")
		return
	}
	go func() {
		if err := s.Rec.Stop(id); err != nil {
			s.Store.LogEvent("warn", "record", "停止录制失败："+err.Error(), id)
		}
	}()
	writeJSON(w, http.StatusOK, map[string]bool{"ok": true})
}

func (s *Server) handleDebugRecord(w http.ResponseWriter, r *http.Request) {
	if !s.Cfg.Dev && os.Getenv("LRS_ALLOW_DEBUG") != "1" {
		http.NotFound(w, r)
		return
	}
	var req struct {
		URL      string `json:"url"`
		Anchor   string `json:"anchor"`
		Segment  int    `json:"segment"`
	}
	if err := readJSON(r, &req); err != nil || req.URL == "" {
		writeError(w, http.StatusBadRequest, "需要 url")
		return
	}
	if s.Rec == nil {
		writeError(w, http.StatusServiceUnavailable, "录制模块未启用")
		return
	}
	anchor := req.Anchor
	if anchor == "" {
		anchor = "debug"
	}
	room := model.Room{Platform: "soop", RoomID: "debug", AnchorName: anchor, Mode: "local"}
	sess, err := s.Rec.Start(room, req.URL, nil, "", req.Segment)
	if err != nil {
		writeError(w, http.StatusInternalServerError, err.Error())
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{"ok": true, "session_id": sess.ID})
}


func (s *Server) setStarting(id int64, v bool) {
	s.startMu.Lock()
	defer s.startMu.Unlock()
	if s.starting == nil {
		s.starting = map[int64]bool{}
	}
	s.starting[id] = v
}

func (s *Server) setStartErr(id int64, msg string) {
	s.startMu.Lock()
	defer s.startMu.Unlock()
	if s.startErr == nil {
		s.startErr = map[int64]string{}
	}
	if msg == "" {
		delete(s.startErr, id)
	} else {
		s.startErr[id] = msg
	}
}

func (s *Server) fillAnchor(id int64, platformID, pageURL, fallback string) {
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()
	res := s.resolveFor(ctx, platformID, pageURL)
	if res.Anchor == "" {
		return
	}
	room, err := s.Store.Room(id)
	if err != nil || room.AnchorName != fallback {
		return
	}
	room.AnchorName = res.Anchor
	_ = s.Store.UpdateRoom(*room)
}

func (s *Server) handleProxyTest(w http.ResponseWriter, r *http.Request) {
	var req struct {
		URL string `json:"url"`
	}
	_ = readJSON(r, &req)
	raw := strings.TrimSpace(req.URL)
	if raw == "" {
		if blob, err := s.Store.Proxy(); err == nil {
			if v, e := s.Box.Open(blob); e == nil {
				raw = v
			}
		}
	}
	if raw == "" {
		writeError(w, http.StatusBadRequest, "没有填写代理地址")
		return
	}
	addr, _, err := netx.Parse(raw)
	if err != nil {
		writeError(w, http.StatusBadRequest, err.Error())
		return
	}
	out := map[string]any{"proxy": addr}
	start := time.Now()
	conn, err := net.DialTimeout("tcp", addr, 8*time.Second)
	if err != nil {
		out["ok"] = false
		out["error"] = "连接代理主机失败：" + err.Error()
		writeJSON(w, http.StatusOK, out)
		return
	}
	out["tcp_ms"] = time.Since(start).Milliseconds()
	_ = conn.Close()

	client, err := netx.HTTPClient(raw, 15*time.Second)
	if err != nil {
		out["ok"] = false
		out["error"] = err.Error()
		writeJSON(w, http.StatusOK, out)
		return
	}
	start = time.Now()
	exit := ""
	var lastErr error
	for _, u := range []string{"https://api.ipify.org?format=json", "https://ifconfig.me/ip"} {
		resp, e := client.Get(u)
		if e != nil {
			lastErr = e
			continue
		}
		b, _ := io.ReadAll(io.LimitReader(resp.Body, 4096))
		_ = resp.Body.Close()
		if resp.StatusCode != http.StatusOK {
			lastErr = fmt.Errorf("HTTP %d", resp.StatusCode)
			continue
		}
		exit = parseExitIP(string(b))
		if exit != "" {
			break
		}
	}
	out["http_ms"] = time.Since(start).Milliseconds()
	if exit == "" {
		out["ok"] = false
		if lastErr != nil {
			out["error"] = "代理已连通，但访问外网失败：" + lastErr.Error()
		} else {
			out["error"] = "代理已连通，但没有拿到出口 IP"
		}
	} else {
		out["ok"] = true
		out["exit_ip"] = exit
	}
	writeJSON(w, http.StatusOK, out)
}

func parseExitIP(s string) string {
	s = strings.TrimSpace(s)
	if strings.HasPrefix(s, "{") {
		var v struct {
			IP string `json:"ip"`
		}
		if json.Unmarshal([]byte(s), &v) == nil {
			return strings.TrimSpace(v.IP)
		}
		return ""
	}
	if len(s) > 64 {
		return ""
	}
	return s
}


// ---------- VPS ----------

func (s *Server) handleVPSList(w http.ResponseWriter, r *http.Request) {
	rows, err := s.Store.VPSList()
	if err != nil {
		writeError(w, http.StatusInternalServerError, err.Error())
		return
	}
	out := make([]map[string]any, 0, len(rows))
	for _, v := range rows {
		online := false
		var stats any
		if s.Tunnel != nil {
			if t := s.Tunnel.Online(v.ID); !t.IsZero() && time.Since(t) < 35*time.Second {
				online = true
			}
			if st, ok := s.Tunnel.Stats(v.ID); ok {
				stats = st
			}
		}
		if !online && v.LastSeen > 0 && time.Since(time.Unix(v.LastSeen, 0)) < 35*time.Second {
			online = true
		}
		out = append(out, map[string]any{
			"id": v.ID, "name": v.Name, "online": online, "last_seen": v.LastSeen,
			"version": v.Version, "arch": v.Arch, "hostname": v.Hostname, "stats": stats,
		})
	}
	writeJSON(w, http.StatusOK, out)
}

func (s *Server) handleVPSCreate(w http.ResponseWriter, r *http.Request) {
	if s.Tunnel == nil {
		writeError(w, http.StatusConflict, "回传未开启，请先在 网络 → 回传 打开并保存")
		return
	}
	var req struct {
		Name string `json:"name"`
	}
	_ = readJSON(r, &req)
	name := strings.TrimSpace(req.Name)
	if name == "" {
		name = "VPS"
	}
	password := randToken(18)
	token := randToken(24)
	pwEnc, err := s.Box.Seal(password)
	if err != nil {
		writeError(w, http.StatusInternalServerError, "加密失败")
		return
	}
	tokEnc, err := s.Box.Seal(token)
	if err != nil {
		writeError(w, http.StatusInternalServerError, "加密失败")
		return
	}
	id, err := s.Store.AddVPS(name, pwEnc, tokEnc, time.Now().Add(30*time.Minute).Unix())
	if err != nil {
		writeError(w, http.StatusInternalServerError, err.Error())
		return
	}
	cmd, err := s.installCommand(token)
	if err != nil {
		_ = s.Store.DeleteVPS(id)
		writeError(w, http.StatusConflict, err.Error())
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{"id": id, "token": token, "command": cmd})
}

func (s *Server) handleVPSDelete(w http.ResponseWriter, r *http.Request) {
	id, err := strconv.ParseInt(r.PathValue("id"), 10, 64)
	if err != nil {
		writeError(w, http.StatusBadRequest, "ID 不正确")
		return
	}
	if err := s.Store.DeleteVPS(id); err != nil {
		writeError(w, http.StatusInternalServerError, err.Error())
		return
	}
	writeJSON(w, http.StatusOK, map[string]bool{"ok": true})
}

func (s *Server) handleVPSToken(w http.ResponseWriter, r *http.Request) {
	if s.Tunnel == nil {
		writeError(w, http.StatusConflict, "回传未开启")
		return
	}
	id, err := strconv.ParseInt(r.PathValue("id"), 10, 64)
	if err != nil {
		writeError(w, http.StatusBadRequest, "ID 不正确")
		return
	}
	if _, err := s.Store.VPSByID(id); err != nil {
		writeError(w, http.StatusNotFound, "VPS 不存在")
		return
	}
	token := randToken(24)
	tokEnc, err := s.Box.Seal(token)
	if err != nil {
		writeError(w, http.StatusInternalServerError, "加密失败")
		return
	}
	if err := s.Store.NewVPSToken(id, tokEnc, time.Now().Add(30*time.Minute).Unix()); err != nil {
		writeError(w, http.StatusInternalServerError, err.Error())
		return
	}
	cmd, err := s.installCommand(token)
	if err != nil {
		writeError(w, http.StatusConflict, err.Error())
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{"token": token, "command": cmd})
}

func (s *Server) installCommand(token string) (string, error) {
	st, _ := s.Store.Settings()
	var hosts []string
	for _, l := range st.Lines {
		h := strings.TrimSpace(l.Host)
		if h == "" {
			h = strings.TrimSpace(l.IP)
		}
		if h != "" {
			hosts = append(hosts, strings.TrimPrefix(strings.TrimPrefix(h, "http://"), "https://"))
		}
	}
	for _, h := range []string{st.Line1Host, st.Line2Host} {
		if strings.TrimSpace(h) != "" {
			hosts = append(hosts, strings.TrimSpace(h))
		}
	}
	if len(hosts) == 0 {
		return "", fmt.Errorf("请先在 网络 → 回传 里配置至少一条线路（域名或 IP）")
	}
	obfs := ""
	fp := ""
	if s.Tunnel != nil {
		obfs = s.Tunnel.Obfs()
		fp = s.Tunnel.Fingerprint()
	}
	return fmt.Sprintf("curl -fsSL https://github.com/reichou1989/LiveRecSync/releases/latest/download/install-vps.sh | sudo bash -s -- --token %s --hosts %s --port %d --obfs %s --pin %s",
		token, strings.Join(hosts, ","), st.UDPPort, obfs, fp), nil
}

func randToken(n int) string {
	b := make([]byte, n)
	if _, err := rand.Read(b); err != nil {
		return strconv.FormatInt(time.Now().UnixNano(), 36)
	}
	return base64.RawURLEncoding.EncodeToString(b)
}

func (s *Server) handleCheckHysteria(w http.ResponseWriter, r *http.Request) {
	v, err := deps.LatestTag(r.Context(), "apernet/hysteria")
	if err != nil {
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}
	s.hysteriaMu.Lock()
	s.hysteriaLatest = v
	s.hysteriaMu.Unlock()
	writeJSON(w, http.StatusOK, map[string]any{"latest": v, "current": version.HysteriaCore})
}

type installYtdlpReq struct {
	Version string `json:"version"`
}

func (s *Server) handleInstallYtdlp(w http.ResponseWriter, r *http.Request) {
	var req installYtdlpReq
	_ = readJSON(r, &req)
	if err := s.Deps.Install(strings.TrimSpace(req.Version)); err != nil {
		writeError(w, http.StatusConflict, err.Error())
		return
	}
	writeJSON(w, http.StatusOK, map[string]bool{"ok": true})
}

func (s *Server) handleCheckYtdlp(w http.ResponseWriter, r *http.Request) {
	v, err := s.Deps.CheckLatest(r.Context())
	if err != nil {
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{"latest": v})
}

func writeJSON(w http.ResponseWriter, code int, v any) {
	w.Header().Set("Content-Type", "application/json; charset=utf-8")
	w.Header().Set("Cache-Control", "no-store")
	w.WriteHeader(code)
	_ = json.NewEncoder(w).Encode(v)
}

func writeError(w http.ResponseWriter, code int, msg string) {
	writeJSON(w, code, map[string]string{"error": msg})
}

func readJSON(r *http.Request, v any) error {
	defer r.Body.Close()
	dec := json.NewDecoder(http.MaxBytesReader(nil, r.Body, 1<<20))
	if err := dec.Decode(v); err != nil {
		return err
	}
	return nil
}

// handleDebugAssign sends a remote recording task to a VPS (development only).
func (s *Server) handleDebugAssign(w http.ResponseWriter, r *http.Request) {
	if !s.Cfg.Dev && os.Getenv("LRS_ALLOW_DEBUG") != "1" {
		http.NotFound(w, r)
		return
	}
	if s.Link == nil {
		writeError(w, http.StatusServiceUnavailable, "隧道未启用")
		return
	}
	var req struct {
		VPSID   int64  `json:"vps_id"`
		RoomID  int64  `json:"room_id"`
		URL     string `json:"url"`
		Anchor  string `json:"anchor"`
		Segment int    `json:"segment"`
	}
	if err := readJSON(r, &req); err != nil || req.URL == "" {
		writeError(w, http.StatusBadRequest, "需要 url")
		return
	}
	if !s.Link.IsOnline(req.VPSID) {
		writeError(w, http.StatusConflict, "VPS 不在线")
		return
	}
	anchor := req.Anchor
	if anchor == "" {
		anchor = "debug"
	}
	sessionID, err := s.Store.AddSession(req.RoomID, "soop", anchor, "remote")
	if err != nil {
		writeError(w, http.StatusInternalServerError, err.Error())
		return
	}
	task := protocol.TaskAssign{
		TaskID: sessionID, SessionID: sessionID, RoomKey: "debug", Platform: "soop",
		AnchorName: anchor, URL: req.URL, SliceSeconds: req.Segment,
	}
	s.Link.RegisterTask(task)
	if err := s.Link.Send(req.VPSID, protocol.TypeTaskAssign, task); err != nil {
		s.Link.UnregisterTask(task.TaskID)
		_ = s.Store.CloseSession(sessionID, 0, "派发失败")
		writeError(w, http.StatusInternalServerError, err.Error())
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{"ok": true, "session_id": sessionID})
}

func (s *Server) handleDebugStop(w http.ResponseWriter, r *http.Request) {
	if !s.Cfg.Dev && os.Getenv("LRS_ALLOW_DEBUG") != "1" {
		http.NotFound(w, r)
		return
	}
	var req struct {
		SessionID int64 `json:"session_id"`
	}
	if err := readJSON(r, &req); err != nil || req.SessionID == 0 {
		writeError(w, http.StatusBadRequest, "需要 session_id")
		return
	}
	if s.Link != nil {
		s.Link.CloseSession(req.SessionID, "调试停止")
	}
	writeJSON(w, http.StatusOK, map[string]bool{"ok": true})
}

func (s *Server) handleRemoteList(w http.ResponseWriter, r *http.Request) {
	if s.Sched == nil {
		writeJSON(w, http.StatusOK, []any{})
		return
	}
	writeJSON(w, http.StatusOK, s.Sched.Assignments())
}

func (s *Server) handleRemoteStop(w http.ResponseWriter, r *http.Request) {
	if s.Sched == nil {
		writeError(w, http.StatusServiceUnavailable, "调度器未启用")
		return
	}
	var req struct {
		TaskID int64 `json:"task_id"`
	}
	if err := readJSON(r, &req); err != nil || req.TaskID == 0 {
		writeError(w, http.StatusBadRequest, "需要 task_id")
		return
	}
	if err := s.Sched.StopRemoteByTask(req.TaskID); err != nil {
		writeError(w, http.StatusConflict, err.Error())
		return
	}
	writeJSON(w, http.StatusOK, map[string]bool{"ok": true})
}

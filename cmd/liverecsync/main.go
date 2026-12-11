// Command liverecsync is the NAS-side application of 直播录传 / LiveRecSync.
package main

import (
	"context"
	"errors"
	"fmt"
	"log"
	"mime"
	"net"
	"net/http"
	"os"
	"os/exec"
	"os/signal"
	"os/user"
	"path"
	"path/filepath"
	"runtime"
	"strings"
	"syscall"
	"time"

	"liverecsync/internal/api"
	"liverecsync/internal/cred"
	"liverecsync/internal/deps"
	"liverecsync/internal/media"
	"liverecsync/internal/model"
	"liverecsync/internal/recorder"
	"liverecsync/internal/resolve"
	"liverecsync/internal/sched"
	"liverecsync/internal/secret"
	"liverecsync/internal/store"
	"liverecsync/internal/tunnel"
	"liverecsync/internal/vpslink"
	"liverecsync/web"
)

const gatewayPrefix = "/app/liverecsync"

type env struct {
	appDest    string
	pkgEtc     string
	pkgVar     string
	pkgTmp     string
	pkgHome    string
	appUser    string
	runUser    string
	version    string
	arch       string
	osVer      string
	sharePaths []string
	authorized []string
	dev        bool
}

func main() {
	log.SetFlags(log.LstdFlags)
	log.SetPrefix("[liverecsync] ")

	e := loadEnv()
	started := time.Now()

	dataDir := e.pkgVar
	if e.dev {
		dataDir = "data"
	}
	if err := os.MkdirAll(dataDir, 0o755); err != nil {
		fatal("创建数据目录失败：" + err.Error())
	}
	st, err := store.Open(filepath.Join(dataDir, "liverecsync.db"))
	if err != nil {
		fatal("打开数据库失败：" + err.Error())
	}
	defer st.Close()

	keyPath := filepath.Join(e.pkgEtc, "secret.key")
	if e.dev {
		keyPath = filepath.Join(dataDir, "secret.key")
	}
	box, err := secret.LoadOrCreate(keyPath)
	if err != nil {
		fatal("加载密钥失败：" + err.Error())
	}

	settings, err := st.Settings()
	if err != nil {
		log.Printf("warning: load settings: %v", err)
		settings = model.DefaultSettings()
	}
	udpPort := settings.UDPPort
	if udpPort == 0 {
		udpPort = 50506
	}

	storageDir, storageSource := pickStorage(settings, e)
	log.Printf("storage: %s (%s)", storageDir, storageSource)

	tools := media.Detect()
	if tools.Available() {
		log.Printf("ffmpeg: %s", tools.FFmpeg)
	} else {
		log.Printf("ffmpeg not found; recording disabled until a binary is available")
	}
	recMgr := recorder.New(st, tools, storageDir, log.Printf)
	credentials := cred.New(st, box)
	resolver := &resolve.Resolver{Ytdlp: findYtdlp(e), TempDir: e.pkgTmp}
	depsMgr := deps.New(filepath.Join(dataDir, "bin"))
	if st := depsMgr.State(); st.Installed {
		log.Printf("yt-dlp (managed): %s", st.Version)
	} else {
		log.Printf("yt-dlp not installed; download it from the settings page")
	}

	link := vpslink.New(st, credentials, resolver, func() string {
		if p := depsMgr.Path(); p != "" {
			return p
		}
		return findYtdlp(e)
	}, storageDir, func() model.Settings { v, _ := st.Settings(); return v }, tools.FFmpeg, log.Printf)
	link.FFprobe = tools.FFprobe

	var udpConn net.PacketConn
	var tun *tunnel.Server
	var udpOK bool
	var udpErr string
	if settings.ReturnEnabled {
		etcDir := e.pkgEtc
		if e.dev {
			etcDir = dataDir
		}
		tun = tunnel.New(tunnel.Config{
			CertPath:    filepath.Join(etcDir, "tls.crt"),
			KeyPath:     filepath.Join(etcDir, "tls.key"),
			ObfsPath:    filepath.Join(etcDir, "tunnel.obfs"),
			ControlAddr: "127.0.0.1:38471",
			Store:       st,
			Box:         box,
			Settings:    func() model.Settings { v, _ := st.Settings(); return v },
			Logf:        log.Printf,
			OnReady:     link.OnReady,
			OnClose:     link.OnClose,
			OnFrame:     link.OnFrame,
			OnData:      link.OnData,
		})
		if err := tun.Start(); err != nil {
			udpErr = err.Error()
			log.Printf("tunnel start: %v", err)
			tun = nil
		} else {
			udpOK = true
		}
	} else {
		udpConn, err = net.ListenPacket("udp", fmt.Sprintf(":%d", udpPort))
		if err != nil {
			udpErr = err.Error()
			log.Printf("udp %d: %v", udpPort, err)
		} else {
			udpOK = true
			log.Printf("udp %d: listening (return disabled)", udpPort)
		}
	}

	go func() {
		// Background update check; failures are silent (offline NAS etc).
		time.Sleep(5 * time.Second)
		if v, err := depsMgr.CheckLatest(context.Background()); err == nil {
			log.Printf("yt-dlp latest: %s", v)
		}
	}()

	sockPath := filepath.Join(e.appDest, "app.sock")
	if e.dev {
		sockPath = filepath.Join(os.TempDir(), "liverecsync-dev.sock")
	}

	apiSrv := &api.Server{
		Cfg: api.Config{
			Version:       e.version,
			Arch:          e.arch,
			OS:            e.osVer,
			AppUser:       e.appUser,
			ProcessUser:   currentUserName(),
			ProcessUID:    os.Getuid(),
			RunUser:       e.runUser,
			Paths:         map[string]string{"TRIM_APPDEST": e.appDest, "TRIM_PKGETC": e.pkgEtc, "TRIM_PKGVAR": e.pkgVar, "TRIM_PKGTMP": e.pkgTmp, "TRIM_PKGHOME": e.pkgHome},
			SocketPath:    sockPath,
			StorageDir:    storageDir,
			StorageSource: storageSource,
			UDPPort:       udpPort,
			UDPOK:         udpOK,
			UDPErr:        udpErr,
			Dev:           e.dev,
			FallbackYtdlp: findYtdlp(e),
			Authorized:    e.authorized,
			SharePaths:    e.sharePaths,
			APIToken:      os.Getenv("TRIM_API_TOKEN"),
			MetaPath:      os.Getenv("TRIM_PKGMETA"),
		},
		Store:    st,
		Box:      box,
		Resolver: resolver,
		Deps:     depsMgr,
		Rec:      recMgr,
		Tools:    tools,
		Cred:     credentials,
		Tunnel:   tun,
		Link:     link,
		Started:  started,
	}

	schedCtx, schedCancel := context.WithCancel(context.Background())
	scheduler := sched.New(st, credentials, resolver, recMgr, link,
		func() model.Settings { v, _ := st.Settings(); return v },
		func() string {
			if p := depsMgr.Path(); p != "" {
				return p
			}
			return findYtdlp(e)
		}, log.Printf)
	go scheduler.Run(schedCtx)
	apiSrv.Sched = scheduler
	link.OnTaskFailed = scheduler.OnTaskFailed
	link.RecoverAssemblies()
	link.OnTaskResumed = scheduler.OnTaskResumed
	if tun != nil {
		scheduler.TunnelStats = func(id int64) (sched.TunnelState, bool) {
			st, ok := tun.Stats(id)
			if !ok {
				return sched.TunnelState{}, false
			}
			return sched.TunnelState{
				DiskFree: st.DiskFree, DiskTotal: st.DiskTotal,
				DataOK: st.DataOK, DataKnown: st.DataKnown, DataOKAt: time.Unix(st.DataOKAt, 0),
			}, true
		}
	}

	mux := apiSrv.Routes()
	mux.HandleFunc("/", staticHandler(e))
	handler := adminOnly(stripGatewayPrefix(mux))

	if err := os.Remove(sockPath); err != nil && !errors.Is(err, os.ErrNotExist) {
		log.Printf("warning: remove stale socket: %v", err)
	}
	ln, err := net.Listen("unix", sockPath)
	if err != nil {
		fatal("监听 Unix Socket 失败：" + err.Error())
	}
	if err := os.Chmod(sockPath, 0o666); err != nil {
		log.Printf("warning: chmod socket: %v", err)
	}
	srv := &http.Server{Handler: handler}
	errCh := make(chan error, 1)
	go func() { errCh <- srv.Serve(ln) }()
	log.Printf("serving on %s (version %s)", sockPath, e.version)

	if e.dev {
		addr := "127.0.0.1:18080"
		go func() {
			log.Printf("dev http on http://%s/app/liverecsync/", addr)
			if err := http.ListenAndServe(addr, handler); err != nil {
				log.Printf("dev http: %v", err)
			}
		}()
	}

	sig := make(chan os.Signal, 1)
	signal.Notify(sig, syscall.SIGTERM, syscall.SIGINT)
	select {
	case s := <-sig:
		log.Printf("signal %s, shutting down", s)
	case err := <-errCh:
		if err != nil && !errors.Is(err, http.ErrServerClosed) {
			log.Printf("serve error: %v", err)
		}
	}

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	_ = srv.Shutdown(ctx)
	schedCancel()
	recMgr.StopAll()
	if tun != nil {
		tun.Stop()
	}
	if udpConn != nil {
		_ = udpConn.Close()
	}
	_ = os.Remove(sockPath)
	log.Printf("stopped")
}

func loadEnv() env {
	e := env{
		appDest: os.Getenv("TRIM_APPDEST"),
		pkgEtc:  os.Getenv("TRIM_PKGETC"),
		pkgVar:  os.Getenv("TRIM_PKGVAR"),
		pkgTmp:  os.Getenv("TRIM_PKGTMP"),
		pkgHome: os.Getenv("TRIM_PKGHOME"),
		appUser: os.Getenv("TRIM_USERNAME"),
		runUser: os.Getenv("TRIM_RUN_USERNAME"),
		version: envOr("TRIM_APPVER", "0.0.0-dev"),
		arch:    envOr("TRIM_SYS_ARCH", runtime.GOARCH),
		osVer:   os.Getenv("TRIM_SYS_VERSION"),
		dev:     os.Getenv("LRS_DEV") == "1",
	}
	if v := os.Getenv("TRIM_DATA_SHARE_PATHS"); v != "" {
		for _, p := range strings.Split(v, ":") {
			if p != "" {
				e.sharePaths = append(e.sharePaths, p)
			}
		}
	}
	if v := os.Getenv("TRIM_DATA_ACCESSIBLE_PATHS"); v != "" {
		for _, p := range strings.Split(v, ":") {
			if p != "" {
				e.authorized = append(e.authorized, p)
			}
		}
	}
	if e.appUser == "" {
		if u, err := user.Current(); err == nil {
			e.appUser = u.Username
		}
	}
	return e
}

func pickStorage(st model.Settings, e env) (dir, source string) {
	if strings.TrimSpace(st.StorageDir) != "" {
		return st.StorageDir, "settings"
	}
	for _, p := range e.sharePaths {
		return p, "share"
	}
	if e.pkgHome != "" {
		return e.pkgHome, "home"
	}
	return "data", "dev"
}

func findYtdlp(e env) string {
	if v := os.Getenv("LRS_YTDLP"); v != "" {
		return v
	}
	if e.appDest != "" {
		p := filepath.Join(e.appDest, "server", "yt-dlp")
		if _, err := os.Stat(p); err == nil {
			return p
		}
	}
	if p, err := exec.LookPath("yt-dlp"); err == nil {
		return p
	}
	return "yt-dlp"
}

// stripGatewayPrefix removes /app/liverecsync before routing. The gateway
// forwards the public path unchanged, so the app has to trim it.
func stripGatewayPrefix(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if strings.HasPrefix(r.URL.Path, gatewayPrefix) {
			r = r.Clone(r.Context())
			r.URL.Path = strings.TrimPrefix(r.URL.Path, gatewayPrefix)
			if r.URL.Path == "" {
				r.URL.Path = "/"
			}
		}
		next.ServeHTTP(w, r)
	})
}

// adminOnly rejects non-admin users when the gateway tells us who is asking.
// Direct socket access (no header) is only possible for local accounts.
func adminOnly(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if v := r.Header.Get("X-Trim-Isadmin"); v != "" && v != "true" {
			w.Header().Set("Content-Type", "text/plain; charset=utf-8")
			w.WriteHeader(http.StatusForbidden)
			_, _ = w.Write([]byte("仅管理员可以使用本应用。\n"))
			return
		}
		next.ServeHTTP(w, r)
	})
}

func staticHandler(e env) http.HandlerFunc {
	read := func(rel string) ([]byte, error) {
		if e.dev {
			return os.ReadFile(filepath.Join("web", "dist", filepath.FromSlash(rel)))
		}
		return web.Dist.ReadFile("dist/" + rel)
	}
	return func(w http.ResponseWriter, r *http.Request) {
		p := path.Clean("/" + strings.TrimPrefix(r.URL.Path, "/"))
		if strings.HasPrefix(p, "/api/") {
			http.NotFound(w, r)
			return
		}
		rel := strings.TrimPrefix(p, "/")
		if rel == "" || rel == "." {
			rel = "index.html"
		}
		data, err := read(rel)
		ct := mime.TypeByExtension(path.Ext(rel))
		if err != nil {
			data, err = read("index.html")
			if err != nil {
				http.NotFound(w, r)
				return
			}
			ct = "text/html; charset=utf-8"
			rel = "index.html"
		}
		if ct == "" {
			ct = "application/octet-stream"
		}
		w.Header().Set("Content-Type", ct)
		if rel == "index.html" {
			w.Header().Set("Cache-Control", "no-cache")
		} else {
			w.Header().Set("Cache-Control", "public, max-age=31536000, immutable")
		}
		_, _ = w.Write(data)
	}
}

func currentUserName() string {
	if u, err := user.Current(); err == nil {
		return u.Username
	}
	return ""
}

func envOr(k, def string) string {
	if v := os.Getenv(k); v != "" {
		return v
	}
	return def
}

func fatal(msg string) {
	log.Print(msg)
	if f := os.Getenv("TRIM_TEMP_LOGFILE"); f != "" {
		_ = os.WriteFile(f, []byte(msg+"\n"), 0o644)
	}
	os.Exit(1)
}

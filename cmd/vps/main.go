// Command liverecsync-vps is the VPS-side agent: it keeps a TCP control
// connection to the NAS (heartbeat, tasks, monitoring) and uploads recorded
// slices through the embedded Hysteria data channel.
package main

import (
	"crypto/rand"
	"crypto/sha256"
	"crypto/tls"
	"crypto/x509"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"log"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/apernet/hysteria/core/v2/client"
	"github.com/apernet/hysteria/extras/v2/obfs"

	"liverecsync/internal/protocol"
	"liverecsync/internal/sysstat"
)

var version = "dev"

const dataTarget = "127.0.0.1:38471"

type Config struct {
	VPSID    int64    `json:"vps_id,omitempty"`
	Password string   `json:"password,omitempty"`
	Token    string   `json:"token,omitempty"`
	Hosts    []string `json:"hosts"`
	Port     int      `json:"port"`
	Obfs     string   `json:"obfs,omitempty"`
	Pin      string   `json:"pin,omitempty"`
	Control  string   `json:"control"`
}

func main() {
	cfgPath := flag.String("config", "/opt/liverecsync/config.json", "配置文件路径")
	flag.Parse()
	log.SetFlags(log.LstdFlags)
	log.SetPrefix("[liverecsync-vps] ")

	// 任务管理器是进程级单例：控制通道断开、回传通道重连都不影响已开始的
	// 录制任务和上传队列。
	a := &agent{cfgPath: *cfgPath, tasks: map[int64]*task{}}

	for {
		cfg, err := loadConfig(*cfgPath)
		if err != nil {
			log.Printf("读取配置失败：%v", err)
			time.Sleep(10 * time.Second)
			continue
		}
		a.applyConfig(*cfg)
		if cfg.Token != "" {
			if err := a.bootstrap(); err != nil {
				log.Printf("%v（10 秒后重试）", err)
				time.Sleep(10 * time.Second)
				continue
			}
			continue // 重新加载正式配置
		}
		break
	}

	go a.dataLoop()
	a.controlLoop()
}

func loadConfig(path string) (*Config, error) {
	b, err := os.ReadFile(path)
	if err != nil {
		return nil, err
	}
	var cfg Config
	if err := json.Unmarshal(b, &cfg); err != nil {
		return nil, err
	}
	if cfg.Port == 0 {
		cfg.Port = 50506
	}
	if cfg.Control == "" {
		cfg.Control = dataTarget
	}
	if len(cfg.Hosts) == 0 {
		return nil, fmt.Errorf("配置里没有线路地址")
	}
	if cfg.Token == "" && cfg.Password == "" {
		return nil, fmt.Errorf("配置里没有令牌或密码")
	}
	return &cfg, nil
}

func saveConfig(path string, cfg *Config) error {
	b, err := json.MarshalIndent(cfg, "", "  ")
	if err != nil {
		return err
	}
	tmp := path + ".tmp"
	if err := os.WriteFile(tmp, b, 0o600); err != nil {
		return err
	}
	return os.Rename(tmp, path)
}

func hostname() string {
	h, err := os.Hostname()
	if err != nil {
		return ""
	}
	return h
}

func markRegistered(configPath string) {
	dir := filepath.Dir(configPath)
	_ = os.WriteFile(filepath.Join(dir, "registered"), []byte(time.Now().Format(time.RFC3339)+"\n"), 0o644)
}

// ---------- agent ----------

type agent struct {
	cfgPath string

	cfgMu sync.Mutex
	cfg   Config

	ctrlMu  sync.Mutex
	ctrl    net.Conn
	writeMu sync.Mutex

	dataMu sync.Mutex
	data   client.Client

	tasksMu sync.Mutex
	tasks   map[int64]*task
}

func (a *agent) config() Config {
	a.cfgMu.Lock()
	defer a.cfgMu.Unlock()
	return a.cfg
}

func (a *agent) applyConfig(cfg Config) {
	a.cfgMu.Lock()
	a.cfg = cfg
	a.cfgMu.Unlock()
}

func (a *agent) setControl(c net.Conn) {
	a.ctrlMu.Lock()
	a.ctrl = c
	a.ctrlMu.Unlock()
}

func (a *agent) dataClient() client.Client {
	a.dataMu.Lock()
	defer a.dataMu.Unlock()
	return a.data
}

func (a *agent) setData(c client.Client) {
	a.dataMu.Lock()
	a.data = c
	a.dataMu.Unlock()
}

func (a *agent) restartData() {
	a.dataMu.Lock()
	cl := a.data
	a.data = nil
	a.dataMu.Unlock()
	if cl != nil {
		_ = cl.Close()
	}
}

func (a *agent) dataTarget() string {
	cfg := a.config()
	if cfg.Control != "" {
		return cfg.Control
	}
	return dataTarget
}

func (a *agent) write(typ byte, v any) error {
	a.ctrlMu.Lock()
	c := a.ctrl
	a.ctrlMu.Unlock()
	if c == nil {
		return fmt.Errorf("控制通道未连接")
	}
	a.writeMu.Lock()
	defer a.writeMu.Unlock()
	return protocol.Write(c, typ, v)
}

// ---------- bootstrap ----------

func (a *agent) bootstrap() error {
	cfg := a.config()
	conn, w, err := dialControl(&cfg, cfg.Token)
	if err != nil {
		return fmt.Errorf("连接 NAS 失败：%v", err)
	}
	_ = conn.Close()

	cfg.VPSID = w.VPSID
	cfg.Password = w.Password
	cfg.Token = ""
	cfg.Obfs = w.Obfs
	cfg.Pin = w.CertSHA256
	if len(w.Hosts) > 0 {
		cfg.Hosts = w.Hosts
	}
	if w.Port > 0 {
		cfg.Port = w.Port
	}
	cfg.Control = dataTarget
	if err := saveConfig(a.cfgPath, &cfg); err != nil {
		return fmt.Errorf("保存配置失败：%v", err)
	}
	a.applyConfig(cfg)
	markRegistered(a.cfgPath)
	log.Printf("接入成功：VPS #%d %s", w.VPSID, w.Name)
	return nil
}

// ---------- control channel (TCP + TLS) ----------

func (a *agent) controlLoop() {
	for {
		cfg := a.config()
		conn, w, err := dialControl(&cfg, "")
		if err != nil {
			log.Printf("控制通道连接失败：%v（3 秒后重试）", err)
			time.Sleep(3 * time.Second)
			continue
		}
		changed := false
		if w.Obfs != "" && w.Obfs != cfg.Obfs {
			cfg.Obfs = w.Obfs
			changed = true
		}
		if w.CertSHA256 != "" && w.CertSHA256 != cfg.Pin {
			cfg.Pin = w.CertSHA256
			changed = true
		}
		if changed {
			a.applyConfig(cfg)
			_ = saveConfig(a.cfgPath, &cfg)
			// 证书或混淆变化后，回传通道需要用新配置重连。
			a.restartData()
		}
		markRegistered(a.cfgPath)
		a.setControl(conn)
		log.Printf("已连接 NAS（VPS #%d %s）", w.VPSID, w.Name)
		// 断联重连后把仍在录制的任务重新上报给 NAS。
		a.reportTasks()
		err = a.serveControl(conn)
		a.setControl(nil)
		_ = conn.Close()
		log.Printf("控制通道断开：%v（3 秒后重连）", err)
		time.Sleep(3 * time.Second)
	}
}

func dialControl(cfg *Config, token string) (net.Conn, *protocol.Welcome, error) {
	var lastErr error
	for _, h := range cfg.Hosts {
		h = strings.TrimSpace(h)
		if h == "" {
			continue
		}
		addr := net.JoinHostPort(h, strconv.Itoa(cfg.Port))
		raw, err := net.DialTimeout("tcp", addr, 10*time.Second)
		if err != nil {
			lastErr = err
			continue
		}
		if tc, ok := raw.(*net.TCPConn); ok {
			_ = tc.SetKeepAlive(true)
			_ = tc.SetKeepAlivePeriod(30 * time.Second)
		}
		conn := tls.Client(raw, &tls.Config{
			ServerName:            "liverecsync",
			InsecureSkipVerify:    true,
			VerifyPeerCertificate: verifier(cfg.Pin),
			MinVersion:            tls.VersionTLS13,
		})
		_ = conn.SetDeadline(time.Now().Add(10 * time.Second))
		if err := conn.Handshake(); err != nil {
			_ = raw.Close()
			lastErr = fmt.Errorf("%s 握手失败：%v", h, err)
			continue
		}
		hello := protocol.Hello{Version: version, Arch: runtime.GOARCH, Hostname: hostname()}
		if token != "" {
			hello.Token = token
		} else {
			hello.VPSID = cfg.VPSID
			hello.Password = cfg.Password
		}
		if err := protocol.Write(conn, protocol.TypeHello, hello); err != nil {
			_ = raw.Close()
			lastErr = err
			continue
		}
		w, err := readWelcome(conn)
		if err != nil {
			_ = raw.Close()
			lastErr = fmt.Errorf("%s：%v", h, err)
			continue
		}
		_ = conn.SetDeadline(time.Time{})
		return conn, w, nil
	}
	if lastErr == nil {
		lastErr = fmt.Errorf("没有可用线路")
	}
	return nil, nil, lastErr
}

func readWelcome(conn net.Conn) (*protocol.Welcome, error) {
	_ = conn.SetReadDeadline(time.Now().Add(30 * time.Second))
	typ, payload, err := protocol.Read(conn)
	if err != nil {
		return nil, err
	}
	_ = conn.SetReadDeadline(time.Time{})
	if typ == protocol.TypeBye {
		var b map[string]string
		_ = json.Unmarshal(payload, &b)
		return nil, fmt.Errorf("NAS 拒绝接入：%s", b["reason"])
	}
	if typ != protocol.TypeWelcome {
		return nil, fmt.Errorf("意外的响应类型 %d", typ)
	}
	var w protocol.Welcome
	if err := json.Unmarshal(payload, &w); err != nil {
		return nil, err
	}
	return &w, nil
}

func (a *agent) serveControl(c net.Conn) error {
	done := make(chan error, 1)
	go func() {
		for {
			typ, payload, err := protocol.Read(c)
			if err != nil {
				done <- err
				return
			}
			switch typ {
			case protocol.TypeTaskAssign:
				var as protocol.TaskAssign
				if json.Unmarshal(payload, &as) == nil {
					go a.startTask(as)
				}
			case protocol.TypeTaskStop:
				var st protocol.TaskStop
				if json.Unmarshal(payload, &st) == nil {
					go a.stopTask(st.TaskID)
				}
			}
		}
	}()

	col := &sysstat.Collector{}
	ticker := time.NewTicker(10 * time.Second)
	defer ticker.Stop()
	for {
		select {
		case err := <-done:
			return err
		case <-ticker.C:
			s := col.Sample()
			dataOK := a.dataClient() != nil
			hb := protocol.Heartbeat{
				TS: time.Now().Unix(), CPU: s.CPU, Mem: s.Mem,
				DiskFree: s.DiskFree, DiskTotal: s.DiskTotal,
				Tasks: a.taskCount(), UpBps: s.UpBps, DownBps: s.DownBps,
				DataOK: &dataOK,
			}
			if err := a.write(protocol.TypeHeartbeat, hb); err != nil {
				return fmt.Errorf("发送心跳失败：%v", err)
			}
		}
	}
}

func (a *agent) reportTasks() {
	time.Sleep(500 * time.Millisecond)
	a.tasksMu.Lock()
	ids := make([]int64, 0, len(a.tasks))
	for id := range a.tasks {
		ids = append(ids, id)
	}
	a.tasksMu.Unlock()
	for _, id := range ids {
		a.state(id, "recording", "断联重连")
	}
}

// ---------- data channel (Hysteria over UDP) ----------

func (a *agent) dataLoop() {
	for {
		cfg := a.config()
		cl, err := dialData(&cfg)
		if err != nil {
			log.Printf("回传通道连接失败：%v（3 秒后重试）", err)
			a.setData(nil)
			time.Sleep(3 * time.Second)
			continue
		}
		a.setData(cl)
		log.Printf("回传通道已连接")

		target := cfg.Control
		if target == "" {
			target = dataTarget
		}
		for {
			time.Sleep(15 * time.Second)
			probe, err := cl.TCP(target)
			if err != nil {
				log.Printf("回传通道中断：%v", err)
				break
			}
			_ = probe.Close()
		}
		a.setData(nil)
		_ = cl.Close()
		time.Sleep(3 * time.Second)
	}
}

func dialData(cfg *Config) (client.Client, error) {
	var lastErr error
	for _, h := range cfg.Hosts {
		h = strings.TrimSpace(h)
		if h == "" {
			continue
		}
		addr, err := net.ResolveUDPAddr("udp", net.JoinHostPort(h, strconv.Itoa(cfg.Port)))
		if err != nil {
			lastErr = err
			continue
		}
		cl, _, err := client.NewClient(&client.Config{
			ServerAddr: addr,
			Auth:       cfg.Password,
			TLSConfig: client.TLSConfig{
				ServerName:            "liverecsync",
				InsecureSkipVerify:    true,
				VerifyPeerCertificate: verifier(cfg.Pin),
			},
			QUICConfig:  client.QUICConfig{MaxIdleTimeout: 60 * time.Second},
			ConnFactory: &obfsFactory{psk: []byte(cfg.Obfs)},
		})
		if err == nil {
			return cl, nil
		}
		lastErr = err
	}
	if lastErr == nil {
		lastErr = fmt.Errorf("没有可用线路")
	}
	return nil, lastErr
}

func verifier(pin string) func(rawCerts [][]byte, _ [][]*x509.Certificate) error {
	return func(rawCerts [][]byte, _ [][]*x509.Certificate) error {
		if pin == "" {
			return fmt.Errorf("缺少证书指纹")
		}
		if len(rawCerts) == 0 {
			return fmt.Errorf("没有收到证书")
		}
		sum := sha256.Sum256(rawCerts[0])
		if !strings.EqualFold(hex.EncodeToString(sum[:]), pin) {
			return fmt.Errorf("证书指纹不匹配")
		}
		return nil
	}
}

type obfsFactory struct{ psk []byte }

func (f *obfsFactory) New(addr net.Addr) (net.PacketConn, error) {
	c, err := net.ListenUDP("udp", nil)
	if err != nil {
		return nil, err
	}
	if len(f.psk) == 0 {
		return c, nil
	}
	return obfs.WrapPacketConnSalamander(c, f.psk)
}

// ---------- tasks ----------

func (a *agent) taskCount() int {
	a.tasksMu.Lock()
	defer a.tasksMu.Unlock()
	return len(a.tasks)
}

func (a *agent) startTask(as protocol.TaskAssign) {
	log.Printf("收到任务 %d：%s / %s", as.TaskID, as.AnchorName, as.Platform)
	dir := filepath.Join("/opt/liverecsync/slices", strconv.FormatInt(as.SessionID, 10))
	if err := os.MkdirAll(dir, 0o755); err != nil {
		a.state(as.TaskID, "failed", "创建切片目录失败："+err.Error())
		return
	}
	_ = os.Remove(filepath.Join(dir, "segments.csv"))
	t := &task{a: a, as: as, dir: dir, list: filepath.Join(dir, "segments.csv"), processed: map[string]bool{}, stopCh: make(chan struct{})}
	a.tasksMu.Lock()
	a.tasks[as.TaskID] = t
	a.tasksMu.Unlock()
	go t.run(as.URL, as.Headers, as.UA)
}

func (a *agent) stopTask(taskID int64) {
	a.tasksMu.Lock()
	t := a.tasks[taskID]
	a.tasksMu.Unlock()
	if t == nil {
		return
	}
	t.stop()
}

func (a *agent) finishTask(taskID int64) {
	a.tasksMu.Lock()
	delete(a.tasks, taskID)
	a.tasksMu.Unlock()
}

func (a *agent) state(taskID int64, state, detail string) {
	_ = a.write(protocol.TypeTaskState, protocol.TaskState{TaskID: taskID, State: state, Detail: detail})
}

type task struct {
	a         *agent
	as        protocol.TaskAssign
	dir       string
	list      string
	cmd       *exec.Cmd
	processed map[string]bool
	stopCh    chan struct{}
	stopOnce  sync.Once
	mu        sync.Mutex
}

func (t *task) stop() {
	t.stopOnce.Do(func() {
		close(t.stopCh)
		if t.cmd != nil && t.cmd.Process != nil {
			_ = t.cmd.Process.Signal(os.Interrupt)
		}
	})
}

func (t *task) run(streamURL string, headers map[string]string, ua string) {
	sliceSec := t.as.SliceSeconds
	if sliceSec < 10 {
		sliceSec = 60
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
			b.WriteString(k + ": " + v + "\r\n")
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
		"-segment_time", strconv.Itoa(sliceSec),
		"-segment_format", "mpegts",
		"-reset_timestamps", "1",
		"-segment_list", t.list,
		"-segment_list_type", "csv",
		filepath.Join(t.dir, "rec_%05d.ts"),
	)

	logFile, err := os.OpenFile(filepath.Join(t.dir, "ffmpeg.log"), os.O_CREATE|os.O_WRONLY|os.O_APPEND, 0o644)
	if err != nil {
		t.a.state(t.as.TaskID, "failed", "打开日志失败")
		t.a.finishTask(t.as.TaskID)
		return
	}
	defer logFile.Close()

	cmd := exec.Command("ffmpeg", args...)
	cmd.Stdout = logFile
	cmd.Stderr = logFile
	if err := cmd.Start(); err != nil {
		t.a.state(t.as.TaskID, "failed", "启动 ffmpeg 失败："+err.Error())
		t.a.finishTask(t.as.TaskID)
		return
	}
	t.mu.Lock()
	t.cmd = cmd
	t.mu.Unlock()
	t.a.state(t.as.TaskID, "recording", "")

	exited := make(chan error, 1)
	go func() { exited <- cmd.Wait() }()
	ticker := time.NewTicker(time.Second)
	defer ticker.Stop()
	stopCh := t.stopCh
	var killCh <-chan time.Time
	for {
		select {
		case err := <-exited:
			t.scan()
			if !t.stopped() {
				detail := "ffmpeg 退出"
				if err != nil {
					detail += "：" + err.Error()
				}
				t.a.state(t.as.TaskID, "failed", detail)
			} else {
				t.a.state(t.as.TaskID, "stopped", "")
			}
			t.a.finishTask(t.as.TaskID)
			return
		case <-stopCh:
			// 只处理一次，避免关闭的通道反复触发。
			stopCh = nil
			if t.cmd != nil && t.cmd.Process != nil {
				_ = t.cmd.Process.Signal(os.Interrupt)
			}
			// ffmpeg 忽略 SIGINT 时兜底强杀，保证任务能真正停下。
			killCh = time.After(10 * time.Second)
		case <-killCh:
			killCh = nil
			if t.cmd != nil && t.cmd.Process != nil {
				_ = t.cmd.Process.Kill()
			}
		case <-ticker.C:
			t.scan()
		}
	}
}

func (t *task) stopped() bool {
	select {
	case <-t.stopCh:
		return true
	default:
		return false
	}
}

func (t *task) scan() {
	data, err := os.ReadFile(t.list)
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
		t.mu.Lock()
		done := t.processed[name]
		t.mu.Unlock()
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
			seg = filepath.Join(t.dir, name)
		}
		if _, err := os.Stat(seg); err != nil {
			continue
		}
		seq := seqOf(name)
		dur := end - start
		if dur <= 0 {
			dur = float64(t.as.SliceSeconds)
		}
		if err := t.upload(seg, seq, dur); err != nil {
			log.Printf("切片上传失败 seq=%d：%v（稍后重试）", seq, err)
			continue
		}
		t.mu.Lock()
		t.processed[name] = true
		t.mu.Unlock()
	}
}

func seqOf(name string) int {
	base := filepath.Base(name)
	digits := strings.TrimSuffix(strings.TrimPrefix(base, "rec_"), filepath.Ext(base))
	n, _ := strconv.Atoi(digits)
	return n
}

func (t *task) upload(path string, seq int, dur float64) error {
	cl := t.a.dataClient()
	if cl == nil {
		return fmt.Errorf("回传通道未连接")
	}
	f, err := os.Open(path)
	if err != nil {
		return err
	}
	defer f.Close()
	h := sha256.New()
	size, err := io.Copy(h, f)
	if err != nil {
		return err
	}
	sum := hex.EncodeToString(h.Sum(nil))
	if _, err := f.Seek(0, io.SeekStart); err != nil {
		return err
	}

	conn, err := cl.TCP(t.a.dataTarget())
	if err != nil {
		return fmt.Errorf("打开上传通道失败：%v", err)
	}
	defer conn.Close()
	_ = conn.SetDeadline(time.Now().Add(5 * time.Minute))

	sliceID := randHex(16)
	begin := protocol.SliceBegin{
		SliceID: sliceID, VPSID: t.a.config().VPSID, SessionID: t.as.SessionID, TaskID: t.as.TaskID,
		Seq: seq, Size: size, SHA256: sum, Duration: dur,
		RoomKey: t.as.RoomKey, Platform: t.as.Platform, AnchorName: t.as.AnchorName,
	}
	if err := protocol.Write(conn, protocol.TypeSliceBegin, begin); err != nil {
		return err
	}
	buf := make([]byte, 256<<10)
	var off uint64
	for {
		n, rerr := f.Read(buf)
		if n > 0 {
			payload := make([]byte, 8+n)
			binary.BigEndian.PutUint64(payload[:8], off)
			copy(payload[8:], buf[:n])
			if err := protocol.WriteRaw(conn, protocol.TypeSliceChunk, payload); err != nil {
				return err
			}
			off += uint64(n)
		}
		if rerr == io.EOF {
			break
		}
		if rerr != nil {
			return rerr
		}
	}
	if err := protocol.Write(conn, protocol.TypeSliceEnd, protocol.SliceEnd{SliceID: sliceID, SHA256: sum}); err != nil {
		return err
	}
	typ, payload, err := protocol.Read(conn)
	if err != nil {
		return err
	}
	if typ != protocol.TypeSliceAck {
		return fmt.Errorf("意外的响应 %d", typ)
	}
	var ack protocol.SliceAck
	if json.Unmarshal(payload, &ack) != nil {
		return fmt.Errorf("响应无法解析")
	}
	if !ack.OK {
		return fmt.Errorf("NAS 拒绝：%s", ack.Error)
	}
	_ = os.Remove(path)
	return nil
}

func randHex(n int) string {
	b := make([]byte, n)
	if _, err := rand.Read(b); err != nil {
		return strconv.FormatInt(time.Now().UnixNano(), 16)
	}
	return hex.EncodeToString(b)
}

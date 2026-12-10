// Command liverecsync-vps is the VPS-side agent: it connects back to the NAS
// through the embedded Hysteria tunnel and keeps a heartbeat.
package main

import (
	"crypto/rand"
	"crypto/sha256"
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

	for {
		cfg, err := loadConfig(*cfgPath)
		if err != nil {
			log.Printf("读取配置失败：%v", err)
			time.Sleep(10 * time.Second)
			continue
		}
		if err := run(cfg, *cfgPath); err != nil {
			log.Printf("连接中断：%v（5 秒后重试）", err)
			time.Sleep(5 * time.Second)
		}
	}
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
		cfg.Control = "127.0.0.1:38471"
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

func run(cfg *Config, path string) error {
	if cfg.Token != "" {
		return bootstrap(cfg, path)
	}
	return normal(cfg, path)
}

func bootstrap(cfg *Config, path string) error {
	cl, _, err := connect(cfg, cfg.Token)
	if err != nil {
		return fmt.Errorf("连接 NAS 失败：%v", err)
	}
	defer cl.Close()

	conn, err := cl.TCP(cfg.Control)
	if err != nil {
		return fmt.Errorf("打开控制通道失败：%v", err)
	}
	defer conn.Close()

	if err := protocol.Write(conn, protocol.TypeHello, protocol.Hello{
		Token: cfg.Token, Version: version, Arch: runtime.GOARCH, Hostname: hostname(),
	}); err != nil {
		return err
	}
	w, err := readWelcome(conn)
	if err != nil {
		return err
	}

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
	cfg.Control = "127.0.0.1:38471"
	if err := saveConfig(path, cfg); err != nil {
		return fmt.Errorf("保存配置失败：%v", err)
	}
	markRegistered(path)
	log.Printf("接入成功：VPS #%d %s", w.VPSID, w.Name)

	return normal(cfg, path)
}

func normal(cfg *Config, path string) error {
	cl, _, err := connect(cfg, cfg.Password)
	if err != nil {
		return fmt.Errorf("连接 NAS 失败：%v", err)
	}
	defer cl.Close()

	conn, err := cl.TCP(cfg.Control)
	if err != nil {
		return fmt.Errorf("打开控制通道失败：%v", err)
	}
	defer conn.Close()

	if err := protocol.Write(conn, protocol.TypeHello, protocol.Hello{
		VPSID: cfg.VPSID, Password: cfg.Password, Version: version, Arch: runtime.GOARCH, Hostname: hostname(),
	}); err != nil {
		return err
	}
	w, err := readWelcome(conn)
	if err != nil {
		return err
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
		_ = saveConfig(path, cfg)
	}
	markRegistered(path)
	log.Printf("已连接 NAS（VPS #%d %s）", w.VPSID, w.Name)

	a := &agent{cfg: cfg, cl: cl, conn: conn, tasks: map[int64]*task{}, done: make(chan error, 1)}
	go a.readLoop()
	// 断联重连后把仍在录制的任务重新上报给 NAS
	go func() {
		time.Sleep(500 * time.Millisecond)
		a.mu.Lock()
		ids := make([]int64, 0, len(a.tasks))
		for id := range a.tasks {
			ids = append(ids, id)
		}
		a.mu.Unlock()
		for _, id := range ids {
			a.state(id, "recording", "断联重连")
		}
	}()

	col := &sysstat.Collector{}
	ticker := time.NewTicker(10 * time.Second)
	defer ticker.Stop()
	for {
		select {
		case err := <-a.done:
			return fmt.Errorf("控制通道断开：%v", err)
		case <-ticker.C:
			s := col.Sample()
			hb := protocol.Heartbeat{
				TS: time.Now().Unix(), CPU: s.CPU, Mem: s.Mem,
				DiskFree: s.DiskFree, DiskTotal: s.DiskTotal,
				Tasks: a.taskCount(), UpBps: s.UpBps, DownBps: s.DownBps,
			}
			if err := a.write(protocol.TypeHeartbeat, hb); err != nil {
				return fmt.Errorf("发送心跳失败：%v", err)
			}
		}
	}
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

func connect(cfg *Config, auth string) (client.Client, string, error) {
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
			Auth:       auth,
			TLSConfig: client.TLSConfig{
				ServerName:            "liverecsync",
				InsecureSkipVerify:    true,
				VerifyPeerCertificate: verifier(cfg.Pin),
			},
			QUICConfig:  client.QUICConfig{MaxIdleTimeout: 60 * time.Second},
			ConnFactory: &obfsFactory{psk: []byte(cfg.Obfs)},
		})
		if err == nil {
			return cl, h, nil
		}
		lastErr = err
	}
	if lastErr == nil {
		lastErr = fmt.Errorf("没有可用线路")
	}
	return nil, "", lastErr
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

// ---------- tasks ----------

type agent struct {
	cfg     *Config
	cl      client.Client
	conn    net.Conn
	writeMu sync.Mutex
	mu      sync.Mutex
	tasks   map[int64]*task
	done    chan error
}

func (a *agent) write(typ byte, v any) error {
	a.writeMu.Lock()
	defer a.writeMu.Unlock()
	return protocol.Write(a.conn, typ, v)
}

func (a *agent) taskCount() int {
	a.mu.Lock()
	defer a.mu.Unlock()
	return len(a.tasks)
}

func (a *agent) readLoop() {
	for {
		typ, payload, err := protocol.Read(a.conn)
		if err != nil {
			a.done <- err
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
	a.mu.Lock()
	a.tasks[as.TaskID] = t
	a.mu.Unlock()
	go t.run(as.URL, as.Headers, as.UA)
}

func (a *agent) stopTask(taskID int64) {
	a.mu.Lock()
	t := a.tasks[taskID]
	a.mu.Unlock()
	if t == nil {
		return
	}
	t.stop()
}

func (a *agent) finishTask(taskID int64) {
	a.mu.Lock()
	delete(a.tasks, taskID)
	a.mu.Unlock()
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
		case <-t.stopCh:
			if t.cmd != nil && t.cmd.Process != nil {
				_ = t.cmd.Process.Signal(os.Interrupt)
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

	conn, err := t.a.cl.TCP(t.a.cfg.Control)
	if err != nil {
		return fmt.Errorf("打开上传通道失败：%v", err)
	}
	defer conn.Close()
	_ = conn.SetDeadline(time.Now().Add(5 * time.Minute))

	sliceID := randHex(16)
	begin := protocol.SliceBegin{
		SliceID: sliceID, VPSID: t.a.cfg.VPSID, SessionID: t.as.SessionID, TaskID: t.as.TaskID,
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

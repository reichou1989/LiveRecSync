// Command liverecsync-vps is the VPS-side agent: it connects back to the NAS
// through the embedded Hysteria tunnel and keeps a heartbeat.
package main

import (
	"crypto/sha256"
	"crypto/x509"
	"encoding/hex"
	"encoding/json"
	"flag"
	"fmt"
	"log"
	"net"
	"os"
	"path/filepath"
	"runtime"
	"strconv"
	"strings"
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

	errCh := make(chan error, 1)
	go func() {
		for {
			if _, _, err := protocol.Read(conn); err != nil {
				errCh <- err
				return
			}
		}
	}()

	col := &sysstat.Collector{}
	ticker := time.NewTicker(10 * time.Second)
	defer ticker.Stop()
	for {
		select {
		case err := <-errCh:
			return fmt.Errorf("控制通道断开：%v", err)
		case <-ticker.C:
			s := col.Sample()
			hb := protocol.Heartbeat{
				TS: time.Now().Unix(), CPU: s.CPU, Mem: s.Mem,
				DiskFree: s.DiskFree, DiskTotal: s.DiskTotal,
				UpBps: s.UpBps, DownBps: s.DownBps,
			}
			if err := protocol.Write(conn, protocol.TypeHeartbeat, hb); err != nil {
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

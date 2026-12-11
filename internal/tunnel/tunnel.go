// Package tunnel embeds the Hysteria 2 server used by VPS agents.
package tunnel

import (
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/sha256"
	"crypto/subtle"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"encoding/pem"
	"fmt"
	"math/big"
	"net"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/apernet/hysteria/core/v2/server"
	"github.com/apernet/hysteria/extras/v2/obfs"

	"liverecsync/internal/model"
	"liverecsync/internal/protocol"
	"liverecsync/internal/secret"
	"liverecsync/internal/store"
)

type Config struct {
	CertPath    string
	KeyPath     string
	ObfsPath    string
	ControlAddr string
	Store       *store.Store
	Box         *secret.Box
	Settings    func() model.Settings
	Logf        func(string, ...any)
	OnReady     func(vpsID int64, c net.Conn)
	OnClose     func(vpsID int64)
	OnFrame     func(vpsID int64, c net.Conn, typ byte, payload []byte)
	OnData      func(c net.Conn, typ byte, payload []byte)
}

type Stats struct {
	CPU       float64 `json:"cpu"`
	Mem       float64 `json:"mem"`
	DiskFree  int64   `json:"disk_free"`
	DiskTotal int64   `json:"disk_total"`
	Tasks     int     `json:"tasks"`
	UpBps     int64   `json:"up_bps"`
	DownBps   int64   `json:"down_bps"`
	DataOK    bool    `json:"data_ok"`
	DataKnown bool    `json:"data_known"`
	DataOKAt  int64   `json:"data_ok_at"`
	At        int64   `json:"at"`
}

type Server struct {
	cfg Config
	srv server.Server
	pc  net.PacketConn
	ln  net.Listener
	fp  string
	psk string

	mu     sync.Mutex
	stats  map[int64]Stats
	online map[int64]time.Time
	ctrl   map[int64]net.Conn

	tcpSem chan struct{}
}

func New(cfg Config) *Server {
	if cfg.Logf == nil {
		cfg.Logf = func(string, ...any) {}
	}
	return &Server{
		cfg: cfg, stats: map[int64]Stats{}, online: map[int64]time.Time{},
		ctrl: map[int64]net.Conn{}, tcpSem: make(chan struct{}, 128),
	}
}

func (s *Server) Fingerprint() string { return s.fp }
func (s *Server) Obfs() string        { return s.psk }

func (s *Server) Stats(id int64) (Stats, bool) {
	s.mu.Lock()
	defer s.mu.Unlock()
	v, ok := s.stats[id]
	return v, ok
}

func (s *Server) Online(id int64) time.Time {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.online[id]
}

func (s *Server) Start() error {
	cert, fp, err := loadOrCreateCert(s.cfg.CertPath, s.cfg.KeyPath)
	if err != nil {
		return err
	}
	s.fp = fp

	psk, err := loadOrCreateObfs(s.cfg.ObfsPath)
	if err != nil {
		return err
	}
	s.psk = psk

	settings := s.cfg.Settings()

	// TCP 控制通道：与 UDP 回传同号端口，TLS + 证书固定。
	tcpLn, err := tls.Listen("tcp", fmt.Sprintf(":%d", settings.UDPPort), &tls.Config{
		Certificates: []tls.Certificate{cert},
		MinVersion:   tls.VersionTLS13,
	})
	if err != nil {
		return fmt.Errorf("TCP 端口 %d 监听失败：%v", settings.UDPPort, err)
	}
	s.ln = tcpLn
	go s.acceptTCP(tcpLn)

	ln, err := net.Listen("tcp", s.cfg.ControlAddr)
	if err != nil {
		_ = tcpLn.Close()
		return fmt.Errorf("控制端口监听失败：%v", err)
	}
	go s.acceptControl(ln)

	pc, err := net.ListenPacket("udp", fmt.Sprintf(":%d", settings.UDPPort))
	if err != nil {
		_ = tcpLn.Close()
		return fmt.Errorf("UDP %d 监听失败：%v", settings.UDPPort, err)
	}
	wrapped, err := obfs.WrapPacketConnSalamander(pc, []byte(psk))
	if err != nil {
		_ = pc.Close()
		_ = tcpLn.Close()
		return err
	}
	s.pc = wrapped

	srv, err := server.NewServer(&server.Config{
		Conn:          wrapped,
		TLSConfig:     server.TLSConfig{Certificates: []tls.Certificate{cert}},
		QUICConfig:    server.QUICConfig{MaxIdleTimeout: 60 * time.Second},
		Authenticator: &auth{st: s.cfg.Store, box: s.cfg.Box},
		Outbound:      &restrictedOutbound{allow: s.cfg.ControlAddr},
	})
	if err != nil {
		_ = wrapped.Close()
		_ = tcpLn.Close()
		return err
	}
	s.srv = srv
	go func() {
		if err := srv.Serve(); err != nil {
			s.cfg.Logf("tunnel serve: %v", err)
		}
	}()
	s.cfg.Logf("tunnel started on tcp+udp %d (control %s)", settings.UDPPort, s.cfg.ControlAddr)
	return nil
}

func (s *Server) Stop() {
	if s.ln != nil {
		_ = s.ln.Close()
	}
	if s.srv != nil {
		_ = s.srv.Close()
	}
}

// ---------- authenticator / outbound ----------

type auth struct {
	st  *store.Store
	box *secret.Box
}

func (a *auth) Authenticate(addr net.Addr, authStr string, tx uint64) (bool, string) {
	if authStr == "" {
		return false, ""
	}
	if rows, err := a.st.VPSList(); err == nil {
		for _, v := range rows {
			pw, _ := a.box.Open(v.PasswordEnc)
			if pw != "" && constantEqual(pw, authStr) {
				return true, "vps:" + strconv.FormatInt(v.ID, 10)
			}
		}
	}
	if toks, err := a.st.PendingTokens(); err == nil {
		for _, t := range toks {
			tv, _ := a.box.Open(t.TokenEnc)
			if tv != "" && constantEqual(tv, authStr) {
				return true, "boot:" + strconv.FormatInt(t.VPSID, 10)
			}
		}
	}
	return false, ""
}

func constantEqual(a, b string) bool {
	return subtle.ConstantTimeCompare([]byte(a), []byte(b)) == 1
}

type restrictedOutbound struct{ allow string }

func (o *restrictedOutbound) TCP(info *server.RequestInfo, reqAddr string) (net.Conn, error) {
	if reqAddr != o.allow {
		return nil, fmt.Errorf("目标地址不允许：%s", reqAddr)
	}
	return (&net.Dialer{Timeout: 10 * time.Second}).Dial("tcp", reqAddr)
}

func (o *restrictedOutbound) UDP(info *server.RequestInfo, reqAddr string) (server.UDPConn, error) {
	return nil, fmt.Errorf("不允许 UDP 转发")
}

func (o *restrictedOutbound) CheckUDP(info *server.RequestInfo, reqAddr string) error {
	return fmt.Errorf("不允许 UDP 转发")
}

// ---------- control channel ----------

func (s *Server) acceptControl(ln net.Listener) {
	for {
		c, err := ln.Accept()
		if err != nil {
			return
		}
		go s.routeConn(c)
	}
}

// acceptTCP accepts TCP control connections (TLS handshake happens in
// handleTCP). A semaphore bounds the number of concurrent handshakes so a
// public port cannot be trivially exhausted.
func (s *Server) acceptTCP(ln net.Listener) {
	for {
		c, err := ln.Accept()
		if err != nil {
			return
		}
		select {
		case s.tcpSem <- struct{}{}:
		default:
			_ = c.Close()
			continue
		}
		go func(c net.Conn) {
			defer func() { <-s.tcpSem }()
			s.handleTCP(c)
		}(c)
	}
}

func (s *Server) handleTCP(c net.Conn) {
	defer c.Close()
	_ = c.SetDeadline(time.Now().Add(10 * time.Second))
	if tc, ok := c.(*tls.Conn); ok {
		if err := tc.Handshake(); err != nil {
			return
		}
	}
	typ, payload, err := protocol.Read(c)
	if err != nil {
		return
	}
	_ = c.SetDeadline(time.Time{})
	if typ != protocol.TypeHello {
		return
	}
	s.handleControl(c, payload)
}

func (s *Server) routeConn(c net.Conn) {
	_ = c.SetReadDeadline(time.Now().Add(30 * time.Second))
	typ, payload, err := protocol.Read(c)
	if err != nil {
		_ = c.Close()
		return
	}
	if typ == protocol.TypeHello {
		s.handleControl(c, payload)
		return
	}
	if s.cfg.OnData != nil {
		s.cfg.OnData(c, typ, payload)
		return
	}
	_ = c.Close()
}

func (s *Server) handleControl(c net.Conn, helloPayload []byte) {
	defer c.Close()
	var hello protocol.Hello
	if err := json.Unmarshal(helloPayload, &hello); err != nil {
		return
	}
	vpsID, name, password, err := s.verifyHello(hello)
	if err != nil {
		_ = protocol.Write(c, protocol.TypeBye, map[string]string{"reason": err.Error()})
		return
	}

	s.cfg.Store.TouchVPS(vpsID, "online", hello.Version, hello.Arch, hello.Hostname)
	s.mu.Lock()
	s.online[vpsID] = time.Now()
	old := s.ctrl[vpsID]
	s.ctrl[vpsID] = c
	s.mu.Unlock()
	// 新连接顶掉旧连接；旧连接关闭时不会影响新连接的登记。
	if old != nil && old != c {
		_ = old.Close()
	}
	defer func() {
		s.mu.Lock()
		current := s.ctrl[vpsID] == c
		if current {
			delete(s.ctrl, vpsID)
		}
		s.mu.Unlock()
		if !current {
			return
		}
		s.cfg.Store.MarkVPSOffline(vpsID)
		s.mu.Lock()
		delete(s.online, vpsID)
		s.mu.Unlock()
		if s.cfg.OnClose != nil {
			s.cfg.OnClose(vpsID)
		}
		s.cfg.Logf("vps %d disconnected", vpsID)
	}()

	st := s.cfg.Settings()
	hosts := hostsOf(st)
	if len(hosts) == 0 {
		_ = protocol.Write(c, protocol.TypeBye, map[string]string{"reason": "NAS 尚未配置回传线路"})
		return
	}
	welcome := protocol.Welcome{
		VPSID: vpsID, Name: name, Password: password,
		Obfs: s.psk, CertSHA256: s.fp, Hosts: hosts, Port: st.UDPPort,
		BitrateCap: 40, RouteCap: 8, HeartbeatSec: 10,
	}
	if err := protocol.Write(c, protocol.TypeWelcome, welcome); err != nil {
		return
	}
	if hello.Token != "" {
		s.cfg.Store.MarkVPSBootstrap(vpsID)
	}
	s.cfg.Logf("vps %d connected (%s/%s)", vpsID, hello.Version, hello.Arch)
	if s.cfg.OnReady != nil {
		s.cfg.OnReady(vpsID, c)
	}

	_ = c.SetDeadline(time.Time{})
	for {
		typ, payload, err := protocol.Read(c)
		if err != nil {
			return
		}
		switch typ {
		case protocol.TypeHeartbeat:
			var hb protocol.Heartbeat
			if json.Unmarshal(payload, &hb) == nil {
				now := time.Now()
				s.mu.Lock()
				prev, had := s.stats[vpsID]
				dataKnown := hb.DataOK != nil
				dataOK := dataKnown && *hb.DataOK
				okAt := prev.DataOKAt
				if !had || !prev.DataKnown || !dataKnown || dataOK || okAt == 0 {
					okAt = now.Unix()
				}
				s.stats[vpsID] = Stats{CPU: hb.CPU, Mem: hb.Mem, DiskFree: hb.DiskFree, DiskTotal: hb.DiskTotal,
					Tasks: hb.Tasks, UpBps: hb.UpBps, DownBps: hb.DownBps,
					DataOK: dataOK, DataKnown: dataKnown, DataOKAt: okAt, At: now.Unix()}
				s.online[vpsID] = now
				s.mu.Unlock()
				s.cfg.Store.TouchVPS(vpsID, "online", "", "", "")
				_ = protocol.Write(c, protocol.TypeHBAck, protocol.Ack{TS: now.Unix()})
			}
		default:
			if s.cfg.OnFrame != nil {
				s.cfg.OnFrame(vpsID, c, typ, payload)
			}
		}
	}
}

func (s *Server) verifyHello(h protocol.Hello) (int64, string, string, error) {
	if h.Token != "" {
		toks, err := s.cfg.Store.PendingTokens()
		if err != nil {
			return 0, "", "", err
		}
		for _, t := range toks {
			tv, _ := s.cfg.Box.Open(t.TokenEnc)
			if tv != "" && constantEqual(tv, h.Token) {
				v, err := s.cfg.Store.VPSByID(t.VPSID)
				if err != nil {
					return 0, "", "", fmt.Errorf("VPS 不存在")
				}
				pw, _ := s.cfg.Box.Open(v.PasswordEnc)
				return v.ID, v.Name, pw, nil
			}
		}
		return 0, "", "", fmt.Errorf("令牌无效或已过期")
	}
	v, err := s.cfg.Store.VPSByID(h.VPSID)
	if err != nil {
		return 0, "", "", fmt.Errorf("VPS 不存在")
	}
	pw, _ := s.cfg.Box.Open(v.PasswordEnc)
	if pw == "" || !constantEqual(pw, h.Password) {
		return 0, "", "", fmt.Errorf("接入密码不正确")
	}
	return v.ID, v.Name, pw, nil
}

func hostsOf(st model.Settings) []string {
	var out []string
	seen := map[string]bool{}
	add := func(s string) {
		s = strings.TrimSpace(s)
		s = strings.TrimPrefix(s, "http://")
		s = strings.TrimPrefix(s, "https://")
		s = strings.TrimSuffix(s, "/")
		if s == "" || seen[s] {
			return
		}
		seen[s] = true
		out = append(out, s)
	}
	for _, l := range st.Lines {
		if l.Host != "" {
			add(l.Host)
		} else {
			add(l.IP)
		}
	}
	add(st.Line1Host)
	add(st.Line2Host)
	return out
}

// ---------- cert / obfs ----------

func loadOrCreateCert(certPath, keyPath string) (tls.Certificate, string, error) {
	if b, err := os.ReadFile(certPath); err == nil {
		if kb, err2 := os.ReadFile(keyPath); err2 == nil {
			cert, err3 := tls.X509KeyPair(b, kb)
			if err3 == nil {
				leaf, _ := x509.ParseCertificate(cert.Certificate[0])
				if leaf != nil {
					sum := sha256.Sum256(leaf.Raw)
					return cert, hex.EncodeToString(sum[:]), nil
				}
			}
		}
	}
	key, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	if err != nil {
		return tls.Certificate{}, "", err
	}
	tmpl := &x509.Certificate{
		SerialNumber: big.NewInt(time.Now().UnixNano()),
		Subject:      pkix.Name{CommonName: "liverecsync"},
		NotBefore:    time.Now().Add(-time.Hour),
		NotAfter:     time.Now().Add(10 * 365 * 24 * time.Hour),
		KeyUsage:     x509.KeyUsageDigitalSignature,
		ExtKeyUsage:  []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth},
	}
	der, err := x509.CreateCertificate(rand.Reader, tmpl, tmpl, &key.PublicKey, key)
	if err != nil {
		return tls.Certificate{}, "", err
	}
	certPEM := pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: der})
	keyDER, err := x509.MarshalECPrivateKey(key)
	if err != nil {
		return tls.Certificate{}, "", err
	}
	keyPEM := pem.EncodeToMemory(&pem.Block{Type: "EC PRIVATE KEY", Bytes: keyDER})
	if err := os.MkdirAll(filepath.Dir(certPath), 0o700); err != nil {
		return tls.Certificate{}, "", err
	}
	if err := os.WriteFile(certPath, certPEM, 0o644); err != nil {
		return tls.Certificate{}, "", err
	}
	if err := os.WriteFile(keyPath, keyPEM, 0o600); err != nil {
		return tls.Certificate{}, "", err
	}
	cert, err := tls.X509KeyPair(certPEM, keyPEM)
	if err != nil {
		return tls.Certificate{}, "", err
	}
	sum := sha256.Sum256(der)
	return cert, hex.EncodeToString(sum[:]), nil
}

func loadOrCreateObfs(path string) (string, error) {
	if b, err := os.ReadFile(path); err == nil {
		if v := strings.TrimSpace(string(b)); len(v) >= 8 {
			return v, nil
		}
	}
	raw := make([]byte, 16)
	if _, err := rand.Read(raw); err != nil {
		return "", err
	}
	psk := base64.RawURLEncoding.EncodeToString(raw)
	if err := os.MkdirAll(filepath.Dir(path), 0o700); err != nil {
		return "", err
	}
	if err := os.WriteFile(path, []byte(psk), 0o600); err != nil {
		return "", err
	}
	return psk, nil
}

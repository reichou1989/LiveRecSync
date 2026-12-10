// Command hysteria-poc verifies that the Hysteria 2 core can be embedded in our
// own Go program (no external hysteria process), including salamander obfs.
//
// Modes:
//
//	server: starts a local TCP service that streams N deterministic bytes, then
//	        starts the embedded Hysteria 2 server on a UDP port.
//	client: connects through the tunnel and downloads N bytes, printing the
//	        SHA-256 and throughput.
//
// The hashes printed by both sides must match.
package main

import (
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/sha256"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/hex"
	"flag"
	"fmt"
	"io"
	"log"
	"math/big"
	mathrand "math/rand"
	"net"
	"time"

	"github.com/apernet/hysteria/core/v2/client"
	"github.com/apernet/hysteria/core/v2/server"
	"github.com/apernet/hysteria/extras/v2/obfs"
)

func main() {
	var (
		mode     = flag.String("mode", "server", "server or client")
		listen   = flag.String("listen", "127.0.0.1:50507", "server: UDP listen address")
		serverAt = flag.String("server", "127.0.0.1:50507", "client: server UDP address")
		target   = flag.String("target", "127.0.0.1:50508", "TCP address served (server) / dialed through tunnel (client)")
		password = flag.String("password", "poc-password", "hysteria auth password")
		obfsPSK  = flag.String("obfs", "poc-obfs-psk", "salamander obfs PSK, empty to disable")
		bytesN   = flag.Int64("bytes", 100<<20, "bytes to transfer")
		bwTx     = flag.Int("bw-tx", 0, "client upload limit in Mbps (brutal), 0 = BBR")
		bwRx     = flag.Int("bw-rx", 0, "client download limit in Mbps (brutal), 0 = BBR")
	)
	flag.Parse()

	var err error
	switch *mode {
	case "server":
		err = runServer(*listen, *target, *password, *obfsPSK, *bytesN)
	case "client":
		err = runClient(*serverAt, *target, *password, *obfsPSK, *bytesN, *bwTx, *bwRx)
	default:
		err = fmt.Errorf("unknown mode %q", *mode)
	}
	if err != nil {
		log.Fatal(err)
	}
}

type staticAuth string

func (a staticAuth) Authenticate(addr net.Addr, auth string, tx uint64) (bool, string) {
	if auth == string(a) {
		return true, "poc"
	}
	return false, ""
}

func runServer(listen, target, password, obfsPSK string, n int64) error {
	// Local TCP service that plays the role of the proxy target.
	ln, err := net.Listen("tcp", target)
	if err != nil {
		return fmt.Errorf("listen target: %w", err)
	}
	go func() {
		for {
			c, err := ln.Accept()
			if err != nil {
				return
			}
			go serveBytes(c, n)
		}
	}()
	log.Printf("target service on %s (%d bytes per connection)", target, n)
	log.Printf("expected sha256: %s", expectedHash(n))

	cert, fingerprint := selfSignedCert()
	log.Printf("server cert sha256: %s", fingerprint)

	pc, err := net.ListenPacket("udp", listen)
	if err != nil {
		return fmt.Errorf("listen udp: %w", err)
	}
	if obfsPSK != "" {
		pc, err = obfs.WrapPacketConnSalamander(pc, []byte(obfsPSK))
		if err != nil {
			return fmt.Errorf("obfs: %w", err)
		}
	}

	srv, err := server.NewServer(&server.Config{
		Conn:          pc,
		TLSConfig:     server.TLSConfig{Certificates: []tls.Certificate{cert}},
		Authenticator: staticAuth(password),
		QUICConfig:    server.QUICConfig{MaxIdleTimeout: 30 * time.Second},
	})
	if err != nil {
		return fmt.Errorf("new server: %w", err)
	}
	log.Printf("hysteria server on udp %s (obfs=%v)", listen, obfsPSK != "")
	return srv.Serve()
}

func serveBytes(c net.Conn, n int64) {
	defer c.Close()
	block := payloadBlock()
	var sent int64
	for sent < n {
		chunk := block
		if rem := n - sent; rem < int64(len(chunk)) {
			chunk = chunk[:rem]
		}
		if _, err := c.Write(chunk); err != nil {
			return
		}
		sent += int64(len(chunk))
	}
}

// payloadBlock returns the 64 KiB block repeated by the target service.
func payloadBlock() []byte {
	block := make([]byte, 64<<10)
	mathrand.New(mathrand.NewSource(1)).Read(block)
	return block
}

// expectedHash is the hash the client must receive.
func expectedHash(n int64) string {
	h := sha256.New()
	block := payloadBlock()
	for sent := int64(0); sent < n; {
		chunk := block
		if rem := n - sent; rem < int64(len(chunk)) {
			chunk = chunk[:rem]
		}
		h.Write(chunk)
		sent += int64(len(chunk))
	}
	return hex.EncodeToString(h.Sum(nil))
}

type obfsConnFactory struct{ psk []byte }

func (f *obfsConnFactory) New(addr net.Addr) (net.PacketConn, error) {
	c, err := net.ListenUDP("udp", nil)
	if err != nil {
		return nil, err
	}
	if len(f.psk) == 0 {
		return c, nil
	}
	return obfs.WrapPacketConnSalamander(c, f.psk)
}

func runClient(serverAt, target, password, obfsPSK string, n int64, bwTx, bwRx int) error {
	addr, err := net.ResolveUDPAddr("udp", serverAt)
	if err != nil {
		return fmt.Errorf("resolve server: %w", err)
	}
	cfg := &client.Config{
		ServerAddr:  addr,
		Auth:        password,
		TLSConfig:   client.TLSConfig{InsecureSkipVerify: true, ServerName: "liverecsync"},
		QUICConfig:  client.QUICConfig{MaxIdleTimeout: 30 * time.Second},
		ConnFactory: &obfsConnFactory{psk: []byte(obfsPSK)},
	}
	if bwTx > 0 || bwRx > 0 {
		cfg.CongestionConfig.Type = "brutal"
		cfg.BandwidthConfig = client.BandwidthConfig{
			MaxTx: uint64(bwTx) * 1000 * 1000 / 8,
			MaxRx: uint64(bwRx) * 1000 * 1000 / 8,
		}
	}
	cl, info, err := client.NewClient(cfg)
	if err != nil {
		return fmt.Errorf("connect: %w", err)
	}
	defer cl.Close()
	log.Printf("connected: server=%s udp=%v tx=%d", info.ServerAddr, info.UDPEnabled, info.Tx)

	conn, err := cl.TCP(target)
	if err != nil {
		return fmt.Errorf("tunnel dial: %w", err)
	}
	defer conn.Close()

	start := time.Now()
	h := sha256.New()
	got, err := io.Copy(h, io.LimitReader(conn, n))
	elapsed := time.Since(start)
	if err != nil {
		return fmt.Errorf("read: %w", err)
	}
	mbps := float64(got) * 8 / elapsed.Seconds() / 1e6
	fmt.Printf("received %d bytes in %.2fs (%.1f Mbps)\nsha256=%s\n", got, elapsed.Seconds(), mbps, hex.EncodeToString(h.Sum(nil)))
	return nil
}

func selfSignedCert() (tls.Certificate, string) {
	key, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	if err != nil {
		panic(err)
	}
	tmpl := &x509.Certificate{
		SerialNumber: big.NewInt(time.Now().UnixNano()),
		Subject:      pkix.Name{CommonName: "liverecsync"},
		NotBefore:    time.Now().Add(-time.Hour),
		NotAfter:     time.Now().Add(10 * 365 * 24 * time.Hour),
		KeyUsage:     x509.KeyUsageDigitalSignature,
		ExtKeyUsage:  []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth},
		DNSNames:     []string{"liverecsync"},
		IPAddresses:  []net.IP{net.ParseIP("127.0.0.1")},
	}
	der, err := x509.CreateCertificate(rand.Reader, tmpl, tmpl, &key.PublicKey, key)
	if err != nil {
		panic(err)
	}
	sum := sha256.Sum256(der)
	return tls.Certificate{Certificate: [][]byte{der}, PrivateKey: key}, hex.EncodeToString(sum[:])
}

// Package netx provides SOCKS5 helpers shared by the resolver, login flows and
// the proxy test endpoint.
package netx

import (
	"context"
	"fmt"
	"net"
	"net/http"
	"net/url"
	"strings"
	"time"

	xproxy "golang.org/x/net/proxy"
)

// Parse reads socks5://user:pass@host:port and returns the dial address and auth.
func Parse(raw string) (addr string, auth *xproxy.Auth, err error) {
	raw = strings.TrimSpace(raw)
	if raw == "" {
		return "", nil, fmt.Errorf("代理地址为空")
	}
	if !strings.Contains(raw, "://") {
		raw = "socks5://" + raw
	}
	u, err := url.Parse(raw)
	if err != nil {
		return "", nil, fmt.Errorf("代理地址格式不正确")
	}
	switch strings.ToLower(u.Scheme) {
	case "socks5", "socks5h":
	default:
		return "", nil, fmt.Errorf("只支持 socks5/socks5h 代理")
	}
	if u.Host == "" {
		return "", nil, fmt.Errorf("代理地址缺少主机和端口")
	}
	if u.User != nil {
		pw, _ := u.User.Password()
		auth = &xproxy.Auth{User: u.User.Username(), Password: pw}
	}
	return u.Host, auth, nil
}

// Dialer returns a SOCKS5 dialer for the proxy URL.
func Dialer(raw string) (xproxy.ContextDialer, error) {
	addr, auth, err := Parse(raw)
	if err != nil {
		return nil, err
	}
	d, err := xproxy.SOCKS5("tcp", addr, auth, xproxy.Direct)
	if err != nil {
		return nil, err
	}
	cd, ok := d.(xproxy.ContextDialer)
	if !ok {
		return nil, fmt.Errorf("代理不支持上下文拨号")
	}
	return cd, nil
}

// HTTPClient builds an HTTP client that dials through the SOCKS5 proxy.
func HTTPClient(raw string, timeout time.Duration) (*http.Client, error) {
	cd, err := Dialer(raw)
	if err != nil {
		return nil, err
	}
	tr := &http.Transport{
		DialContext: func(ctx context.Context, network, address string) (net.Conn, error) {
			return cd.DialContext(ctx, network, address)
		},
		ForceAttemptHTTP2: true,
	}
	return &http.Client{Transport: tr, Timeout: timeout}, nil
}

// DialThrough connects to target through the proxy (used by the test page).
func DialThrough(raw, target string, timeout time.Duration) (net.Conn, time.Duration, error) {
	cd, err := Dialer(raw)
	if err != nil {
		return nil, 0, err
	}
	ctx, cancel := context.WithTimeout(context.Background(), timeout)
	defer cancel()
	start := time.Now()
	conn, err := cd.DialContext(ctx, "tcp", target)
	return conn, time.Since(start), err
}

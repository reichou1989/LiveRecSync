package platform

import (
	"context"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"strings"
	"time"

	"liverecsync/internal/netx"
)

// SoopLogin performs the web login used by sooplive.com and returns a Cookie
// header value (contains AuthTicket on success).
func SoopLogin(ctx context.Context, proxyURL, username, password string) (string, error) {
	if username == "" || password == "" {
		return "", fmt.Errorf("没有配置 SOOP 账号密码")
	}
	form := url.Values{
		"szWork":         {"login"},
		"szType":         {"json"},
		"szUid":          {username},
		"szPassword":     {password},
		"isSaveId":       {"true"},
		"isSavePw":       {"true"},
		"isSaveJoin":     {"true"},
		"isLoginRetain":  {"Y"},
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodPost,
		"https://login.sooplive.com/app/LoginAction.php", strings.NewReader(form.Encode()))
	if err != nil {
		return "", err
	}
	req.Header.Set("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/141.0.0.0 Safari/537.36")
	req.Header.Set("Content-Type", "application/x-www-form-urlencoded; charset=UTF-8")
	req.Header.Set("Origin", "https://play.sooplive.com")
	req.Header.Set("Referer", "https://play.sooplive.com/")

	client := &http.Client{Timeout: 30 * time.Second}
	if proxyURL != "" {
		c, err := netx.HTTPClient(proxyURL, 30*time.Second)
		if err != nil {
			return "", err
		}
		client = c
	}
	resp, err := client.Do(req)
	if err != nil {
		return "", fmt.Errorf("登录请求失败：%v", err)
	}
	defer resp.Body.Close()
	body, _ := io.ReadAll(io.LimitReader(resp.Body, 1<<16))
	if resp.StatusCode != http.StatusOK {
		return "", fmt.Errorf("登录返回 HTTP %d", resp.StatusCode)
	}
	if !strings.Contains(string(body), `"RESULT":1`) {
		return "", fmt.Errorf("账号或密码不正确")
	}
	var parts []string
	hasTicket := false
	for _, c := range resp.Cookies() {
		if c.Name == "" {
			continue
		}
		parts = append(parts, c.Name+"="+c.Value)
		if c.Name == "AuthTicket" {
			hasTicket = true
		}
	}
	if !hasTicket {
		return "", fmt.Errorf("登录成功但没有拿到 AuthTicket")
	}
	return strings.Join(parts, "; "), nil
}

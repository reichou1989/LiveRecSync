package resolve

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"sort"
	"strings"

	"liverecsync/internal/platform"
)

type Resolver struct {
	Ytdlp   string
	TempDir string
}

type Result struct {
	Platform  string            `json:"platform"`
	RoomID    string            `json:"room_id"`
	Live      bool              `json:"live"`
	Title     string            `json:"title"`
	Anchor    string            `json:"anchor"`
	StreamURL string            `json:"stream_url,omitempty"`
	Headers   map[string]string `json:"headers,omitempty"`
	Error     string            `json:"error,omitempty"`
}

func (r *Resolver) Available() (bool, string) {
	if r.Ytdlp == "" {
		return false, "未找到 yt-dlp"
	}
	out, err := exec.Command(r.Ytdlp, "--version").Output()
	if err != nil {
		return false, err.Error()
	}
	return true, strings.TrimSpace(string(out))
}

// Resolve asks yt-dlp for the room's state and best stream URL. cookie is the
// raw Cookie header value; proxy is a socks5h:// URL or empty.
func (r *Resolver) Resolve(ctx context.Context, platformID, pageURL, cookie, proxy string) *Result {
	res := &Result{Platform: platformID}
	def, _ := platform.Get(platformID)

	args := []string{"--no-warnings", "--no-playlist", "-j"}
	var cookieFile string
	if cookie != "" && def.CookieDomain != "" {
		var err error
		cookieFile, err = r.writeCookieFile(def.CookieDomain, cookie)
		if err != nil {
			res.Error = "写入 Cookie 失败：" + err.Error()
			return res
		}
		defer os.Remove(cookieFile)
		args = append(args, "--cookies", cookieFile)
	}
	if proxy != "" {
		args = append(args, "--proxy", proxy)
	}
	args = append(args, pageURL)

	cmd := exec.CommandContext(ctx, r.Ytdlp, args...)
	var stdout, stderr strings.Builder
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr
	err := cmd.Run()
	if err != nil {
		msg := lastLine(stderr.String())
		if msg == "" {
			msg = err.Error()
		}
		res.Error = cleanYtdlpError(msg)
		return res
	}

	var info struct {
		IsLive      *bool             `json:"is_live"`
		Title       string            `json:"title"`
		Uploader    string            `json:"uploader"`
		Channel     string            `json:"channel"`
		Creator     string            `json:"creator"`
		URL         string            `json:"url"`
		HTTPHeaders map[string]string `json:"http_headers"`
		Formats     []struct {
			URL         string            `json:"url"`
			Height      int               `json:"height"`
			TBR         float64           `json:"tbr"`
			HTTPHeaders map[string]string `json:"http_headers"`
		} `json:"formats"`
	}
	if err := json.Unmarshal([]byte(stdout.String()), &info); err != nil {
		res.Error = "解析 yt-dlp 输出失败：" + err.Error()
		return res
	}

	res.Title = info.Title
	res.Anchor = firstNonEmpty(info.Uploader, info.Channel, info.Creator)
	if info.IsLive != nil {
		res.Live = *info.IsLive
	}
	if res.Anchor == "" {
		res.Anchor = info.Title
	}

	sort.SliceStable(info.Formats, func(i, j int) bool {
		if info.Formats[i].Height != info.Formats[j].Height {
			return info.Formats[i].Height > info.Formats[j].Height
		}
		return info.Formats[i].TBR > info.Formats[j].TBR
	})
	if len(info.Formats) > 0 && info.Formats[0].URL != "" {
		res.StreamURL = info.Formats[0].URL
		res.Headers = info.Formats[0].HTTPHeaders
	} else {
		res.StreamURL = info.URL
		res.Headers = info.HTTPHeaders
	}
	return res
}

func (r *Resolver) writeCookieFile(domain, cookie string) (string, error) {
	dir := r.TempDir
	if dir == "" {
		dir = os.TempDir()
	}
	f, err := os.CreateTemp(dir, "lrs-cookie-*.txt")
	if err != nil {
		return "", err
	}
	var b strings.Builder
	b.WriteString("# Netscape HTTP Cookie File\n")
	for _, part := range strings.Split(cookie, ";") {
		part = strings.TrimSpace(part)
		if part == "" {
			continue
		}
		name, value, ok := strings.Cut(part, "=")
		if !ok {
			continue
		}
		b.WriteString(fmt.Sprintf("%s\tTRUE\t/\tTRUE\t0\t%s\t%s\n", domain, strings.TrimSpace(name), strings.TrimSpace(value)))
	}
	if _, err := f.WriteString(b.String()); err != nil {
		f.Close()
		os.Remove(f.Name())
		return "", err
	}
	if err := f.Close(); err != nil {
		os.Remove(f.Name())
		return "", err
	}
	return f.Name(), nil
}

func lastLine(s string) string {
	lines := strings.Split(strings.TrimSpace(s), "\n")
	for i := len(lines) - 1; i >= 0; i-- {
		if l := strings.TrimSpace(lines[i]); l != "" {
			return l
		}
	}
	return ""
}

func cleanYtdlpError(s string) string {
	s = strings.TrimPrefix(s, "ERROR: ")
	return s
}

func firstNonEmpty(v ...string) string {
	for _, s := range v {
		if strings.TrimSpace(s) != "" {
			return strings.TrimSpace(s)
		}
	}
	return ""
}

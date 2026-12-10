// Package deps manages external tools that are downloaded at runtime instead
// of being bundled in the fpk (currently yt-dlp).
package deps

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"sync"
	"time"
)

type Manager struct {
	Dir    string
	Client *http.Client

	mu    sync.Mutex
	state YtdlpState
}

type YtdlpState struct {
	Installed       bool   `json:"installed"`
	Version         string `json:"version"`
	Path            string `json:"path"`
	Busy            bool   `json:"busy"`
	Progress        int    `json:"progress"`
	Error           string `json:"error,omitempty"`
	Latest          string `json:"latest,omitempty"`
	UpdateAvailable bool   `json:"update_available"`
	CheckedAt       int64  `json:"checked_at,omitempty"`
}

func New(dir string) *Manager {
	if abs, err := filepath.Abs(dir); err == nil {
		dir = abs
	}
	m := &Manager{Dir: dir, Client: &http.Client{Timeout: 15 * time.Minute}}
	_ = os.MkdirAll(dir, 0o755)
	m.mu.Lock()
	m.refreshLocked()
	m.mu.Unlock()
	return m
}

func (m *Manager) refreshLocked() {
	p := filepath.Join(m.Dir, localName())
	if fi, err := os.Stat(p); err == nil && fi.Mode().IsRegular() {
		m.state.Installed = true
		m.state.Path = p
		m.state.Version = readTrim(filepath.Join(m.Dir, "yt-dlp.version"))
	} else {
		m.state.Installed = false
		m.state.Path = ""
		m.state.Version = ""
	}
}

// assetName returns the GitHub release asset and the local file name.
func assetName() (asset, local string) {
	switch runtime.GOOS {
	case "windows":
		return "yt-dlp.exe", "yt-dlp.exe"
	case "darwin":
		return "yt-dlp_macos", "yt-dlp"
	default:
		if runtime.GOARCH == "arm64" {
			return "yt-dlp_linux_aarch64", "yt-dlp"
		}
		return "yt-dlp_linux", "yt-dlp"
	}
}

func localName() string {
	_, local := assetName()
	return local
}

func (m *Manager) State() YtdlpState {
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.state
}

// Path returns the managed yt-dlp path, or "" when it is not installed.
func (m *Manager) Path() string {
	m.mu.Lock()
	defer m.mu.Unlock()
	if m.state.Installed {
		return m.state.Path
	}
	return ""
}

// Install starts a background download. An empty version means "latest".
func (m *Manager) Install(version string) error {
	m.mu.Lock()
	if m.state.Busy {
		m.mu.Unlock()
		return fmt.Errorf("正在下载中，请稍候")
	}
	m.state.Busy = true
	m.state.Progress = 0
	m.state.Error = ""
	m.mu.Unlock()

	go func() {
		err := m.install(context.Background(), version)
		m.mu.Lock()
		defer m.mu.Unlock()
		m.state.Busy = false
		if err != nil {
			m.state.Error = err.Error()
			return
		}
		m.state.Progress = 100
		m.refreshLocked()
	}()
	return nil
}

func (m *Manager) install(ctx context.Context, version string) error {
	if version == "" {
		v, err := m.latestVersion(ctx)
		if err != nil {
			return err
		}
		version = v
	}
	asset, local := assetName()
	base := "https://github.com/yt-dlp/yt-dlp/releases/download/" + version + "/"

	sums, err := m.getText(ctx, base+"SHA2-256SUMS")
	if err != nil {
		return fmt.Errorf("下载校验文件失败：%v", err)
	}
	want := ""
	for _, line := range strings.Split(sums, "\n") {
		f := strings.Fields(line)
		if len(f) == 2 && f[1] == asset {
			want = strings.ToLower(f[0])
			break
		}
	}
	if want == "" {
		return fmt.Errorf("校验文件里没有 %s", asset)
	}

	req, err := http.NewRequestWithContext(ctx, http.MethodGet, base+asset, nil)
	if err != nil {
		return err
	}
	req.Header.Set("User-Agent", "LiveRecSync")
	resp, err := m.Client.Do(req)
	if err != nil {
		return fmt.Errorf("下载失败：%v", err)
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		return fmt.Errorf("下载失败：HTTP %d", resp.StatusCode)
	}

	tmp, err := os.CreateTemp(m.Dir, "yt-dlp-*.tmp")
	if err != nil {
		return err
	}
	tmpName := tmp.Name()
	defer os.Remove(tmpName)

	h := sha256.New()
	var done int64
	total := resp.ContentLength
	buf := make([]byte, 256<<10)
	lastReport := time.Now()
	for {
		n, rerr := resp.Body.Read(buf)
		if n > 0 {
			if _, werr := tmp.Write(buf[:n]); werr != nil {
				tmp.Close()
				return werr
			}
			h.Write(buf[:n])
			done += int64(n)
			if total > 0 && time.Since(lastReport) > 300*time.Millisecond {
				lastReport = time.Now()
				m.setProgress(int(done * 100 / total))
			}
		}
		if rerr == io.EOF {
			break
		}
		if rerr != nil {
			tmp.Close()
			return fmt.Errorf("下载中断：%v", rerr)
		}
	}
	if err := tmp.Close(); err != nil {
		return err
	}
	got := hex.EncodeToString(h.Sum(nil))
	if got != want {
		return fmt.Errorf("哈希校验失败（期望 %s，实际 %s）", want[:12], got[:12])
	}
	target := filepath.Join(m.Dir, local)
	_ = os.Remove(target)
	if err := os.Chmod(tmpName, 0o755); err != nil {
		return err
	}
	if err := os.Rename(tmpName, target); err != nil {
		return err
	}
	if err := os.WriteFile(filepath.Join(m.Dir, "yt-dlp.version"), []byte(version+"\n"), 0o644); err != nil {
		return err
	}
	return nil
}

func (m *Manager) setProgress(p int) {
	m.mu.Lock()
	m.state.Progress = p
	m.mu.Unlock()
}

// CheckLatest queries GitHub for the newest release and compares it.
func (m *Manager) CheckLatest(ctx context.Context) (string, error) {
	v, err := m.latestVersion(ctx)
	if err != nil {
		return "", err
	}
	m.mu.Lock()
	defer m.mu.Unlock()
	m.state.Latest = v
	m.state.CheckedAt = time.Now().Unix()
	m.state.UpdateAvailable = m.state.Installed && m.state.Version != "" && m.state.Version != v
	return v, nil
}

func (m *Manager) latestVersion(ctx context.Context) (string, error) {
	return LatestTag(ctx, "yt-dlp/yt-dlp")
}

// LatestTag returns the newest release tag of a GitHub repository by following
// the /releases/latest redirect. This avoids the rate-limited GitHub API.
func LatestTag(ctx context.Context, repo string) (string, error) {
	ctx, cancel := context.WithTimeout(ctx, 30*time.Second)
	defer cancel()
	url := "https://github.com/" + repo + "/releases/latest"
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, url, nil)
	if err != nil {
		return "", err
	}
	req.Header.Set("User-Agent", "LiveRecSync")
	client := &http.Client{Timeout: 30 * time.Second}
	resp, err := client.Do(req)
	if err != nil {
		return "", fmt.Errorf("查询最新版本失败：%v", err)
	}
	defer resp.Body.Close()
	_, _ = io.Copy(io.Discard, io.LimitReader(resp.Body, 1<<20))
	if resp.StatusCode != http.StatusOK {
		return "", fmt.Errorf("查询最新版本失败：HTTP %d", resp.StatusCode)
	}
	// Redirects to /<owner>/<repo>/releases/tag/<tag>
	parts := strings.Split(strings.TrimSuffix(resp.Request.URL.Path, "/"), "/")
	tag := parts[len(parts)-1]
	if tag == "" || tag == "latest" {
		return "", fmt.Errorf("无法识别最新版本")
	}
	return tag, nil
}

func (m *Manager) getText(ctx context.Context, url string) (string, error) {
	ctx, cancel := context.WithTimeout(ctx, 60*time.Second)
	defer cancel()
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, url, nil)
	if err != nil {
		return "", err
	}
	req.Header.Set("User-Agent", "LiveRecSync")
	resp, err := m.Client.Do(req)
	if err != nil {
		return "", err
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		return "", fmt.Errorf("HTTP %d", resp.StatusCode)
	}
	b, err := io.ReadAll(io.LimitReader(resp.Body, 1<<20))
	return string(b), err
}

func readTrim(path string) string {
	b, err := os.ReadFile(path)
	if err != nil {
		return ""
	}
	return strings.TrimSpace(string(b))
}

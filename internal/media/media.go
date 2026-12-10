// Package media locates the ffmpeg/ffprobe binaries used for recording.
package media

import (
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
)

type Tools struct {
	FFmpeg  string
	FFprobe string
}

func Detect() Tools {
	t := Tools{}
	if v := os.Getenv("LRS_FFMPEG"); v != "" {
		t.FFmpeg = v
	}
	if t.FFmpeg == "" {
		candidates := []string{"/usr/trim/lib/mediasrv/ffmpeg", "/usr/local/bin/ffmpeg", "/usr/bin/ffmpeg"}
		if runtime.GOOS == "windows" {
			candidates = []string{"ffmpeg.exe", "ffmpeg"}
		}
		for _, c := range candidates {
			if fi, err := os.Stat(c); err == nil && !fi.IsDir() {
				t.FFmpeg = c
				break
			}
		}
	}
	if t.FFmpeg == "" {
		if p, err := exec.LookPath("ffmpeg"); err == nil {
			t.FFmpeg = p
		}
	}
	if t.FFmpeg != "" {
		dir := filepath.Dir(t.FFmpeg)
		name := "ffprobe"
		if runtime.GOOS == "windows" {
			name = "ffprobe.exe"
		}
		probe := filepath.Join(dir, name)
		if fi, err := os.Stat(probe); err == nil && !fi.IsDir() {
			t.FFprobe = probe
		}
		if t.FFprobe == "" {
			if p, err := exec.LookPath("ffprobe"); err == nil {
				t.FFprobe = p
			}
		}
	}
	return t
}

func (t Tools) Available() bool { return t.FFmpeg != "" }

func (t Tools) Version() string {
	if !t.Available() {
		return ""
	}
	out, err := exec.Command(t.FFmpeg, "-version").Output()
	if err != nil {
		return ""
	}
	line := strings.SplitN(string(out), "\n", 2)[0]
	return strings.TrimSpace(line)
}

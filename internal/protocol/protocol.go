// Package protocol defines the framed messages used inside the Hysteria tunnel.
package protocol

import (
	"encoding/binary"
	"encoding/json"
	"fmt"
	"io"
)

const (
	TypeHello     byte = 1
	TypeWelcome   byte = 2
	TypeHeartbeat byte = 3
	TypeHBAck     byte = 4
	TypeBye       byte = 41
)

const maxFrame = 1 << 20

type Hello struct {
	VPSID    int64  `json:"vps_id,omitempty"`
	Token    string `json:"token,omitempty"`
	Password string `json:"password,omitempty"`
	Version  string `json:"version,omitempty"`
	Arch     string `json:"arch,omitempty"`
	Hostname string `json:"hostname,omitempty"`
}

type Welcome struct {
	VPSID        int64    `json:"vps_id"`
	Name         string   `json:"name"`
	Password     string   `json:"password"`
	Obfs         string   `json:"obfs"`
	CertSHA256   string   `json:"cert_sha256"`
	Hosts        []string `json:"hosts"`
	Port         int      `json:"port"`
	BitrateCap   int      `json:"bitrate_cap"`
	RouteCap     int      `json:"route_cap"`
	HeartbeatSec int      `json:"heartbeat_sec"`
}

type Heartbeat struct {
	TS        int64   `json:"ts"`
	CPU       float64 `json:"cpu"`
	Mem       float64 `json:"mem"`
	DiskFree  int64   `json:"disk_free"`
	DiskTotal int64   `json:"disk_total"`
	Tasks     int     `json:"tasks"`
	UpBps     int64   `json:"up_bps"`
	DownBps   int64   `json:"down_bps"`
}

type Ack struct {
	TS int64 `json:"ts"`
}

// Write sends one framed message: 4-byte length, 1-byte type, JSON payload.
func Write(w io.Writer, typ byte, v any) error {
	body, err := json.Marshal(v)
	if err != nil {
		return err
	}
	if len(body) > maxFrame {
		return fmt.Errorf("消息过大")
	}
	buf := make([]byte, 5+len(body))
	binary.BigEndian.PutUint32(buf[:4], uint32(len(body)))
	buf[4] = typ
	copy(buf[5:], body)
	_, err = w.Write(buf)
	return err
}

// Read reads one framed message.
func Read(r io.Reader) (byte, []byte, error) {
	hdr := make([]byte, 5)
	if _, err := io.ReadFull(r, hdr); err != nil {
		return 0, nil, err
	}
	n := binary.BigEndian.Uint32(hdr[:4])
	if n > maxFrame {
		return 0, nil, fmt.Errorf("消息长度不合法")
	}
	body := make([]byte, n)
	if _, err := io.ReadFull(r, body); err != nil {
		return 0, nil, err
	}
	return hdr[4], body, nil
}

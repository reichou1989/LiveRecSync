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
	// DataOK reports whether the Hysteria data channel (slice upload) is
	// usable. nil means the agent predates this field.
	DataOK *bool `json:"data_ok,omitempty"`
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

const (
	TypeTaskAssign byte = 10
	TypeTaskStop   byte = 11
	TypeTaskState  byte = 12
	TypeURLRequest byte = 13
	TypeURLReply   byte = 14
	TypeSliceBegin byte = 20
	TypeSliceChunk byte = 21
	TypeSliceEnd   byte = 22
	TypeSliceAck   byte = 23
)

type TaskAssign struct {
	TaskID       int64             `json:"task_id"`
	SessionID    int64             `json:"session_id"`
	RoomKey      string            `json:"room_key"`
	Platform     string            `json:"platform"`
	AnchorName   string            `json:"anchor_name"`
	URL          string            `json:"url"`
	Headers      map[string]string `json:"headers"`
	UA           string            `json:"ua"`
	SliceSeconds int               `json:"slice_seconds"`
}

type TaskStop struct {
	TaskID int64  `json:"task_id"`
	Reason string `json:"reason"`
}

type TaskState struct {
	TaskID int64  `json:"task_id"`
	State  string `json:"state"`
	Detail string `json:"detail"`
}

type URLRequest struct {
	TaskID int64 `json:"task_id"`
}

type URLReply struct {
	TaskID  int64             `json:"task_id"`
	URL     string            `json:"url"`
	Headers map[string]string `json:"headers"`
	UA      string            `json:"ua"`
	Error   string            `json:"error,omitempty"`
}

type SliceBegin struct {
	SliceID    string  `json:"slice_id"`
	VPSID      int64   `json:"vps_id"`
	SessionID  int64   `json:"session_id"`
	TaskID     int64   `json:"task_id"`
	Seq        int     `json:"seq"`
	Size       int64   `json:"size"`
	SHA256     string  `json:"sha256"`
	Duration   float64 `json:"duration"`
	FirstPTS   float64 `json:"first_pts"`
	LastPTS    float64 `json:"last_pts"`
	Offset     int64   `json:"offset"`
	RoomKey    string  `json:"room_key"`
	Platform   string  `json:"platform"`
	AnchorName string  `json:"anchor_name"`
}

type SliceEnd struct {
	SliceID string `json:"slice_id"`
	SHA256  string `json:"sha256"`
}

type SliceAck struct {
	SliceID string `json:"slice_id"`
	OK      bool   `json:"ok"`
	Offset  int64  `json:"offset"`
	Error   string `json:"error,omitempty"`
}

// WriteRaw sends a frame with a raw byte payload (used for slice chunks).
func WriteRaw(w io.Writer, typ byte, payload []byte) error {
	if len(payload) > maxFrame {
		return fmt.Errorf("消息过大")
	}
	buf := make([]byte, 5+len(payload))
	binary.BigEndian.PutUint32(buf[:4], uint32(len(payload)))
	buf[4] = typ
	copy(buf[5:], payload)
	_, err := w.Write(buf)
	return err
}

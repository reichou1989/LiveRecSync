package model

// Settings is the user-editable configuration. Secrets (proxy URL, cookies,
// passwords) are stored separately and never part of this struct.
type Settings struct {
	StorageDir     string `json:"storage_dir"`
	SegmentMinutes int    `json:"segment_minutes"`
	GapMinutes     int    `json:"gap_minutes"`
	CheckSeconds   int    `json:"check_seconds"`
	PauseFailures  int    `json:"pause_failures"`
	LogRetention   int    `json:"log_retention_days"`
	UDPPort        int       `json:"udp_port"`
	Line1Host      string    `json:"line1_host"`
	Line2Host      string    `json:"line2_host"`
	BandwidthMbps  int       `json:"bandwidth_mbps"`
	ReturnEnabled  bool      `json:"return_enabled"`
	Multiline      bool      `json:"multiline_enabled"`
	Lines          []LineCfg `json:"lines"`
}

type LineCfg struct {
	Host string `json:"host"`
	IP   string `json:"ip"`
}

func DefaultSettings() Settings {
	return Settings{
		SegmentMinutes: 30,
		GapMinutes:     10,
		CheckSeconds:   60,
		PauseFailures:  10,
		LogRetention:   30,
		UDPPort:        50506,
		BandwidthMbps:  0,
		ReturnEnabled:  true,
	}
}

// Room is one live room managed by the app.
type Room struct {
	ID         int64  `json:"id"`
	Platform   string `json:"platform"`
	RoomID     string `json:"room_id"`
	AnchorName string `json:"anchor_name"`
	URL        string `json:"url"`
	Mode       string `json:"mode"` // local | remote
	Priority   int    `json:"priority"`
	Enabled    bool   `json:"enabled"`
	Note       string `json:"note"`
	CreatedAt  int64  `json:"created_at"`
}

// PlatformState is what the UI may know about a platform's credentials.
type PlatformState struct {
	ID            string `json:"id"`
	Name          string `json:"name"`
	SupportsLogin bool   `json:"supports_login"`
	UseProxy      bool   `json:"use_proxy"`
	HasCookie     bool   `json:"has_cookie"`
	HasLogin      bool   `json:"has_login"`
}

// Session is one recording session (used from M1b on).
type Session struct {
	ID         int64  `json:"id"`
	RoomID     int64  `json:"room_id"`
	Platform   string `json:"platform"`
	AnchorName string `json:"anchor_name"`
	StartedAt  int64  `json:"started_at"`
	EndedAt    int64  `json:"ended_at"`
	Mode       string `json:"mode"`
	State      string `json:"state"`
	Bytes      int64  `json:"bytes"`
	Note       string `json:"note"`
}

// File is one finished video file.
type File struct {
	ID        int64  `json:"id"`
	SessionID int64  `json:"session_id"`
	Path      string `json:"path"`
	StartAt   int64  `json:"start_at"`
	EndAt     int64  `json:"end_at"`
	Size      int64  `json:"size"`
	Duration  int    `json:"duration"`
	Kind      string `json:"kind"`
}

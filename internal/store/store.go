package store

import (
	"database/sql"
	"encoding/json"
	"fmt"
	"time"

	_ "modernc.org/sqlite"

	"liverecsync/internal/model"
	"liverecsync/internal/platform"
)

type Store struct {
	db *sql.DB
}

func Open(path string) (*Store, error) {
	dsn := "file:" + path + "?_pragma=busy_timeout(5000)&_pragma=journal_mode(WAL)"
	db, err := sql.Open("sqlite", dsn)
	if err != nil {
		return nil, err
	}
	db.SetMaxOpenConns(1)
	s := &Store{db: db}
	if err := s.migrate(); err != nil {
		_ = db.Close()
		return nil, err
	}
	return s, nil
}

func (s *Store) Close() error { return s.db.Close() }

func (s *Store) migrate() error {
	stmts := []string{
		`CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value BLOB NOT NULL)`,
		`CREATE TABLE IF NOT EXISTS platforms (
			id TEXT PRIMARY KEY,
			use_proxy INTEGER NOT NULL DEFAULT 0,
			cookie BLOB, username BLOB, password BLOB,
			updated_at INTEGER NOT NULL DEFAULT 0)`,
		`CREATE TABLE IF NOT EXISTS rooms (
			id INTEGER PRIMARY KEY AUTOINCREMENT,
			platform TEXT NOT NULL,
			room_id TEXT NOT NULL,
			anchor_name TEXT NOT NULL DEFAULT '',
			url TEXT NOT NULL,
			mode TEXT NOT NULL DEFAULT 'local',
			priority INTEGER NOT NULL DEFAULT 3,
			enabled INTEGER NOT NULL DEFAULT 1,
			note TEXT NOT NULL DEFAULT '',
			created_at INTEGER NOT NULL,
			UNIQUE(platform, room_id))`,
		`CREATE TABLE IF NOT EXISTS sessions (
			id INTEGER PRIMARY KEY AUTOINCREMENT,
			room_id INTEGER NOT NULL,
			platform TEXT NOT NULL,
			anchor_name TEXT NOT NULL DEFAULT '',
			started_at INTEGER NOT NULL,
			ended_at INTEGER NOT NULL DEFAULT 0,
			mode TEXT NOT NULL DEFAULT 'local',
			state TEXT NOT NULL DEFAULT 'recording',
			bytes INTEGER NOT NULL DEFAULT 0,
			note TEXT NOT NULL DEFAULT '')`,
		`CREATE TABLE IF NOT EXISTS files (
			id INTEGER PRIMARY KEY AUTOINCREMENT,
			session_id INTEGER NOT NULL,
			path TEXT NOT NULL,
			start_at INTEGER NOT NULL,
			end_at INTEGER NOT NULL,
			size INTEGER NOT NULL DEFAULT 0,
			duration INTEGER NOT NULL DEFAULT 0,
			kind TEXT NOT NULL DEFAULT 'local')`,
		`CREATE TABLE IF NOT EXISTS vps (
			id INTEGER PRIMARY KEY AUTOINCREMENT,
			name TEXT NOT NULL,
			password_enc BLOB NOT NULL,
			state TEXT NOT NULL DEFAULT 'offline',
			last_seen INTEGER NOT NULL DEFAULT 0,
			version TEXT NOT NULL DEFAULT '',
			arch TEXT NOT NULL DEFAULT '',
			hostname TEXT NOT NULL DEFAULT '',
			created_at INTEGER NOT NULL)`,
		`CREATE TABLE IF NOT EXISTS vps_tokens (
			id INTEGER PRIMARY KEY AUTOINCREMENT,
			vps_id INTEGER NOT NULL,
			token_enc BLOB NOT NULL,
			expires_at INTEGER NOT NULL,
			used_at INTEGER NOT NULL DEFAULT 0)`,
		`CREATE TABLE IF NOT EXISTS slices (
			id INTEGER PRIMARY KEY AUTOINCREMENT,
			session_id INTEGER NOT NULL,
			vps_id INTEGER NOT NULL,
			seq INTEGER NOT NULL,
			path TEXT NOT NULL,
			size INTEGER NOT NULL DEFAULT 0,
			sha256 TEXT NOT NULL DEFAULT '',
			duration REAL NOT NULL DEFAULT 0,
			first_pts REAL NOT NULL DEFAULT 0,
			last_pts REAL NOT NULL DEFAULT 0,
			received_at INTEGER NOT NULL)`,
		`CREATE TABLE IF NOT EXISTS events (
			id INTEGER PRIMARY KEY AUTOINCREMENT,
			ts INTEGER NOT NULL,
			level TEXT NOT NULL,
			category TEXT NOT NULL,
			room_id INTEGER NOT NULL DEFAULT 0,
			message TEXT NOT NULL)`,
	}
	for _, q := range stmts {
		if _, err := s.db.Exec(q); err != nil {
			return fmt.Errorf("migrate: %w", err)
		}
	}
	for _, d := range platform.All() {
		if _, err := s.db.Exec(`INSERT OR IGNORE INTO platforms(id) VALUES(?)`, d.ID); err != nil {
			return err
		}
	}
	return nil
}

// ---------- settings ----------

func (s *Store) Settings() (model.Settings, error) {
	out := model.DefaultSettings()
	var raw []byte
	err := s.db.QueryRow(`SELECT value FROM settings WHERE key='config'`).Scan(&raw)
	if err == sql.ErrNoRows {
		return out, nil
	}
	if err != nil {
		return out, err
	}
	if err := json.Unmarshal(raw, &out); err != nil {
		return model.DefaultSettings(), nil
	}
	// 旧版本只有 line1_host/line2_host，升级时迁移到 lines
	if len(out.Lines) == 0 {
		if out.Line1Host != "" {
			out.Lines = append(out.Lines, model.LineCfg{Host: out.Line1Host})
		}
		if out.Line2Host != "" {
			out.Lines = append(out.Lines, model.LineCfg{Host: out.Line2Host})
		}
	}
	return out, nil
}

func (s *Store) SaveSettings(v model.Settings) error {
	raw, err := json.Marshal(v)
	if err != nil {
		return err
	}
	_, err = s.db.Exec(`INSERT INTO settings(key,value) VALUES('config',?) ON CONFLICT(key) DO UPDATE SET value=excluded.value`, raw)
	return err
}

func (s *Store) Proxy() ([]byte, error) {
	var v []byte
	err := s.db.QueryRow(`SELECT value FROM settings WHERE key='proxy'`).Scan(&v)
	if err == sql.ErrNoRows {
		return nil, nil
	}
	return v, err
}

func (s *Store) SetProxy(blob []byte) error {
	if blob == nil {
		_, err := s.db.Exec(`DELETE FROM settings WHERE key='proxy'`)
		return err
	}
	_, err := s.db.Exec(`INSERT INTO settings(key,value) VALUES('proxy',?) ON CONFLICT(key) DO UPDATE SET value=excluded.value`, blob)
	return err
}

// ---------- platforms ----------

type PlatformUpdate struct {
	UseProxy bool
	Cookie   *[]byte // nil = unchanged
	Username *[]byte
	Password *[]byte
}

func (s *Store) Platforms() ([]model.PlatformState, error) {
	rows, err := s.db.Query(`SELECT id, use_proxy, length(cookie), length(username), length(password) FROM platforms`)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	got := map[string]model.PlatformState{}
	for rows.Next() {
		var id string
		var useProxy int
		var ck, un, pw sql.NullInt64
		if err := rows.Scan(&id, &useProxy, &ck, &un, &pw); err != nil {
			return nil, err
		}
		got[id] = model.PlatformState{
			ID:        id,
			UseProxy:  useProxy != 0,
			HasCookie: ck.Int64 > 0,
			HasLogin:  un.Int64 > 0 && pw.Int64 > 0,
		}
	}
	var out []model.PlatformState
	for _, d := range platform.All() {
		st := got[d.ID]
		st.ID = d.ID
		st.Name = d.Name
		st.SupportsLogin = d.SupportsLogin
		out = append(out, st)
	}
	return out, nil
}

func (s *Store) SetPlatform(id string, u PlatformUpdate) error {
	if _, err := s.db.Exec(`UPDATE platforms SET use_proxy=? WHERE id=?`, boolInt(u.UseProxy), id); err != nil {
		return err
	}
	set := func(col string, v *[]byte) error {
		if v == nil {
			return nil
		}
		_, err := s.db.Exec(`UPDATE platforms SET `+col+`=? WHERE id=?`, *v, id)
		return err
	}
	if err := set("cookie", u.Cookie); err != nil {
		return err
	}
	if err := set("username", u.Username); err != nil {
		return err
	}
	if err := set("password", u.Password); err != nil {
		return err
	}
	_, err := s.db.Exec(`UPDATE platforms SET updated_at=? WHERE id=?`, time.Now().Unix(), id)
	return err
}

// PlatformSecrets returns the encrypted blobs for one platform.
func (s *Store) PlatformSecrets(id string) (cookie, username, password []byte, err error) {
	var ck, un, pw []byte
	err = s.db.QueryRow(`SELECT cookie, username, password FROM platforms WHERE id=?`, id).Scan(&ck, &un, &pw)
	if err == sql.ErrNoRows {
		return nil, nil, nil, nil
	}
	return ck, un, pw, err
}

// ---------- rooms ----------

func (s *Store) Rooms() ([]model.Room, error) {
	rows, err := s.db.Query(`SELECT id, platform, room_id, anchor_name, url, mode, priority, enabled, note, created_at FROM rooms ORDER BY id`)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var out []model.Room
	for rows.Next() {
		var r model.Room
		var enabled int
		if err := rows.Scan(&r.ID, &r.Platform, &r.RoomID, &r.AnchorName, &r.URL, &r.Mode, &r.Priority, &enabled, &r.Note, &r.CreatedAt); err != nil {
			return nil, err
		}
		r.Enabled = enabled != 0
		out = append(out, r)
	}
	return out, rows.Err()
}

func (s *Store) Room(id int64) (*model.Room, error) {
	var r model.Room
	var enabled int
	err := s.db.QueryRow(`SELECT id, platform, room_id, anchor_name, url, mode, priority, enabled, note, created_at FROM rooms WHERE id=?`, id).
		Scan(&r.ID, &r.Platform, &r.RoomID, &r.AnchorName, &r.URL, &r.Mode, &r.Priority, &enabled, &r.Note, &r.CreatedAt)
	if err != nil {
		return nil, err
	}
	r.Enabled = enabled != 0
	return &r, nil
}

func (s *Store) AddRoom(r model.Room) (int64, error) {
	res, err := s.db.Exec(`INSERT INTO rooms(platform, room_id, anchor_name, url, mode, priority, enabled, note, created_at)
		VALUES(?,?,?,?,?,?,?,?,?)`,
		r.Platform, r.RoomID, r.AnchorName, r.URL, r.Mode, r.Priority, boolInt(r.Enabled), r.Note, time.Now().Unix())
	if err != nil {
		return 0, err
	}
	return res.LastInsertId()
}

func (s *Store) UpdateRoom(r model.Room) error {
	_, err := s.db.Exec(`UPDATE rooms SET anchor_name=?, mode=?, priority=?, enabled=?, note=?, url=? WHERE id=?`,
		r.AnchorName, r.Mode, r.Priority, boolInt(r.Enabled), r.Note, r.URL, r.ID)
	return err
}

func (s *Store) DeleteRoom(id int64) error {
	_, err := s.db.Exec(`DELETE FROM rooms WHERE id=?`, id)
	return err
}

// ---------- stats ----------

func (s *Store) Counts() (rooms, enabled int, err error) {
	err = s.db.QueryRow(`SELECT count(*), coalesce(sum(enabled),0) FROM rooms`).Scan(&rooms, &enabled)
	return rooms, enabled, err
}

func (s *Store) LogEvent(level, category, message string, roomID int64) {
	_, _ = s.db.Exec(`INSERT INTO events(ts, level, category, room_id, message) VALUES(?,?,?,?,?)`,
		time.Now().Unix(), level, category, roomID, message)
}

func boolInt(b bool) int {
	if b {
		return 1
	}
	return 0
}

// ---------- recording sessions and files ----------

func (s *Store) AddSession(roomID int64, platform, anchor, mode string) (int64, error) {
	res, err := s.db.Exec(`INSERT INTO sessions(room_id, platform, anchor_name, started_at, mode, state)
		VALUES(?,?,?,?,?,'recording')`, roomID, platform, anchor, time.Now().Unix(), mode)
	if err != nil {
		return 0, err
	}
	return res.LastInsertId()
}

func (s *Store) CloseSession(id int64, bytes int64, note string) error {
	_, err := s.db.Exec(`UPDATE sessions SET state='closed', ended_at=?, bytes=?, note=? WHERE id=?`,
		time.Now().Unix(), bytes, note, id)
	return err
}

func (s *Store) AddFile(sessionID int64, path string, startAt, endAt, size int64, duration int, kind string) (int64, error) {
	res, err := s.db.Exec(`INSERT INTO files(session_id, path, start_at, end_at, size, duration, kind)
		VALUES(?,?,?,?,?,?,?)`, sessionID, path, startAt, endAt, size, duration, kind)
	if err != nil {
		return 0, err
	}
	return res.LastInsertId()
}

func (s *Store) UpdateFilePath(id int64, path string) error {
	_, err := s.db.Exec(`UPDATE files SET path=? WHERE id=?`, path, id)
	return err
}

func (s *Store) Sessions(limit int) ([]model.Session, error) {
	if limit <= 0 {
		limit = 50
	}
	rows, err := s.db.Query(`SELECT id, room_id, platform, anchor_name, started_at, ended_at, mode, state, bytes, note
		FROM sessions ORDER BY id DESC LIMIT ?`, limit)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var out []model.Session
	for rows.Next() {
		var v model.Session
		if err := rows.Scan(&v.ID, &v.RoomID, &v.Platform, &v.AnchorName, &v.StartedAt, &v.EndedAt, &v.Mode, &v.State, &v.Bytes, &v.Note); err != nil {
			return nil, err
		}
		out = append(out, v)
	}
	return out, rows.Err()
}

func (s *Store) FilesBySession(sessionID int64) ([]model.File, error) {
	rows, err := s.db.Query(`SELECT id, session_id, path, start_at, end_at, size, duration, kind
		FROM files WHERE session_id=? ORDER BY start_at, id`, sessionID)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var out []model.File
	for rows.Next() {
		var f model.File
		if err := rows.Scan(&f.ID, &f.SessionID, &f.Path, &f.StartAt, &f.EndAt, &f.Size, &f.Duration, &f.Kind); err != nil {
			return nil, err
		}
		out = append(out, f)
	}
	return out, rows.Err()
}

func (s *Store) FileByID(id int64) (*model.File, error) {
	var f model.File
	err := s.db.QueryRow(`SELECT id, session_id, path, start_at, end_at, size, duration, kind FROM files WHERE id=?`, id).
		Scan(&f.ID, &f.SessionID, &f.Path, &f.StartAt, &f.EndAt, &f.Size, &f.Duration, &f.Kind)
	if err != nil {
		return nil, err
	}
	return &f, nil
}

func (s *Store) LastFileOfSession(sessionID int64) (*model.File, error) {
	var f model.File
	err := s.db.QueryRow(`SELECT id, session_id, path, start_at, end_at, size, duration, kind
		FROM files WHERE session_id=? ORDER BY start_at DESC, id DESC LIMIT 1`, sessionID).
		Scan(&f.ID, &f.SessionID, &f.Path, &f.StartAt, &f.EndAt, &f.Size, &f.Duration, &f.Kind)
	if err != nil {
		return nil, err
	}
	return &f, nil
}

// ---------- VPS ----------

type VPSRow struct {
	ID            int64
	Name          string
	PasswordEnc   []byte
	State         string
	LastSeen      int64
	Version       string
	Arch          string
	Hostname      string
	CreatedAt     int64
}

func (s *Store) AddVPS(name string, passwordEnc, tokenEnc []byte, tokenExpires int64) (int64, error) {
	res, err := s.db.Exec(`INSERT INTO vps(name, password_enc, created_at) VALUES(?,?,?)`, name, passwordEnc, time.Now().Unix())
	if err != nil {
		return 0, err
	}
	id, err := res.LastInsertId()
	if err != nil {
		return 0, err
	}
	_, err = s.db.Exec(`INSERT INTO vps_tokens(vps_id, token_enc, expires_at) VALUES(?,?,?)`, id, tokenEnc, tokenExpires)
	return id, err
}

func (s *Store) VPSList() ([]VPSRow, error) {
	rows, err := s.db.Query(`SELECT id, name, password_enc, state, last_seen, version, arch, hostname, created_at FROM vps ORDER BY id`)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var out []VPSRow
	for rows.Next() {
		var v VPSRow
		if err := rows.Scan(&v.ID, &v.Name, &v.PasswordEnc, &v.State, &v.LastSeen, &v.Version, &v.Arch, &v.Hostname, &v.CreatedAt); err != nil {
			return nil, err
		}
		out = append(out, v)
	}
	return out, rows.Err()
}

func (s *Store) VPSByID(id int64) (*VPSRow, error) {
	var v VPSRow
	err := s.db.QueryRow(`SELECT id, name, password_enc, state, last_seen, version, arch, hostname, created_at FROM vps WHERE id=?`, id).
		Scan(&v.ID, &v.Name, &v.PasswordEnc, &v.State, &v.LastSeen, &v.Version, &v.Arch, &v.Hostname, &v.CreatedAt)
	if err != nil {
		return nil, err
	}
	return &v, nil
}

func (s *Store) DeleteVPS(id int64) error {
	_, err := s.db.Exec(`DELETE FROM vps WHERE id=?`, id)
	if err != nil {
		return err
	}
	_, err = s.db.Exec(`DELETE FROM vps_tokens WHERE vps_id=?`, id)
	return err
}

func (s *Store) TouchVPS(id int64, state, version, arch, hostname string) {
	_, _ = s.db.Exec(`UPDATE vps SET state=?, last_seen=?, version=COALESCE(NULLIF(?,''),version), arch=COALESCE(NULLIF(?,''),arch), hostname=COALESCE(NULLIF(?,''),hostname) WHERE id=?`,
		state, time.Now().Unix(), version, arch, hostname, id)
}

func (s *Store) MarkVPSOffline(id int64) {
	_, _ = s.db.Exec(`UPDATE vps SET state='offline' WHERE id=?`, id)
}

func (s *Store) NewVPSToken(vpsID int64, tokenEnc []byte, expires int64) error {
	_, err := s.db.Exec(`INSERT INTO vps_tokens(vps_id, token_enc, expires_at) VALUES(?,?,?)`, vpsID, tokenEnc, expires)
	return err
}

func (s *Store) VPSPendingTokens(vpsID int64) (int64, error) {
	var n int64
	err := s.db.QueryRow(`SELECT COUNT(*) FROM vps_tokens WHERE vps_id=? AND used_at=0`, vpsID).Scan(&n)
	return n, err
}

func (s *Store) MarkVPSBootstrap(vpsID int64) {
	_, _ = s.db.Exec(`UPDATE vps_tokens SET used_at=? WHERE vps_id=? AND used_at=0`, time.Now().Unix(), vpsID)
}

type VPSTokenRow struct {
	ID        int64
	VPSID     int64
	TokenEnc  []byte
	ExpiresAt int64
}

func (s *Store) PendingTokens() ([]VPSTokenRow, error) {
	rows, err := s.db.Query(`SELECT id, vps_id, token_enc, expires_at FROM vps_tokens WHERE used_at=0 AND expires_at>?`, time.Now().Unix())
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var out []VPSTokenRow
	for rows.Next() {
		var t VPSTokenRow
		if err := rows.Scan(&t.ID, &t.VPSID, &t.TokenEnc, &t.ExpiresAt); err != nil {
			return nil, err
		}
		out = append(out, t)
	}
	return out, rows.Err()
}

// ---------- remote slices ----------

type SliceRow struct {
	ID         int64
	SessionID  int64
	VPSID      int64
	Seq        int
	Path       string
	Size       int64
	SHA256     string
	Duration   float64
	FirstPTS   float64
	LastPTS    float64
	ReceivedAt int64
}

func (s *Store) AddSlice(v SliceRow) error {
	_, err := s.db.Exec(`INSERT INTO slices(session_id, vps_id, seq, path, size, sha256, duration, first_pts, last_pts, received_at)
		VALUES(?,?,?,?,?,?,?,?,?,?)`, v.SessionID, v.VPSID, v.Seq, v.Path, v.Size, v.SHA256, v.Duration, v.FirstPTS, v.LastPTS, time.Now().Unix())
	return err
}

func (s *Store) SlicesBySession(sessionID int64) ([]SliceRow, error) {
	rows, err := s.db.Query(`SELECT id, session_id, vps_id, seq, path, size, sha256, duration, first_pts, last_pts, received_at
		FROM slices WHERE session_id=? ORDER BY seq`, sessionID)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var out []SliceRow
	for rows.Next() {
		var v SliceRow
		if err := rows.Scan(&v.ID, &v.SessionID, &v.VPSID, &v.Seq, &v.Path, &v.Size, &v.SHA256, &v.Duration, &v.FirstPTS, &v.LastPTS, &v.ReceivedAt); err != nil {
			return nil, err
		}
		out = append(out, v)
	}
	return out, rows.Err()
}

func (s *Store) DeleteSlice(id int64) error {
	_, err := s.db.Exec(`DELETE FROM slices WHERE id=?`, id)
	return err
}

func (s *Store) SessionByID(id int64) (*model.Session, error) {
	var v model.Session
	err := s.db.QueryRow(`SELECT id, room_id, platform, anchor_name, started_at, ended_at, mode, state, bytes, note
		FROM sessions WHERE id=?`, id).
		Scan(&v.ID, &v.RoomID, &v.Platform, &v.AnchorName, &v.StartedAt, &v.EndedAt, &v.Mode, &v.State, &v.Bytes, &v.Note)
	if err != nil {
		return nil, err
	}
	return &v, nil
}

func (s *Store) OpenRemoteSession(roomID int64) (*model.Session, error) {
	var v model.Session
	err := s.db.QueryRow(`SELECT id, room_id, platform, anchor_name, started_at, ended_at, mode, state, bytes, note
		FROM sessions WHERE room_id=? AND mode='remote' AND state='recording' ORDER BY id DESC LIMIT 1`, roomID).
		Scan(&v.ID, &v.RoomID, &v.Platform, &v.AnchorName, &v.StartedAt, &v.EndedAt, &v.Mode, &v.State, &v.Bytes, &v.Note)
	if err != nil {
		return nil, err
	}
	return &v, nil
}

package platform

import (
	"fmt"
	"net/url"
	"strings"
)

// Def describes a supported platform.
type Def struct {
	ID            string
	Name          string
	SupportsLogin bool
	CookieDomain  string
}

var defs = []Def{
	{ID: "bilibili", Name: "B站", CookieDomain: ".bilibili.com"},
	{ID: "douyin", Name: "抖音", CookieDomain: ".douyin.com"},
	{ID: "huya", Name: "虎牙", CookieDomain: ".huya.com"},
	{ID: "douyu", Name: "斗鱼", CookieDomain: ".douyu.com"},
	{ID: "youtube", Name: "YouTube", CookieDomain: ".youtube.com"},
	{ID: "twitch", Name: "Twitch", CookieDomain: ".twitch.tv"},
	{ID: "soop", Name: "SOOP", SupportsLogin: true, CookieDomain: ".sooplive.com"},
	{ID: "pandatv", Name: "PandaTV", CookieDomain: ".pandalive.co.kr"},
}

var byID = func() map[string]Def {
	m := make(map[string]Def, len(defs))
	for _, d := range defs {
		m[d.ID] = d
	}
	return m
}()

func All() []Def { return defs }

func Get(id string) (Def, bool) {
	d, ok := byID[id]
	return d, ok
}

func Name(id string) string {
	if d, ok := byID[id]; ok {
		return d.Name
	}
	return id
}

// Parse turns a pasted room link into a platform id, a room id and a
// normalized URL. It accepts links without a scheme.
func Parse(raw string) (platformID, roomID, normalized string, err error) {
	raw = strings.TrimSpace(raw)
	if raw == "" {
		return "", "", "", fmt.Errorf("请输入直播间链接")
	}
	if !strings.Contains(raw, "://") {
		raw = "https://" + raw
	}
	u, err := url.Parse(raw)
	if err != nil || u.Host == "" {
		return "", "", "", fmt.Errorf("链接格式不正确")
	}
	host := strings.ToLower(strings.TrimPrefix(u.Host, "www."))
	parts := splitPath(u.Path)

	switch {
	case host == "live.bilibili.com" && len(parts) > 0:
		return "bilibili", parts[0], raw, nil

	case host == "live.douyin.com" && len(parts) > 0:
		return "douyin", parts[0], raw, nil

	case host == "huya.com" && len(parts) > 0:
		return "huya", parts[0], raw, nil

	case (host == "douyu.com" || host == "www.douyu.com") && len(parts) > 0:
		return "douyu", parts[0], raw, nil

	case host == "twitch.tv" || host == "m.twitch.tv":
		if len(parts) > 0 {
			return "twitch", parts[0], "https://www.twitch.tv/" + parts[0], nil
		}

	case host == "youtube.com" || host == "m.youtube.com":
		if len(parts) >= 2 && parts[0] == "live" {
			return "youtube", parts[1], raw, nil
		}
		if len(parts) >= 2 && parts[0] == "watch" {
			if v := u.Query().Get("v"); v != "" {
				return "youtube", v, raw, nil
			}
		}
		if len(parts) >= 2 && strings.HasPrefix(parts[0], "@") {
			return "youtube", parts[0] + "/live", raw, nil
		}

	case host == "youtu.be" && len(parts) > 0:
		return "youtube", parts[0], raw, nil

	case strings.HasSuffix(host, "sooplive.com") || strings.HasSuffix(host, "sooplive.co.kr") || strings.HasSuffix(host, "afreecatv.com"):
		for _, p := range parts {
			if p == "play" || p == "player" {
				continue
			}
			return "soop", p, raw, nil
		}

	case strings.HasSuffix(host, "pandalive.co.kr"):
		for i, p := range parts {
			if p == "play" && i+1 < len(parts) {
				return "pandatv", parts[i+1], raw, nil
			}
		}
		if len(parts) > 0 {
			return "pandatv", parts[0], raw, nil
		}
	}

	return "", "", "", fmt.Errorf("暂不支持这个链接（%s）", host)
}

func splitPath(p string) []string {
	var out []string
	for _, s := range strings.Split(p, "/") {
		if s != "" {
			out = append(out, s)
		}
	}
	return out
}

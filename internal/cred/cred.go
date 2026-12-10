// Package cred resolves platform credentials (cookies, SOOP login) and caches
// short-lived results so the UI and the scheduler do not repeat slow work.
package cred

import (
	"context"
	"fmt"
	"sync"
	"time"

	"liverecsync/internal/platform"
	"liverecsync/internal/resolve"
	"liverecsync/internal/secret"
	"liverecsync/internal/store"
)

type Provider struct {
	Store *store.Store
	Box   *secret.Box

	mu      sync.Mutex
	cache   map[string]entry
	results map[string]resultEntry
	errs    map[string]string
}

type entry struct {
	cookie, proxy string
	at            time.Time
}

type resultEntry struct {
	res *resolve.Result
	at  time.Time
}

func New(st *store.Store, box *secret.Box) *Provider {
	return &Provider{
		Store: st, Box: box,
		cache:   map[string]entry{},
		results: map[string]resultEntry{},
		errs:    map[string]string{},
	}
}

func (p *Provider) values(platformID string) (cookie, proxy, user, pass string) {
	ck, un, pw, err := p.Store.PlatformSecrets(platformID)
	if err == nil {
		if v, e := p.Box.Open(ck); e == nil {
			cookie = v
		}
		if v, e := p.Box.Open(un); e == nil {
			user = v
		}
		if v, e := p.Box.Open(pw); e == nil {
			pass = v
		}
	}
	states, _ := p.Store.Platforms()
	for _, st := range states {
		if st.ID == platformID && st.UseProxy {
			if blob, e := p.Store.Proxy(); e == nil {
				if v, e2 := p.Box.Open(blob); e2 == nil {
					proxy = v
				}
			}
		}
	}
	return
}

// Login performs a fresh platform login (SOOP only for now) and caches the
// resulting cookie.
func (p *Provider) Login(ctx context.Context, platformID string) (string, error) {
	_, proxy, user, pass := p.values(platformID)
	if platformID != "soop" {
		return "", fmt.Errorf("这个平台不支持账号密码登录")
	}
	if user == "" || pass == "" {
		return "", fmt.Errorf("没有配置账号密码")
	}
	cookie, err := platform.SoopLogin(ctx, proxy, user, pass)
	if err != nil {
		p.mu.Lock()
		p.errs[platformID] = err.Error()
		p.mu.Unlock()
		return "", err
	}
	p.mu.Lock()
	p.cache[platformID] = entry{cookie: cookie, proxy: proxy, at: time.Now()}
	delete(p.errs, platformID)
	p.mu.Unlock()
	return cookie, nil
}

// For returns the cookie and proxy to use for a platform. For SOOP it will log
// in automatically when no cookie is configured.
func (p *Provider) For(ctx context.Context, platformID string) (cookie, proxy string) {
	p.mu.Lock()
	if e, ok := p.cache[platformID]; ok && time.Since(e.at) < 30*time.Minute && e.cookie != "" {
		p.mu.Unlock()
		return e.cookie, e.proxy
	}
	p.mu.Unlock()

	cookie, proxy, user, pass := p.values(platformID)
	if platformID == "soop" && cookie == "" && user != "" && pass != "" {
		if c, err := p.Login(ctx, platformID); err == nil {
			return c, proxy
		} else {
			p.mu.Lock()
			p.errs[platformID] = err.Error()
			p.mu.Unlock()
		}
	}
	p.mu.Lock()
	p.cache[platformID] = entry{cookie: cookie, proxy: proxy, at: time.Now()}
	p.mu.Unlock()
	return cookie, proxy
}

// CachedResolve resolves a room, caching results briefly and retrying SOOP with
// a fresh login when the cached cookie is rejected.
func (p *Provider) CachedResolve(ctx context.Context, r *resolve.Resolver, platformID, pageURL string) *resolve.Result {
	key := platformID + "|" + pageURL
	p.mu.Lock()
	if e, ok := p.results[key]; ok && time.Since(e.at) < 15*time.Second {
		p.mu.Unlock()
		return e.res
	}
	p.mu.Unlock()

	cookie, proxy := p.For(ctx, platformID)
	res := r.Resolve(ctx, platformID, pageURL, cookie, proxy)
	if res.Error != "" && platformID == "soop" {
		if _, _, user, pass := p.values(platformID); user != "" && pass != "" {
			if _, err := p.Login(ctx, platformID); err == nil {
				cookie, proxy = p.For(ctx, platformID)
				if res2 := r.Resolve(ctx, platformID, pageURL, cookie, proxy); res2.Error == "" {
					res = res2
				}
			}
		}
	}
	p.mu.Lock()
	p.results[key] = resultEntry{res: res, at: time.Now()}
	p.mu.Unlock()
	return res
}

func (p *Provider) LastError(platformID string) string {
	p.mu.Lock()
	defer p.mu.Unlock()
	return p.errs[platformID]
}

// Invalidate drops cached results for a platform (after credentials change).
func (p *Provider) Invalidate(platformID string) {
	p.mu.Lock()
	defer p.mu.Unlock()
	delete(p.cache, platformID)
	delete(p.errs, platformID)
	for k := range p.results {
		if len(k) > len(platformID) && k[:len(platformID)] == platformID {
			delete(p.results, k)
		}
	}
}

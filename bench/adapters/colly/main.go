// Colly (Go, async mode) competitor adapter for bench/ (spec #152, #181).
// Built by `just bench-build-colly`.
package main

import (
	"bufio"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/url"
	"os"
	"regexp"
	"strings"
	"sync"

	"github.com/gocolly/colly/v2"
)

type hostHeaderTransport struct {
	host string
	base http.RoundTripper
}

func (t *hostHeaderTransport) RoundTrip(req *http.Request) (*http.Response, error) {
	cloned := req.Clone(req.Context())
	cloned.Host = t.host
	return t.base.RoundTrip(cloned)
}

type request struct {
	Version int             `json:"version"`
	ID      int             `json:"id"`
	Method  string          `json:"method"`
	Params  json.RawMessage `json:"params"`
}

type prepareParams struct {
	ProvingGround struct {
		Address string `json:"address"`
	} `json:"proving_ground"`
	Concurrency int `json:"concurrency"`
}

type runParams struct {
	Task struct {
		ID       string `json:"id"`
		Kind     string `json:"kind"`
		StartURL string `json:"start_url"`
	} `json:"task"`
}

type productRecord struct {
	ID    string `json:"id"`
	Name  string `json:"name"`
	Price string `json:"price"`
}

var priceRe = regexp.MustCompile(`([0-9]+\.[0-9]{2})`)

func writeJSON(v any) error {
	b, err := json.Marshal(v)
	if err != nil {
		fmt.Fprintf(os.Stderr, "colly adapter: marshal response: %v\n", err)
		return err
	}
	if _, err := fmt.Fprintln(os.Stdout, string(b)); err != nil {
		fmt.Fprintf(os.Stderr, "colly adapter: write response: %v\n", err)
		return err
	}
	return nil
}

func crawlCatalog(startURL string, pgAddr string, concurrency int) ([]productRecord, error) {
	parsed, err := url.Parse(startURL)
	if err != nil {
		return nil, err
	}
	hostHeader := parsed.Host
	if concurrency < 1 {
		concurrency = 1
	}

	c := colly.NewCollector(colly.Async(true))
	c.WithTransport(&hostHeaderTransport{host: hostHeader, base: http.DefaultTransport})
	if err := c.Limit(&colly.LimitRule{DomainGlob: "*", Parallelism: concurrency}); err != nil {
		return nil, err
	}

	var mu sync.Mutex
	var records []productRecord
	var firstErr error
	seen := map[string]bool{}

	recordErr := func(err error) {
		var alreadyVisited *colly.AlreadyVisitedError
		if err == nil || errors.As(err, &alreadyVisited) {
			return
		}
		mu.Lock()
		if firstErr == nil {
			firstErr = err
		}
		mu.Unlock()
	}

	c.OnRequest(func(r *colly.Request) {
		r.Headers.Set("Host", hostHeader)
	})

	c.OnError(func(_ *colly.Response, err error) {
		recordErr(err)
	})

	c.OnHTML("li.product", func(e *colly.HTMLElement) {
		priceMatch := priceRe.FindStringSubmatch(e.ChildText("span.price"))
		price := ""
		if len(priceMatch) > 1 {
			price = priceMatch[1]
		}
		mu.Lock()
		records = append(records, productRecord{
			ID:    e.Attr("data-id"),
			Name:  e.ChildText("a"),
			Price: price,
		})
		mu.Unlock()
	})

	c.OnHTML("a[rel=next]", func(e *colly.HTMLElement) {
		href := e.Attr("href")
		nextRef, err := url.Parse(href)
		if err != nil {
			recordErr(err)
			return
		}
		resolved := e.Request.URL.ResolveReference(nextRef)
		loopback := fmt.Sprintf("http://%s%s", pgAddr, resolved.RequestURI())
		mu.Lock()
		already := seen[loopback]
		seen[loopback] = true
		mu.Unlock()
		if !already {
			recordErr(c.Visit(loopback))
		}
	})

	startLoopback := fmt.Sprintf("http://%s%s", pgAddr, parsed.RequestURI())
	seen[startLoopback] = true
	if err := c.Visit(startLoopback); err != nil {
		return nil, err
	}
	c.Wait()
	if firstErr != nil {
		return nil, firstErr
	}
	return records, nil
}

func main() {
	scanner := bufio.NewScanner(os.Stdin)
	scanner.Buffer(make([]byte, 0, 64*1024), 4*1024*1024)
	pgAddr := ""
	concurrency := 1

	for scanner.Scan() {
		line := strings.TrimSpace(scanner.Text())
		if line == "" {
			continue
		}
		var req request
		if err := json.Unmarshal([]byte(line), &req); err != nil {
			_ = writeJSON(map[string]any{"version": 1, "id": 0, "error": fmt.Sprintf("invalid request JSON: %v", err)})
			continue
		}
		var writeErr error
		switch req.Method {
		case "hello":
			writeErr = writeJSON(map[string]any{
				"version": 1,
				"id":      req.ID,
				"result":  map[string]any{"capabilities": []string{"crawl"}, "max_concurrency": 8},
			})
		case "prepare":
			var p prepareParams
			if err := json.Unmarshal(req.Params, &p); err != nil {
				writeErr = writeJSON(map[string]any{"version": 1, "id": req.ID, "error": err.Error()})
			} else {
				pgAddr = p.ProvingGround.Address
				if p.Concurrency > 0 {
					concurrency = p.Concurrency
				}
				writeErr = writeJSON(map[string]any{"version": 1, "id": req.ID, "result": map[string]any{}})
			}
		case "run":
			var p runParams
			if err := json.Unmarshal(req.Params, &p); err != nil {
				writeErr = writeJSON(map[string]any{"version": 1, "id": req.ID, "error": err.Error()})
			} else if p.Task.Kind != "crawl" {
				writeErr = writeJSON(map[string]any{
					"version": 1,
					"id":      req.ID,
					"result": map[string]any{
						"status": "unsupported",
						"reason": fmt.Sprintf("colly does not handle task kind %s", p.Task.Kind),
					},
				})
			} else {
				records, err := crawlCatalog(p.Task.StartURL, pgAddr, concurrency)
				if err != nil {
					writeErr = writeJSON(map[string]any{"version": 1, "id": req.ID, "error": err.Error()})
				} else {
					writeErr = writeJSON(map[string]any{
						"version": 1,
						"id":      req.ID,
						"result":  map[string]any{"status": "success", "records": records},
					})
				}
			}
		case "close":
			_ = writeJSON(map[string]any{"version": 1, "id": req.ID, "result": map[string]any{}})
			return
		default:
			writeErr = writeJSON(map[string]any{
				"version": 1,
				"id":      req.ID,
				"error":   fmt.Sprintf("unknown method %s", req.Method),
			})
		}
		if writeErr != nil {
			os.Exit(1)
		}
	}
}

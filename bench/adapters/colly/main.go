// Colly (Go, async mode) competitor adapter for bench/ (spec #152, #181).
// Built by `just bench-build-colly`.
package main

import (
	"bufio"
	"encoding/json"
	"fmt"
	"net/url"
	"os"
	"regexp"
	"sync"

	"github.com/gocolly/colly/v2"
)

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

func writeJSON(v any) {
	b, _ := json.Marshal(v)
	fmt.Fprintln(os.Stdout, string(b))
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
	if err := c.Limit(&colly.LimitRule{DomainGlob: "*", Parallelism: concurrency}); err != nil {
		return nil, err
	}

	var mu sync.Mutex
	var records []productRecord
	seen := map[string]bool{}

	c.OnRequest(func(r *colly.Request) {
		r.Headers.Set("Host", hostHeader)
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
			return
		}
		resolved := parsed.ResolveReference(nextRef)
		loopback := fmt.Sprintf("http://%s%s", pgAddr, resolved.RequestURI())
		mu.Lock()
		already := seen[loopback]
		seen[loopback] = true
		mu.Unlock()
		if !already {
			_ = c.Visit(loopback)
		}
	})

	startLoopback := fmt.Sprintf("http://%s%s", pgAddr, parsed.RequestURI())
	seen[startLoopback] = true
	if err := c.Visit(startLoopback); err != nil {
		return nil, err
	}
	c.Wait()
	return records, nil
}

func main() {
	scanner := bufio.NewScanner(os.Stdin)
	scanner.Buffer(make([]byte, 0, 64*1024), 4*1024*1024)
	pgAddr := ""
	concurrency := 1

	for scanner.Scan() {
		var req request
		if err := json.Unmarshal(scanner.Bytes(), &req); err != nil {
			continue
		}
		switch req.Method {
		case "hello":
			writeJSON(map[string]any{
				"version": 1,
				"id":      req.ID,
				"result":  map[string]any{"capabilities": []string{"crawl"}, "max_concurrency": 8},
			})
		case "prepare":
			var p prepareParams
			if err := json.Unmarshal(req.Params, &p); err != nil {
				writeJSON(map[string]any{"version": 1, "id": req.ID, "error": err.Error()})
				continue
			}
			pgAddr = p.ProvingGround.Address
			if p.Concurrency > 0 {
				concurrency = p.Concurrency
			}
			writeJSON(map[string]any{"version": 1, "id": req.ID, "result": map[string]any{}})
		case "run":
			var p runParams
			if err := json.Unmarshal(req.Params, &p); err != nil {
				writeJSON(map[string]any{"version": 1, "id": req.ID, "error": err.Error()})
				continue
			}
			if p.Task.Kind != "crawl" {
				writeJSON(map[string]any{
					"version": 1,
					"id":      req.ID,
					"result": map[string]any{
						"status": "unsupported",
						"reason": fmt.Sprintf("colly does not handle task kind %s", p.Task.Kind),
					},
				})
				continue
			}
			records, err := crawlCatalog(p.Task.StartURL, pgAddr, concurrency)
			if err != nil {
				writeJSON(map[string]any{"version": 1, "id": req.ID, "error": err.Error()})
				continue
			}
			writeJSON(map[string]any{
				"version": 1,
				"id":      req.ID,
				"result":  map[string]any{"status": "success", "records": records},
			})
		case "close":
			writeJSON(map[string]any{"version": 1, "id": req.ID, "result": map[string]any{}})
			return
		default:
			writeJSON(map[string]any{
				"version": 1,
				"id":      req.ID,
				"error":   fmt.Sprintf("unknown method %s", req.Method),
			})
		}
	}
}

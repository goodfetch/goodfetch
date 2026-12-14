// Layer 3 Colly (`github.com/gocolly/colly/v2 v2.3.0`) competitor adapter in
// async mode (ADR 0025; spec #4667, ticket #4670).
//
// Speaks symmetric `cold` (`--spec <in> --out <out>`) and `warm` (`--warm`
// NDJSON `ready` -> `run` -> `done` -> `quit`) protocols.
package main

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"flag"
	"fmt"
	"net"
	"net/http"
	"net/url"
	"os"
	"strings"
	"sync"
	"time"

	"github.com/PuerkitoBio/goquery"
	"github.com/gocolly/colly/v2"
)

type TrialSpec struct {
	Scenario           string                 `json:"scenario"`
	SeedURL            string                 `json:"seed_url"`
	ProvingGroundAddr  string                 `json:"proving_ground_addr"`
	ExpectedPages      int                    `json:"expected_pages"`
	Concurrency        int                    `json:"concurrency"`
	CompileAxis        string                 `json:"compile_axis"`
	GuaranteeAxis      string                 `json:"guarantee_axis"`
	ProfileName        string                 `json:"profile_name"`
	RespectRobots      bool                   `json:"respect_robots"`
	RenderJS           bool                   `json:"render_js"`
	ExtractMainContent bool                   `json:"extract_main_content"`
	TimeoutMs          int64                  `json:"timeout_ms"`
	Extra              map[string]interface{} `json:"extra"`
}

type DeliveryTiming struct {
	FirstResultMs    *float64 `json:"first_result_ms,omitempty"`
	LastConsumedMs   *float64 `json:"last_consumed_ms,omitempty"`
	CloseCompletedMs float64  `json:"close_completed_ms"`
	SteadyRatePerSec *float64 `json:"steady_rate_per_sec,omitempty"`
}

type AdapterItem struct {
	URL      string             `json:"url"`
	Status   int                `json:"status"`
	Title    *string            `json:"title,omitempty"`
	MainText *string            `json:"main_text,omitempty"`
	Format   *string            `json:"format,omitempty"`
	Fields   map[string]*string `json:"fields,omitempty"`
	Bytes    int                `json:"bytes"`
}

type TrialOutput struct {
	OK              bool            `json:"ok"`
	Error           *string         `json:"error,omitempty"`
	PagesFetched    int             `json:"pages_fetched"`
	Items           []AdapterItem   `json:"items"`
	BrowserLaunched bool            `json:"browser_launched"`
	ElapsedMs       float64         `json:"elapsed_ms"`
	DeliveryTiming  *DeliveryTiming `json:"delivery_timing,omitempty"`
	HandlerCalls    *int            `json:"handler_calls,omitempty"`
}

type WarmIn struct {
	Type string    `json:"type"`
	ID   string    `json:"id"`
	Spec TrialSpec `json:"spec"`
}

func collapseWS(s string) string {
	return strings.Join(strings.Fields(s), " ")
}

func optString(s string) *string {
	c := collapseWS(s)
	if c == "" {
		return nil
	}
	return &c
}

func extractHandledFields(doc *goquery.Document) map[string]*string {
	fields := make(map[string]*string, 20)
	article := doc.Find("article.item").First()
	pages := doc.Find("ul.pages").First()

	fields["title"] = optString(doc.Find("title").First().Text())
	fields["name"] = optString(article.Find("h1.name").First().Text())
	if id, ok := article.Attr("data-id"); ok {
		fields["id"] = optString(id)
	} else {
		fields["id"] = nil
	}
	navLink := doc.Find("nav a").First()
	if href, ok := navLink.Attr("href"); ok {
		fields["home"] = optString(href)
	} else {
		fields["home"] = nil
	}
	fields["home_label"] = optString(navLink.Text())
	fields["header"] = optString(doc.Find("header p").First().Text())
	fields["nav"] = optString(doc.Find("nav p").First().Text())
	fields["footer"] = optString(doc.Find("footer p").First().Text())

	liLinks := pages.Find("li > a")
	if liLinks.Length() >= 1 {
		first := liLinks.Eq(0)
		if href, ok := first.Attr("href"); ok {
			fields["first_child"] = optString(href)
		} else {
			fields["first_child"] = nil
		}
		fields["first_child_name"] = optString(first.Text())
	} else {
		fields["first_child"] = nil
		fields["first_child_name"] = nil
	}
	if liLinks.Length() >= 2 {
		second := liLinks.Eq(1)
		if href, ok := second.Attr("href"); ok {
			fields["second_child"] = optString(href)
		} else {
			fields["second_child"] = nil
		}
		fields["second_child_name"] = optString(second.Text())
	} else {
		fields["second_child"] = nil
		fields["second_child_name"] = nil
	}

	paragraphs := article.ChildrenFiltered("p")
	for i := 1; i <= 8; i++ {
		key := fmt.Sprintf("paragraph_%d", i)
		if i-1 < paragraphs.Length() {
			fields[key] = optString(paragraphs.Eq(i - 1).Text())
		} else {
			fields[key] = nil
		}
	}
	return fields
}

func extractMainArticle(doc *goquery.Document, requestedFormat string) (string, string) {
	title := collapseWS(doc.Find("title").First().Text())
	var parts []string
	article := doc.Find("article.item").First()
	if article.Length() > 0 {
		article.ChildrenFiltered("p").Each(func(_ int, s *goquery.Selection) {
			txt := collapseWS(s.Text())
			if txt != "" {
				parts = append(parts, txt)
			}
		})
	}
	if len(parts) == 0 {
		clone := doc.Clone()
		clone.Find("header, nav, aside, footer, script, style, .ad-slot").Remove()
		root := clone.Find("main")
		if root.Length() == 0 {
			root = clone.Find("body")
		}
		root.Find("p").Each(func(_ int, s *goquery.Selection) {
			txt := collapseWS(s.Text())
			if txt != "" {
				parts = append(parts, txt)
			}
		})
	}
	if requestedFormat == "markdown" {
		heading := collapseWS(doc.Find("article.item h1.name").First().Text())
		if heading != "" {
			all := append([]string{"# " + heading}, parts...)
			return title, strings.Join(all, "\n\n")
		}
	}
	return title, strings.Join(parts, "\n\n")
}

func requestedExtractionFormat(spec TrialSpec) string {
	if spec.Extra != nil {
		if raw, ok := spec.Extra["format"].(string); ok && strings.TrimSpace(raw) == "markdown" {
			return "markdown"
		}
	}
	return "text"
}

func newTransport(pgAddr string, timeout time.Duration) *http.Transport {
	dialer := &net.Dialer{Timeout: timeout, KeepAlive: 30 * time.Second}
	return &http.Transport{
		DialContext: func(ctx context.Context, network, _ string) (net.Conn, error) {
			return dialer.DialContext(ctx, network, pgAddr)
		},
		MaxIdleConns:        128,
		MaxIdleConnsPerHost: 64,
		IdleConnTimeout:     30 * time.Second,
	}
}

func runTrial(spec TrialSpec) TrialOutput {
	started := time.Now()
	target := spec.ExpectedPages
	if target < 1 {
		target = 1
	}
	concurrency := spec.Concurrency
	if concurrency < 1 {
		concurrency = 4
	}
	timeout := time.Duration(spec.TimeoutMs) * time.Millisecond
	if timeout < time.Second {
		timeout = 30 * time.Second
	}
	parsedSeed, err := url.Parse(spec.SeedURL)
	if err != nil {
		msg := fmt.Sprintf("invalid seed_url: %v", err)
		return TrialOutput{
			OK:        false,
			Error:     &msg,
			Items:     []AdapterItem{},
			ElapsedMs: float64(time.Since(started).Microseconds()) / 1000.0,
		}
	}
	seedOrigin := parsedSeed.Host
	seedPort := parsedSeed.Port()
	extFmt := requestedExtractionFormat(spec)

	opts := []colly.CollectorOption{
		colly.Async(true),
	}
	if !spec.RespectRobots {
		opts = append(opts, colly.IgnoreRobotsTxt())
	}
	c := colly.NewCollector(opts...)
	transport := newTransport(spec.ProvingGroundAddr, timeout)
	defer transport.CloseIdleConnections()
	c.WithTransport(transport)
	c.SetRequestTimeout(timeout)
	_ = c.Limit(&colly.LimitRule{
		DomainGlob:  "*",
		Parallelism: concurrency,
	})

	var mu sync.Mutex
	items := make([]AdapterItem, 0, target)
	seen := make(map[string]struct{}, target*2)
	queued := make(map[string]struct{}, target*2)
	var firstResultMs *float64
	var lastConsumedMs *float64
	handlerCalls := 0

	shouldFollow := func(raw string, base *url.URL) (string, bool) {
		ref, err := url.Parse(raw)
		if err != nil {
			return "", false
		}
		resolved := base.ResolveReference(ref)
		resolved.Fragment = ""
		if resolved.Scheme != "http" && resolved.Scheme != "https" {
			return "", false
		}
		if spec.Scenario == "polite" {
			host := resolved.Hostname()
			if !strings.HasSuffix(host, ".localhost") || resolved.Port() != seedPort {
				return "", false
			}
		} else if resolved.Host != seedOrigin {
			return "", false
		}
		return resolved.String(), true
	}

	c.OnResponse(func(r *colly.Response) {
		finalURL := r.Request.URL.String()
		status := r.StatusCode
		body := r.Body

		var doc *goquery.Document
		if status == 200 && len(body) > 0 {
			doc, _ = goquery.NewDocumentFromReader(bytes.NewReader(body))
		}

		var nextLinks []string
		if doc != nil {
			doc.Find("a[href]").Each(func(_ int, s *goquery.Selection) {
				if href, ok := s.Attr("href"); ok {
					if resolved, ok := shouldFollow(href, r.Request.URL); ok {
						nextLinks = append(nextLinks, resolved)
					}
				}
			})
		}

		mu.Lock()
		if len(items) < target && (status == 200 || status >= 400) {
			if _, dup := seen[finalURL]; !dup {
				seen[finalURL] = struct{}{}
				nowMs := float64(time.Since(started).Microseconds()) / 1000.0
				if firstResultMs == nil {
					v := nowMs
					firstResultMs = &v
				}
				v := nowMs
				lastConsumedMs = &v

				item := AdapterItem{
					URL:    finalURL,
					Status: status,
					Bytes:  len(body),
				}
				if spec.Scenario == "handled" && status == 200 && doc != nil {
					fields := extractHandledFields(doc)
					fmtLabel := "fields"
					item.Title = fields["title"]
					item.Format = &fmtLabel
					item.Fields = fields
					handlerCalls++
				} else if (spec.Scenario == "extraction" || spec.ExtractMainContent) && status == 200 && doc != nil {
					title, mainText := extractMainArticle(doc, extFmt)
					fmtLabel := extFmt
					item.Title = &title
					item.MainText = &mainText
					item.Format = &fmtLabel
				}
				items = append(items, item)
			}
		}
		needMore := len(items) < target
		var toVisit []string
		if needMore {
			for _, nxt := range nextLinks {
				if _, ok := queued[nxt]; !ok {
					queued[nxt] = struct{}{}
					toVisit = append(toVisit, nxt)
				}
			}
		}
		mu.Unlock()

		for _, nxt := range toVisit {
			_ = c.Visit(nxt)
		}
	})

	queued[spec.SeedURL] = struct{}{}
	_ = c.Visit(spec.SeedURL)
	c.Wait()

	closeCompletedMs := float64(time.Since(started).Microseconds()) / 1000.0
	fetched := len(items)
	var steadyRate *float64
	if fetched >= 2 && firstResultMs != nil && lastConsumedMs != nil && *lastConsumedMs > *firstResultMs {
		rate := float64(fetched-1) / ((*lastConsumedMs - *firstResultMs) / 1000.0)
		steadyRate = &rate
	}
	ok := fetched >= target
	var errMsg *string
	if !ok {
		msg := fmt.Sprintf("Colly fetched %d/%d pages", fetched, target)
		errMsg = &msg
	}
	var hc *int
	if spec.Scenario == "handled" {
		hc = &handlerCalls
	}
	return TrialOutput{
		OK:              ok,
		Error:           errMsg,
		PagesFetched:    fetched,
		Items:           items,
		BrowserLaunched: false,
		ElapsedMs:       closeCompletedMs,
		DeliveryTiming: &DeliveryTiming{
			FirstResultMs:    firstResultMs,
			LastConsumedMs:   lastConsumedMs,
			CloseCompletedMs: closeCompletedMs,
			SteadyRatePerSec: steadyRate,
		},
		HandlerCalls: hc,
	}
}

func emitJSON(v interface{}) {
	enc, _ := json.Marshal(v)
	fmt.Println(string(enc))
}

func main() {
	specPath := flag.String("spec", "", "input spec json")
	outPath := flag.String("out", "", "output result json")
	warm := flag.Bool("warm", false, "run warm NDJSON loop")
	flag.Parse()

	if *warm {
		emitJSON(map[string]interface{}{
			"type":     "ready",
			"protocol": 1,
			"pid":      os.Getpid(),
		})
		scanner := bufio.NewScanner(os.Stdin)
		scanner.Buffer(make([]byte, 0, 64*1024), 4*1024*1024)
		for scanner.Scan() {
			line := strings.TrimSpace(scanner.Text())
			if line == "" {
				continue
			}
			var msg WarmIn
			if err := json.Unmarshal([]byte(line), &msg); err != nil {
				continue
			}
			switch msg.Type {
			case "quit":
				return
			case "run":
				res := runTrial(msg.Spec)
				emitJSON(map[string]interface{}{
					"type":   "done",
					"id":     msg.ID,
					"result": res,
				})
			}
		}
		return
	}

	if *specPath == "" || *outPath == "" {
		fmt.Fprintln(os.Stderr, "usage: colly-adapter --spec <spec.json> --out <out.json> | --warm")
		os.Exit(2)
	}
	raw, err := os.ReadFile(*specPath)
	if err != nil {
		fmt.Fprintf(os.Stderr, "reading spec: %v\n", err)
		os.Exit(1)
	}
	var spec TrialSpec
	if err := json.Unmarshal(raw, &spec); err != nil {
		fmt.Fprintf(os.Stderr, "parsing spec: %v\n", err)
		os.Exit(1)
	}
	out := runTrial(spec)
	encoded, err := json.MarshalIndent(out, "", "  ")
	if err != nil {
		fmt.Fprintf(os.Stderr, "encoding output: %v\n", err)
		os.Exit(1)
	}
	if err := os.WriteFile(*outPath, encoded, 0o644); err != nil {
		fmt.Fprintf(os.Stderr, "writing output: %v\n", err)
		os.Exit(1)
	}
}

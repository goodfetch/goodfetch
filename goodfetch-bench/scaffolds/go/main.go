// Cross-platform Go competitor adapter scaffold (spec #4144, ticket #4172).
// Speaks both `--spec <in> --out <out>` (cold) and `--warm` NDJSON
// (`ready` -> `run` -> `done` -> `quit`) using only the Go standard library.
package main

import (
	"bufio"
	"context"
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/url"
	"os"
	"regexp"
	"strings"
	"time"
)

type TrialSpec struct {
	SeedURL           string `json:"seed_url"`
	ProvingGroundAddr string `json:"proving_ground_addr"`
	ExpectedPages     int    `json:"expected_pages"`
	RespectRobots     bool   `json:"respect_robots"`
	TimeoutMs         int64  `json:"timeout_ms"`
}

type AdapterItem struct {
	URL    string `json:"url"`
	Status int    `json:"status"`
	Bytes  int    `json:"bytes"`
}

type HTTPClientSettings struct {
	WorkerLimit         int    `json:"worker_limit"`
	PageBudget          *int   `json:"page_budget"`
	RequestTimeoutMs    int64  `json:"request_timeout_ms"`
	RetryLimit          int    `json:"retry_limit"`
	TransportRetryLimit *int   `json:"transport_retry_limit"`
	ClientScope         string `json:"client_scope"`
	PolicyScope         string `json:"policy_scope"`
	DocumentCache       string `json:"document_cache"`
}

type HTTPClientEvidence struct {
	PageAttempts     int                `json:"page_attempts"`
	BudgetRejections *int               `json:"budget_rejections"`
	Settings         HTTPClientSettings `json:"settings"`
}

type TrialOutput struct {
	OK              bool               `json:"ok"`
	Error           *string            `json:"error,omitempty"`
	PagesFetched    int                `json:"pages_fetched"`
	Items           []AdapterItem      `json:"items"`
	BrowserLaunched bool               `json:"browser_launched"`
	ElapsedMs       float64            `json:"elapsed_ms"`
	HTTPClient      HTTPClientEvidence `json:"http_client"`
}

type WarmIn struct {
	Type string    `json:"type"`
	ID   string    `json:"id"`
	Spec TrialSpec `json:"spec"`
}

var hrefRe = regexp.MustCompile(`(?i)<a\s[^>]*href=["']([^"']+)["']`)

func newClient(pgAddr string, timeout time.Duration) *http.Client {
	dialer := &net.Dialer{Timeout: timeout}
	return &http.Client{
		Timeout: timeout,
		Transport: &http.Transport{
			DialContext: func(ctx context.Context, network, _ string) (net.Conn, error) {
				return dialer.DialContext(ctx, network, pgAddr)
			},
			DisableKeepAlives: true,
		},
	}
}

func fetch(client *http.Client, target string) (int, []byte, error) {
	resp, err := client.Get(target)
	if err != nil {
		return 0, nil, err
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK && resp.StatusCode != http.StatusNotFound {
		return resp.StatusCode, nil, fmt.Errorf("HTTP status %d", resp.StatusCode)
	}
	body, err := io.ReadAll(resp.Body)
	return resp.StatusCode, body, err
}

func parseDisallow(robots string) []string {
	var rules []string
	applies := false
	for _, raw := range strings.Split(robots, "\n") {
		line := strings.TrimSpace(strings.SplitN(raw, "#", 2)[0])
		if line == "" {
			continue
		}
		lower := strings.ToLower(line)
		if strings.HasPrefix(lower, "user-agent:") {
			agent := strings.TrimSpace(line[len("user-agent:"):])
			applies = agent == "*"
		} else if applies && strings.HasPrefix(lower, "disallow:") {
			pat := strings.TrimSpace(line[len("disallow:"):])
			if pat != "" {
				rules = append(rules, pat)
			}
		}
	}
	return rules
}

func isDisallowed(pathname string, rules []string) bool {
	for _, rule := range rules {
		if strings.Contains(rule, "*") {
			parts := strings.SplitN(rule, "*", 2)
			if strings.HasPrefix(pathname, parts[0]) && strings.Contains(pathname[len(parts[0]):], parts[1]) {
				return true
			}
		} else if strings.HasPrefix(pathname, rule) {
			return true
		}
	}
	return false
}

func runTrial(spec TrialSpec) TrialOutput {
	started := time.Now()
	if spec.ExpectedPages < 1 {
		spec.ExpectedPages = 1
	}
	if spec.TimeoutMs < 1 {
		spec.TimeoutMs = 30_000
	}
	client := newClient(spec.ProvingGroundAddr, time.Duration(spec.TimeoutMs)*time.Millisecond)
	policyScope := "disabled"
	if spec.RespectRobots {
		policyScope = "job"
	}
	// ExpectedPages caps deliveries. There is no dispatch budget, and
	// net/http does not expose a transport retry limit.
	evidence := HTTPClientEvidence{Settings: HTTPClientSettings{
		WorkerLimit:      1,
		RequestTimeoutMs: client.Timeout.Milliseconds(),
		RetryLimit:       0,
		ClientScope:      "request",
		PolicyScope:      policyScope,
		DocumentCache:    "bypassed",
	}}

	queue := []string{spec.SeedURL}
	visited := map[string]bool{}
	robotsCache := map[string][]string{}
	items := []AdapterItem{}

	for len(queue) > 0 && len(items) < spec.ExpectedPages {
		cur := queue[0]
		queue = queue[1:]
		if visited[cur] {
			continue
		}
		visited[cur] = true
		parsed, err := url.Parse(cur)
		if err != nil {
			continue
		}

		if spec.RespectRobots {
			rules, ok := robotsCache[parsed.Host]
			if !ok {
				rURL := fmt.Sprintf("%s://%s/robots.txt", parsed.Scheme, parsed.Host)
				status, body, err := fetch(client, rURL)
				if err != nil {
					break
				}
				if status == http.StatusOK {
					rules = parseDisallow(string(body))
				}
				robotsCache[parsed.Host] = rules
			}
			if isDisallowed(parsed.Path, rules) {
				continue
			}
		}

		evidence.PageAttempts++
		status, body, err := fetch(client, cur)
		if err != nil {
			break
		}
		if status == http.StatusNotFound {
			continue
		}
		items = append(items, AdapterItem{URL: cur, Status: status, Bytes: len(body)})
		for _, m := range hrefRe.FindAllStringSubmatch(string(body), -1) {
			if ref, err := url.Parse(m[1]); err == nil {
				next := parsed.ResolveReference(ref).String()
				if !visited[next] {
					queue = append(queue, next)
				}
			}
		}
	}

	ok := len(items) >= spec.ExpectedPages
	var errMsg *string
	if !ok {
		msg := fmt.Sprintf("fetched %d/%d pages", len(items), spec.ExpectedPages)
		errMsg = &msg
	}
	return TrialOutput{
		OK:              ok,
		Error:           errMsg,
		PagesFetched:    len(items),
		Items:           items,
		BrowserLaunched: false,
		ElapsedMs:       float64(time.Since(started).Microseconds()) / 1000.0,
		HTTPClient:      evidence,
	}
}

func main() {
	specPath := flag.String("spec", "", "input spec json")
	outPath := flag.String("out", "", "output result json")
	warm := flag.Bool("warm", false, "run warm NDJSON loop")
	flag.Parse()

	if *warm {
		fmt.Printf(`{"type":"ready","protocol":1,"pid":%d}`+"\n", os.Getpid())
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
			if msg.Type == "quit" {
				return
			}
			if msg.Type == "run" {
				res := runTrial(msg.Spec)
				enc, _ := json.Marshal(map[string]any{"type": "done", "id": msg.ID, "result": res})
				fmt.Println(string(enc))
			}
		}
		return
	}

	if *specPath == "" || *outPath == "" {
		fmt.Fprintln(os.Stderr, "usage: scaffold-go --spec <spec.json> --out <out.json> | --warm")
		os.Exit(2)
	}
	raw, err := os.ReadFile(*specPath)
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
	var spec TrialSpec
	if err := json.Unmarshal(raw, &spec); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
	res := runTrial(spec)
	encoded, _ := json.MarshalIndent(res, "", "  ")
	if err := os.WriteFile(*outPath, encoded, 0o644); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}

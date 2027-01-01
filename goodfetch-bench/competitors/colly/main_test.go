package main

import (
	"encoding/json"
	"fmt"
	"maps"
	"net/http"
	"net/http/httptest"
	"reflect"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
)

func TestPoliteCountsOnlyAdmittedPagesAcrossRedirects(t *testing.T) {
	for _, axis := range []string{"default", "matched"} {
		t.Run(axis, func(t *testing.T) {
			checkPoliteRedirects(t, axis)
		})
	}
}

func checkPoliteRedirects(t *testing.T, axis string) {
	t.Helper()
	var hits atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		hits.Add(1)
		switch r.URL.Path {
		case "/robots.txt":
			fmt.Fprintln(w, "User-agent: *\nDisallow: /private")
		case "/":
			fmt.Fprint(w, `<a href="/private">private</a><a href="/moved">leaf</a>`)
		case "/moved":
			http.Redirect(w, r, "/leaf", http.StatusFound)
		case "/leaf":
			fmt.Fprint(w, "done")
		default:
			t.Errorf("unexpected request %q", r.URL.Path)
		}
	}))
	defer server.Close()
	got := runTrial(TrialSpec{
		Scenario: "polite", ExpectedPages: 2, RespectRobots: true, Concurrency: 4, TimeoutMs: 1500,
		GuaranteeAxis:     axis,
		SeedURL:           strings.Replace(server.URL, "127.0.0.1", "one.localhost", 1) + "/",
		ProvingGroundAddr: server.Listener.Addr().String(),
	})
	if !got.OK || got.PagesFetched != 2 || hits.Load() != 4 {
		t.Fatalf("got %+v and %d requests", got, hits.Load())
	}
	encoded, err := json.Marshal(got)
	if err != nil {
		t.Fatal(err)
	}
	var result struct {
		Client map[string]any `json:"http_client"`
	}
	if err := json.Unmarshal(encoded, &result); err != nil {
		t.Fatal(err)
	}
	want := map[string]any{
		"page_attempts": 2.0, "budget_rejections": nil,
		"settings": map[string]any{
			"worker_limit": 4.0, "page_budget": nil, "request_timeout_ms": 1500.0,
			"retry_limit": 0.0, "transport_retry_limit": nil,
			"client_scope": "job", "policy_scope": "job", "document_cache": "bypassed",
		},
	}
	if !reflect.DeepEqual(result.Client, want) {
		t.Fatalf("got HTTP evidence %v, want %v", result.Client, want)
	}
}

func TestHostSettingsCannotReplaceTheTrialPolicy(t *testing.T) {
	for key, value := range map[string]string{
		"COLLY_CACHE_DIR":        t.TempDir(),
		"COLLY_MAX_REQUESTS":     "1",
		"COLLY_FOLLOW_REDIRECTS": "false",
	} {
		t.Run(key, func(t *testing.T) {
			t.Setenv(key, value)
			var hits atomic.Int32
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				hits.Add(1)
				switch r.URL.Path {
				case "/":
					fmt.Fprint(w, `<a href="/moved">leaf</a>`)
				case "/moved":
					http.Redirect(w, r, "/leaf", http.StatusFound)
				case "/leaf":
					fmt.Fprint(w, "done")
				}
			}))
			defer server.Close()
			spec := TrialSpec{SeedURL: server.URL + "/", ProvingGroundAddr: server.Listener.Addr().String(), Scenario: "raw", ExpectedPages: 2, Concurrency: 1}
			first, second := runTrial(spec), runTrial(spec)
			if !first.OK || !second.OK || hits.Load() != 6 {
				t.Fatalf("want two complete jobs including redirects, got %d requests and results %+v, %+v", hits.Load(), first, second)
			}
		})
	}
}

func TestPoliteChecksRulesOnEachDiscoveredOrigin(t *testing.T) {
	var mu sync.Mutex
	hits := map[string]int{}
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		host, port, _ := strings.Cut(r.Host, ":")
		key := host + r.URL.Path
		mu.Lock()
		hits[key]++
		mu.Unlock()
		switch key {
		case "one.localhost/robots.txt":
			fmt.Fprintln(w, "User-agent: *\nDisallow: /sites/*/private")
		case "two.localhost/robots.txt":
			fmt.Fprintln(w, "User-agent: *\nDisallow: /sites/*/other")
		case "one.localhost/sites/3/1":
			fmt.Fprintf(w, `<a href="/sites/3/private">blocked</a>
				<a href="http://two.localhost:%[1]s/sites/3/2">page two</a>
				<a href="http://two.localhost:%[1]s/sites/3/private">allowed</a>
				<a href="http://two.localhost:%[1]s/sites/3/other">blocked</a>`, port)
		default:
			fmt.Fprint(w, "<p>terminal page</p>")
		}
	}))
	defer server.Close()
	spec := TrialSpec{
		Scenario: "polite", ExpectedPages: 3, RespectRobots: true, Concurrency: 4,
		SeedURL:           strings.Replace(server.URL, "127.0.0.1", "one.localhost", 1) + "/sites/3/1",
		ProvingGroundAddr: server.Listener.Addr().String(),
	}
	got := runTrial(spec)
	want := map[string]int{
		"one.localhost/robots.txt": 1, "two.localhost/robots.txt": 1,
		"one.localhost/sites/3/1": 1, "two.localhost/sites/3/2": 1,
		"two.localhost/sites/3/private": 1,
	}
	mu.Lock()
	defer mu.Unlock()
	if !got.OK || got.PagesFetched != 3 || !maps.Equal(hits, want) {
		t.Fatalf("got %+v and hits %v, want exactly %v", got, hits, want)
	}
}

func TestPoliteStatusAndAttemptBudget(t *testing.T) {
	for _, status := range []int{404, 429, 503} {
		for _, failRobots := range []bool{false, true} {
			t.Run(fmt.Sprintf("status-%d-robots-%t", status, failRobots), func(t *testing.T) {
				var rules, pages atomic.Int32
				server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
					robots := r.URL.Path == "/robots.txt"
					if robots {
						rules.Add(1)
					} else {
						pages.Add(1)
					}
					if robots == failRobots {
						w.WriteHeader(status)
					}
					fmt.Fprintln(w, "User-agent: *\nAllow: /")
				}))
				defer server.Close()
				got := runTrial(TrialSpec{
					Scenario: "polite", ExpectedPages: 1, RespectRobots: true, Concurrency: 1,
					SeedURL: server.URL + "/page", ProvingGroundAddr: server.Listener.Addr().String(),
				})
				wantOK := status == 404
				wantPages := int32(1)
				if failRobots && !wantOK {
					wantPages = 0
				}
				if got.OK != wantOK || rules.Load() != 1 || pages.Load() != wantPages {
					t.Fatalf("got %+v and %d rule, %d page requests", got, rules.Load(), pages.Load())
				}
				if got.HTTPClient.PageAttempts != uint64(wantPages) {
					t.Fatalf("got %d page attempts, want %d", got.HTTPClient.PageAttempts, wantPages)
				}
				if !wantOK && (got.Error == nil || !strings.Contains(*got.Error, fmt.Sprint(status))) {
					t.Fatalf("expected failure identifying HTTP %d, got %+v", status, got)
				}
			})
		}
	}
}

func TestMatchedDoesNotReplayDroppedKeepAliveRequests(t *testing.T) {
	var attempts atomic.Int32
	var firstAddr atomic.Value
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/" {
			firstAddr.Store(r.RemoteAddr)
			fmt.Fprintln(w, `<a href="/next">next</a>`)
			return
		}
		attempts.Add(1)
		if firstAddr.Load() != r.RemoteAddr {
			t.Error("expected reuse of the first connection")
		}
		conn, _, err := http.NewResponseController(w).Hijack()
		if err != nil {
			t.Error(err)
			return
		}
		conn.Close()
	}))
	defer server.Close()
	got := runTrial(TrialSpec{
		Scenario: "raw", ExpectedPages: 2, GuaranteeAxis: "matched", Concurrency: 1,
		SeedURL: server.URL + "/", ProvingGroundAddr: server.Listener.Addr().String(),
	})
	if got.OK || got.PagesFetched != 1 || attempts.Load() != 1 {
		t.Fatalf("got %+v and %d attempts", got, attempts.Load())
	}
	settings := got.HTTPClient.Settings
	if got.HTTPClient.PageAttempts != 2 || settings.TransportRetryLimit != nil ||
		settings.RetryLimit == nil || *settings.RetryLimit != 0 ||
		settings.WorkerLimit == nil || *settings.WorkerLimit != 1 || settings.PolicyScope == nil || *settings.PolicyScope != "disabled" {
		t.Fatalf("missing matched controls or failed dispatch in %+v", got.HTTPClient)
	}
}

func TestHandledCountsResponsesBeforeFieldExtractionAndFiltering(t *testing.T) {
	var responses atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		responses.Add(1)
		switch r.URL.Path {
		case "/":
			fmt.Fprint(w, `<a href="/missing">one</a><a href="/other">two</a>`)
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer server.Close()
	spec := TrialSpec{SeedURL: server.URL + "/", ProvingGroundAddr: server.Listener.Addr().String(), Scenario: "handled", ExpectedPages: 2}
	got := runTrial(spec)
	if len(got.Items) != 2 || got.HandlerCalls == nil || *got.HandlerCalls != int(responses.Load()) {
		t.Fatalf("want %d callbacks even with two delivered items, got %+v", responses.Load(), got)
	}
	if got.HTTPClient.PageAttempts != 3 || got.HTTPClient.Settings.PageBudget != nil || got.HTTPClient.BudgetRejections != nil {
		t.Fatalf("the delivery cap allows both discovered pages, got %+v", got.HTTPClient)
	}
}

func TestCompleteArticleDelivery(t *testing.T) {
	html := `<html><title>Oak &amp; Co</title><body>
	<header><p>Masthead</p></header><nav><p>Index</p><a href="/">Home</a>
	<ul class="pages"><li><a href="/2">Second</a></li><li><a href="/3">Third</a></li></ul></nav>
	<article class="item" data-id="7"><h1 class="name">Oak</h1>
	<div class="ad-slot"><p>Ad copy</p></div>`
	want := map[string]string{
		"title": "Oak & Co", "name": "Oak", "id": "7", "home": "/", "home_label": "Home",
		"header": "Masthead", "nav": "Index", "footer": "End",
		"first_child": "/2", "first_child_name": "Second", "second_child": "/3", "second_child_name": "Third",
	}
	var paragraphs []string
	for i := 1; i <= 8; i++ {
		html += fmt.Sprintf("<p>Paragraph <b>%d</b></p>", i)
		text := fmt.Sprintf("Paragraph %d", i)
		want[fmt.Sprintf("paragraph_%d", i)] = text
		paragraphs = append(paragraphs, text)
	}
	html += "</article><footer><p>End</p></footer></body></html>"
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/fallback" {
			fmt.Fprint(w, "<main><p>Outside article</p></main>")
			return
		}
		fmt.Fprint(w, html)
	}))
	defer server.Close()
	spec := TrialSpec{SeedURL: server.URL + "/", ProvingGroundAddr: server.Listener.Addr().String(), Scenario: "handled", ExpectedPages: 1}
	got := runTrial(spec)
	if !got.OK || len(got.Items) != 1 || got.HandlerCalls == nil || *got.HandlerCalls != 1 || len(got.Items[0].Fields) != 20 {
		t.Fatalf("unexpected handled output %+v", got)
	}
	for k, v := range want {
		if actual := got.Items[0].Fields[k]; actual == nil || *actual != v {
			t.Errorf("field %s: got %v, want %s", k, actual, v)
		}
	}
	spec.Scenario = "extraction"
	got = runTrial(spec)
	if !got.OK || *got.Items[0].Title != "Oak & Co" || *got.Items[0].MainText != strings.Join(paragraphs, "\n\n") || *got.Items[0].Format != "text" {
		t.Fatalf("unexpected extraction output %+v", got)
	}
	spec.SeedURL += "fallback"
	got = runTrial(spec)
	if got.OK && *got.Items[0].MainText != "" {
		t.Fatal("selector recipe must not substitute unrelated text for an absent article")
	}
}

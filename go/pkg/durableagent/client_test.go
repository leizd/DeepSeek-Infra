package durableagent

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
)

func TestNewClientValidation(t *testing.T) {
	if _, err := NewClient("not-a-url"); err == nil {
		t.Fatal("expected error for invalid URL")
	}
	if _, err := NewClient("ftp://127.0.0.1:8000"); err == nil {
		t.Fatal("expected error for unsupported scheme")
	}
	client, err := NewClient("http://127.0.0.1:8000/", WithBearerToken("tok-123"), WithHTTPClient(http.DefaultClient))
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if client.baseURL != "http://127.0.0.1:8000" || client.token != "tok-123" {
		t.Fatalf("unexpected client fields: %+v", client)
	}
}

func TestValidatePlanDAG(t *testing.T) {
	if err := ValidatePlanDAG(nil); err == nil {
		t.Fatal("expected empty plan error")
	}
	if err := ValidatePlanDAG([]PlanNode{{ID: "", Task: "x"}}); err == nil {
		t.Fatal("expected missing id error")
	}
	if err := ValidatePlanDAG([]PlanNode{{ID: "a", Task: "1"}, {ID: "a", Task: "2"}}); err == nil {
		t.Fatal("expected duplicate id error")
	}
	if err := ValidatePlanDAG([]PlanNode{{ID: "a", Task: "1", DependsOn: []string{"missing"}}}); err == nil {
		t.Fatal("expected missing dependency error")
	}
	if err := ValidatePlanDAG([]PlanNode{
		{ID: "a", Task: "1", DependsOn: []string{"b"}},
		{ID: "b", Task: "2", DependsOn: []string{"a"}},
	}); err == nil {
		t.Fatal("expected cycle error")
	}
	if err := ValidatePlanDAG([]PlanNode{
		{ID: "researcher", Task: "search"},
		{ID: "coder", Task: "code", DependsOn: []string{"researcher"}},
		{ID: "critic", Task: "review", DependsOn: []string{"researcher", "coder"}},
	}); err != nil {
		t.Fatalf("expected valid DAG, got %v", err)
	}
}

func TestClientLifecycleAndSSEStreaming(t *testing.T) {
	var seenAuth string
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		seenAuth = r.Header.Get("Authorization")
		switch {
		case r.Method == http.MethodPost && r.URL.Path == "/api/agent-runs":
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`{"runId":"run_abc12345","run":{"runId":"run_abc12345","status":"awaiting_plan","nextIndex":1,"plan":[{"id":"researcher","task":"find"}]}}`))
		case r.Method == http.MethodGet && r.URL.Path == "/api/agent-runs/run_abc12345":
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`{"run":{"runId":"run_abc12345","status":"running","nextIndex":2}}`))
		case r.Method == http.MethodPost && r.URL.Path == "/api/agent-runs/run_abc12345/plan":
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`{"started":true,"run":{"runId":"run_abc12345","status":"running","nextIndex":3}}`))
		case r.Method == http.MethodPost && r.URL.Path == "/api/agent-runs/run_abc12345/rerun":
			var body map[string]any
			_ = json.NewDecoder(r.Body).Decode(&body)
			if body["executionEpoch"] != float64(7) {
				w.WriteHeader(http.StatusConflict)
				_, _ = w.Write([]byte(`{"code":"STALE_EXECUTION_EPOCH","error":"stale epoch"}`))
				return
			}
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`{"started":true,"run":{"runId":"run_abc12345","status":"running","nextIndex":4}}`))
		case r.Method == http.MethodPost && r.URL.Path == "/api/agent-runs/run_abc12345/resume":
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`{"started":true,"run":{"runId":"run_abc12345","status":"running","nextIndex":5}}`))
		case r.Method == http.MethodPost && r.URL.Path == "/api/agent-runs/run_abc12345/cancel":
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`{"cancelled":true,"run":{"runId":"run_abc12345","status":"cancelled","nextIndex":6}}`))
		case r.Method == http.MethodGet && r.URL.Path == "/api/agent-runs/run_abc12345/stream":
			w.Header().Set("Content-Type", "text/event-stream")
			fmt.Fprintln(w, ": heartbeat")
			fmt.Fprintln(w, "data: not-json")
			fmt.Fprintln(w, `data: {"index":1,"type":"run_status","status":"running"}`)
			fmt.Fprintln(w, `data: {"index":2,"type":"content","text":"hello"}`)
			fmt.Fprintln(w, "data: [DONE]")
		default:
			w.WriteHeader(http.StatusNotFound)
			_, _ = w.Write([]byte("not found"))
		}
	}))
	defer srv.Close()

	client, err := NewClient(srv.URL, WithBearerToken("unit-test-bearer"), WithHTTPClient(srv.Client()))
	if err != nil {
		t.Fatalf("NewClient: %v", err)
	}
	ctx := context.Background()

	if _, err := client.CreateRun(ctx, CreateRunRequest{}); err == nil {
		t.Fatal("expected error for empty messages")
	}

	created, err := client.CreateRun(ctx, CreateRunRequest{
		Messages:     []Message{{Role: "user", Content: "Audit architecture"}},
		Model:        "deepseek-reasoner",
		ConfirmPlan:  true,
		ExtraPayload: map[string]any{"thinkingEnabled": true},
	})
	if err != nil || created.RunID != "run_abc12345" || seenAuth != "Bearer unit-test-bearer" {
		t.Fatalf("CreateRun failed: resp=%+v err=%v auth=%q", created, err, seenAuth)
	}

	snap, err := client.GetRun(ctx, "run_abc12345")
	if err != nil || snap.Status != "running" {
		t.Fatalf("GetRun failed: %+v %v", snap, err)
	}

	if _, err := client.ConfirmPlan(ctx, "run_abc12345", []PlanNode{{ID: "a", Task: "x", DependsOn: []string{"a"}}}); err == nil {
		t.Fatal("expected DAG validation error")
	}
	confirmed, err := client.ConfirmPlan(ctx, "run_abc12345", []PlanNode{{ID: "researcher", Task: "gather docs"}})
	if err != nil || !confirmed.Started {
		t.Fatalf("ConfirmPlan failed: %+v %v", confirmed, err)
	}

	// Stale epoch conflict
	_, err = client.RerunNode(ctx, "run_abc12345", "coder", true, 3)
	var apiErr *APIError
	if !errors.As(err, &apiErr) || apiErr.Code != "STALE_EXECUTION_EPOCH" || !strings.Contains(apiErr.Error(), "STALE_EXECUTION_EPOCH") {
		t.Fatalf("expected STALE_EXECUTION_EPOCH APIError, got %v", err)
	}

	rerun, err := client.RerunNode(ctx, "run_abc12345", "coder", true, 7)
	if err != nil || !rerun.Started {
		t.Fatalf("RerunNode failed: %+v %v", rerun, err)
	}

	resumed, err := client.ResumeRun(ctx, "run_abc12345", 7)
	if err != nil || !resumed.Started {
		t.Fatalf("ResumeRun failed: %+v %v", resumed, err)
	}

	cancelled, err := client.CancelRun(ctx, "run_abc12345")
	if err != nil || !cancelled.Cancelled {
		t.Fatalf("CancelRun failed: %+v %v", cancelled, err)
	}

	var events []StreamEvent
	if err := client.StreamEvents(ctx, "run_abc12345", 0, func(e StreamEvent) error {
		events = append(events, e)
		return nil
	}); err != nil {
		t.Fatalf("StreamEvents: %v", err)
	}
	if len(events) != 2 || events[1].Text != "hello" {
		t.Fatalf("unexpected events: %+v", events)
	}

	// Handler error stops stream cleanly
	stopErr := errors.New("stop")
	if err := client.StreamEvents(ctx, "run_abc12345", 0, func(StreamEvent) error {
		return stopErr
	}); !errors.Is(err, stopErr) {
		t.Fatalf("expected stopErr, got %v", err)
	}

	// Plain-text 404 APIError formatting
	if _, err := client.GetRun(ctx, "missing"); !errors.As(err, &apiErr) || !strings.Contains(apiErr.Error(), "http 404") {
		t.Fatalf("expected 404 APIError, got %v", err)
	}
	if err := client.StreamEvents(ctx, "missing", -1, func(StreamEvent) error { return nil }); !errors.As(err, &apiErr) {
		t.Fatalf("expected stream 404 APIError, got %v", err)
	}

	// Transport & marshal error paths for high statement coverage
	if _, err := client.CreateRun(ctx, CreateRunRequest{
		Messages:     []Message{{Role: "user", Content: "x"}},
		ExtraPayload: map[string]any{"bad": make(chan int)},
	}); err == nil {
		t.Fatal("expected marshal error")
	}
	closedSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {}))
	closedURL := closedSrv.URL
	closedSrv.Close()
	deadClient, err := NewClient(closedURL, WithHTTPClient(closedSrv.Client()))
	if err != nil {
		t.Fatalf("deadClient: %v", err)
	}
	if _, err := deadClient.CreateRun(ctx, CreateRunRequest{Messages: []Message{{Role: "user", Content: "x"}}}); err == nil {
		t.Fatal("expected CreateRun transport error")
	}
	if _, err := deadClient.ConfirmPlan(ctx, "run_1", nil); err == nil {
		t.Fatal("expected ConfirmPlan transport error")
	}
	if _, err := deadClient.ResumeRun(ctx, "run_1", 0); err == nil {
		t.Fatal("expected ResumeRun transport error")
	}
	if _, err := deadClient.CancelRun(ctx, "run_1"); err == nil {
		t.Fatal("expected CancelRun transport error")
	}
	if err := deadClient.StreamEvents(ctx, "run_1", -1, func(StreamEvent) error { return nil }); err == nil {
		t.Fatal("expected StreamEvents transport error")
	}
}

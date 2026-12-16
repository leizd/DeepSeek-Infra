// Package durableagent provides a zero-dependency Go client SDK for
// DeepSeek Infra's fenced Durable Agent Run plane backed by deepseekd
// and exposed through deepseek-gateway (/api/agent-runs/*).
//
// Every mutating operation supports explicit executionEpoch fencing and
// cursor-resumable SSE streaming without duplicating side effects.
package durableagent

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"strconv"
	"strings"
	"time"
)

// APIError represents a structured non-2xx response from deepseek-gateway.
type APIError struct {
	StatusCode int
	Code       string
	Message    string
}

func (e *APIError) Error() string {
	if e.Code != "" {
		return fmt.Sprintf("durableagent: http %d (%s): %s", e.StatusCode, e.Code, e.Message)
	}
	return fmt.Sprintf("durableagent: http %d: %s", e.StatusCode, e.Message)
}

// PlanNode defines one DAG step inside an Agent Run execution plan.
type PlanNode struct {
	ID        string   `json:"id"`
	Task      string   `json:"task"`
	DependsOn []string `json:"depends_on,omitempty"`
}

// Message represents a chat message in an Agent Run request payload.
type Message struct {
	Role      string `json:"role"`
	Content   string `json:"content"`
	ProjectID string `json:"projectId,omitempty"`
}

// CreateRunRequest configures a new durable Agent Run.
type CreateRunRequest struct {
	Messages       []Message      `json:"-"`
	Model          string         `json:"-"`
	AgentPreset    string         `json:"agentPreset,omitempty"`
	ConfirmPlan    bool           `json:"confirmPlan,omitempty"`
	ConversationID string         `json:"conversationId,omitempty"`
	MessageID      string         `json:"messageId,omitempty"`
	ExtraPayload   map[string]any `json:"-"`
}

// AgentRun captures the authoritative state snapshot returned by deepseekd/gateway.
type AgentRun struct {
	RunID       string         `json:"runId"`
	Status      string         `json:"status"`
	NextIndex   int64          `json:"nextIndex"`
	Plan        []PlanNode     `json:"plan"`
	FinalAnswer string         `json:"finalAnswer"`
	Diagnostics map[string]any `json:"diagnostics"`
}

// RunActionResponse wraps create/confirm/rerun/resume/cancel responses.
type RunActionResponse struct {
	RunID     string   `json:"runId,omitempty"`
	Started   bool     `json:"started,omitempty"`
	Cancelled bool     `json:"cancelled,omitempty"`
	Run       AgentRun `json:"run"`
}

// StreamEvent represents one cursor-indexed durable event frame from SSE.
type StreamEvent struct {
	Index  int64          `json:"index"`
	Type   string         `json:"type"`
	Phase  string         `json:"phase,omitempty"`
	Status string         `json:"status,omitempty"`
	Text   string         `json:"text,omitempty"`
	Raw    map[string]any `json:"-"`
}

// Client talks to deepseek-gateway's durable Agent Run HTTP/SSE API.
type Client struct {
	baseURL    string
	token      string
	httpClient *http.Client
}

// Option customizes a Client.
type Option func(*Client)

// WithBearerToken sets the Authorization bearer token for gateway requests.
func WithBearerToken(token string) Option {
	return func(c *Client) {
		c.token = strings.TrimSpace(token)
	}
}

// WithHTTPClient injects a custom *http.Client (for TLS, proxies, or tests).
func WithHTTPClient(hc *http.Client) Option {
	return func(c *Client) {
		if hc != nil {
			c.httpClient = hc
		}
	}
}

// NewClient constructs a Durable Agent SDK client for the given gateway origin.
func NewClient(baseURL string, opts ...Option) (*Client, error) {
	trimmed := strings.TrimRight(strings.TrimSpace(baseURL), "/")
	parsed, err := url.Parse(trimmed)
	if err != nil || (parsed.Scheme != "http" && parsed.Scheme != "https") || parsed.Host == "" {
		return nil, errors.New("durableagent: baseURL must be a valid http(s) URL")
	}
	c := &Client{
		baseURL:    trimmed,
		httpClient: &http.Client{Timeout: 30 * time.Second},
	}
	for _, opt := range opts {
		if opt != nil {
			opt(c)
		}
	}
	return c, nil
}

// ValidatePlanDAG verifies that a custom Agent plan contains unique nodes,
// valid dependency references, and zero dependency cycles.
func ValidatePlanDAG(plan []PlanNode) error {
	if len(plan) == 0 {
		return errors.New("durableagent: plan must contain at least one node")
	}
	nodes := make(map[string]PlanNode, len(plan))
	for _, node := range plan {
		if strings.TrimSpace(node.ID) == "" || strings.TrimSpace(node.Task) == "" {
			return errors.New("durableagent: every plan node requires non-empty id and task")
		}
		if _, dup := nodes[node.ID]; dup {
			return fmt.Errorf("durableagent: duplicate plan node id %q", node.ID)
		}
		nodes[node.ID] = node
	}
	for _, node := range plan {
		for _, dep := range node.DependsOn {
			if _, ok := nodes[dep]; !ok {
				return fmt.Errorf("durableagent: node %q depends on unknown node %q", node.ID, dep)
			}
		}
	}
	ready := make(map[string]bool, len(plan))
	for range plan {
		progress := false
		for _, node := range plan {
			if ready[node.ID] {
				continue
			}
			allReady := true
			for _, dep := range node.DependsOn {
				if !ready[dep] {
					allReady = false
					break
				}
			}
			if allReady {
				ready[node.ID] = true
				progress = true
			}
		}
		if len(ready) == len(plan) {
			return nil
		}
		if !progress {
			break
		}
	}
	return errors.New("durableagent: plan dependency cycle detected")
}

// CreateRun creates a new durable Agent Run in Go control custody.
func (c *Client) CreateRun(ctx context.Context, req CreateRunRequest) (*RunActionResponse, error) {
	if len(req.Messages) == 0 {
		return nil, errors.New("durableagent: at least one message is required")
	}
	payload := map[string]any{
		"messages":  req.Messages,
		"agentMode": true,
	}
	if req.Model != "" {
		payload["model"] = req.Model
	}
	for k, v := range req.ExtraPayload {
		payload[k] = v
	}
	preset := req.AgentPreset
	if preset == "" {
		preset = "full"
	}
	body := map[string]any{
		"payload":        payload,
		"agentPreset":    preset,
		"confirmPlan":    req.ConfirmPlan,
		"conversationId": req.ConversationID,
		"messageId":      req.MessageID,
	}
	var resp RunActionResponse
	if err := c.doJSON(ctx, http.MethodPost, "/api/agent-runs", body, &resp); err != nil {
		return nil, err
	}
	return &resp, nil
}

// GetRun retrieves the current authoritative Agent Run snapshot.
func (c *Client) GetRun(ctx context.Context, runID string) (*AgentRun, error) {
	var envelope struct {
		Run AgentRun `json:"run"`
	}
	path := "/api/agent-runs/" + url.PathEscape(runID)
	if err := c.doJSON(ctx, http.MethodGet, path, nil, &envelope); err != nil {
		return nil, err
	}
	return &envelope.Run, nil
}

// ConfirmPlan validates and submits an edited DAG plan to start an awaiting run.
func (c *Client) ConfirmPlan(ctx context.Context, runID string, plan []PlanNode) (*RunActionResponse, error) {
	if len(plan) > 0 {
		if err := ValidatePlanDAG(plan); err != nil {
			return nil, err
		}
	}
	body := map[string]any{"payload": map[string]any{}}
	if len(plan) > 0 {
		body["plan"] = plan
	}
	var resp RunActionResponse
	path := "/api/agent-runs/" + url.PathEscape(runID) + "/plan"
	if err := c.doJSON(ctx, http.MethodPost, path, body, &resp); err != nil {
		return nil, err
	}
	return &resp, nil
}

// RerunNode triggers a fenced single-node rerun for a completed or failed phase.
func (c *Client) RerunNode(ctx context.Context, runID, agentID string, resynthesize bool, executionEpoch uint64) (*RunActionResponse, error) {
	body := map[string]any{
		"payload":      map[string]any{},
		"agentId":      agentID,
		"resynthesize": resynthesize,
	}
	if executionEpoch > 0 {
		body["executionEpoch"] = executionEpoch
	}
	var resp RunActionResponse
	path := "/api/agent-runs/" + url.PathEscape(runID) + "/rerun"
	if err := c.doJSON(ctx, http.MethodPost, path, body, &resp); err != nil {
		return nil, err
	}
	return &resp, nil
}

// ResumeRun resumes an orphaned or interrupted run under an optional execution epoch fence.
func (c *Client) ResumeRun(ctx context.Context, runID string, executionEpoch uint64) (*RunActionResponse, error) {
	body := map[string]any{"payload": map[string]any{}}
	if executionEpoch > 0 {
		body["executionEpoch"] = executionEpoch
	}
	var resp RunActionResponse
	path := "/api/agent-runs/" + url.PathEscape(runID) + "/resume"
	if err := c.doJSON(ctx, http.MethodPost, path, body, &resp); err != nil {
		return nil, err
	}
	return &resp, nil
}

// CancelRun transitions an active run to cancelled.
func (c *Client) CancelRun(ctx context.Context, runID string) (*RunActionResponse, error) {
	var resp RunActionResponse
	path := "/api/agent-runs/" + url.PathEscape(runID) + "/cancel"
	if err := c.doJSON(ctx, http.MethodPost, path, map[string]any{}, &resp); err != nil {
		return nil, err
	}
	return &resp, nil
}

// StreamEvents subscribes to the durable SSE event log starting after cursor `after`
// and invokes `handler` for each parsed JSON event frame.
func (c *Client) StreamEvents(ctx context.Context, runID string, after int64, handler func(StreamEvent) error) error {
	endpoint := c.baseURL + "/api/agent-runs/" + url.PathEscape(runID) + "/stream?after=" + strconv.FormatInt(after, 10)
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, endpoint, nil)
	if err != nil {
		return err
	}
	req.Header.Set("Accept", "text/event-stream")
	if c.token != "" {
		req.Header.Set("Authorization", "Bearer "+c.token)
	}
	resp, err := c.httpClient.Do(req)
	if err != nil {
		return err
	}
	defer resp.Body.Close()
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return decodeAPIError(resp)
	}

	scanner := bufio.NewScanner(resp.Body)
	scanner.Buffer(make([]byte, 0, 64*1024), 4*1024*1024)
	for scanner.Scan() {
		line := strings.TrimSpace(scanner.Text())
		if !strings.HasPrefix(line, "data:") {
			continue
		}
		rawData := strings.TrimSpace(strings.TrimPrefix(line, "data:"))
		if rawData == "" || rawData == "[DONE]" {
			continue
		}
		var evt StreamEvent
		if err := json.Unmarshal([]byte(rawData), &evt); err != nil {
			continue
		}
		var rawMap map[string]any
		_ = json.Unmarshal([]byte(rawData), &rawMap)
		evt.Raw = rawMap
		if err := handler(evt); err != nil {
			return err
		}
	}
	return scanner.Err()
}

func (c *Client) doJSON(ctx context.Context, method, path string, body any, out any) error {
	var reader io.Reader
	if body != nil {
		encoded, err := json.Marshal(body)
		if err != nil {
			return err
		}
		reader = bytes.NewReader(encoded)
	}
	req, err := http.NewRequestWithContext(ctx, method, c.baseURL+path, reader)
	if err != nil {
		return err
	}
	req.Header.Set("Accept", "application/json")
	if body != nil {
		req.Header.Set("Content-Type", "application/json")
	}
	if c.token != "" {
		req.Header.Set("Authorization", "Bearer "+c.token)
	}
	resp, err := c.httpClient.Do(req)
	if err != nil {
		return err
	}
	defer resp.Body.Close()
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return decodeAPIError(resp)
	}
	return json.NewDecoder(resp.Body).Decode(out)
}

func decodeAPIError(resp *http.Response) error {
	raw, _ := io.ReadAll(io.LimitReader(resp.Body, 32*1024))
	var parsed struct {
		Code  string `json:"code"`
		Error string `json:"error"`
	}
	_ = json.Unmarshal(raw, &parsed)
	msg := parsed.Error
	if msg == "" {
		msg = strings.TrimSpace(string(raw))
	}
	return &APIError{
		StatusCode: resp.StatusCode,
		Code:       parsed.Code,
		Message:    msg,
	}
}

# `go/pkg/durableagent` — Durable Agent SDK for Go

<!-- docs-language-switcher:start -->
[中文](../../../README.md) / [English](../../../README.en.md)
<!-- docs-language-switcher:end -->


Zero-dependency Go client SDK targeting DeepSeek Infra's fenced Durable Agent Run plane (`deepseekd` + `deepseek-gateway`).

## Features

- Pure Go standard library (`net/http`, `encoding/json`, `bufio`) with zero `os/exec` imports and `CGO_ENABLED=0` compatibility.
- Client-side DAG plan validation (`ValidatePlanDAG`) preventing dependency cycles before submission.
- Explicit `executionEpoch` fencing on `RerunNode` and `ResumeRun` with typed `APIError` decoding (`STALE_EXECUTION_EPOCH`, `FENCE_MISMATCH`).
- Cursor-resumable SSE streaming (`StreamEvents(ctx, runID, after, handler)`).

## Example

```go
client, err := durableagent.NewClient(
    "http://127.0.0.1:8000",
    durableagent.WithBearerToken(os.Getenv("DEEPSEEK_AUTH_TOKEN")),
)
if err != nil {
    log.Fatal(err)
}

created, err := client.CreateRun(ctx, durableagent.CreateRunRequest{
    Messages:    []durableagent.Message{{Role: "user", Content: "Audit backup failover path"}},
    ConfirmPlan: true,
})
if err != nil {
    log.Fatal(err)
}

_, err = client.ConfirmPlan(ctx, created.RunID, []durableagent.PlanNode{
    {ID: "researcher", Task: "Inspect ADR-0048 & gateway routes"},
    {ID: "coder", Task: "Propose patch", DependsOn: []string{"researcher"}},
    {ID: "critic", Task: "Review security invariants", DependsOn: []string{"researcher", "coder"}},
})
```

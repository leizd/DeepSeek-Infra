package api

import (
	"errors"
	"net"
	"testing"

	"github.com/leizd/DeepSeek-Infra/go/internal/config"
	agentv1 "github.com/leizd/DeepSeek-Infra/go/internal/protocol/agentv1"
	commonv1 "github.com/leizd/DeepSeek-Infra/go/internal/protocol/commonv1"
	"github.com/leizd/DeepSeek-Infra/go/internal/store"
	"google.golang.org/grpc"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/credentials/insecure"
	"google.golang.org/grpc/status"
)

func codingRPCStore(t *testing.T, clock *int64, promoteAction bool) *store.Control {
	t.Helper()
	control, err := store.OpenControl(store.OpenOptions{
		Path:                     t.TempDir(),
		Owner:                    "coding-rpc-test",
		Now:                      func() int64 { return *clock },
		LeaseSeconds:             300,
		AuthorizeCutover:         true,
		PromotionSignerPublicKey: promotionRoutePublic,
		FleetID:                  mutationFleetID,
		Environment:              mutationEnvironment,
	})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = control.Close() })
	if !promoteAction {
		return control
	}
	checkpoint := authorityCheckpointFixture(t)
	if _, _, err := control.ClaimControlAuthority(checkpoint); err != nil {
		t.Fatal(err)
	}
	for _, next := range []store.CutoverState{store.CutoverDualEvaluate, store.CutoverGoAuthoritative} {
		current, err := control.GetCutover("action")
		if err != nil {
			t.Fatal(err)
		}
		request := signedPromotionRoute(t, store.CutoverTransition{
			Domain:           "action",
			To:               next,
			ExpectedRevision: current.Revision,
			ExpectedEpoch:    current.Epoch,
			FencingToken:     current.FencingToken,
			TransferID:       "coding-rpc-" + string(next),
			Authority:        checkpoint,
		}, current, *clock, nil)
		if _, err := control.TransitionCutover(request); err != nil {
			t.Fatal(err)
		}
	}
	return control
}

func codingControlRPCClient(t *testing.T, control *store.Control, health ControlPlaneHealth) agentv1.CodingSessionControlClient {
	t.Helper()
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	rpc := NewControlRPC(control, testInternalBearer, health)
	done := make(chan error, 1)
	go func() { done <- rpc.Serve(listener) }()
	conn, err := grpc.NewClient(listener.Addr().String(), grpc.WithTransportCredentials(insecure.NewCredentials()))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = conn.Close(); rpc.Stop(); <-done })
	return agentv1.NewCodingSessionControlClient(conn)
}

func TestCodingSessionControlLifecycleTakeoverAndEffectUnknown(t *testing.T) {
	now := int64(1000)
	control := codingRPCStore(t, &now, true)
	auth := HealthFor(config.Config{Mode: config.ModeAuthoritative})
	client := codingControlRPCClient(t, control, auth)
	ctx := controlRPCContext(t, testInternalBearer)

	// 1. Missing action returns Found=false.
	missing, err := client.GetToolAction(ctx, &agentv1.GetCodingToolActionRequest{
		Fence: &commonv1.ActionFence{ActionId: "code-act-1", ExecutionEpoch: 1},
	})
	if err != nil || missing.Found {
		t.Fatalf("expected not found, got %v %v", missing, err)
	}

	// 2. Claim transitions PENDING -> CLAIMED -> EXECUTING with lease + resource keys.
	claimed, err := client.ClaimToolAction(ctx, &agentv1.ClaimCodingToolActionRequest{
		SchemaVersion: 1,
		Fence:         &commonv1.ActionFence{ActionId: "code-act-1", ExecutionEpoch: 1},
		RunId:         "run-1",
		ToolCallId:    "tc-1",
		ToolName:      "sandbox_exec",
		Owner:         "worker-a",
		LeaseSeconds:  30,
		ResourceKeys:  []string{"worktree:wt-1"},
		PayloadDigest: "sha256:abc",
	})
	if err != nil || claimed.AlreadyExists || claimed.Lease == nil || claimed.Lease.State != "EXECUTING" || claimed.Lease.Fence.ExecutionEpoch != 1 {
		t.Fatalf("unexpected claim: %v %v", claimed, err)
	}

	// 3. Concurrent active claim is rejected with ACTION_LEASE_ACTIVE.
	if _, err := client.ClaimToolAction(ctx, &agentv1.ClaimCodingToolActionRequest{
		SchemaVersion: 1,
		Fence:         &commonv1.ActionFence{ActionId: "code-act-1", ExecutionEpoch: 1},
		RunId:         "run-1",
		ToolCallId:    "tc-1",
		ToolName:      "sandbox_exec",
		Owner:         "worker-b",
		LeaseSeconds:  30,
		ResourceKeys:  []string{"worktree:wt-1"},
	}); status.Code(err) != codes.FailedPrecondition {
		t.Fatalf("expected active lease conflict, got %v", err)
	}

	// 4. Renew extends lease deadline and returns resource keys.
	now = 1010
	renewed, err := client.RenewToolAction(ctx, &agentv1.RenewCodingToolActionRequest{
		Fence:        claimed.Lease.Fence,
		Owner:        "worker-a",
		ClaimToken:   claimed.Lease.ClaimToken,
		LeaseSeconds: 30,
	})
	if err != nil || renewed.Lease.LeaseUntil <= claimed.Lease.LeaseUntil || len(renewed.Lease.ResourceKeys) != 1 {
		t.Fatalf("unexpected renew: %v %v", renewed, err)
	}

	// 5. GetToolAction returns active lease and resource keys.
	got, err := client.GetToolAction(ctx, &agentv1.GetCodingToolActionRequest{
		Fence: claimed.Lease.Fence,
	})
	if err != nil || !got.Found || got.State != "EXECUTING" || got.ActiveLease == nil || len(got.ActiveLease.ResourceKeys) != 1 {
		t.Fatalf("unexpected get: %v %v", got, err)
	}

	// 6. MarkToolEffectUnknown preserves resource reservation and marks EFFECT_UNKNOWN.
	unknown, err := client.MarkToolEffectUnknown(ctx, &agentv1.MarkCodingToolEffectUnknownRequest{
		Fence:      claimed.Lease.Fence,
		ClaimToken: claimed.Lease.ClaimToken,
		Reason:     "worker crashed during sandbox wait",
	})
	if err != nil || unknown.State != "EFFECT_UNKNOWN" {
		t.Fatalf("unexpected effect_unknown: %v %v", unknown, err)
	}

	// 7. After lease expiry, worker-b takes over with epoch 2 (RECONCILING) while stale worker-a is fenced!
	now = 1060
	takeover, err := client.ClaimToolAction(ctx, &agentv1.ClaimCodingToolActionRequest{
		SchemaVersion: 1,
		Fence:         &commonv1.ActionFence{ActionId: "code-act-1", ExecutionEpoch: 1},
		RunId:         "run-1",
		ToolCallId:    "tc-1",
		ToolName:      "sandbox_exec",
		Owner:         "worker-b",
		LeaseSeconds:  60,
		ResourceKeys:  []string{"worktree:wt-1"},
	})
	if err != nil || !takeover.AlreadyExists || takeover.Lease.Fence.ExecutionEpoch != 2 || takeover.Lease.State != "RECONCILING" {
		t.Fatalf("unexpected takeover: %v %v", takeover, err)
	}
	if _, err := client.SettleToolAction(ctx, &agentv1.SettleCodingToolActionRequest{
		Fence:      claimed.Lease.Fence,
		ClaimToken: claimed.Lease.ClaimToken,
		Outcome:    agentv1.CodingActionOutcome_CODING_ACTION_OUTCOME_SUCCEEDED,
	}); status.Code(err) != codes.FailedPrecondition {
		t.Fatalf("stale epoch settle must fail closed, got %v", err)
	}

	// 8. Worker-b settles SUCCEEDED and re-claiming returns idempotent AlreadyExists=true.
	settled, err := client.SettleToolAction(ctx, &agentv1.SettleCodingToolActionRequest{
		Fence:        takeover.Lease.Fence,
		ClaimToken:   takeover.Lease.ClaimToken,
		Outcome:      agentv1.CodingActionOutcome_CODING_ACTION_OUTCOME_SUCCEEDED,
		ResultDigest: "sha256:def",
		Summary:      "ok",
	})
	if err != nil || settled.State != "SUCCEEDED" {
		t.Fatalf("unexpected settle: %v %v", settled, err)
	}
	idempotent, err := client.ClaimToolAction(ctx, &agentv1.ClaimCodingToolActionRequest{
		SchemaVersion: 1,
		Fence:         &commonv1.ActionFence{ActionId: "code-act-1", ExecutionEpoch: 2},
		RunId:         "run-1",
		ToolCallId:    "tc-1",
		ToolName:      "sandbox_exec",
		Owner:         "worker-b",
		LeaseSeconds:  30,
	})
	if err != nil || !idempotent.AlreadyExists || idempotent.Lease.State != "SUCCEEDED" {
		t.Fatalf("expected idempotent terminal claim, got %v %v", idempotent, err)
	}

	// 9. Second action exercises FAILED_BEFORE_EFFECT settlement.
	failClaim, err := client.ClaimToolAction(ctx, &agentv1.ClaimCodingToolActionRequest{
		SchemaVersion: 1,
		Fence:         &commonv1.ActionFence{ActionId: "code-act-2", ExecutionEpoch: 1},
		RunId:         "run-1",
		ToolCallId:    "tc-2",
		ToolName:      "write_file",
		Owner:         "worker-b",
		LeaseSeconds:  30,
	})
	if err != nil {
		t.Fatal(err)
	}
	failed, err := client.SettleToolAction(ctx, &agentv1.SettleCodingToolActionRequest{
		Fence:      failClaim.Lease.Fence,
		ClaimToken: failClaim.Lease.ClaimToken,
		Outcome:    agentv1.CodingActionOutcome_CODING_ACTION_OUTCOME_FAILED_BEFORE_EFFECT,
		Summary:    "denied",
	})
	if err != nil || failed.State != "FAILED_BEFORE_EFFECT" {
		t.Fatalf("unexpected fail settle: %v %v", failed, err)
	}
}

func TestCodingSessionControlAuthorityValidationAndErrorMapping(t *testing.T) {
	now := int64(1000)
	ctx := controlRPCContext(t, testInternalBearer)
	auth := HealthFor(config.Config{Mode: config.ModeAuthoritative})

	// 1. Shadow mode rejects all writes with PermissionDenied.
	shadowClient := codingControlRPCClient(t, nil, ShadowHealth())
	validClaim := &agentv1.ClaimCodingToolActionRequest{
		SchemaVersion: 1,
		Fence:         &commonv1.ActionFence{ActionId: "code-x", ExecutionEpoch: 1},
		RunId:         "run-x",
		ToolCallId:    "tc-x",
		ToolName:      "exec",
	}
	if _, err := shadowClient.ClaimToolAction(ctx, validClaim); status.Code(err) != codes.PermissionDenied {
		t.Fatalf("shadow claim: %v", err)
	}
	if _, err := shadowClient.RenewToolAction(ctx, &agentv1.RenewCodingToolActionRequest{}); status.Code(err) != codes.PermissionDenied {
		t.Fatalf("shadow renew: %v", err)
	}
	if _, err := shadowClient.SettleToolAction(ctx, &agentv1.SettleCodingToolActionRequest{}); status.Code(err) != codes.PermissionDenied {
		t.Fatalf("shadow settle: %v", err)
	}
	if _, err := shadowClient.MarkToolEffectUnknown(ctx, &agentv1.MarkCodingToolEffectUnknownRequest{}); status.Code(err) != codes.PermissionDenied {
		t.Fatalf("shadow effect_unknown: %v", err)
	}
	if _, err := shadowClient.GetToolAction(ctx, &agentv1.GetCodingToolActionRequest{}); status.Code(err) != codes.Unavailable {
		t.Fatalf("nil store get: %v", err)
	}

	// 2. Authoritative mode with nil store returns Unavailable.
	nilStoreClient := codingControlRPCClient(t, nil, auth)
	if _, err := nilStoreClient.ClaimToolAction(ctx, validClaim); status.Code(err) != codes.Unavailable {
		t.Fatalf("nil store claim: %v", err)
	}

	// 3. Authoritative mode without action domain cutover fails closed with FailedPrecondition.
	unpromoted := codingRPCStore(t, &now, false)
	unpromotedClient := codingControlRPCClient(t, unpromoted, auth)
	if _, err := unpromotedClient.ClaimToolAction(ctx, validClaim); status.Code(err) != codes.FailedPrecondition {
		t.Fatalf("unpromoted cutover claim: %v", err)
	}

	// 4. Invalid inputs across all RPCs return InvalidArgument.
	promoted := codingRPCStore(t, &now, true)
	client := codingControlRPCClient(t, promoted, auth)
	if _, err := client.ClaimToolAction(ctx, &agentv1.ClaimCodingToolActionRequest{SchemaVersion: 2}); status.Code(err) != codes.InvalidArgument {
		t.Fatalf("bad schema claim: %v", err)
	}
	if _, err := client.RenewToolAction(ctx, &agentv1.RenewCodingToolActionRequest{}); status.Code(err) != codes.InvalidArgument {
		t.Fatalf("bad renew: %v", err)
	}
	if _, err := client.SettleToolAction(ctx, &agentv1.SettleCodingToolActionRequest{}); status.Code(err) != codes.InvalidArgument {
		t.Fatalf("bad settle: %v", err)
	}
	if _, err := client.SettleToolAction(ctx, &agentv1.SettleCodingToolActionRequest{
		Fence:      &commonv1.ActionFence{ActionId: "code-x", ExecutionEpoch: 1},
		ClaimToken: "tok",
		Outcome:    agentv1.CodingActionOutcome_CODING_ACTION_OUTCOME_UNSPECIFIED,
	}); status.Code(err) != codes.InvalidArgument {
		t.Fatalf("unspecified outcome settle: %v", err)
	}
	if _, err := client.MarkToolEffectUnknown(ctx, &agentv1.MarkCodingToolEffectUnknownRequest{}); status.Code(err) != codes.InvalidArgument {
		t.Fatalf("bad mark unknown: %v", err)
	}
	if _, err := client.GetToolAction(ctx, &agentv1.GetCodingToolActionRequest{}); status.Code(err) != codes.InvalidArgument {
		t.Fatalf("bad get: %v", err)
	}
	if _, err := client.RenewToolAction(ctx, &agentv1.RenewCodingToolActionRequest{
		Fence:      &commonv1.ActionFence{ActionId: "missing-act", ExecutionEpoch: 1},
		ClaimToken: "tok",
	}); status.Code(err) != codes.FailedPrecondition {
		t.Fatalf("missing renew: %v", err)
	}
	if _, err := client.MarkToolEffectUnknown(ctx, &agentv1.MarkCodingToolEffectUnknownRequest{
		Fence:      &commonv1.ActionFence{ActionId: "missing-act", ExecutionEpoch: 1},
		ClaimToken: "tok",
	}); status.Code(err) != codes.FailedPrecondition {
		t.Fatalf("missing mark unknown: %v", err)
	}

	// 5. Closed store triggers authority/read/write error paths cleanly.
	closed := codingRPCStore(t, &now, true)
	_ = closed.Close()
	closedClient := codingControlRPCClient(t, closed, auth)
	if _, err := closedClient.ClaimToolAction(ctx, validClaim); status.Code(err) != codes.DataLoss {
		t.Fatalf("closed store authority read: %v", err)
	}
	if _, err := closedClient.GetToolAction(ctx, &agentv1.GetCodingToolActionRequest{
		Fence: &commonv1.ActionFence{ActionId: "code-x", ExecutionEpoch: 1},
	}); status.Code(err) != codes.FailedPrecondition {
		t.Fatalf("closed store get: %v", err)
	}

	// 6. Direct table verification of codingActionError mapping.
	for _, tc := range []struct {
		err  error
		want codes.Code
	}{
		{store.ErrActionLeaseActive, codes.FailedPrecondition},
		{store.ErrResourceConflict, codes.FailedPrecondition},
		{store.ErrBudgetExceeded, codes.ResourceExhausted},
		{store.ErrActionLeaseStale, codes.FailedPrecondition},
		{store.ErrEmptyRecordID, codes.InvalidArgument},
		{errors.New("unexpected"), codes.Internal},
	} {
		if got := status.Code(codingActionError(tc.err)); got != tc.want {
			t.Fatalf("codingActionError(%v) = %v, want %v", tc.err, got, tc.want)
		}
	}
}

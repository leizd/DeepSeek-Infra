package api

import (
	"context"
	"encoding/json"
	"errors"
	"strings"

	agentv1 "github.com/leizd/DeepSeek-Infra/go/internal/protocol/agentv1"
	commonv1 "github.com/leizd/DeepSeek-Infra/go/internal/protocol/commonv1"
	controlv1 "github.com/leizd/DeepSeek-Infra/go/internal/protocol/controlv1"
	"github.com/leizd/DeepSeek-Infra/go/internal/store"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
)

type codingControlService struct {
	agentv1.UnimplementedCodingSessionControlServer
	control *store.Control
	health  ControlPlaneHealth
}

func (service *codingControlService) requireWriteAuthority() error {
	if service.health.Mode != controlv1.RuntimeMode_RUNTIME_MODE_AUTHORITATIVE || service.health.MutationAuthority != "go" {
		return status.Error(codes.PermissionDenied, "MUTATION_DENIED")
	}
	if service.control == nil {
		return status.Error(codes.Unavailable, "CONTROL_STORE_UNAVAILABLE")
	}
	cutover, err := service.control.GetCutover("action")
	if err != nil {
		return status.Error(codes.DataLoss, "CODING_CONTROL_AUTHORITY_READ_FAILED")
	}
	if !store.IsDomainGoAuthoritative(cutover.State) {
		return status.Error(codes.FailedPrecondition, store.ErrCutoverNotAuthorized.Error())
	}
	return nil
}

func codingActionError(err error) error {
	switch {
	case errors.Is(err, store.ErrActionLeaseActive):
		return status.Error(codes.FailedPrecondition, "ACTION_LEASE_ACTIVE")
	case errors.Is(err, store.ErrResourceConflict):
		return status.Error(codes.FailedPrecondition, "ACTION_RESOURCE_CONFLICT")
	case errors.Is(err, store.ErrBudgetExceeded):
		return status.Error(codes.ResourceExhausted, "ACTION_BUDGET_EXCEEDED")
	case errors.Is(err, store.ErrActionLeaseStale),
		errors.Is(err, store.ErrInvalidClaimToken),
		errors.Is(err, store.ErrActionLeaseExpired),
		errors.Is(err, store.ErrActionLeaseNotFound),
		errors.Is(err, store.ErrActionNotClaimable),
		errors.Is(err, store.ErrIllegalTransition),
		errors.Is(err, store.ErrEpochOutOfRange),
		errors.Is(err, store.ErrWriterFenceHeld),
		errors.Is(err, store.ErrSchemaInactive):
		return status.Error(codes.FailedPrecondition, err.Error())
	case errors.Is(err, store.ErrEmptyRecordID),
		errors.Is(err, store.ErrInvalidPayload),
		errors.Is(err, store.ErrSecretDetected):
		return status.Error(codes.InvalidArgument, err.Error())
	default:
		return status.Error(codes.Internal, err.Error())
	}
}

func codingLeaseProto(lease store.ActionLease, state string, revision int64, keys []string) *agentv1.CodingToolActionLease {
	return &agentv1.CodingToolActionLease{
		Fence: &commonv1.ActionFence{
			ActionId:       lease.ActionID,
			ExecutionEpoch: lease.Epoch,
		},
		Owner:              lease.Owner,
		ClaimToken:         lease.ClaimToken,
		LeaseUntil:         lease.LeaseUntil,
		ClaimRevision:      revision,
		WriterFencingToken: lease.WriterFencingToken,
		State:              state,
		ResourceKeys:       keys,
	}
}

func resourceKeyNames(leases []store.ActionResourceLease) []string {
	keys := make([]string, 0, len(leases))
	for _, item := range leases {
		keys = append(keys, item.ResourceKey)
	}
	return keys
}

func validCodingFence(fence *commonv1.ActionFence) bool {
	return fence != nil && store.ValidRecordID(fence.ActionId) && fence.ExecutionEpoch > 0
}

func (service *codingControlService) ClaimToolAction(_ context.Context, req *agentv1.ClaimCodingToolActionRequest) (*agentv1.ClaimCodingToolActionResponse, error) {
	if err := service.requireWriteAuthority(); err != nil {
		return nil, err
	}
	if req == nil || req.SchemaVersion != 1 || !validCodingFence(req.Fence) ||
		strings.TrimSpace(req.RunId) == "" || strings.TrimSpace(req.ToolCallId) == "" || strings.TrimSpace(req.ToolName) == "" {
		return nil, status.Error(codes.InvalidArgument, "CODING_ACTION_INVALID")
	}
	actionID := req.Fence.ActionId
	existing, exists, err := service.control.Get("action", actionID)
	if err != nil {
		return nil, codingActionError(err)
	}
	if !exists {
		payload, _ := json.Marshal(map[string]string{
			"kind":          "coding_tool_action",
			"runId":         strings.TrimSpace(req.RunId),
			"toolCallId":    strings.TrimSpace(req.ToolCallId),
			"toolName":      strings.TrimSpace(req.ToolName),
			"payloadDigest": strings.TrimSpace(req.PayloadDigest),
		})
		if err := service.control.Put(store.Record{
			Domain:         "action",
			ID:             actionID,
			Revision:       1,
			ExecutionEpoch: req.Fence.ExecutionEpoch,
			State:          "PENDING",
			Payload:        payload,
		}); err != nil {
			return nil, codingActionError(err)
		}
	} else if existing.State == "SUCCEEDED" || existing.State == "FAILED_BEFORE_EFFECT" {
		return &agentv1.ClaimCodingToolActionResponse{
			AlreadyExists: true,
			Lease: &agentv1.CodingToolActionLease{
				Fence: &commonv1.ActionFence{
					ActionId:       actionID,
					ExecutionEpoch: existing.ExecutionEpoch,
				},
				ClaimRevision: existing.Revision,
				State:         existing.State,
			},
		}, nil
	}

	admit, err := service.control.AdmitAndClaimAction(store.AdmissionRequest{
		ActionID:     actionID,
		Owner:        req.Owner,
		LeaseSeconds: int64(req.LeaseSeconds),
		ResourceKeys: req.ResourceKeys,
	})
	if err != nil {
		return nil, codingActionError(err)
	}
	state := admit.Record.State
	revision := admit.Record.Revision
	if state == "CLAIMED" {
		executing, err := service.control.BeginActionExecution(actionID, admit.Lease.Epoch, admit.Lease.ClaimToken, nil)
		if err != nil {
			return nil, codingActionError(err)
		}
		state = executing.State
		revision = executing.Revision
	}
	return &agentv1.ClaimCodingToolActionResponse{
		Lease:         codingLeaseProto(admit.Lease, state, revision, admit.ResourceKeys),
		AlreadyExists: exists,
	}, nil
}

func (service *codingControlService) RenewToolAction(_ context.Context, req *agentv1.RenewCodingToolActionRequest) (*agentv1.RenewCodingToolActionResponse, error) {
	if err := service.requireWriteAuthority(); err != nil {
		return nil, err
	}
	if req == nil || !validCodingFence(req.Fence) || strings.TrimSpace(req.ClaimToken) == "" {
		return nil, status.Error(codes.InvalidArgument, "CODING_ACTION_INVALID")
	}
	lease, err := service.control.RenewActionLease(store.ActionLeaseRenewal{
		ActionID:     req.Fence.ActionId,
		Epoch:        req.Fence.ExecutionEpoch,
		ClaimToken:   req.ClaimToken,
		Owner:        req.Owner,
		LeaseSeconds: int64(req.LeaseSeconds),
	})
	if err != nil {
		return nil, codingActionError(err)
	}
	rec, _, _ := service.control.Get("action", req.Fence.ActionId)
	resLeases, _ := service.control.GetResourceLeases(req.Fence.ActionId)
	return &agentv1.RenewCodingToolActionResponse{
		Lease: codingLeaseProto(lease, rec.State, rec.Revision, resourceKeyNames(resLeases)),
	}, nil
}

func (service *codingControlService) SettleToolAction(_ context.Context, req *agentv1.SettleCodingToolActionRequest) (*agentv1.SettleCodingToolActionResponse, error) {
	if err := service.requireWriteAuthority(); err != nil {
		return nil, err
	}
	if req == nil || !validCodingFence(req.Fence) || strings.TrimSpace(req.ClaimToken) == "" {
		return nil, status.Error(codes.InvalidArgument, "CODING_ACTION_INVALID")
	}
	payload, _ := json.Marshal(map[string]string{
		"resultDigest": strings.TrimSpace(req.ResultDigest),
		"summary":      strings.TrimSpace(req.Summary),
	})
	var (
		rec store.Record
		err error
	)
	switch req.Outcome {
	case agentv1.CodingActionOutcome_CODING_ACTION_OUTCOME_SUCCEEDED:
		rec, err = service.control.CompleteAction(req.Fence.ActionId, req.Fence.ExecutionEpoch, req.ClaimToken, payload)
	case agentv1.CodingActionOutcome_CODING_ACTION_OUTCOME_FAILED_BEFORE_EFFECT:
		rec, err = service.control.FailAction(req.Fence.ActionId, req.Fence.ExecutionEpoch, req.ClaimToken, payload)
	default:
		return nil, status.Error(codes.InvalidArgument, "CODING_ACTION_OUTCOME_INVALID")
	}
	if err != nil {
		return nil, codingActionError(err)
	}
	return &agentv1.SettleCodingToolActionResponse{
		State:    rec.State,
		Revision: rec.Revision,
	}, nil
}

func (service *codingControlService) MarkToolEffectUnknown(_ context.Context, req *agentv1.MarkCodingToolEffectUnknownRequest) (*agentv1.MarkCodingToolEffectUnknownResponse, error) {
	if err := service.requireWriteAuthority(); err != nil {
		return nil, err
	}
	if req == nil || !validCodingFence(req.Fence) || strings.TrimSpace(req.ClaimToken) == "" {
		return nil, status.Error(codes.InvalidArgument, "CODING_ACTION_INVALID")
	}
	rec, err := service.control.MarkActionEffectUnknown(req.Fence.ActionId, req.Fence.ExecutionEpoch, req.ClaimToken)
	if err != nil {
		return nil, codingActionError(err)
	}
	return &agentv1.MarkCodingToolEffectUnknownResponse{
		State:    rec.State,
		Revision: rec.Revision,
	}, nil
}

func (service *codingControlService) GetToolAction(_ context.Context, req *agentv1.GetCodingToolActionRequest) (*agentv1.GetCodingToolActionResponse, error) {
	if service.control == nil {
		return nil, status.Error(codes.Unavailable, "CONTROL_STORE_UNAVAILABLE")
	}
	if req == nil || !validCodingFence(req.Fence) {
		return nil, status.Error(codes.InvalidArgument, "CODING_ACTION_INVALID")
	}
	rec, found, err := service.control.Get("action", req.Fence.ActionId)
	if err != nil {
		return nil, codingActionError(err)
	}
	if !found {
		return &agentv1.GetCodingToolActionResponse{Found: false}, nil
	}
	resp := &agentv1.GetCodingToolActionResponse{
		Found:          true,
		State:          rec.State,
		Revision:       rec.Revision,
		ExecutionEpoch: rec.ExecutionEpoch,
	}
	if lease, active, err := service.control.GetActionLease(req.Fence.ActionId); err == nil && active {
		resLeases, _ := service.control.GetResourceLeases(req.Fence.ActionId)
		resp.ActiveLease = codingLeaseProto(lease, rec.State, rec.Revision, resourceKeyNames(resLeases))
	}
	return resp, nil
}

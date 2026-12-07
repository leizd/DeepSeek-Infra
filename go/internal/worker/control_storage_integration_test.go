//go:build integration

package worker

import (
	"bytes"
	"context"
	"crypto/ed25519"
	"crypto/hmac"
	"crypto/rand"
	"crypto/sha256"
	"encoding/base64"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/leizd/DeepSeek-Infra/go/internal/action"
	actionv1 "github.com/leizd/DeepSeek-Infra/go/internal/protocol/actionv1"
	commonv1 "github.com/leizd/DeepSeek-Infra/go/internal/protocol/commonv1"
	"github.com/leizd/DeepSeek-Infra/go/internal/store"
	"google.golang.org/protobuf/proto"
)

// Rust provisions and holds the worker signing key; Go receives public metadata
// and signatures only. Promotion uses an isolated offline administrative fixture.
// This remains provider qualification, not a production or whole-fleet cutover.
func TestRustWorkerPromotedControlWritesAndRecoversRealProviders(t *testing.T) {
	binaryPath := os.Getenv("DEEPSEEK_TEST_RUST_WORKER_BINARY")
	endpoints := strings.Split(os.Getenv("DEEPSEEK_NATIVE_S3_ENDPOINTS"), ",")
	bucket := os.Getenv("DEEPSEEK_NATIVE_S3_BUCKET")
	if binaryPath == "" || len(endpoints) != 3 || bucket == "" || os.Getenv("AWS_ACCESS_KEY_ID") == "" || os.Getenv("AWS_SECRET_ACCESS_KEY") == "" {
		t.Fatal("default worker binary and three isolated real providers are required")
	}
	for index, endpoint := range endpoints {
		t.Run(strconv.Itoa(index), func(t *testing.T) {
			var clock atomic.Int64
			clock.Store(time.Now().Unix())
			control, promotionKey, checkpoint := isolatedLiveControl(t, clock.Load)
			defer control.Close()
			writerFence := control.Writer().FencingToken
			prefix := "go-control-" + randomHex64(t)[:16]
			payload := []byte("Go durable admission reaches the default Rust worker and real S3")
			digest := sha256.Sum256(payload)
			request := &actionv1.StorageMutationRequest{
				Fence:       &commonv1.ActionFence{ActionId: "go-provider-action", ExecutionEpoch: 1},
				OperationId: randomHex64(t), RequestId: randomHex64(t), Nonce: randomHex64(t),
				MutationType: "PUT_CHUNK", Provider: "s3", TargetIdentity: isolatedS3TargetIdentity(endpoint, bucket, prefix),
				Bucket: bucket, Prefix: prefix, ObjectKey: "native-object", PayloadDigest: hex.EncodeToString(digest[:]),
				ExpectedLength: uint64(len(payload)), Payload: payload, SchemaVersion: 1,
				Precondition: &actionv1.StoragePrecondition{ConditionType: actionv1.StorageConditionType_STORAGE_CONDITION_TYPE_CREATE_ONLY},
			}
			root := t.TempDir()
			public, bundleFile, passwordFile := provisionNativeControlSigner(t, binaryPath, root)
			t.Setenv("DEEPSEEK_WORKER_AUTHORITY_SIGNER_PUBLIC_KEY", public)
			t.Setenv("DEEPSEEK_WORKER_AUTHORITY_FLEET_ID", "fleet-a")
			t.Setenv("DEEPSEEK_WORKER_AUTHORITY_ENVIRONMENT", "test")
			material := generateTLSMaterial(t, root, "deepseek-worker.test")
			reservation, err := net.Listen("tcp", "127.0.0.1:0")
			if err != nil {
				t.Fatal(err)
			}
			target := reservation.Addr().String()
			if err := reservation.Close(); err != nil {
				t.Fatal(err)
			}
			expires := time.Now().UTC().Add(10 * time.Minute).Truncate(time.Second)
			cfg := TLSDialConfig{Target: target, TrustRootFile: material.caFile, ServerName: "deepseek-worker.test", BearerToken: tlsTestSecret, ExpiresAt: expires}
			workerEndpoint := endpoint
			start := func() func() {
				cmd := exec.Command(binaryPath)
				hideTestWorker(cmd)
				for _, name := range []string{"PATH", "SYSTEMROOT", "WINDIR", "TEMP", "TMP"} {
					if value, found := os.LookupEnv(name); found {
						cmd.Env = append(cmd.Env, name+"="+value)
					}
				}
				cmd.Env = append(cmd.Env,
					"DEEPSEEK_WORKER_LISTEN="+target, "DEEPSEEK_WORKER_STATE_ROOT="+root,
					"DEEPSEEK_WORKER_AUTHORITY_SIGNER_PUBLIC_KEY="+public,
					"DEEPSEEK_WORKER_AUTHORITY_FLEET_ID=fleet-a", "DEEPSEEK_WORKER_AUTHORITY_ENVIRONMENT=test",
					"DEEPSEEK_WORKER_AUTHORITY_FENCING_TOKEN="+strconv.FormatInt(writerFence, 10),
					"DEEPSEEK_WORKER_CONTROL_SIGNER_BUNDLE_FILE="+bundleFile,
					"DEEPSEEK_WORKER_CONTROL_SIGNER_PASSPHRASE_FILE="+passwordFile,
					EnvWorkerTLSCertFile+"="+material.certFile, EnvWorkerTLSKeyFile+"="+material.keyFile,
					EnvWorkerServiceBearer+"="+tlsTestSecret, EnvWorkerServiceBearerExpires+"="+expires.Format("2006-01-02T15:04:05Z"),
					EnvWorkerServiceName+"=go-control-plane", EnvWorkerServiceRole+"=controller",
					"DEEPSEEK_WORKER_S3_ENDPOINT="+workerEndpoint, "DEEPSEEK_WORKER_S3_BUCKET="+bucket,
					"DEEPSEEK_WORKER_S3_PREFIX="+prefix, "DEEPSEEK_WORKER_S3_REGION=us-east-1",
					"DEEPSEEK_WORKER_S3_ACCESS_KEY="+os.Getenv("AWS_ACCESS_KEY_ID"),
					"DEEPSEEK_WORKER_S3_SECRET_KEY="+os.Getenv("AWS_SECRET_ACCESS_KEY"),
					"DEEPSEEK_WORKER_S3_ALLOW_HTTP_LOOPBACK=true")
				var stderr bytes.Buffer
				cmd.Stderr = &stderr
				cmd.WaitDelay = 2 * time.Second
				if err := cmd.Start(); err != nil {
					t.Fatal(err)
				}
				exited := make(chan error, 1)
				go func() { exited <- cmd.Wait() }()
				stopped := false
				stop := func() {
					if !stopped {
						stopped = true
						_ = cmd.Process.Kill()
						<-exited
					}
				}
				t.Cleanup(stop)
				deadline := time.Now().Add(10 * time.Second)
				for {
					connection, err := net.DialTimeout("tcp", target, 100*time.Millisecond)
					if err == nil {
						_ = connection.Close()
						return stop
					}
					select {
					case err := <-exited:
						stopped = true
						t.Fatalf("worker exited before readiness: %v; %s", err, stderr.String())
					default:
					}
					if time.Now().After(deadline) {
						t.Fatal("worker readiness timed out")
					}
					time.Sleep(25 * time.Millisecond)
				}
			}
			stop := start()
			client, err := DialTLS(cfg)
			if err != nil {
				t.Fatal(err)
			}
			defer client.Close()
			ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
			defer cancel()
			coordinator := action.NewCoordinator(control, client, action.WithAuthoritative(true), action.WithNow(clock.Load))
			if _, err := coordinator.ExecuteStorageAction(ctx, request.Fence.ActionId, request); !errors.Is(err, store.ErrCutoverNotAuthorized) {
				t.Fatalf("unpromoted control reached dispatch: %v", err)
			}
			if status, _, _, _ := readIsolatedS3(t, endpoint, bucket, prefix, request.ObjectKey); status != http.StatusNotFound {
				t.Fatalf("refused dispatch created an object: %d", status)
			}
			promoteLiveAction(t, control, promotionKey, checkpoint)
			if err := control.Put(store.Record{Domain: "action", ID: request.Fence.ActionId, Revision: 1, ExecutionEpoch: 1, State: "PENDING"}); err != nil {
				t.Fatal(err)
			}
			response, err := coordinator.ExecuteStorageAction(ctx, request.Fence.ActionId, request)
			if err != nil {
				t.Fatalf("promoted Go control to real Rust/provider: %v", err)
			}
			record, exists, err := control.Get("action", request.Fence.ActionId)
			if err != nil || !exists || record.State != "SUCCEEDED" {
				t.Fatalf("control did not settle: exists=%v state=%s err=%v", exists, record.State, err)
			}
			dispatch, bound, err := control.GetStorageDispatch(request.Fence.ActionId, 1)
			if err != nil || !bound || dispatch.Intent.OperationID != request.OperationId || dispatch.Intent.TargetIdentity != request.TargetIdentity {
				t.Fatalf("dispatch identity was not durable: bound=%v err=%v", bound, err)
			}
			status, body, etag, version := readIsolatedS3(t, endpoint, bucket, prefix, request.ObjectKey)
			if status != http.StatusOK || !bytes.Equal(body, payload) || strings.Trim(etag, "\"") != strings.Trim(response.Etag, "\"") {
				t.Fatalf("actual provider bytes/etag mismatch: status=%d", status)
			}
			if strconv.Itoa(index) == os.Getenv("DEEPSEEK_TEST_VERSIONED_PROVIDER_INDEX") && version == "" {
				t.Fatal("versioned provider returned no version")
			}
			// Exercise the renewable action/resource claim through the same Rust
			// custody path, without a caller-supplied grant or Go private key.
			leased := proto.Clone(request).(*actionv1.StorageMutationRequest)
			leased.Fence = &commonv1.ActionFence{ActionId: "go-provider-leased-action", ExecutionEpoch: 1}
			leased.OperationId, leased.RequestId, leased.Nonce = randomHex64(t), randomHex64(t), randomHex64(t)
			leased.ObjectKey = "native-leased-对象<>&\u2028"
			if err = control.Put(store.Record{Domain: "action", ID: leased.Fence.ActionId, Revision: 1, ExecutionEpoch: 1, State: "PENDING"}); err != nil {
				t.Fatal(err)
			}
			claim, err := control.AdmitAndClaimAction(store.AdmissionRequest{ActionID: leased.Fence.ActionId, LeaseSeconds: 60, ResourceKeys: []string{"native-provider-target"}})
			if err != nil {
				t.Fatalf("native action admission: %v", err)
			}
			if _, err = coordinator.ExecuteClaimedStorageAction(ctx, claim.Lease, leased); err != nil {
				t.Fatalf("leased native custody dispatch: %v", err)
			}
			leasedRecord, found, err := control.Get("action", leased.Fence.ActionId)
			if err != nil || !found || leasedRecord.State != "VERIFYING" {
				t.Fatalf("leased action verification state: %v", err)
			}
			leasedStatus, leasedBody, _, _ := readIsolatedS3(t, endpoint, bucket, prefix, leased.ObjectKey)
			if leasedStatus != http.StatusOK || !bytes.Equal(leasedBody, payload) {
				t.Fatalf("leased custody provider read mismatch: status=%d body=%q", leasedStatus, leasedBody)
			}
			stop()
			_ = client.Close()
			stop = start()
			client, err = DialTLS(cfg)
			if err != nil {
				t.Fatal(err)
			}
			defer client.Close()
			request, err = client.AuthorizeStorage(ctx, request, 2, writerFence)
			if err != nil {
				t.Fatalf("Rust custody replay after forced restart: %v", err)
			}
			queried, err := client.QueryStorageEffect(ctx, request.Fence, request.OperationId, "")
			if err != nil || !proto.Equal(response, queried) {
				t.Fatalf("receipt changed after forced restart: %v", err)
			}
			replayed, err := client.ExecuteStorageMutation(ctx, request, "")
			if err != nil || !proto.Equal(response, replayed) {
				t.Fatalf("completed replay changed receipt: %v", err)
			}
			status, body, replayETag, replayVersion := readIsolatedS3(t, endpoint, bucket, prefix, request.ObjectKey)
			if status != http.StatusOK || !bytes.Equal(body, payload) || replayETag != etag || replayVersion != version {
				t.Fatal("completed replay changed the actual provider object")
			}
			stop()
			_ = client.Close()
			for _, committed := range []bool{true, false} {
				t.Run(fmt.Sprintf("lost-response-committed-%t", committed), func(t *testing.T) {
					gate := newIsolatedProviderFault(t, endpoint, committed)
					gate.versioned = strconv.Itoa(index) == os.Getenv("DEEPSEEK_TEST_VERSIONED_PROVIDER_INDEX")
					workerEndpoint = gate.server.URL
					stop = start()
					faultClient, dialErr := DialTLS(cfg)
					if dialErr != nil {
						t.Fatal(dialErr)
					}
					defer faultClient.Close()
					qualifyLostProviderResponse(t, control, faultClient, cfg, request, gate, clock.Load, clock.Store, stop, start, public, writerFence)
				})
			}
			t.Logf("real Go control/provider %d: durable promotion, Rust key custody and signed epoch/grant, TLS, SUCCEEDED, forced restart, unchanged object version", index)
		})
	}
}

func TestRustWorkerControllerTakeoverAndSignerRotationRealProviders(t *testing.T) {
	binaryPath := os.Getenv("DEEPSEEK_TEST_RUST_WORKER_BINARY")
	endpoints := strings.Split(os.Getenv("DEEPSEEK_NATIVE_S3_ENDPOINTS"), ",")
	bucket := os.Getenv("DEEPSEEK_NATIVE_S3_BUCKET")
	if binaryPath == "" || len(endpoints) != 3 || bucket == "" || os.Getenv("AWS_ACCESS_KEY_ID") == "" || os.Getenv("AWS_SECRET_ACCESS_KEY") == "" {
		t.Fatal("default worker binary and three isolated real providers are required")
	}
	providerIdx := 0
	if rawIdx := strings.TrimSpace(os.Getenv("DEEPSEEK_TEST_VERSIONED_PROVIDER_INDEX")); rawIdx != "" {
		if parsed, err := strconv.Atoi(rawIdx); err == nil && parsed >= 0 && parsed < len(endpoints) {
			providerIdx = parsed
		}
	}
	endpoint := endpoints[providerIdx]
	versioned := strconv.Itoa(providerIdx) == os.Getenv("DEEPSEEK_TEST_VERSIONED_PROVIDER_INDEX")

	var clock atomic.Int64
	clock.Store(time.Now().Unix())
	controlDir := t.TempDir()
	pub, promKey, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	promPub := base64.RawURLEncoding.EncodeToString(pub)
	openControl := func(owner string) (*store.Control, error) {
		return store.OpenControl(store.OpenOptions{
			Path:                     controlDir,
			Owner:                    owner,
			AuthorizeCutover:         true,
			Now:                      clock.Load,
			LeaseSeconds:             600,
			PromotionSignerPublicKey: promPub,
			FleetID:                  "fleet-a",
			Environment:              "test",
		})
	}

	control1, err := openControl("native-provider-primary")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = control1.Close() })
	checkpoint := &store.AuthorityCheckpoint{
		Schema:                     store.ControlAuthoritySchema,
		AuthorityGeneration:        1,
		CreatedAt:                  time.Now().UTC().Format("2006-01-02T15:04:05Z"),
		ControlSchemaVersion:       7,
		Policies:                   []any{},
		Targets:                    []any{},
		ReceiptMutationGenerations: map[string]int64{},
		PromotionEpochs:            map[string]int64{},
		DrainGenerations:           map[string]int64{},
		PlacementGenerations:       map[string]int64{},
	}
	checkpoint.PayloadDigest, err = store.ComputePayloadDigest(checkpoint)
	if err != nil {
		t.Fatal(err)
	}
	checkpoint.Digest, err = store.ComputeCheckpointDigest(checkpoint)
	if err != nil {
		t.Fatal(err)
	}
	if _, advanced, err := control1.ClaimControlAuthority(checkpoint); err != nil || !advanced {
		t.Fatalf("claim authority: advanced=%v err=%v", advanced, err)
	}
	promoteLiveAction(t, control1, promKey, checkpoint)
	fence1 := control1.Writer().FencingToken

	root := t.TempDir()
	public, bundleFile, passwordFile := provisionNativeControlSigner(t, binaryPath, root)
	t.Setenv("DEEPSEEK_WORKER_AUTHORITY_SIGNER_PUBLIC_KEY", public)
	t.Setenv("DEEPSEEK_WORKER_AUTHORITY_FLEET_ID", "fleet-a")
	t.Setenv("DEEPSEEK_WORKER_AUTHORITY_ENVIRONMENT", "test")

	reservation, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	target := reservation.Addr().String()
	if err := reservation.Close(); err != nil {
		t.Fatal(err)
	}

	prefix := "go-takeover-" + randomHex64(t)[:16]
	workerEnv := func(fence int64, mat tlsMaterial, bearer string, expires time.Time, signerPub, signerBundle, signerPass string) []string {
		env := make([]string, 0, 24)
		for _, name := range []string{"PATH", "SYSTEMROOT", "WINDIR", "TEMP", "TMP"} {
			if value, found := os.LookupEnv(name); found {
				env = append(env, name+"="+value)
			}
		}
		return append(env,
			"DEEPSEEK_WORKER_LISTEN="+target,
			"DEEPSEEK_WORKER_STATE_ROOT="+root,
			"DEEPSEEK_WORKER_AUTHORITY_SIGNER_PUBLIC_KEY="+signerPub,
			"DEEPSEEK_WORKER_AUTHORITY_FLEET_ID=fleet-a",
			"DEEPSEEK_WORKER_AUTHORITY_ENVIRONMENT=test",
			"DEEPSEEK_WORKER_AUTHORITY_FENCING_TOKEN="+strconv.FormatInt(fence, 10),
			"DEEPSEEK_WORKER_CONTROL_SIGNER_BUNDLE_FILE="+signerBundle,
			"DEEPSEEK_WORKER_CONTROL_SIGNER_PASSPHRASE_FILE="+signerPass,
			EnvWorkerTLSCertFile+"="+mat.certFile,
			EnvWorkerTLSKeyFile+"="+mat.keyFile,
			EnvWorkerServiceBearer+"="+bearer,
			EnvWorkerServiceBearerExpires+"="+expires.Format("2006-01-02T15:04:05Z"),
			EnvWorkerServiceName+"=go-control-plane",
			EnvWorkerServiceRole+"=controller",
			"DEEPSEEK_WORKER_S3_ENDPOINT="+endpoint,
			"DEEPSEEK_WORKER_S3_BUCKET="+bucket,
			"DEEPSEEK_WORKER_S3_PREFIX="+prefix,
			"DEEPSEEK_WORKER_S3_REGION=us-east-1",
			"DEEPSEEK_WORKER_S3_ACCESS_KEY="+os.Getenv("AWS_ACCESS_KEY_ID"),
			"DEEPSEEK_WORKER_S3_SECRET_KEY="+os.Getenv("AWS_SECRET_ACCESS_KEY"),
			"DEEPSEEK_WORKER_S3_ALLOW_HTTP_LOOPBACK=true",
		)
	}
	startWorker := func(fence int64, mat tlsMaterial, bearer string, expires time.Time, signerPub, signerBundle, signerPass string) func() {
		cmd := exec.Command(binaryPath)
		hideTestWorker(cmd)
		cmd.Env = workerEnv(fence, mat, bearer, expires, signerPub, signerBundle, signerPass)
		var stderr bytes.Buffer
		cmd.Stderr = &stderr
		cmd.WaitDelay = 2 * time.Second
		if err := cmd.Start(); err != nil {
			t.Fatal(err)
		}
		exited := make(chan error, 1)
		go func() { exited <- cmd.Wait() }()
		stopped := false
		stop := func() {
			if !stopped {
				stopped = true
				_ = cmd.Process.Kill()
				<-exited
			}
		}
		t.Cleanup(stop)
		deadline := time.Now().Add(10 * time.Second)
		for {
			connection, err := net.DialTimeout("tcp", target, 100*time.Millisecond)
			if err == nil {
				_ = connection.Close()
				return stop
			}
			select {
			case err := <-exited:
				stopped = true
				t.Fatalf("worker exited before readiness: %v; %s", err, stderr.String())
			default:
			}
			if time.Now().After(deadline) {
				t.Fatal("worker readiness timed out")
			}
			time.Sleep(25 * time.Millisecond)
		}
	}

	newStorageReq := func(actionID, objectKey string, payload []byte) *actionv1.StorageMutationRequest {
		digest := sha256.Sum256(payload)
		return &actionv1.StorageMutationRequest{
			Fence:          &commonv1.ActionFence{ActionId: actionID, ExecutionEpoch: 1},
			OperationId:    randomHex64(t),
			RequestId:      randomHex64(t),
			Nonce:          randomHex64(t),
			MutationType:   "PUT_CHUNK",
			Provider:       "s3",
			TargetIdentity: isolatedS3TargetIdentity(endpoint, bucket, prefix),
			Bucket:         bucket,
			Prefix:         prefix,
			ObjectKey:      objectKey,
			PayloadDigest:  hex.EncodeToString(digest[:]),
			ExpectedLength: uint64(len(payload)),
			Payload:        payload,
			SchemaVersion:  1,
			Precondition:   &actionv1.StoragePrecondition{ConditionType: actionv1.StorageConditionType_STORAGE_CONDITION_TYPE_CREATE_ONLY},
		}
	}

	material1 := generateTLSMaterial(t, t.TempDir(), "deepseek-worker.test")
	expires1 := time.Now().UTC().Add(10 * time.Minute).Truncate(time.Second)
	cfg1 := TLSDialConfig{Target: target, TrustRootFile: material1.caFile, ServerName: "deepseek-worker.test", BearerToken: tlsTestSecret, ExpiresAt: expires1}

	stop := startWorker(fence1, material1, tlsTestSecret, expires1, public, bundleFile, passwordFile)
	client1, err := DialTLS(cfg1)
	if err != nil {
		t.Fatal(err)
	}
	defer client1.Close()

	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()

	payload1 := []byte("controller-1 primary payload before takeover")
	req1 := newStorageReq("go-takeover-action-1", "takeover-object-1", payload1)
	if err := control1.Put(store.Record{Domain: "action", ID: req1.Fence.ActionId, Revision: 1, ExecutionEpoch: 1, State: "PENDING"}); err != nil {
		t.Fatal(err)
	}
	resp1, err := action.NewCoordinator(control1, client1, action.WithAuthoritative(true), action.WithNow(clock.Load)).ExecuteStorageAction(ctx, req1.Fence.ActionId, req1)
	if err != nil {
		t.Fatalf("primary controller write failed: %v", err)
	}
	rec1, exists, err := control1.Get("action", req1.Fence.ActionId)
	if err != nil || !exists || rec1.State != "SUCCEEDED" {
		t.Fatalf("primary action did not settle: exists=%v state=%s err=%v", exists, rec1.State, err)
	}
	status, body, etag1, version1 := readIsolatedS3(t, endpoint, bucket, prefix, req1.ObjectKey)
	if status != http.StatusOK || !bytes.Equal(body, payload1) || strings.Trim(etag1, "\"") != strings.Trim(resp1.Etag, "\"") {
		t.Fatalf("primary provider bytes/etag mismatch: status=%d", status)
	}
	if versioned && version1 == "" {
		t.Fatal("versioned provider returned empty version for primary object")
	}

	// Phase 2: concurrent takeover refused while lease is live, allowed after close/expiry.
	if concurrent, err := openControl("native-provider-takeover"); !errors.Is(err, store.ErrWriterFenceHeld) {
		if concurrent != nil {
			_ = concurrent.Close()
		}
		t.Fatalf("concurrent controller acquired live lease: %v", err)
	}
	_ = client1.Close()
	if err := control1.Close(); err != nil {
		t.Fatal(err)
	}
	stop()
	clock.Store(clock.Load() + 601)

	control2, err := openControl("native-provider-takeover")
	if err != nil {
		t.Fatalf("controller takeover after expiry failed: %v", err)
	}
	defer control2.Close()
	fence2 := control2.Writer().FencingToken
	if fence2 <= fence1 {
		t.Fatalf("takeover did not advance fencing token: fence1=%d fence2=%d", fence1, fence2)
	}
	if err := control1.Put(store.Record{Domain: "action", ID: "stale-writer-probe", Revision: 1, ExecutionEpoch: 1, State: "PENDING"}); !errors.Is(err, store.ErrWriterFenceHeld) {
		t.Fatalf("closed controller write was not fenced: %v", err)
	}
	if cutover, err := control2.GetCutover("action"); err != nil || cutover.State != store.CutoverGoAuthoritative {
		t.Fatalf("cutover state lost across controller takeover: state=%v err=%v", cutover.State, err)
	}

	// Phase 3: restart worker on advanced fence, verify stale fence rejected and receipt/object preserved.
	stop = startWorker(fence2, material1, tlsTestSecret, expires1, public, bundleFile, passwordFile)
	client2, err := DialTLS(cfg1)
	if err != nil {
		t.Fatal(err)
	}
	defer client2.Close()

	staleReq := newStorageReq("go-stale-fence-action", "stale-fence-object", []byte("stale-fence"))
	if _, err := client2.AuthorizeStorage(ctx, staleReq, 1, fence1); err == nil {
		t.Fatal("worker authorized request under stale fencing token")
	}
	queried1, err := client2.QueryStorageEffect(ctx, req1.Fence, req1.OperationId, "")
	if err != nil || !proto.Equal(resp1, queried1) {
		t.Fatalf("receipt mismatch after controller takeover: %v", err)
	}
	status, body, checkETag1, checkVersion1 := readIsolatedS3(t, endpoint, bucket, prefix, req1.ObjectKey)
	if status != http.StatusOK || !bytes.Equal(body, payload1) || checkETag1 != etag1 || checkVersion1 != version1 {
		t.Fatal("controller takeover modified primary provider object")
	}

	payload2 := []byte("controller-2 takeover payload")
	req2 := newStorageReq("go-takeover-action-2", "takeover-object-2", payload2)
	if err := control2.Put(store.Record{Domain: "action", ID: req2.Fence.ActionId, Revision: 1, ExecutionEpoch: 1, State: "PENDING"}); err != nil {
		t.Fatal(err)
	}
	resp2, err := action.NewCoordinator(control2, client2, action.WithAuthoritative(true), action.WithNow(clock.Load)).ExecuteStorageAction(ctx, req2.Fence.ActionId, req2)
	if err != nil {
		t.Fatalf("takeover controller write failed: %v", err)
	}
	rec2, exists, err := control2.Get("action", req2.Fence.ActionId)
	if err != nil || !exists || rec2.State != "SUCCEEDED" {
		t.Fatalf("takeover action did not settle: exists=%v state=%s err=%v", exists, rec2.State, err)
	}
	status, body, etag2, _ := readIsolatedS3(t, endpoint, bucket, prefix, req2.ObjectKey)
	if status != http.StatusOK || !bytes.Equal(body, payload2) || strings.Trim(etag2, "\"") != strings.Trim(resp2.Etag, "\"") {
		t.Fatalf("takeover provider bytes/etag mismatch: status=%d", status)
	}
	_ = client2.Close()
	stop()

	// Phase 4: unauthorized authority signer substitution must fail closed on worker startup.
	otherPublic, otherBundle, otherPass := provisionNativeControlSigner(t, binaryPath, t.TempDir())
	swapCtx, swapCancel := context.WithTimeout(ctx, 10*time.Second)
	defer swapCancel()
	swapCmd := exec.CommandContext(swapCtx, binaryPath)
	hideTestWorker(swapCmd)
	swapCmd.Env = workerEnv(fence2, material1, tlsTestSecret, expires1, otherPublic, otherBundle, otherPass)
	if swapOut, swapErr := swapCmd.CombinedOutput(); swapErr == nil {
		t.Fatalf("worker accepted mismatched authority signer: %s", swapOut)
	}

	// Phase 5: rotate TLS CA/cert + service bearer, verify stale creds fail closed and rotated creds succeed.
	material2 := generateTLSMaterial(t, t.TempDir(), "deepseek-worker.test")
	rotatedSecret := "rotated-native-worker-bearer-" + randomHex64(t)[:16]
	expires2 := time.Now().UTC().Add(15 * time.Minute).Truncate(time.Second)
	cfg2 := TLSDialConfig{Target: target, TrustRootFile: material2.caFile, ServerName: "deepseek-worker.test", BearerToken: rotatedSecret, ExpiresAt: expires2}
	stop = startWorker(fence2, material2, rotatedSecret, expires2, public, bundleFile, passwordFile)

	if oldCAClient, dialErr := DialTLS(cfg1); dialErr == nil {
		probeCtx, probeCancel := context.WithTimeout(ctx, 5*time.Second)
		_, queryErr := oldCAClient.QueryStorageEffect(probeCtx, req1.Fence, req1.OperationId, "")
		probeCancel()
		_ = oldCAClient.Close()
		if queryErr == nil {
			t.Fatal("stale TLS CA succeeded after credential rotation")
		}
	}
	cfgWrongBearer := TLSDialConfig{Target: target, TrustRootFile: material2.caFile, ServerName: "deepseek-worker.test", BearerToken: tlsTestSecret, ExpiresAt: expires2}
	if wrongBearerClient, dialErr := DialTLS(cfgWrongBearer); dialErr == nil {
		probeCtx, probeCancel := context.WithTimeout(ctx, 5*time.Second)
		_, queryErr := wrongBearerClient.QueryStorageEffect(probeCtx, req1.Fence, req1.OperationId, "")
		probeCancel()
		_ = wrongBearerClient.Close()
		if queryErr == nil {
			t.Fatal("stale bearer token succeeded after credential rotation")
		}
	}

	clientRotated, err := DialTLS(cfg2)
	if err != nil {
		t.Fatalf("dial with rotated TLS/bearer failed: %v", err)
	}
	defer clientRotated.Close()
	if q1, err := clientRotated.QueryStorageEffect(ctx, req1.Fence, req1.OperationId, ""); err != nil || !proto.Equal(resp1, q1) {
		t.Fatalf("post-rotation receipt 1 mismatch: %v", err)
	}
	if q2, err := clientRotated.QueryStorageEffect(ctx, req2.Fence, req2.OperationId, ""); err != nil || !proto.Equal(resp2, q2) {
		t.Fatalf("post-rotation receipt 2 mismatch: %v", err)
	}

	payload3 := []byte("controller-2 rotated credential payload")
	req3 := newStorageReq("go-rotated-cred-action-3", "rotated-cred-object-3", payload3)
	if err := control2.Put(store.Record{Domain: "action", ID: req3.Fence.ActionId, Revision: 1, ExecutionEpoch: 1, State: "PENDING"}); err != nil {
		t.Fatal(err)
	}
	resp3, err := action.NewCoordinator(control2, clientRotated, action.WithAuthoritative(true), action.WithNow(clock.Load)).ExecuteStorageAction(ctx, req3.Fence.ActionId, req3)
	if err != nil {
		t.Fatalf("post-rotation controller write failed: %v", err)
	}
	status, body, etag3, version3 := readIsolatedS3(t, endpoint, bucket, prefix, req3.ObjectKey)
	if status != http.StatusOK || !bytes.Equal(body, payload3) || strings.Trim(etag3, "\"") != strings.Trim(resp3.Etag, "\"") {
		t.Fatalf("post-rotation provider bytes/etag mismatch: status=%d", status)
	}
	if versioned && version3 == "" {
		t.Fatal("versioned provider returned empty version after rotation")
	}
	t.Logf("real Go controller takeover & credential rotation: fence %d->%d, stale fence/signer/TLS/bearer rejected, zero duplicate effects", fence1, fence2)
}

func provisionNativeControlSigner(t *testing.T, workerBinary, root string) (string, string, string) {
	t.Helper()
	bundleFile := filepath.Join(root, "control-key.encrypted.json")
	passwordFile := filepath.Join(root, "control-key.credential")
	if err := os.WriteFile(passwordFile, []byte("isolated-native-control-passphrase-32bytes"), 0o600); err != nil {
		t.Fatal(err)
	}
	name := "deepseek-control-signer-init"
	if strings.HasSuffix(workerBinary, ".exe") {
		name += ".exe"
	}
	cmd := exec.Command(filepath.Join(filepath.Dir(workerBinary), name))
	hideTestWorker(cmd)
	for _, key := range []string{"PATH", "SYSTEMROOT", "WINDIR", "TEMP", "TMP"} {
		if value, ok := os.LookupEnv(key); ok {
			cmd.Env = append(cmd.Env, key+"="+value)
		}
	}
	cmd.Env = append(cmd.Env, "DEEPSEEK_WORKER_CONTROL_SIGNER_BUNDLE_FILE="+bundleFile, "DEEPSEEK_WORKER_CONTROL_SIGNER_PASSPHRASE_FILE="+passwordFile, "DEEPSEEK_WORKER_AUTHORITY_FLEET_ID=fleet-a", "DEEPSEEK_WORKER_AUTHORITY_ENVIRONMENT=test")
	raw, err := cmd.Output()
	if err != nil {
		t.Fatal("native custody provisioning failed")
	}
	var binding map[string]string
	if err = json.Unmarshal(raw, &binding); err != nil || binding["signerPublicKey"] == "" || binding["fleetId"] != "fleet-a" || binding["environment"] != "test" {
		t.Fatal("native custody public metadata invalid")
	}
	return binding["signerPublicKey"], bundleFile, passwordFile
}

func isolatedLiveControl(t *testing.T, clocks ...func() int64) (*store.Control, ed25519.PrivateKey, *store.AuthorityCheckpoint) {
	t.Helper()
	public, private, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	var now func() int64
	if len(clocks) != 0 {
		now = clocks[0]
	}
	control, err := store.OpenControl(store.OpenOptions{Path: t.TempDir(), Owner: "native-provider-qualification", AuthorizeCutover: true, Now: now, LeaseSeconds: 600,
		PromotionSignerPublicKey: base64.RawURLEncoding.EncodeToString(public), FleetID: "fleet-a", Environment: "test"})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = control.Close() })
	checkpoint := &store.AuthorityCheckpoint{Schema: store.ControlAuthoritySchema, AuthorityGeneration: 1, CreatedAt: time.Now().UTC().Format("2006-01-02T15:04:05Z"),
		ControlSchemaVersion: 7, Policies: []any{}, Targets: []any{}, ReceiptMutationGenerations: map[string]int64{}, PromotionEpochs: map[string]int64{}, DrainGenerations: map[string]int64{}, PlacementGenerations: map[string]int64{}}
	checkpoint.PayloadDigest, err = store.ComputePayloadDigest(checkpoint)
	if err != nil {
		t.Fatal(err)
	}
	checkpoint.Digest, err = store.ComputeCheckpointDigest(checkpoint)
	if err != nil {
		t.Fatal(err)
	}
	if _, advanced, err := control.ClaimControlAuthority(checkpoint); err != nil || !advanced {
		t.Fatalf("claim authority: advanced=%v err=%v", advanced, err)
	}
	return control, private, checkpoint
}

func isolatedS3TargetIdentity(endpoint, bucket, prefix string) string {
	identity := sha256.New()
	_, _ = identity.Write([]byte("deepseek-infra:s3-target-v1\x00"))
	for _, field := range []string{strings.TrimRight(endpoint, "/"), "us-east-1", bucket, prefix} {
		_ = binary.Write(identity, binary.BigEndian, uint64(len(field)))
		_, _ = identity.Write([]byte(field))
	}
	return hex.EncodeToString(identity.Sum(nil))
}

func promoteLiveAction(t *testing.T, control *store.Control, private ed25519.PrivateKey, authority *store.AuthorityCheckpoint) {
	t.Helper()
	for _, state := range []store.CutoverState{store.CutoverDualEvaluate, store.CutoverGoAuthoritative} {
		current, err := control.GetCutover("action")
		if err != nil {
			t.Fatal(err)
		}
		request := store.CutoverTransition{Domain: "action", To: state, ExpectedRevision: current.Revision, ExpectedEpoch: current.Epoch,
			FencingToken: current.FencingToken, TransferID: "actual-provider-" + string(state), Authority: authority}
		if store.IsDomainGoAuthoritative(state) {
			artifact := store.PromotionArtifactForTransition(request, current, time.Now().Unix(), "fleet-a", "test")
			request.Promotion, err = store.SignPromotionArtifact(artifact, private)
			if err != nil {
				t.Fatal(err)
			}
		}
		if _, err := control.TransitionCutover(request); err != nil {
			t.Fatal(err)
		}
	}
}

// Test-only SigV4 GET verifies provider bytes independently of the worker journal.
func readIsolatedS3(t *testing.T, endpoint, bucket, prefix, key string) (int, []byte, string, string) {
	t.Helper()
	u, err := url.Parse(endpoint)
	if err != nil || u.Scheme != "http" || u.Hostname() != "127.0.0.1" || u.Path != "" || u.User != nil {
		t.Fatal("only explicit isolated loopback providers are allowed")
	}
	u.Path = "/" + bucket + "/" + prefix + "/" + key
	u.RawPath = isolatedS3CanonicalPath(u.Path)
	now := time.Now().UTC()
	date := now.Format("20060102")
	stamp := now.Format("20060102T150405Z")
	empty := sha256.Sum256(nil)
	bodyDigest := hex.EncodeToString(empty[:])
	headers := "host:" + u.Host + "\nx-amz-content-sha256:" + bodyDigest + "\nx-amz-date:" + stamp + "\n"
	canonical := "GET\n" + u.EscapedPath() + "\n\n" + headers + "\nhost;x-amz-content-sha256;x-amz-date\n" + bodyDigest
	canonicalDigest := sha256.Sum256([]byte(canonical))
	scope := date + "/us-east-1/s3/aws4_request"
	message := "AWS4-HMAC-SHA256\n" + stamp + "\n" + scope + "\n" + hex.EncodeToString(canonicalDigest[:])
	mac := func(key []byte, value string) []byte {
		h := hmac.New(sha256.New, key)
		_, _ = h.Write([]byte(value))
		return h.Sum(nil)
	}
	signingKey := mac(mac(mac(mac([]byte("AWS4"+os.Getenv("AWS_SECRET_ACCESS_KEY")), date), "us-east-1"), "s3"), "aws4_request")
	request, err := http.NewRequest(http.MethodGet, u.String(), nil)
	if err != nil {
		t.Fatal(err)
	}
	request.Header.Set("x-amz-content-sha256", bodyDigest)
	request.Header.Set("x-amz-date", stamp)
	request.Header.Set("Authorization", "AWS4-HMAC-SHA256 Credential="+os.Getenv("AWS_ACCESS_KEY_ID")+"/"+scope+", SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature="+hex.EncodeToString(mac(signingKey, message)))
	client := &http.Client{Timeout: 5 * time.Second, Transport: &http.Transport{Proxy: nil}, CheckRedirect: func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse }}
	defer client.CloseIdleConnections()
	response, err := client.Do(request)
	if err != nil {
		t.Fatal("isolated provider GET failed")
	}
	defer response.Body.Close()
	body, err := io.ReadAll(io.LimitReader(response.Body, 1024*1024))
	if err != nil {
		t.Fatal(err)
	}
	return response.StatusCode, body, response.Header.Get("ETag"), response.Header.Get("x-amz-version-id")
}

// S3 SigV4 permits only unreserved bytes and object-key slashes; URL.EscapedPath
// alone also leaves reserved '&' and '+' bytes unescaped.
// https://docs.aws.amazon.com/AmazonS3/latest/developerguide/sig-v4-header-based-auth.html
func isolatedS3CanonicalPath(path string) string {
	const hexDigits = "0123456789ABCDEF"
	var result strings.Builder
	for i := 0; i < len(path); i++ {
		b := path[i]
		if b >= 'a' && b <= 'z' || b >= 'A' && b <= 'Z' || b >= '0' && b <= '9' || strings.ContainsRune("-._~/", rune(b)) {
			result.WriteByte(b)
		} else {
			result.WriteByte('%')
			result.WriteByte(hexDigits[b>>4])
			result.WriteByte(hexDigits[b&15])
		}
	}
	return result.String()
}

func TestIsolatedS3CanonicalPath(t *testing.T) {
	path := "/bucket/prefix/对象<>&\u2028 +%?#/A-Z_a.~"
	want := "/bucket/prefix/%E5%AF%B9%E8%B1%A1%3C%3E%26%E2%80%A8%20%2B%25%3F%23/A-Z_a.~"
	if got := isolatedS3CanonicalPath(path); got != want {
		t.Fatalf("S3 canonical path: %q", got)
	}
	u := &url.URL{Scheme: "http", Host: "127.0.0.1", Path: path, RawPath: want}
	if u.EscapedPath() != want {
		t.Fatal("canonical path did not survive URL encoding")
	}
}

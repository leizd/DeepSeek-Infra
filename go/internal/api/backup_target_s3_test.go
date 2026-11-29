package api

import (
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/leizd/DeepSeek-Infra/go/internal/store"
)

type mockS3Object struct {
	data         []byte
	etag         string
	sha256Hex    string
	b64SHA256    string
	skipProvider bool
}

type mockS3Server struct {
	mu                sync.Mutex
	objects           map[string]mockS3Object
	uploads           map[string][]byte
	uploadSeq         atomic.Int64
	versioningMode    string // "enabled", "off", "xml-error", "http-error"
	failConditional   bool
	failReplace       bool
	failRange         bool
	failList          bool
	failMultipartInit bool
	failDelete        bool
	omitDateHeader    bool
	noSuchBucket      bool
	badUploadXML      bool
	forceStatus       map[string]int
	requests          []string
	lastHeaders       http.Header
	server            *httptest.Server
}

func newMockS3Server(t *testing.T) *mockS3Server {
	t.Helper()
	m := &mockS3Server{
		objects:        map[string]mockS3Object{},
		uploads:        map[string][]byte{},
		versioningMode: "enabled",
	}
	m.server = httptest.NewServer(http.HandlerFunc(m.serveHTTP))
	t.Cleanup(m.server.Close)
	return m
}

func (m *mockS3Server) serveHTTP(w http.ResponseWriter, r *http.Request) {
	body, _ := io.ReadAll(r.Body)
	m.mu.Lock()
	defer m.mu.Unlock()
	if !m.omitDateHeader {
		w.Header().Set("Date", time.Now().UTC().Format(http.TimeFormat))
	}
	m.requests = append(m.requests, r.Method+" "+r.URL.RequestURI())
	m.lastHeaders = r.Header.Clone()

	if m.noSuchBucket {
		w.WriteHeader(http.StatusNotFound)
		_, _ = w.Write([]byte(`<Error><Code>NoSuchBucket</Code></Error>`))
		return
	}
	if code := m.forceStatus[r.Method]; code != 0 {
		w.WriteHeader(code)
		return
	}

	q := r.URL.Query()
	if q.Has("versioning") {
		switch m.versioningMode {
		case "enabled":
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write([]byte(`<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>`))
		case "off":
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write([]byte(`<VersioningConfiguration></VersioningConfiguration>`))
		case "xml-error":
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write([]byte(`not-xml`))
		default:
			w.WriteHeader(http.StatusServiceUnavailable)
		}
		return
	}
	if q.Get("list-type") == "2" {
		if m.failList {
			w.WriteHeader(http.StatusInternalServerError)
			return
		}
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte(`<ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>`))
		return
	}

	key := strings.TrimPrefix(r.URL.Path, "/")
	if r.Method == http.MethodPost && q.Has("uploads") {
		if m.failMultipartInit {
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		if m.badUploadXML {
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write([]byte(`not-xml`))
			return
		}
		uid := "u-" + string(rune('a'+m.uploadSeq.Add(1)))
		m.uploads[uid] = nil
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte(`<InitiateMultipartUploadResult><UploadId>` + uid + `</UploadId></InitiateMultipartUploadResult>`))
		return
	}
	if r.Method == http.MethodPost && q.Has("uploadId") {
		uid := q.Get("uploadId")
		data := m.uploads[uid]
		delete(m.uploads, uid)
		sum := sha256.Sum256(data)
		hexSum := hex.EncodeToString(sum[:])
		b64 := base64.StdEncoding.EncodeToString(sum[:])
		m.objects[key] = mockS3Object{
			data:      data,
			etag:      `"` + hexSum[:16] + `"`,
			sha256Hex: hexSum,
			b64SHA256: b64,
		}
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte(`<CompleteMultipartUploadResult><ETag>"` + hexSum[:16] + `"</ETag></CompleteMultipartUploadResult>`))
		return
	}
	if r.Method == http.MethodPut && q.Has("uploadId") {
		uid := q.Get("uploadId")
		m.uploads[uid] = append([]byte(nil), body...)
		sum := sha256.Sum256(body)
		w.Header().Set("ETag", `"`+hex.EncodeToString(sum[:8])+`"`)
		w.WriteHeader(http.StatusOK)
		return
	}

	switch r.Method {
	case http.MethodPut:
		if r.Header.Get("If-None-Match") == "*" {
			if m.failConditional {
				w.WriteHeader(http.StatusForbidden)
				return
			}
			if _, exists := m.objects[key]; exists {
				w.WriteHeader(http.StatusPreconditionFailed)
				return
			}
		}
		if expected := r.Header.Get("If-Match"); expected != "" {
			if m.failReplace {
				w.WriteHeader(http.StatusPreconditionFailed)
				return
			}
			cur, exists := m.objects[key]
			if !exists || cur.etag != expected {
				w.WriteHeader(http.StatusPreconditionFailed)
				return
			}
		}
		sum := sha256.Sum256(body)
		hexSum := hex.EncodeToString(sum[:])
		b64 := base64.StdEncoding.EncodeToString(sum[:])
		etag := `"` + hexSum[:16] + `"`
		m.objects[key] = mockS3Object{
			data:      append([]byte(nil), body...),
			etag:      etag,
			sha256Hex: hexSum,
			b64SHA256: b64,
		}
		w.Header().Set("ETag", etag)
		w.WriteHeader(http.StatusOK)
	case http.MethodHead:
		obj, exists := m.objects[key]
		if !exists {
			w.WriteHeader(http.StatusNotFound)
			return
		}
		w.Header().Set("ETag", obj.etag)
		w.Header().Set("Content-Length", strconv.Itoa(len(obj.data)))
		w.Header().Set("X-Amz-Meta-Sha256", obj.sha256Hex)
		if !obj.skipProvider {
			w.Header().Set("X-Amz-Checksum-Type", "FULL_OBJECT")
			w.Header().Set("X-Amz-Checksum-Sha256", obj.b64SHA256)
		}
		w.WriteHeader(http.StatusOK)
	case http.MethodGet:
		if m.failRange && r.Header.Get("Range") != "" {
			w.WriteHeader(http.StatusRequestedRangeNotSatisfiable)
			return
		}
		obj, exists := m.objects[key]
		if !exists {
			w.WriteHeader(http.StatusNotFound)
			_, _ = w.Write([]byte(`<Error><Code>NoSuchKey</Code></Error>`))
			return
		}
		out := obj.data
		if r.Header.Get("Range") != "" && len(out) > 8 {
			out = out[:8]
		}
		w.Header().Set("ETag", obj.etag)
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write(out)
	case http.MethodDelete:
		if m.failDelete {
			w.WriteHeader(http.StatusInternalServerError)
			return
		}
		delete(m.objects, key)
		w.WriteHeader(http.StatusNoContent)
	default:
		w.WriteHeader(http.StatusMethodNotAllowed)
	}
}

func TestS3TargetCreateAndProbeLifecycle(t *testing.T) {
	base := t.TempDir()
	t.Setenv("DEEPSEEK_INFRA_ROOT", filepath.Join(base, "runtime"))
	t.Setenv("AUTH_TOKEN", "target-s3-secret")
	t.Setenv("AUTH_DISABLED", "false")
	t.Setenv("AUTH_ALLOWED_HOSTS", "")
	t.Setenv("HOST", "127.0.0.1")

	control := targetHealthPublicStore(t, true, 1000)

	mock := newMockS3Server(t)
	awsDir := filepath.Join(base, "aws")
	if err := os.MkdirAll(awsDir, 0o755); err != nil {
		t.Fatal(err)
	}
	credFile := filepath.Join(awsDir, "credentials")
	cfgFile := filepath.Join(awsDir, "config")
	if err := os.WriteFile(credFile, []byte("# comment\n; semi\n[backup]\naws_access_key_id = AKIA_PROF\naws_secret_access_key = SEC_PROF\naws_session_token = TOK_PROF\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(cfgFile, []byte("[profile backup]\nregion = eu-west-1\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	t.Setenv("AWS_SHARED_CREDENTIALS_FILE", credFile)
	t.Setenv("AWS_CONFIG_FILE", cfgFile)
	t.Setenv("AWS_REGION", "")
	t.Setenv("AWS_DEFAULT_REGION", "")
	t.Setenv("AWS_ACCESS_KEY_ID", "")
	t.Setenv("AWS_SECRET_ACCESS_KEY", "")

	mux := http.NewServeMux()
	RegisterPublic(mux, control)
	server := httptest.NewServer(mux)
	t.Cleanup(server.Close)
	client := server.Client()
	send := func(method, path, body string) (int, map[string]any) {
		t.Helper()
		return sendTargetReqWith(t, client, method, server.URL+path, "127.0.0.1", "target-s3-secret", body)
	}

	// 1. Happy path create with prefix, profile creds, quotaBytes, expectedBucketOwner, full canary probe.
	createBody := mustJSON(map[string]any{
		"kind":                "s3",
		"bucket":              "corp-backups",
		"prefix":              "/tenant-a/prod/",
		"endpointUrl":         mock.server.URL + "/s3-base",
		"expectedBucketOwner": "123456789012",
		"quotaBytes":          2097152,
		"label":               "Offsite S3",
		"credentialProvider":  map[string]any{"type": "aws-default-chain", "profile": "backup"},
	})
	code, created := send(http.MethodPost, "/api/workspace/backup-targets", createBody)
	if code != http.StatusOK || created["kind"] != "s3" || created["region"] != nil || created["expectedBucketOwner"] != "123456789012" {
		t.Fatalf("create S3 failed: code=%d resp=%v", code, created)
	}
	targetID := created["targetId"].(string)
	probeMap := created["lastProbe"].(map[string]any)
	caps := probeMap["capabilities"].(map[string]any)
	if probeMap["scheduledBackupReady"] != true || caps["integrityMode"] != "strong-provider-checksum" || caps["versioning"] != true {
		t.Fatalf("unexpected probe caps: %v", probeMap)
	}
	if mock.lastHeaders.Get("X-Amz-Expected-Bucket-Owner") != "123456789012" || mock.lastHeaders.Get("X-Amz-Security-Token") == "" {
		t.Fatalf("missing owner/session headers on S3 requests: %v", mock.lastHeaders)
	}

	// 2. Re-creating same bucket+prefix with probe=false adopts targetId & updates revision.
	reBody := mustJSON(map[string]any{
		"kind":               "s3-compatible",
		"bucket":             "corp-backups",
		"prefix":             "tenant-a/prod",
		"region":             "ap-southeast-1",
		"endpointUrl":        mock.server.URL + "/s3-base",
		"probe":              false,
		"credentialProvider": map[string]any{"type": "aws-profile", "profile": "backup"},
	})
	code, reCreated := send(http.MethodPost, "/api/workspace/backup-targets", reBody)
	if code != http.StatusOK || reCreated["targetId"] != targetID || reCreated["lastProbe"] != nil {
		t.Fatalf("idempotent S3 adopt failed: %d %v", code, reCreated)
	}

	// 3. Advance control/head.json and run live probe; verifies lastSeenGeneration sync and list response.
	mock.mu.Lock()
	headKey := "s3-base/corp-backups/tenant-a/prod/control/head.json"
	mock.objects[headKey] = mockS3Object{
		data: []byte(`{"schemaVersion":1,"targetGeneration":4,"latestCommitHash":"` + strings.Repeat("b", 64) + `"}`),
	}
	mock.mu.Unlock()
	code, probed := send(http.MethodPost, "/api/workspace/backup-targets/"+targetID+"/probe", "")
	if code != http.StatusOK || probed["ready"] != true || probed["status"] != "READY" || probed["kind"] != "s3" {
		t.Fatalf("probe S3 failed: %d %v", code, probed)
	}
	code, listed := send(http.MethodGet, "/api/workspace/backup-targets", "")
	if code != http.StatusOK {
		t.Fatalf("list failed: %d", code)
	}
	targets := listed["targets"].([]any)
	if len(targets) != 1 || targets[0].(map[string]any)["lastSeenCommitHash"] != strings.Repeat("b", 64) {
		t.Fatalf("expected updated S3 target in list: %v", targets)
	}

	// 4. Probe failure modes: partial degrade, conditional fail, identity mismatch, unreachable endpoint.
	mock.mu.Lock()
	mock.versioningMode = "off"
	mock.failReplace = true
	mock.failRange = true
	mock.failList = true
	mock.failDelete = true
	mock.omitDateHeader = true
	mock.mu.Unlock()
	code, degradedProbe := send(http.MethodPost, "/api/workspace/backup-targets/"+targetID+"/probe", "")
	if code != http.StatusOK || degradedProbe["ready"] != false || degradedProbe["status"] != "unsupported-conditional-target" {
		t.Fatalf("expected unsupported-conditional-target, got %d %v", code, degradedProbe)
	}

	mock.mu.Lock()
	mock.failReplace = false
	mock.failMultipartInit = true
	mock.failRange = false
	mock.failList = false
	mock.failDelete = false
	mock.versioningMode = "xml-error"
	mock.objects["s3-base/corp-backups/tenant-a/prod/control/identity.json"] = mockS3Object{
		data: []byte(`{"targetId":"target_other"}`),
	}
	mock.mu.Unlock()
	code, mismatchProbe := send(http.MethodPost, "/api/workspace/backup-targets/"+targetID+"/probe", "")
	if code != http.StatusOK || mismatchProbe["status"] != "blocked-target-unavailable" {
		t.Fatalf("identity mismatch should block probe: %d %v", code, mismatchProbe)
	}

	// 5. Env fallback + non-loopback insecure override + validation/error branches.
	t.Setenv("DEEPSEEK_WORKER_S3_ACCESS_KEY", "WK_AK")
	t.Setenv("DEEPSEEK_WORKER_S3_SECRET_KEY", "WK_SK")
	t.Setenv("AWS_ENDPOINT_URL_S3", mock.server.URL)
	mock.mu.Lock()
	mock.objects["corp-backups/control/identity.json"] = mockS3Object{
		data: []byte(`{"targetId":"target_env999","incarnationId":"inc_env9","createdAt":"2026-11-01T00:00:00Z"}`),
	}
	mock.mu.Unlock()
	code, envCreated := send(http.MethodPost, "/api/workspace/backup-targets", `{"kind":"s3","bucket":"corp-backups","credentialProvider":{"type":"environment"}}`)
	if code != http.StatusOK || envCreated["targetId"] != "target_env999" || envCreated["endpointUrl"] != nil {
		t.Fatalf("env fallback S3 create failed: %d %v", code, envCreated)
	}

	mock.mu.Lock()
	mock.noSuchBucket = true
	mock.mu.Unlock()
	code, _ = send(http.MethodPost, "/api/workspace/backup-targets", `{"kind":"s3","bucket":"missing-bkt"}`)
	if code != http.StatusServiceUnavailable {
		t.Fatalf("NoSuchBucket expected 503, got %d", code)
	}
	code, offlineProbe := send(http.MethodPost, "/api/workspace/backup-targets/"+targetID+"/probe", "")
	if code != http.StatusOK || offlineProbe["status"] != "blocked-target-unavailable" {
		t.Fatalf("NoSuchBucket probe expected blocked-target-unavailable, got %d %v", code, offlineProbe)
	}

	// Non-authoritative store refuses BEFORE touching S3, and config validation covers invalid fields.
	nonAuth, nonAuthErr := store.OpenControl(store.OpenOptions{
		Path:  filepath.Join(base, "non-auth"),
		Owner: "non-auth",
		Now:   func() int64 { return 1000 },
	})
	if nonAuthErr != nil {
		t.Fatal(nonAuthErr)
	}
	t.Cleanup(func() { _ = nonAuth.Close() })
	nonAuthMux := http.NewServeMux()
	RegisterPublic(nonAuthMux, nonAuth)
	nonAuthSrv := httptest.NewServer(nonAuthMux)
	t.Cleanup(nonAuthSrv.Close)
	nonAuthCode, _ := sendTargetReqWith(t, nonAuthSrv.Client(), http.MethodPost, nonAuthSrv.URL+"/api/workspace/backup-targets", "127.0.0.1", "target-s3-secret", `{"kind":"s3","bucket":"corp-backups"}`)
	if nonAuthCode != http.StatusServiceUnavailable {
		t.Fatalf("non-authoritative store expected 503, got %d", nonAuthCode)
	}

	for _, badBody := range []string{
		`{"kind":"s3","bucket":"b","credentialProvider":"bad"}`,
		`{"kind":"s3","bucket":"b","endpointUrl":"://bad"}`,
		`{"kind":"s3","bucket":"b","endpointUrl":"https://user:pass@s3.example.com"}`,
		`{"kind":"s3","bucket":"b","endpointUrl":"https://s3.example.com?x=1"}`,
		`{"kind":"s3","bucket":"b","endpointUrl":"ftp://s3.example.com"}`,
		`{"kind":"s3","bucket":"b","endpointUrl":"https://localhost:9000","priority":"bad"}`,
	} {
		badCode, _ := send(http.MethodPost, "/api/workspace/backup-targets", badBody)
		if badCode != http.StatusBadRequest {
			t.Fatalf("expected 400 for %s, got %d", badBody, badCode)
		}
	}
	if !isLoopbackHost("localhost") || !isLoopbackHost("[::1]") || isLoopbackHost("example.com") {
		t.Fatal("isLoopbackHost mismatch")
	}

	// Cover insecure non-loopback toggle, putIfAbsent idempotency/conflict, and unknown target kind probe.
	t.Setenv("DEEPSEEK_ALLOW_INSECURE_S3_ENDPOINT", "true")
	if cfg, cfgErr := parseS3TargetConfig(map[string]any{
		"kind":        "s3",
		"bucket":      "bkt",
		"endpointUrl": "http://remote.example.com:9000",
	}); cfgErr != nil || !cfg.AllowInsecure {
		t.Fatalf("expected insecure toggle to permit http endpoint: %v %v", cfg, cfgErr)
	}
	mock.mu.Lock()
	mock.noSuchBucket = false
	mock.objects["corp-backups/control/idem.json"] = mockS3Object{
		data:      []byte(`{"same":true}`),
		etag:      `"idem1"`,
		sha256Hex: sha256HexBytes([]byte(`{"same":true}`)),
	}
	mock.mu.Unlock()
	idemCfg, _ := parseS3TargetConfig(map[string]any{"kind": "s3", "bucket": "corp-backups", "endpointUrl": mock.server.URL})
	s3c, _ := openS3Client(idemCfg)
	if _, createdIdem, idemErr := s3c.putIfAbsent("control/idem.json", []byte(`{"same":true}`), "application/json"); idemErr != nil || createdIdem {
		t.Fatalf("expected idempotent putIfAbsent match, got created=%v err=%v", createdIdem, idemErr)
	}
	if _, _, diffErr := s3c.putIfAbsent("control/idem.json", []byte(`{"diff":true}`), "application/json"); diffErr == nil {
		t.Fatal("expected conflict error when sha256 mismatches")
	}
	webdavPayload, _ := json.Marshal(map[string]any{"targetId": "target_webdav", "kind": "webdav", "topologyGeneration": 1})
	_, _ = control.ApplyOperatorMutation(store.OperatorMutation{
		OperationID: newOperationID(),
		ActionID:    newActionID(),
		Actor:       "test",
		Record:      store.Record{Domain: "target", ID: "target_webdav", Revision: 1, State: "ACTIVE", Payload: webdavPayload},
	})
	code, wProbe := send(http.MethodPost, "/api/workspace/backup-targets/target_webdav/probe", "")
	if code != http.StatusOK || wProbe["status"] != "blocked-target-unavailable" {
		t.Fatalf("unknown target kind probe expected blocked-target-unavailable: %d %v", code, wProbe)
	}
}

func TestS3TargetHelpersAndErrorBranches(t *testing.T) {
	base := t.TempDir()
	t.Setenv("DEEPSEEK_INFRA_ROOT", filepath.Join(base, "runtime"))
	t.Setenv("AUTH_TOKEN", "target-s3-helpers-secret")
	t.Setenv("AUTH_DISABLED", "false")
	t.Setenv("AUTH_ALLOWED_HOSTS", "")
	t.Setenv("HOST", "127.0.0.1")

	fakeHome := filepath.Join(base, "home")
	awsDir := filepath.Join(fakeHome, ".aws")
	if err := os.MkdirAll(awsDir, 0o755); err != nil {
		t.Fatal(err)
	}
	defaultCred := filepath.Join(awsDir, "credentials")
	if err := os.WriteFile(defaultCred, []byte("[default]\naws_access_key_id = DEF_AK\naws_secret_access_key = DEF_SK\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	t.Setenv("HOME", fakeHome)
	t.Setenv("USERPROFILE", fakeHome)
	t.Setenv("AWS_SHARED_CREDENTIALS_FILE", "")
	t.Setenv("AWS_CONFIG_FILE", "")
	t.Setenv("AWS_PROFILE", "")
	t.Setenv("AWS_ACCESS_KEY_ID", "")
	t.Setenv("AWS_SECRET_ACCESS_KEY", "")
	t.Setenv("AWS_SESSION_TOKEN", "")
	t.Setenv("DEEPSEEK_WORKER_S3_ACCESS_KEY", "")
	t.Setenv("DEEPSEEK_WORKER_S3_SECRET_KEY", "")
	t.Setenv("DEEPSEEK_WORKER_S3_SESSION_TOKEN", "")

	if got := awsConfigDirFile("AWS_SHARED_CREDENTIALS_FILE", "credentials"); got != defaultCred {
		t.Fatalf("awsConfigDirFile fallback=%q want %q", got, defaultCred)
	}
	if profCfg, err := parseS3TargetConfig(map[string]any{
		"kind": "s3", "bucket": "bkt", "endpointUrl": "https://127.0.0.1:9000",
		"credentialProvider": map[string]any{"type": "aws-profile"},
	}); err != nil {
		t.Fatal(err)
	} else if profClient, err := openS3Client(profCfg); err != nil || profClient.creds.AccessKey != "DEF_AK" {
		t.Fatalf("expected default profile creds, got client=%v err=%v", profClient, err)
	}

	t.Setenv("AWS_ACCESS_KEY_ID", "ENV_AK")
	t.Setenv("AWS_SECRET_ACCESS_KEY", "ENV_SK")
	t.Setenv("AWS_SESSION_TOKEN", "ENV_TOK")
	envCreds := resolveEnvS3Credentials()
	if envCreds == nil || envCreds.AccessKey != "ENV_AK" || envCreds.SessionToken != "ENV_TOK" {
		t.Fatalf("unexpected resolveEnvS3Credentials: %v", envCreds)
	}

	if normalizeETagValue("") != "" || normalizeETagValue(`W/"wk"`) != `"wk"` || normalizeETagValue("bare") != `"bare"` {
		t.Fatal("normalizeETagValue mismatch")
	}
	if full := (&s3Client{cfg: &s3TargetConfig{Prefix: "p"}}).fullKey(""); full != "p/" {
		t.Fatalf("fullKey empty rel mismatch: %q", full)
	}
	built := buildS3TargetRecord(targetCommonFields{Label: "L"}, nil, &s3TargetConfig{
		Bucket: "bkt", CredentialProvider: map[string]any{"type": "environment"},
	}, "t_def", "inc_def", "", 0, "", nil)
	if built["createdAt"] == "" || built["lastSeenCommitHash"] != targetGenesisHash {
		t.Fatalf("expected default createdAt and genesis hash: %v", built)
	}

	mock := newMockS3Server(t)
	cfg, err := parseS3TargetConfig(map[string]any{
		"kind": "s3", "bucket": "corp-backups", "endpointUrl": mock.server.URL,
	})
	if err != nil {
		t.Fatal(err)
	}
	client, err := openS3Client(cfg)
	if err != nil {
		t.Fatal(err)
	}

	// Missing stat/get/read, then status failures & multipart error branches.
	if _, ok, stErr := client.stat("absent.bin"); stErr != nil || ok {
		t.Fatalf("expected absent stat ok=false err=nil, got ok=%v err=%v", ok, stErr)
	}
	if _, ok, gErr := client.getBytes("absent.bin", ""); gErr != nil || ok {
		t.Fatalf("expected absent getBytes ok=false err=nil, got ok=%v err=%v", ok, gErr)
	}
	if _, ok, rErr := client.readJSON("absent.json"); rErr != nil || ok {
		t.Fatalf("expected absent readJSON ok=false err=nil, got ok=%v err=%v", ok, rErr)
	}

	mock.mu.Lock()
	mock.objects["corp-backups/bad.json"] = mockS3Object{data: []byte("{bad-json")}
	mock.objects["corp-backups/good.bin"] = mockS3Object{data: []byte("payload"), etag: `"e1"`}
	mock.forceStatus = map[string]int{"HEAD": http.StatusForbidden}
	mock.mu.Unlock()
	if _, _, stErr := client.stat("good.bin"); stErr == nil {
		t.Fatal("expected 403 stat error")
	}
	mock.mu.Lock()
	mock.forceStatus = map[string]int{"HEAD": http.StatusBadRequest, "GET": http.StatusInternalServerError, "PUT": http.StatusForbidden, "DELETE": http.StatusInternalServerError}
	mock.mu.Unlock()
	if _, _, stErr := client.stat("good.bin"); stErr == nil {
		t.Fatal("expected 400 stat error")
	}
	if _, _, gErr := client.getBytes("good.bin", "bytes=0-3"); gErr == nil {
		t.Fatal("expected 500 getBytes error")
	}
	if _, _, pErr := client.putIfAbsent("new.bin", []byte("x"), "application/octet-stream"); pErr == nil {
		t.Fatal("expected 403 putIfAbsent error")
	}
	if pErr := client.putIfMatch("good.bin", []byte("x"), `"e1"`); pErr == nil {
		t.Fatal("expected 403 putIfMatch error")
	}
	if dErr := client.deleteObject("good.bin"); dErr == nil {
		t.Fatal("expected 500 deleteObject error")
	}

	mock.mu.Lock()
	mock.forceStatus = map[string]int{"PUT": http.StatusBadRequest}
	mock.badUploadXML = true
	mock.mu.Unlock()
	if _, _, rErr := client.readJSON("bad.json"); rErr == nil {
		t.Fatal("expected invalid JSON readJSON error")
	}
	if _, _, pErr := client.putIfAbsent("new2.bin", []byte("x"), "application/octet-stream"); pErr == nil {
		t.Fatal("expected 400 putIfAbsent error")
	}
	if up, cs, pv := client.runMultipartProbe("mp.bin", []byte("abc"), sha256HexBytes([]byte("abc"))); up != "FAIL" || cs != "FAIL" || pv != "FAIL" {
		t.Fatalf("expected badUploadXML FAIL, got %s %s %s", up, cs, pv)
	}
	mock.mu.Lock()
	mock.badUploadXML = false
	mock.forceStatus = map[string]int{"PUT": http.StatusBadRequest}
	mock.mu.Unlock()
	if up, _, _ := client.runMultipartProbe("mp.bin", []byte("abc"), sha256HexBytes([]byte("abc"))); up != "FAIL" {
		t.Fatalf("expected part failure FAIL, got %s", up)
	}
	mock.mu.Lock()
	mock.forceStatus = nil
	mock.mu.Unlock()
	if err := client.deleteObject("good.bin"); err != nil {
		t.Fatalf("expected deleteObject success, got %v", err)
	}

	// Transport errors against a closed server.
	closedSrv := httptest.NewServer(http.NewServeMux())
	closedURL := closedSrv.URL
	closedSrv.Close()
	closedCfg, _ := parseS3TargetConfig(map[string]any{"kind": "s3", "bucket": "b", "endpointUrl": closedURL})
	closedClient, _ := openS3Client(closedCfg)
	if _, _, e := closedClient.stat("k"); e == nil {
		t.Fatal("expected transport stat err")
	}
	if _, _, e := closedClient.getBytes("k", ""); e == nil {
		t.Fatal("expected transport get err")
	}
	if _, _, e := closedClient.putIfAbsent("k", []byte("a"), "text/plain"); e == nil {
		t.Fatal("expected transport put err")
	}
	if e := closedClient.putIfMatch("k", []byte("a"), `"1"`); e == nil {
		t.Fatal("expected transport putIfMatch err")
	}
	if e := closedClient.deleteObject("k"); e == nil {
		t.Fatal("expected transport delete err")
	}
	if v := closedClient.detectVersioning(); v != nil {
		t.Fatalf("expected nil detectVersioning on transport err, got %v", v)
	}

	// API create & probe refusal branches.
	control := targetHealthPublicStore(t, true, 1000)
	mux := http.NewServeMux()
	RegisterPublic(mux, control)
	srv := httptest.NewServer(mux)
	t.Cleanup(srv.Close)
	cli := srv.Client()
	send := func(method, path, body string) (int, map[string]any) {
		t.Helper()
		return sendTargetReqWith(t, cli, method, srv.URL+path, "127.0.0.1", "target-s3-helpers-secret", body)
	}

	if code, _ := send(http.MethodPost, "/api/workspace/backup-targets", `{"kind":"s3","bucket":"bkt","endpointUrl":`+mustJSON(mock.server.URL)+`,"maxReadBytesPerSecond":0}`); code != http.StatusBadRequest {
		t.Fatalf("expected 400 bad maxReadBytesPerSecond, got %d", code)
	}
	if code, _ := send(http.MethodPost, "/api/workspace/backup-targets", `{"kind":"s3","bucket":"bkt","endpointUrl":`+mustJSON(mock.server.URL)+`,"quotaBytes":-1}`); code != http.StatusBadRequest {
		t.Fatalf("expected 400 bad quotaBytes, got %d", code)
	}

	// Corrupt identity JSON -> create 503.
	mock.mu.Lock()
	mock.objects["corp-backups/control/identity.json"] = mockS3Object{data: []byte("{bad")}
	mock.mu.Unlock()
	if code, _ := send(http.MethodPost, "/api/workspace/backup-targets", `{"kind":"s3","bucket":"corp-backups","endpointUrl":`+mustJSON(mock.server.URL)+`}`); code != http.StatusServiceUnavailable {
		t.Fatalf("expected 503 on corrupt identity, got %d", code)
	}

	// Failed conditional identity create -> 503.
	mock.mu.Lock()
	delete(mock.objects, "corp-backups/control/identity.json")
	mock.failConditional = true
	mock.mu.Unlock()
	if code, _ := send(http.MethodPost, "/api/workspace/backup-targets", `{"kind":"s3","bucket":"corp-backups","endpointUrl":`+mustJSON(mock.server.URL)+`}`); code != http.StatusServiceUnavailable {
		t.Fatalf("expected 503 on conditional put failure, got %d", code)
	}

	// Corrupt head JSON -> 503.
	mock.mu.Lock()
	mock.failConditional = false
	mock.objects["corp-backups/control/head.json"] = mockS3Object{data: []byte("{bad-head")}
	mock.mu.Unlock()
	if code, _ := send(http.MethodPost, "/api/workspace/backup-targets", `{"kind":"s3","bucket":"corp-backups","endpointUrl":`+mustJSON(mock.server.URL)+`}`); code != http.StatusServiceUnavailable {
		t.Fatalf("expected 503 on corrupt head, got %d", code)
	}

	// No credentials -> create 503, and probe on stored S3 target blocks.
	missingCredBody := `{"kind":"s3","bucket":"corp-backups","endpointUrl":` + mustJSON(mock.server.URL) + `,"credentialProvider":{"type":"aws-default-chain","profile":"missing-prof"}}`
	t.Setenv("AWS_ACCESS_KEY_ID", "")
	t.Setenv("AWS_SECRET_ACCESS_KEY", "")
	t.Setenv("AWS_PROFILE", "missing-prof")
	if code, _ := send(http.MethodPost, "/api/workspace/backup-targets", missingCredBody); code != http.StatusServiceUnavailable {
		t.Fatalf("expected 503 NoCredentials, got %d", code)
	}

	badRecPayload, _ := json.Marshal(map[string]any{"targetId": "target_s3_bad", "kind": "s3", "bucket": ""})
	_, _ = control.ApplyOperatorMutation(store.OperatorMutation{
		OperationID: newOperationID(),
		ActionID:    newActionID(),
		Actor:       "test",
		Record:      store.Record{Domain: "target", ID: "target_s3_bad", Revision: 1, State: "ACTIVE", Payload: badRecPayload},
	})
	if code, res := send(http.MethodPost, "/api/workspace/backup-targets/target_s3_bad/probe", ""); code != http.StatusOK || res["status"] != "blocked-target-unavailable" {
		t.Fatalf("expected blocked-target-unavailable on bad S3 config, got %d %v", code, res)
	}

	noCredPayload, _ := json.Marshal(map[string]any{"targetId": "target_s3_nocred", "kind": "s3", "bucket": "corp-backups", "endpointUrl": mock.server.URL, "credentialProvider": map[string]any{"type": "aws-profile", "profile": "missing-prof"}})
	_, _ = control.ApplyOperatorMutation(store.OperatorMutation{
		OperationID: newOperationID(),
		ActionID:    newActionID(),
		Actor:       "test",
		Record:      store.Record{Domain: "target", ID: "target_s3_nocred", Revision: 1, State: "ACTIVE", Payload: noCredPayload},
	})
	if code, res := send(http.MethodPost, "/api/workspace/backup-targets/target_s3_nocred/probe", ""); code != http.StatusOK || res["status"] != "blocked-target-unavailable" {
		t.Fatalf("expected blocked-target-unavailable on missing S3 creds, got %d %v", code, res)
	}

	t.Setenv("AWS_ACCESS_KEY_ID", "ENV_AK")
	t.Setenv("AWS_SECRET_ACCESS_KEY", "ENV_SK")
	mock.mu.Lock()
	mock.objects["corp-backups/control/identity.json"] = mockS3Object{data: []byte("{bad-id")}
	mock.mu.Unlock()
	corruptIDPayload, _ := json.Marshal(map[string]any{"targetId": "target_s3_corrupt", "kind": "s3", "bucket": "corp-backups", "endpointUrl": mock.server.URL})
	_, _ = control.ApplyOperatorMutation(store.OperatorMutation{
		OperationID: newOperationID(),
		ActionID:    newActionID(),
		Actor:       "test",
		Record:      store.Record{Domain: "target", ID: "target_s3_corrupt", Revision: 1, State: "ACTIVE", Payload: corruptIDPayload},
	})
	if code, res := send(http.MethodPost, "/api/workspace/backup-targets/target_s3_corrupt/probe", ""); code != http.StatusOK || res["status"] != "blocked-target-unavailable" {
		t.Fatalf("expected blocked-target-unavailable on corrupt identity probe, got %d %v", code, res)
	}
}

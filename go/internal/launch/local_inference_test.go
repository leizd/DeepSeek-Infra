package launch

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
)

func TestProductionPlanLoadsVerifiedLocalModelPackAndScopesCredentials(t *testing.T) {
	for _, packName := range []string{"models", "local-ai"} {
		t.Run(packName, func(t *testing.T) {
			checkVerifiedLocalModelPack(t, packName)
		})
	}
	t.Run("additional-chat-and-idle-gpu-settings", func(t *testing.T) {
		root := t.TempDir()
		layout := Layout{BinDir: root}
		serverDigest := writeLocalModelFixture(t,
			filepath.Join(root, platformBinaryCandidates("llama-server")[0]), "server fixture")
		chatDigest := writeLocalModelFixture(t, filepath.Join(root, "chat-fast.gguf"), "fast-chat")
		extraDigest := writeLocalModelFixture(t, filepath.Join(root, "chat-large.gguf"), "large-chat")
		profile := localInferenceProfile{
			SchemaVersion: 1,
			ServerSHA256:  serverDigest,
			Chat: &localModel{
				File: "chat-fast.gguf", Alias: "llama/fast", SHA256: chatDigest,
				GPULayers: 16, SleepIdleSeconds: 180,
			},
			AdditionalChat: []localModel{
				{
					File: "chat-large.gguf", Alias: "llama/large", SHA256: extraDigest,
					ContextTokens: 8192, GPULayers: 32, SleepIdleSeconds: 300,
				},
			},
		}
		manifest, err := json.Marshal(profile)
		if err != nil {
			t.Fatal(err)
		}
		path := filepath.Join(root, "local-inference.json")
		if err := os.WriteFile(path, manifest, 0o600); err != nil {
			t.Fatal(err)
		}
		processes, gatewayEnv, err := localInferenceProcesses(layout, "127.0.0.1:8000", []string{localInferenceProfileKey + "=" + path})
		if err != nil {
			t.Fatal(err)
		}
		if len(processes) != 2 || processes[1].Name != localChatProcess+"-2" || !isLocalModelProcess(processes[1].Name) {
			t.Fatalf("unexpected additional chat processes: %+v", processes)
		}
		if launchEnvironmentValue(processes[0].Env, "LLAMA_ARG_N_GPU_LAYERS") != "16" ||
			launchEnvironmentValue(processes[0].Env, "LLAMA_ARG_SLEEP_IDLE_SECONDS") != "180" ||
			launchEnvironmentValue(processes[1].Env, "LLAMA_ARG_N_GPU_LAYERS") != "32" ||
			launchEnvironmentValue(processes[1].Env, "LLAMA_ARG_SLEEP_IDLE_SECONDS") != "300" {
			t.Fatalf("missing GPU or idle sleep arguments: %v / %v", processes[0].Env, processes[1].Env)
		}
		var extras []gatewayLocalModelEntry
		if err := json.Unmarshal([]byte(launchEnvironmentValue(gatewayEnv, "EDGE_LOCAL_MODELS")), &extras); err != nil {
			t.Fatalf("invalid EDGE_LOCAL_MODELS JSON: %v", err)
		}
		if len(extras) != 1 || extras[0].Alias != "llama/large" || extras[0].BaseURL != "http://127.0.0.1:8084" ||
			extras[0].ContextTokens != 8192 || len(extras[0].Token) != 64 ||
			extras[0].Token != launchEnvironmentValue(processes[1].Env, "LLAMA_API_KEY") {
			t.Fatalf("unexpected EDGE_LOCAL_MODELS entry: %+v", extras)
		}
		// Additional-chat-only manifest still enables llama_server in gatewayEnv.
		profile.Chat = nil
		manifest, err = json.Marshal(profile)
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(path, manifest, 0o600); err != nil {
			t.Fatal(err)
		}
		_, onlyExtraEnv, err := localInferenceProcesses(layout, "127.0.0.1:8000", []string{localInferenceProfileKey + "=" + path})
		if err != nil || launchEnvironmentValue(onlyExtraEnv, "EDGE_INFERENCE_ENABLED") != "1" {
			t.Fatalf("additional-only manifest failed: err=%v env=%v", err, onlyExtraEnv)
		}
	})
}

func checkVerifiedLocalModelPack(t *testing.T, packName string) {
	t.Helper()
	t.Setenv(localInferenceProfileKey, "")
	t.Setenv("OPENAI_API_KEY", "provider-fixture")
	t.Setenv("DEEPSEEK_PROVIDER_MODELS", "openai/fixture")
	t.Setenv("SEMANTIC_CACHE_THRESHOLD", "0.91")
	binDir := t.TempDir()
	bundleDir := t.TempDir()
	packDir := filepath.Join(bundleDir, packName)
	serverDir := binDir
	if packName == "local-ai" {
		serverDir = filepath.Join(packDir, "bin")
	}
	if err := os.MkdirAll(packDir, 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(serverDir, 0o700); err != nil {
		t.Fatal(err)
	}
	for _, role := range []string{"deepseekd", "deepseek-worker", "deepseek-gateway"} {
		writeLocalModelFixture(t, filepath.Join(binDir, platformBinaryCandidates(role)[0]), role)
	}
	serverDigest := writeLocalModelFixture(t,
		filepath.Join(serverDir, platformBinaryCandidates("llama-server")[0]), "llama-server")
	profile := localInferenceProfile{
		SchemaVersion: 1,
		ServerSHA256:  serverDigest,
		Chat: &localModel{
			File: "chat.gguf", Alias: "llama/local",
			SHA256: writeLocalModelFixture(t, filepath.Join(packDir, "chat.gguf"), "chat-model-fixture"),
		},
		Embeddings: &localModel{
			File: "embedding.gguf", Alias: "llama/embed", Dimensions: 1024,
			SHA256: writeLocalModelFixture(t, filepath.Join(packDir, "embedding.gguf"), "embedding-fixture"),
		},
		Reranker: &localModel{
			File: "reranker.gguf", Alias: "llama/rerank",
			SHA256: writeLocalModelFixture(t, filepath.Join(packDir, "reranker.gguf"), "reranking-fixture"),
		},
	}
	manifest, err := json.Marshal(profile)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(packDir, "local-inference.json"), manifest, 0o600); err != nil {
		t.Fatal(err)
	}
	layout := Layout{BinDir: binDir, DataRoot: t.TempDir(), StaticDir: t.TempDir(), BundleRoot: bundleDir}
	plan, err := ProductionPlanForLayout(layout, "127.0.0.1:8000")
	if err != nil {
		t.Fatal(err)
	}
	var roles []string
	byRole := map[string]Process{}
	for _, process := range plan.Processes {
		roles = append(roles, process.Name)
		byRole[process.Name] = process
	}
	want := []string{"deepseekd", "deepseek-worker", "deepseek-gateway", localChatProcess, localEmbeddingProcess, localRerankingProcess}
	if !reflect.DeepEqual(roles, want) {
		t.Fatalf("process order = %v", roles)
	}
	gateway := byRole["deepseek-gateway"].Env
	for key, want := range map[string]string{
		"EDGE_INFERENCE_PROVIDER":          "llama_server",
		"EDGE_LLAMA_BASE_URL":              "http://127.0.0.1:8081",
		"EDGE_MODEL_SHA256":                profile.Chat.SHA256,
		"EDGE_CONTEXT_TOKENS":              "4096",
		"LOCAL_RAG_EMBEDDING_MODEL_SHA256": profile.Embeddings.SHA256,
		"LOCAL_RAG_EMBEDDING_DIMENSIONS":   "1024",
		"LOCAL_RAG_RERANKER_BASE_URL":      "http://127.0.0.1:8083",
		"OPENAI_API_KEY":                   "provider-fixture",
		"DEEPSEEK_PROVIDER_MODELS":         "openai/fixture",
		"SEMANTIC_CACHE_THRESHOLD":         "0.91",
	} {
		if launchEnvironmentValue(gateway, key) != want {
			t.Errorf("gateway lost %s", key)
		}
	}
	tokenKeys := map[string]string{
		localChatProcess:      "EDGE_LLAMA_TOKEN",
		localEmbeddingProcess: "LOCAL_RAG_LLAMA_TOKEN",
		localRerankingProcess: "LOCAL_RAG_RERANKER_TOKEN",
	}
	tokens := map[string]bool{}
	for role, key := range tokenKeys {
		modelEnv := byRole[role].Env
		token := launchEnvironmentValue(gateway, key)
		if len(token) != 64 || token != launchEnvironmentValue(modelEnv, "LLAMA_API_KEY") || tokens[token] {
			t.Errorf("unexpected authentication binding for %s", role)
		}
		tokens[token] = true
		if launchEnvironmentValue(modelEnv, "LLAMA_ARG_HOST") != "127.0.0.1" ||
			launchEnvironmentValue(modelEnv, "OPENAI_API_KEY") != "" {
			t.Errorf("unexpected child environment for %s", role)
		}
		for _, core := range []string{"deepseekd", "deepseek-worker"} {
			if launchEnvironmentValue(byRole[core].Env, key) != "" {
				t.Errorf("%s received %s", core, key)
			}
		}
	}
	updated := withProductionEnvironment(plan, []string{"DEEPSEEKD_INTERNAL_BEARER=control-fixture"})
	for index, process := range updated.Processes {
		if isLocalModelProcess(process.Name) && !reflect.DeepEqual(process.Env, plan.Processes[index].Env) {
			t.Errorf("backend overrides changed the model environment for %s", process.Name)
		}
	}
	if rejected, err := ProductionPlanForLayout(layout, "127.0.0.1:8081"); err == nil || len(rejected.Processes) != 0 {
		t.Fatalf("plan accepted a model port collision: %v", err)
	}
	writeLocalModelFixture(t, filepath.Join(packDir, "embedding.gguf"), "changed-embedding-fixture")
	if rejected, err := ProductionPlanForLayout(layout, "127.0.0.1:8000"); err == nil ||
		!strings.Contains(err.Error(), "SHA-256 digest mismatch") || len(rejected.Processes) != 0 {
		t.Fatalf("plan accepted a changed model file: %v", err)
	}
}

func TestLocalModelManifestRejectsInvalidOrAmbiguousInput(t *testing.T) {
	for _, test := range []struct {
		name string
		data string
		want string
	}{
		{"oversized", strings.Repeat(" ", 64*1024+1), "exceeds 64 KiB"},
		{"unknown property", `{"schemaVersion":1,"chat":{},"unspecified":true}`, "unknown field"},
		{"extra document", `{"schemaVersion":1,"chat":{}} {}`, "extra JSON"},
		{"wrong schema", `{"schemaVersion":2,"chat":{}}`, "requires schema version 1"},
		{"no roles", `{"schemaVersion":1}`, "at least one model"},
	} {
		t.Run(test.name, func(t *testing.T) {
			path := filepath.Join(t.TempDir(), "local-inference.json")
			if err := os.WriteFile(path, []byte(test.data), 0o600); err != nil {
				t.Fatal(err)
			}
			_, err := readLocalInferenceProfile(path)
			if err == nil || !strings.Contains(err.Error(), test.want) {
				t.Fatalf("manifest error = %v, want %q", err, test.want)
			}
		})
	}
}

func TestLocalModelPlanRejectsUnverifiedAssetsAndInvalidRoles(t *testing.T) {
	for _, test := range []struct {
		name string
		edit func(*localInferenceProfile, *Layout)
		want string
	}{
		{"missing server", func(_ *localInferenceProfile, layout *Layout) {
			layout.BinDir = filepath.Join(layout.BinDir, "missing")
		}, "native binary missing"},
		{"wrong server digest", func(profile *localInferenceProfile, _ *Layout) {
			profile.ServerSHA256 = strings.Repeat("0", 64)
		}, "local inference server: SHA-256 digest mismatch"},
		{"reserved control RPC port", func(profile *localInferenceProfile, _ *Layout) {
			profile.Embeddings.Port = 8091
		}, "reserved or invalid port"},
		{"bad context", func(profile *localInferenceProfile, _ *Layout) {
			profile.Embeddings.ContextTokens = 512_000
		}, "invalid context window"},
		{"missing namespace", func(profile *localInferenceProfile, _ *Layout) {
			profile.Embeddings.Alias = "embed"
		}, "valid llama/ model alias"},
		{"invalid alias characters", func(profile *localInferenceProfile, _ *Layout) {
			profile.Embeddings.Alias = "llama/embed model"
		}, "valid llama/ model alias"},
		{"invalid dimensions", func(profile *localInferenceProfile, _ *Layout) {
			profile.Embeddings.Dimensions = 8
		}, "requires a supported dimension"},
		{"model outside pack", func(profile *localInferenceProfile, _ *Layout) {
			profile.Embeddings.File = "../outside.gguf"
		}, "GGUF path inside the model pack"},
		{"missing model", func(profile *localInferenceProfile, _ *Layout) {
			profile.Embeddings.File = "missing.gguf"
		}, "missing.gguf"},
		{"malformed digest", func(profile *localInferenceProfile, _ *Layout) {
			profile.Embeddings.SHA256 = "bad"
		}, "expected a SHA-256 digest"},
		{"invalid gpu layers", func(profile *localInferenceProfile, _ *Layout) {
			profile.Embeddings.GPULayers = -1
		}, "invalid GPU layer or idle sleep"},
		{"invalid idle sleep", func(profile *localInferenceProfile, _ *Layout) {
			profile.Embeddings.SleepIdleSeconds = 100_000
		}, "invalid GPU layer or idle sleep"},
		{"duplicate alias", func(profile *localInferenceProfile, _ *Layout) {
			profile.AdditionalChat = []localModel{*profile.Embeddings}
		}, "duplicates model alias"},
	} {
		t.Run(test.name, func(t *testing.T) {
			root := t.TempDir()
			layout := Layout{BinDir: root}
			profile := localInferenceProfile{
				SchemaVersion: 1,
				ServerSHA256: writeLocalModelFixture(t,
					filepath.Join(root, platformBinaryCandidates("llama-server")[0]), "server fixture"),
				Embeddings: &localModel{
					File: "embeddings.gguf", Alias: "llama/embed", Dimensions: 1024,
					SHA256: writeLocalModelFixture(t, filepath.Join(root, "embeddings.gguf"), "model fixture"),
				},
			}
			test.edit(&profile, &layout)
			manifest, err := json.Marshal(profile)
			if err != nil {
				t.Fatal(err)
			}
			path := filepath.Join(root, "local-inference.json")
			if err := os.WriteFile(path, manifest, 0o600); err != nil {
				t.Fatal(err)
			}
			processes, gatewayEnv, err := localInferenceProcesses(layout, "127.0.0.1:8000", []string{localInferenceProfileKey + "=" + path})
			if err == nil || !strings.Contains(err.Error(), test.want) || len(processes) != 0 || len(gatewayEnv) != 0 {
				t.Fatalf("plan should reject %q before exposing any model process: %v", test.want, err)
			}
		})
	}
}

func TestModelFileMustStayInsideThePack(t *testing.T) {
	pack := t.TempDir()
	_, _, err := localInferenceProcesses(Layout{}, "127.0.0.1:8000", []string{localInferenceProfileKey + "=" + pack})
	if err == nil || !strings.Contains(err.Error(), "expected a regular file") {
		t.Fatalf("expected a manifest file error, got %v", err)
	}
	external := filepath.Join(t.TempDir(), "external.gguf")
	digest := writeLocalModelFixture(t, external, "external fixture")
	if err := verifyLocalModelFile(pack, digest); err == nil {
		t.Fatal("accepted a directory as model data")
	}
	if err := verifyLocalModelFile(filepath.Join(pack, "missing.gguf"), digest); !os.IsNotExist(err) {
		t.Fatalf("expected a missing file error, got %v", err)
	}
	if err := os.Symlink(external, filepath.Join(pack, "redirected.gguf")); err != nil {
		t.Skipf("symbolic links are unavailable: %v", err)
	}
	if _, err := localPackModelPath(pack, "redirected.gguf"); err == nil || !strings.Contains(err.Error(), "leaves the model pack") {
		t.Fatalf("symlink outside the pack should be refused: %v", err)
	}
}

func writeLocalModelFixture(t *testing.T, path, content string) string {
	t.Helper()
	if err := os.WriteFile(path, []byte(content), 0o755); err != nil {
		t.Fatal(err)
	}
	digest := sha256.Sum256([]byte(content))
	return hex.EncodeToString(digest[:])
}

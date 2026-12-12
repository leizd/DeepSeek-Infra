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
	want := []string{"deepseekd", "deepseek-worker", localChatProcess, localEmbeddingProcess, localRerankingProcess, "deepseek-gateway"}
	if !reflect.DeepEqual(roles, want) {
		t.Fatalf("process order = %v", roles)
	}
	gateway := byRole["deepseek-gateway"].Env
	for key, want := range map[string]string{
		"EDGE_INFERENCE_PROVIDER":          "llama_server",
		"EDGE_LLAMA_BASE_URL":              "http://127.0.0.1:8081",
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

func writeLocalModelFixture(t *testing.T, path, content string) string {
	t.Helper()
	if err := os.WriteFile(path, []byte(content), 0o755); err != nil {
		t.Fatal(err)
	}
	digest := sha256.Sum256([]byte(content))
	return hex.EncodeToString(digest[:])
}

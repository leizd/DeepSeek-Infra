package launch

import (
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"path/filepath"
	"runtime"
	"slices"
	"strconv"
	"strings"
)

const (
	localInferenceProfileKey = "DEEPSEEK_LOCAL_AI_PROFILE"
	localChatProcess         = "deepseek-local-chat"
	localEmbeddingProcess    = "deepseek-local-embedding"
	localRerankingProcess    = "deepseek-local-reranking"
)

type localInferenceProfile struct {
	SchemaVersion  int          `json:"schemaVersion"`
	ServerSHA256   string       `json:"serverSha256"`
	Chat           *localModel  `json:"chat"`
	AdditionalChat []localModel `json:"additionalChat,omitempty"`
	Embeddings     *localModel  `json:"embeddings"`
	Reranker       *localModel  `json:"reranker"`
}

type localModel struct {
	File             string `json:"file"`
	SHA256           string `json:"sha256"`
	Alias            string `json:"alias"`
	Port             int    `json:"port"`
	ContextTokens    int    `json:"contextTokens"`
	Threads          int    `json:"threads"`
	Dimensions       int    `json:"dimensions"`
	GPULayers        int    `json:"gpuLayers,omitempty"`
	SleepIdleSeconds int    `json:"sleepIdleSeconds,omitempty"`
}

type gatewayLocalModelEntry struct {
	Alias         string `json:"alias"`
	BaseURL       string `json:"baseUrl"`
	Token         string `json:"token"`
	SHA256        string `json:"sha256"`
	ContextTokens int    `json:"contextTokens"`
}

func isLocalModelProcess(name string) bool {
	if strings.HasPrefix(name, localChatProcess+"-") {
		return true
	}
	switch name {
	case localChatProcess, localEmbeddingProcess, localRerankingProcess:
		return true
	default:
		return false
	}
}

// HasLocalModelPack reports whether the launch plan includes managed inference.
func (plan Plan) HasLocalModelPack() bool {
	return slices.ContainsFunc(plan.Processes, func(process Process) bool { return isLocalModelProcess(process.Name) })
}

func localInferenceProcesses(layout Layout, gatewayBind string, env []string) ([]Process, []string, error) {
	profilePath := launchEnvironmentValue(env, localInferenceProfileKey)
	bundled := profilePath == ""
	binDir := layout.BinDir
	if bundled {
		if layout.BundleRoot == "" {
			return nil, nil, nil
		}
		profilePath = filepath.Join(layout.BundleRoot, "models", "local-inference.json")
	}
	profile, err := readLocalInferenceProfile(profilePath)
	if bundled && errors.Is(err, os.ErrNotExist) {
		pack := filepath.Join(layout.BundleRoot, "local-ai")
		profilePath = filepath.Join(pack, "local-inference.json")
		binDir = filepath.Join(pack, "bin")
		profile, err = readLocalInferenceProfile(profilePath)
	}
	if err != nil {
		if bundled && errors.Is(err, os.ErrNotExist) {
			return nil, nil, nil
		}
		return nil, nil, fmt.Errorf("local inference profile: %w", err)
	}
	server, err := resolveBinary(binDir, "llama-server")
	if err != nil {
		return nil, nil, err
	}
	if err = verifyLocalModelFile(server, profile.ServerSHA256); err != nil {
		return nil, nil, fmt.Errorf("local inference server: %w", err)
	}
	packRoot, err := filepath.EvalSymlinks(filepath.Dir(profilePath))
	if err != nil {
		return nil, nil, fmt.Errorf("local inference pack: %w", err)
	}
	packRoot, err = filepath.Abs(packRoot)
	if err != nil {
		return nil, nil, err
	}
	usedPorts := map[int]bool{8090: true, 8091: true, 8092: true, 50052: true}
	if _, port, err := net.SplitHostPort(gatewayBind); err == nil {
		if value, err := strconv.Atoi(port); err == nil {
			usedPorts[value] = true
		}
	}
	var processes []Process
	var gatewayEnv []string
	var extraChatEntries []gatewayLocalModelEntry
	usedAliases := map[string]bool{}
	type roleEntry struct {
		name       string
		port       int
		model      *localModel
		additional bool
	}
	roles := []roleEntry{
		{localChatProcess, 8081, profile.Chat, false},
		{localEmbeddingProcess, 8082, profile.Embeddings, false},
		{localRerankingProcess, 8083, profile.Reranker, false},
	}
	for index := range profile.AdditionalChat {
		extra := profile.AdditionalChat[index]
		roles = append(roles, roleEntry{
			name:       localChatProcess + "-" + strconv.Itoa(index+2),
			port:       8084 + index,
			model:      &extra,
			additional: true,
		})
	}
	for _, role := range roles {
		if role.model == nil {
			continue
		}
		model := *role.model
		if model.Port == 0 {
			model.Port = role.port
		}
		if model.Port < 1 || model.Port > 65535 || usedPorts[model.Port] {
			return nil, nil, fmt.Errorf("%s uses a reserved or invalid port", role.name)
		}
		usedPorts[model.Port] = true
		if model.ContextTokens == 0 {
			model.ContextTokens = 4096
		}
		if model.Threads == 0 {
			model.Threads = min(runtime.NumCPU(), 4)
		}
		if model.ContextTokens < 512 || model.ContextTokens > 65536 || model.Threads < 1 || model.Threads > 128 {
			return nil, nil, fmt.Errorf("%s has an invalid context window or thread count", role.name)
		}
		if model.GPULayers < 0 || model.GPULayers > 512 || model.SleepIdleSeconds < 0 || model.SleepIdleSeconds > 86400 {
			return nil, nil, fmt.Errorf("%s has an invalid GPU layer or idle sleep setting", role.name)
		}
		if !validLocalModelAlias(model.Alias) {
			return nil, nil, fmt.Errorf("%s requires a valid llama/ model alias", role.name)
		}
		if usedAliases[model.Alias] {
			return nil, nil, fmt.Errorf("%s duplicates model alias %s", role.name, model.Alias)
		}
		usedAliases[model.Alias] = true
		if role.name == localEmbeddingProcess && (model.Dimensions < 16 || model.Dimensions > 4096) {
			return nil, nil, errors.New("the local embedding model requires a supported dimension")
		}
		modelPath, err := localPackModelPath(packRoot, model.File)
		if err != nil {
			return nil, nil, fmt.Errorf("%s: %w", role.name, err)
		}
		if err = verifyLocalModelFile(modelPath, model.SHA256); err != nil {
			return nil, nil, fmt.Errorf("%s: %w", role.name, err)
		}
		token, err := randomManagedHex(32)
		if err != nil {
			return nil, nil, fmt.Errorf("%s authentication: %w", role.name, err)
		}
		origin := "http://127.0.0.1:" + strconv.Itoa(model.Port)
		modelEnv := localModelEnvironment(env, model, modelPath, token)
		switch {
		case role.additional:
			extraChatEntries = append(extraChatEntries, gatewayLocalModelEntry{
				Alias:         model.Alias,
				BaseURL:       origin,
				Token:         token,
				SHA256:        strings.ToLower(model.SHA256),
				ContextTokens: model.ContextTokens,
			})
		case role.name == localChatProcess:
			gatewayEnv = append(gatewayEnv, "EDGE_INFERENCE_ENABLED=1", "EDGE_INFERENCE_PROVIDER=llama_server",
				"EDGE_LLAMA_BASE_URL="+origin, "EDGE_MODEL_NAME="+model.Alias, "EDGE_LLAMA_TOKEN="+token,
				"EDGE_MODEL_SHA256="+strings.ToLower(model.SHA256), "EDGE_CONTEXT_TOKENS="+strconv.Itoa(model.ContextTokens))
		case role.name == localEmbeddingProcess:
			modelEnv = append(modelEnv, "LLAMA_ARG_EMBEDDINGS=1")
			gatewayEnv = append(gatewayEnv, "LOCAL_RAG_EMBEDDING_PROVIDER=llama_server",
				"LOCAL_RAG_LLAMA_BASE_URL="+origin, "LOCAL_RAG_EMBEDDING_MODEL="+model.Alias,
				"LOCAL_RAG_EMBEDDING_DIMENSIONS="+strconv.Itoa(model.Dimensions),
				"LOCAL_RAG_EMBEDDING_MODEL_SHA256="+strings.ToLower(model.SHA256), "LOCAL_RAG_LLAMA_TOKEN="+token)
		case role.name == localRerankingProcess:
			modelEnv = append(modelEnv, "LLAMA_ARG_RERANKING=1")
			gatewayEnv = append(gatewayEnv, "LOCAL_RAG_RERANKER_BASE_URL="+origin,
				"LOCAL_RAG_RERANKER_MODEL="+model.Alias, "LOCAL_RAG_RERANKER_TOKEN="+token)
		}
		processes = append(processes, Process{Name: role.name, Path: server, Env: modelEnv})
	}
	if len(extraChatEntries) > 0 {
		encoded, err := json.Marshal(extraChatEntries)
		if err != nil {
			return nil, nil, fmt.Errorf("encode additional local chat models: %w", err)
		}
		if profile.Chat == nil {
			gatewayEnv = append(gatewayEnv, "EDGE_INFERENCE_ENABLED=1", "EDGE_INFERENCE_PROVIDER=llama_server")
		}
		gatewayEnv = append(gatewayEnv, "EDGE_LOCAL_MODELS="+string(encoded))
	}
	return processes, gatewayEnv, nil
}

func readLocalInferenceProfile(path string) (localInferenceProfile, error) {
	var profile localInferenceProfile
	if err := requireRegularLocalFile(path); err != nil {
		return profile, err
	}
	file, err := os.Open(path)
	if err != nil {
		return profile, err
	}
	defer file.Close()
	const maxProfileBytes = 64 * 1024
	data, err := io.ReadAll(io.LimitReader(file, maxProfileBytes+1))
	if err != nil {
		return profile, err
	}
	if len(data) > maxProfileBytes {
		return profile, errors.New("manifest exceeds 64 KiB")
	}
	decoder := json.NewDecoder(bytes.NewReader(data))
	decoder.DisallowUnknownFields()
	if err = decoder.Decode(&profile); err != nil {
		return profile, err
	}
	if decoder.Decode(new(any)) != io.EOF {
		return profile, errors.New("manifest contains extra JSON")
	}
	if profile.SchemaVersion != 1 || (profile.Chat == nil && len(profile.AdditionalChat) == 0 && profile.Embeddings == nil && profile.Reranker == nil) {
		return profile, errors.New("manifest requires schema version 1 and at least one model")
	}
	return profile, nil
}

func localPackModelPath(root, file string) (string, error) {
	if !filepath.IsLocal(file) || !strings.EqualFold(filepath.Ext(file), ".gguf") {
		return "", errors.New("model file must be a GGUF path inside the model pack")
	}
	resolved, err := filepath.EvalSymlinks(filepath.Join(root, file))
	if err != nil {
		return "", err
	}
	relative, err := filepath.Rel(root, resolved)
	if err != nil || !filepath.IsLocal(relative) {
		return "", errors.New("resolved model file leaves the model pack")
	}
	return resolved, nil
}

func verifyLocalModelFile(path, expected string) error {
	want, err := hex.DecodeString(expected)
	if err != nil || len(want) != sha256.Size {
		return errors.New("expected a SHA-256 digest")
	}
	if err := requireRegularLocalFile(path); err != nil {
		return err
	}
	file, err := os.Open(path)
	if err != nil {
		return err
	}
	defer file.Close()
	info, err := file.Stat()
	if err != nil || !info.Mode().IsRegular() {
		return errors.New("expected a regular file")
	}
	digest := sha256.New()
	if _, err := io.Copy(digest, file); err != nil {
		return err
	}
	if !bytes.Equal(digest.Sum(nil), want) {
		return errors.New("SHA-256 digest mismatch")
	}
	return nil
}

func requireRegularLocalFile(path string) error {
	info, err := os.Stat(path)
	if err != nil {
		return err
	}
	if !info.Mode().IsRegular() {
		return errors.New("expected a regular file")
	}
	return nil
}

func validLocalModelAlias(alias string) bool {
	name, found := strings.CutPrefix(alias, "llama/")
	if !found || len(name) == 0 || len(name) > 120 {
		return false
	}
	for _, char := range name {
		if !(char >= 'a' && char <= 'z' || char >= 'A' && char <= 'Z' ||
			char >= '0' && char <= '9' || strings.ContainsRune("._-", char)) {
			return false
		}
	}
	return true
}

func localModelEnvironment(env []string, model localModel, path, token string) []string {
	var isolated []string
	for _, key := range []string{"PATH", "SYSTEMROOT", "WINDIR", "TEMP", "TMP", "TMPDIR"} {
		if value := launchEnvironmentValue(env, key); value != "" {
			isolated = append(isolated, key+"="+value)
		}
	}
	isolated = append(isolated, "LLAMA_ARG_HOST=127.0.0.1", "LLAMA_ARG_PORT="+strconv.Itoa(model.Port),
		"LLAMA_ARG_MODEL="+path, "LLAMA_ARG_ALIAS="+model.Alias, "LLAMA_API_KEY="+token,
		"LLAMA_ARG_THREADS="+strconv.Itoa(model.Threads), "LLAMA_ARG_CTX_SIZE="+strconv.Itoa(model.ContextTokens),
		"LLAMA_ARG_N_PARALLEL=1")
	if model.GPULayers > 0 {
		isolated = append(isolated, "LLAMA_ARG_N_GPU_LAYERS="+strconv.Itoa(model.GPULayers))
	}
	if model.SleepIdleSeconds > 0 {
		isolated = append(isolated, "LLAMA_ARG_SLEEP_IDLE_SECONDS="+strconv.Itoa(model.SleepIdleSeconds))
	}
	return isolated
}

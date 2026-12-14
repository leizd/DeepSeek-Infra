// Package launch is the production supervisor for the Rust public listener,
// the Go control process, and the Rust worker. It never starts Python or Node.
package launch

import (
	"context"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"syscall"
	"time"
)

const (
	runtimeMode = "python_disabled"
	controlMode = "authoritative"
)

// Process is one production binary. Path is absolute.
type Process struct {
	Name string
	Path string
	// Env, when non-nil, isolates native child roles and platform UI glue.
	Env []string
}

// Plan is the process tree a production launch starts.
type Plan struct {
	Processes  []Process
	Env        []string
	GatewayURL string
}

// ProductionPlan resolves deepseekd, deepseek-worker, and deepseek-gateway
// under binDir (or PATH) and builds the authoritative environment. A missing
// binary is an error. There is no Python or Node fallback.
func ProductionPlan(binDir, dataRoot, staticDir string) (Plan, error) {
	return ProductionPlanWithAddress(binDir, dataRoot, staticDir, os.Getenv("GATEWAY_BIND_ADDR"))
}

// ProductionPlanWithAddress applies a parsed launch address without changing
// the parent process environment or another concurrent native plan.
func ProductionPlanWithAddress(binDir, dataRoot, staticDir, address string) (Plan, error) {
	return ProductionPlanForLayout(Layout{
		BinDir:     binDir,
		DataRoot:   dataRoot,
		StaticDir:  staticDir,
		BundleRoot: os.Getenv("DEEPSEEK_INFRA_BUNDLE_ROOT"),
	}, address)
}

// ProductionPlanForLayout builds an authoritative native plan for an explicit
// resolved directory layout without requiring callers to mutate process env.
func ProductionPlanForLayout(layout Layout, address string) (Plan, error) {
	if strings.TrimSpace(layout.DataRoot) == "" {
		return Plan{}, errors.New("data root is required")
	}
	if strings.TrimSpace(layout.StaticDir) == "" {
		return Plan{}, errors.New("static dir is required")
	}
	dataRoot, err := filepath.Abs(layout.DataRoot)
	if err != nil {
		return Plan{}, fmt.Errorf("resolve data root: %w", err)
	}
	staticDir, err := filepath.Abs(layout.StaticDir)
	if err != nil {
		return Plan{}, fmt.Errorf("resolve static dir: %w", err)
	}
	if err := validateBundledResourceRoot(layout.BundleRoot); err != nil {
		return Plan{}, err
	}
	names := []string{"deepseekd", "deepseek-worker", "deepseek-gateway"}
	processes := make([]Process, 0, len(names))
	for _, name := range names {
		path, err := resolveBinary(layout.BinDir, name)
		if err != nil {
			return Plan{}, err
		}
		processes = append(processes, Process{Name: name, Path: path})
	}
	controlListen := "127.0.0.1:8090"
	gatewayBind, gatewayURL, err := gatewayAddress(address)
	if err != nil {
		return Plan{}, err
	}
	resolved := Layout{
		BinDir:     layout.BinDir,
		DataRoot:   dataRoot,
		StaticDir:  staticDir,
		BundleRoot: layout.BundleRoot,
	}
	env := productionEnvForLayout(resolved, controlListen, gatewayBind)
	if !managedOperatorConfiguration(env) {
		env = append(env, managedRequired+"=1")
	}
	if err := validatePrivateControlDeployment(env); err != nil {
		return Plan{}, err
	}
	for index := range processes {
		processes[index].Env = productionChildEnvironment(processes[index].Name, env)
	}
	plan := Plan{
		Processes:  processes,
		Env:        env,
		GatewayURL: gatewayURL,
	}
	models, gatewayModelEnv, err := localInferenceProcesses(resolved, gatewayBind, env)
	if err != nil {
		return Plan{}, err
	}
	if len(models) > 0 {
		plan = withProductionEnvironment(plan, gatewayModelEnv)
		plan.Processes = append(plan.Processes, models...)
	}
	return plan, nil
}

func gatewayAddress(raw string) (string, string, error) {
	bind := strings.TrimSpace(raw)
	if bind == "" {
		bind = "127.0.0.1:8000"
	}
	host, port, err := net.SplitHostPort(bind)
	if err != nil {
		return "", "", errors.New("invalid native gateway listen address")
	}
	ip := net.ParseIP(host)
	number, err := strconv.Atoi(port)
	if ip == nil || err != nil || number < 1 || number > 65535 {
		return "", "", errors.New("invalid native gateway listen address")
	}
	if ip.IsUnspecified() {
		if ip.To4() != nil {
			host = "127.0.0.1"
		} else {
			host = "::1"
		}
	}
	return bind, "http://" + net.JoinHostPort(host, port) + "/", nil
}

func productionEnv(dataRoot, staticDir, controlListen, gatewayBind string) []string {
	return productionEnvForLayout(Layout{
		DataRoot:   dataRoot,
		StaticDir:  staticDir,
		BundleRoot: os.Getenv("DEEPSEEK_INFRA_BUNDLE_ROOT"),
	}, controlListen, gatewayBind)
}

func productionEnvForLayout(layout Layout, controlListen, gatewayBind string) []string {
	store := filepath.Join(layout.DataRoot, "go-control")
	values := map[string]string{
		"DEEPSEEK_INFRA_ROOT":        layout.DataRoot,
		"DEEPSEEK_INFRA_STATIC_DIR":  layout.StaticDir,
		"DEEPSEEK_INFRA_BUNDLE_ROOT": layout.BundleRoot,
		"DEEPSEEK_RUNTIME_MODE":      runtimeMode,
		"DEEPSEEKD_MODE":             controlMode,
		"DEEPSEEKD_LISTEN":           controlListen,
		"DEEPSEEKD_PRODUCTION_STORE": store,
		"DEEPSEEKD_SHADOW_STORE":     "",
		"DEEPSEEKD_OWNER":            "deepseekd",
		"GO_CONTROL_ADDR":            "http://" + controlListen,
		"DEEPSEEK_WORKER_LISTEN":     "127.0.0.1:50052",
		"GATEWAY_BIND_ADDR":          gatewayBind,
		"PATH":                       filteredPath(os.Getenv("PATH")),
		"SYSTEMROOT":                 os.Getenv("SYSTEMROOT"),
		"WINDIR":                     os.Getenv("WINDIR"),
		"PATHEXT":                    os.Getenv("PATHEXT"),
		"TEMP":                       os.Getenv("TEMP"),
		"TMP":                        os.Getenv("TMP"),
		"TMPDIR":                     os.Getenv("TMPDIR"),
	}
	order := []string{
		"DEEPSEEK_INFRA_ROOT",
		"DEEPSEEK_INFRA_STATIC_DIR",
		"DEEPSEEK_INFRA_BUNDLE_ROOT",
		"DEEPSEEK_RUNTIME_MODE",
		"DEEPSEEKD_MODE",
		"DEEPSEEKD_LISTEN",
		"DEEPSEEKD_PRODUCTION_STORE",
		"DEEPSEEKD_SHADOW_STORE",
		"DEEPSEEKD_OWNER",
		"GO_CONTROL_ADDR",
		"DEEPSEEK_WORKER_LISTEN",
		"GATEWAY_BIND_ADDR",
		"PATH",
		"SYSTEMROOT",
		"WINDIR",
		"PATHEXT",
		"TEMP",
		"TMP",
		"TMPDIR",
	}
	env := make([]string, 0, len(order)+len(operatorConfigKeys))
	for _, key := range order {
		env = append(env, key+"="+values[key])
	}
	// COM, WinRT and WebView2 expand these OS directories. Missing SystemDrive
	// makes system caches appear under a literal relative %SystemDrive% path.
	for _, key := range platformRootKeys {
		if value, exists := os.LookupEnv(key); exists {
			env = append(env, key+"="+value)
		}
	}
	// Operator configuration is not a runtime implementation. Forward it so the
	// public listener can authenticate and reach the model provider. Interpreter
	// paths stay out: PATH was already filtered above.
	for _, key := range operatorConfigKeys {
		if strings.HasPrefix(key, "DEEPSEEK_WORKER_S3_") || strings.HasPrefix(key, "DEEPSEEK_WORKER_CONTROL_SIGNER_") ||
			strings.HasPrefix(key, "DEEPSEEKD_INTERNAL_RPC_") || strings.HasPrefix(key, "DEEPSEEK_GO_CONTROL_RPC_") {
			// Preserve even blank or whitespace-containing values: the worker
			// validates the complete configuration, and credentials are exact.
			if value, exists := os.LookupEnv(key); exists {
				env = append(env, key+"="+value)
			}
			continue
		}
		value := strings.TrimSpace(os.Getenv(key))
		if value == "" {
			continue
		}
		env = append(env, key+"="+value)
	}
	return env
}

var operatorConfigKeys = []string{
	"DEEPSEEK_MEDIA_PHASE_TIMING",
	"AUTH_TOKEN",
	"AUTH_DISABLED",
	"DEEPSEEK_API_KEY",
	"DEEPSEEK_DEFAULT_MODEL",
	"TAVILY_API_KEY",
	"OCR_MODE",
	"DEEPSEEK_ANDROID_PLATFORM_OCR_ADDR",
	"DEEPSEEK_ANDROID_PLATFORM_OCR_TOKEN",
	"DEEPSEEK_APP_VERSION",
	"AUTH_ALLOWED_HOSTS",
	"DEEPSEEK_API_URL",
	"DEEPSEEK_TIMEOUT_SECONDS",
	"TAVILY_API_URL",
	"TAVILY_TIMEOUT_SECONDS",
	localInferenceProfileKey,
	"EDGE_INFERENCE_ENABLED",
	"EDGE_INFERENCE_PROVIDER",
	"EDGE_MODE",
	"EDGE_MODEL_NAME",
	"EDGE_MODEL_SHA256",
	"EDGE_CONTEXT_TOKENS",
	"EDGE_MAX_TOKENS",
	"EDGE_SIMPLE_MAX_CHARS",
	"EDGE_LLAMA_BASE_URL",
	"EDGE_LLAMA_TOKEN",
	"EDGE_LLAMA_TIMEOUT_SECONDS",
	"EDGE_LOCAL_MODELS",
	"LOCAL_RAG_ENABLED",
	"LOCAL_RAG_EMBEDDING_PROVIDER",
	"LOCAL_RAG_EMBEDDING_DIMENSIONS",
	"LOCAL_RAG_EMBEDDING_MODEL",
	"LOCAL_RAG_EMBEDDING_MODEL_SHA256",
	"LOCAL_RAG_LLAMA_BASE_URL",
	"LOCAL_RAG_LLAMA_TOKEN",
	"LOCAL_RAG_LLAMA_TIMEOUT_SECONDS",
	"LOCAL_RAG_RERANKER_BASE_URL",
	"LOCAL_RAG_RERANKER_MODEL",
	"LOCAL_RAG_RERANKER_TOKEN",
	"LOCAL_RAG_RERANKER_TIMEOUT_SECONDS",
	"SEMANTIC_CACHE_ENABLED",
	"SEMANTIC_CACHE_THRESHOLD",
	"SEMANTIC_CACHE_TTL_SECONDS",
	"SEMANTIC_CACHE_VERSION",
	"TRACE_ENABLED",
	"GATEWAY_CONTEXT_MANAGER_ENABLED",
	"GATEWAY_CONTEXT_WINDOW_MESSAGES",
	"CONTEXT_ENGINE_ENABLED",
	"CONTEXT_ENGINE_TOKEN_AWARE_TRIM",
	"DEEPSEEK_PROVIDER_MODELS",
	"DEEPSEEK_PROVIDER_PRICES",
	"DEEPSEEK_PROVIDER_AUTO_ENABLED",
	"DEEPSEEK_PROVIDER_FALLBACK_MODELS",
	"DEEPSEEK_PROVIDER_ALLOW_CUSTOM_ORIGINS",
	"DEEPSEEK_PROVIDER_ALLOWED_HOSTS",
	"DEEPSEEK_PROVIDER_CIRCUIT_FAILURES",
	"DEEPSEEK_PROVIDER_CIRCUIT_RESET_SECONDS",
	"DEEPSEEK_PROVIDER_MAX_TOKENS",
	"DEEPSEEK_PROVIDER_TIMEOUT_SECONDS",
	"DEEPSEEK_OPENAI_ORIGIN",
	"DEEPSEEK_ANTHROPIC_ORIGIN",
	"DEEPSEEK_GEMINI_ORIGIN",
	"DEEPSEEK_VLLM_ORIGIN",
	"DEEPSEEK_OLLAMA_ORIGIN",
	"OPENAI_API_KEY",
	"ANTHROPIC_API_KEY",
	"GEMINI_API_KEY",
	"VLLM_API_KEY",
	"OLLAMA_API_KEY",
	"MCP_OAUTH_RESOURCE",
	"MCP_OAUTH_ISSUER",
	"MCP_OAUTH_INTROSPECTION_URL",
	"MCP_OAUTH_CLIENT_ID",
	"MCP_OAUTH_CLIENT_SECRET",
	"MCP_OAUTH_SCOPE",
	"MCP_OAUTH_WRITE_SCOPE",
	"MCP_OAUTH_STATELESS_SCOPE",
	"MCP_OAUTH_CACHE_TTL_SECONDS",
	"MCP_OAUTH_CA_FILE",
	"MCP_STATELESS_SERVICE_URL",
	"MCP_STATELESS_SERVICE_TOKEN",
	"MCP_STATELESS_SUMMARY_KEY",
	"MCP_CONTINUATION_KEY",
	"WEB_SEARCH_TURN_LIMIT",
	"A2A_ENABLED",
	"A2A_CLIENT_ENABLED",
	"A2A_EXTERNAL_PEERS",
	"A2A_CLIENT_TIMEOUT_SECONDS",
	"A2A_CLIENT_CIRCUIT_BREAKER_FAILURES",
	"A2A_CLIENT_CIRCUIT_BREAKER_RESET_SECONDS",
	"A2A_CLIENT_ALLOW_PRIVATE_HTTP",
	"DEEPSEEKD_A2A_LISTEN",
	"DEEPSEEKD_A2A_STORE",
	"DEEPSEEKD_A2A_TLS_CA",
	"DEEPSEEKD_A2A_TLS_CERT",
	"DEEPSEEKD_A2A_TLS_KEY",
	"DEEPSEEK_A2A_CONTROL_URL",
	"DEEPSEEK_A2A_PUBLIC_ORIGIN",
	"DEEPSEEK_A2A_LOCAL_MODEL",
	"DEEPSEEK_A2A_LOCAL_MODEL_ALL",
	"DEEPSEEK_A2A_MODEL",
	"DEEPSEEK_A2A_MODEL_ORCHESTRATOR",
	"DEEPSEEK_A2A_MODEL_RESEARCHER",
	"DEEPSEEK_A2A_MODEL_CODER",
	"DEEPSEEK_A2A_MODEL_REASONER",
	"DEEPSEEK_A2A_MODEL_CRITIC",
	"DEEPSEEK_A2A_TLS_CA",
	"DEEPSEEK_A2A_TLS_SERVER_NAME",
	"DEEPSEEK_A2A_TLS_CERT",
	"DEEPSEEK_A2A_TLS_KEY",
	"DEEPSEEK_WORKER_S3_ENDPOINT",
	"DEEPSEEK_WORKER_S3_BUCKET",
	"DEEPSEEK_WORKER_S3_PREFIX",
	"DEEPSEEK_WORKER_S3_REGION",
	"DEEPSEEK_WORKER_S3_ACCESS_KEY",
	"DEEPSEEK_WORKER_S3_SECRET_KEY",
	"DEEPSEEK_WORKER_S3_SESSION_TOKEN",
	"DEEPSEEK_WORKER_S3_ALLOW_HTTP_LOOPBACK",
	"RUST_LOG",
	"DEEPSEEKD_INTERNAL_BEARER",
	"DEEPSEEK_INTERNAL_BEARER",
	"DEEPSEEKD_INTERNAL_RPC_LISTEN",
	"DEEPSEEKD_INTERNAL_RPC_TLS_CA_FILE",
	"DEEPSEEKD_INTERNAL_RPC_TLS_CERT_FILE",
	"DEEPSEEKD_INTERNAL_RPC_TLS_KEY_FILE",
	"DEEPSEEK_GO_CONTROL_RPC_URL",
	"DEEPSEEK_GO_CONTROL_RPC_TLS_CA_FILE",
	"DEEPSEEK_GO_CONTROL_RPC_TLS_CERT_FILE",
	"DEEPSEEK_GO_CONTROL_RPC_TLS_KEY_FILE",
	"DEEPSEEK_GO_CONTROL_RPC_TLS_SERVER_NAME",
	"DEEPSEEKD_CONTROL_AUTHORITY",
	"DEEPSEEKD_MUTATION_SIGNER_KEY",
	"DEEPSEEKD_PROMOTION_SIGNER_KEY",
	"DEEPSEEKD_FLEET_ID",
	"DEEPSEEKD_ENVIRONMENT",
	"DEEPSEEK_WORKER_STATE_ROOT",
	"DEEPSEEK_WORKER_AUTHORITY_SIGNER_PUBLIC_KEY",
	"DEEPSEEK_WORKER_AUTHORITY_FLEET_ID",
	"DEEPSEEK_WORKER_AUTHORITY_ENVIRONMENT",
	"DEEPSEEK_WORKER_AUTHORITY_FENCING_TOKEN",
	"DEEPSEEK_WORKER_CONTROL_SIGNER_BUNDLE_FILE",
	"DEEPSEEK_WORKER_CONTROL_SIGNER_PASSPHRASE_FILE",
	"DEEPSEEK_WORKER_TLS_CERT_FILE",
	"DEEPSEEK_WORKER_TLS_KEY_FILE",
	"DEEPSEEK_WORKER_SERVICE_BEARER",
	"DEEPSEEK_WORKER_SERVICE_BEARER_EXPIRES_AT",
	"DEEPSEEK_WORKER_SERVICE_NAME",
	"DEEPSEEK_WORKER_SERVICE_ROLE",
}

var platformRootKeys = []string{
	"APPDATA", "LOCALAPPDATA", "USERPROFILE", "SYSTEMDRIVE", "PROGRAMDATA",
	"ALLUSERSPROFILE", "PROGRAMFILES", "PROGRAMFILES(X86)", "PROGRAMW6432",
	"COMMONPROGRAMFILES", "COMMONPROGRAMFILES(X86)", "COMMONPROGRAMW6432",
}

func filteredPath(raw string) string {
	parts := filepath.SplitList(raw)
	kept := make([]string, 0, len(parts))
	for _, part := range parts {
		lower := strings.ToLower(part)
		if strings.Contains(lower, "python") || strings.Contains(lower, "nodejs") || strings.Contains(lower, "stateless-mcp") {
			continue
		}
		kept = append(kept, part)
	}
	return strings.Join(kept, string(os.PathListSeparator))
}

func resolveBinary(binDir, name string) (string, error) {
	candidates := platformBinaryCandidates(name)
	if strings.TrimSpace(binDir) != "" {
		for _, candidate := range candidates {
			path := filepath.Join(binDir, candidate)
			info, err := os.Stat(path)
			if err == nil && !info.IsDir() {
				return filepath.Abs(path)
			}
		}
		return "", fmt.Errorf("native binary missing: %s", name)
	}
	for _, candidate := range candidates {
		path, err := exec.LookPath(candidate)
		if err == nil {
			return path, nil
		}
	}
	return "", fmt.Errorf("native binary missing: %s", name)
}

// Run starts every process and stops the whole tree when ctx is cancelled or
// any child exits. Children are not restarted: a lost child is not treated as
// an unapplied effect that should be launched again.
type supervisorFence interface {
	attributes() *syscall.SysProcAttr
	prepare(Process, []string) (fencedProcess, error)
	admit(int) error
	close()
}

func Run(ctx context.Context, processes []Process, env []string, output io.Writer) error {
	if launchEnvironmentValue(env, managedRequired) == "1" {
		return runManagedRuntime(ctx, processes, env, output)
	}
	return runWithFence(ctx, processes, env, output, func() (supervisorFence, error) { return newProcessFence() })
}

func runWithFence(ctx context.Context, processes []Process, env []string, output io.Writer, createFence func() (supervisorFence, error)) error {
	return runWithFenceAfterStart(ctx, processes, env, output, createFence, nil)
}

func runWithFenceAfterStart(ctx context.Context, processes []Process, env []string, output io.Writer, createFence func() (supervisorFence, error), afterStart func(int) error) error {
	if len(processes) == 0 {
		return errors.New("no production processes")
	}
	if output == nil {
		output = os.Stdout
	}
	ctx, cancel := context.WithCancel(ctx)
	defer cancel()
	fence, err := createFence()
	if err != nil {
		return fmt.Errorf("create native process fence: %w", err)
	}
	defer fence.close()
	commands := make([]*exec.Cmd, 0, len(processes))
	for _, process := range processes {
		if legacyCommand(process.Path) {
			cancel()
			waitAll(commands)
			return fmt.Errorf("refusing legacy runtime: %s", process.Path)
		}
		cmd := exec.CommandContext(ctx, process.Path)
		cmd.SysProcAttr = fence.attributes()
		cmd.Env = env
		if process.Env != nil {
			cmd.Env = process.Env
		}
		cmd.Stdout = output
		cmd.Stderr = output
		prepared, err := fence.prepare(process, cmd.Env)
		if err != nil {
			cancel()
			waitAll(commands)
			return fmt.Errorf("start %s: %w", process.Name, err)
		}
		cmd.Path, cmd.Args, cmd.Env, cmd.ExtraFiles = prepared.path, prepared.args, prepared.env, prepared.files
		if prepared.cancel != nil {
			cmd.Cancel = prepared.cancel
		}
		if err := cmd.Start(); err != nil {
			cancel()
			waitAll(commands)
			return fmt.Errorf("start %s: %w", process.Name, err)
		}
		commands = append(commands, cmd)
		if err := fence.admit(cmd.Process.Pid); err != nil {
			cancel()
			waitAll(commands)
			return fmt.Errorf("fence %s: %w", process.Name, err)
		}
		if afterStart != nil {
			if err := afterStart(len(commands) - 1); err != nil {
				cancel()
				waitAll(commands)
				return err
			}
		}

	}
	errorsCh := make(chan processExit, len(commands))
	for index, cmd := range commands {
		go func(index int, cmd *exec.Cmd) {
			errorsCh <- processExit{name: processes[index].Name, err: cmd.Wait()}
		}(index, cmd)
	}
	for remaining := len(commands); remaining > 0; {
		select {
		case <-ctx.Done():
			cancel()
			waitCount(errorsCh, remaining)
			return nil
		case result := <-errorsCh:
			remaining--
			if isLocalModelProcess(result.name) {
				if ctx.Err() == nil {
					fmt.Fprintf(output, "Local model process %s exited (%v)\n", result.name, result.err)
				}
				continue
			}
			parentDone := ctx.Err() != nil
			cancel()
			waitCount(errorsCh, remaining)
			if parentDone {
				return nil
			}
			if result.err == nil && result.name == "deepseek-desktop" {
				return nil
			}
			if result.err == nil {
				return errors.New("production process exited")
			}
			return result.err
		}
	}
	return nil
}

// fencedProcess contains only OS launch parameters, never control messages or
// business state. On Linux its anonymous pipe is retained only by this root.
type fencedProcess struct {
	path   string
	args   []string
	env    []string
	files  []*os.File
	cancel func() error
}

func legacyCommand(path string) bool {
	base := strings.ToLower(filepath.Base(path))
	switch base {
	case "python", "python.exe", "python3", "python3.exe", "node", "node.exe", "py", "py.exe":
		return true
	default:
		return false
	}
}

func waitAll(commands []*exec.Cmd) {
	for _, cmd := range commands {
		if cmd.Process != nil {
			_ = cmd.Wait()
		}
	}
}

type processExit struct {
	name string
	err  error
}

func waitCount(errorsCh <-chan processExit, count int) {
	timeout := time.After(5 * time.Second)
	for count > 0 {
		select {
		case <-errorsCh:
			count--
		case <-timeout:
			return
		}
	}
}

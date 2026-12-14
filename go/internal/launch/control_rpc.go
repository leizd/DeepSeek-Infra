package launch

import (
	"errors"
	"net"
	"net/url"
	"strconv"
	"strings"
)

var privateControlSettings = []string{
	"DEEPSEEKD_INTERNAL_RPC_LISTEN", "DEEPSEEKD_INTERNAL_RPC_TLS_CA_FILE",
	"DEEPSEEKD_INTERNAL_RPC_TLS_CERT_FILE", "DEEPSEEKD_INTERNAL_RPC_TLS_KEY_FILE",
	"DEEPSEEK_GO_CONTROL_RPC_URL", "DEEPSEEK_GO_CONTROL_RPC_TLS_CA_FILE",
	"DEEPSEEK_GO_CONTROL_RPC_TLS_CERT_FILE", "DEEPSEEK_GO_CONTROL_RPC_TLS_KEY_FILE",
	"DEEPSEEK_GO_CONTROL_RPC_TLS_SERVER_NAME",
}

func validatePrivateControlDeployment(environment []string) error {
	values := make(map[string]string, len(environment))
	for _, entry := range environment {
		key, value, _ := strings.Cut(entry, "=")
		values[key] = strings.TrimSpace(value)
	}
	requested := false
	for _, key := range privateControlSettings {
		_, exists := values[key]
		requested = requested || exists
	}
	if !requested {
		return nil
	}
	invalid := errors.New("invalid paired native control RPC transport")
	for _, key := range privateControlSettings {
		if values[key] == "" {
			return invalid
		}
	}
	serverBearer, clientBearer := values["DEEPSEEKD_INTERNAL_BEARER"], values["DEEPSEEK_INTERNAL_BEARER"]
	if len(serverBearer) < 32 || len(serverBearer) > 4096 || serverBearer != clientBearer {
		return invalid
	}
	for _, character := range serverBearer {
		if character < '!' || character > '~' {
			return invalid
		}
	}
	serverAddress, err := privateControlAddress(values["DEEPSEEKD_INTERNAL_RPC_LISTEN"])
	if err != nil {
		return invalid
	}
	origin, err := url.Parse(values["DEEPSEEK_GO_CONTROL_RPC_URL"])
	if err != nil || origin.Scheme != "https" || origin.User != nil || origin.RawQuery != "" || origin.ForceQuery ||
		origin.Fragment != "" || origin.RawPath != "" || (origin.Path != "" && origin.Path != "/") {
		return invalid
	}
	clientAddress, err := privateControlAddress(origin.Host)
	if err != nil || clientAddress != serverAddress || strings.ContainsAny(values["DEEPSEEK_GO_CONTROL_RPC_TLS_SERVER_NAME"], " \t\r\n/\\?#@") {
		return invalid
	}
	return nil
}

func privateControlAddress(raw string) (string, error) {
	host, port, err := net.SplitHostPort(raw)
	if err != nil || !net.ParseIP(host).IsLoopback() {
		return "", errors.New("private control RPC requires a literal loopback address")
	}
	number, err := strconv.ParseUint(port, 10, 16)
	if err != nil || number == 0 {
		return "", errors.New("private control RPC requires a fixed valid port")
	}
	return net.JoinHostPort(net.ParseIP(host).String(), strconv.FormatUint(number, 10)), nil
}

// Only the Rust worker receives authority custody paths. Transport identities
// and model credentials also stay with their respective native child roles.
func productionChildEnvironment(name string, environment []string) []string {
	result := make([]string, 0, len(environment))
	for _, entry := range environment {
		key, _, _ := strings.Cut(entry, "=")
		if key == "DEEPSEEK_MEDIA_PHASE_TIMING" && name != "deepseek-worker" {
			continue
		}
		if name != "deepseek-gateway" {
			switch key {
			case "EDGE_LLAMA_TOKEN", "EDGE_LOCAL_MODELS", "LOCAL_RAG_LLAMA_TOKEN", "LOCAL_RAG_RERANKER_TOKEN",
				"OPENAI_API_KEY", "ANTHROPIC_API_KEY", "GEMINI_API_KEY", "VLLM_API_KEY", "OLLAMA_API_KEY":
				continue
			}
		}
		denied := name != "deepseekd" && (strings.HasPrefix(key, "DEEPSEEKD_INTERNAL_RPC_") || strings.HasPrefix(key, "DEEPSEEKD_A2A_"))
		denied = denied || name != "deepseek-gateway" && strings.HasPrefix(key, "DEEPSEEK_A2A_")
		denied = denied || name != "deepseek-gateway" && strings.HasPrefix(key, "MCP_OAUTH_")
		denied = denied || name != "deepseek-gateway" && strings.HasPrefix(key, "MCP_STATELESS_")
		denied = denied || name != "deepseek-gateway" && (key == "MCP_CONTINUATION_KEY" || key == "A2A_EXTERNAL_PEERS")
		denied = denied || name != "deepseek-worker" && name != "deepseek-gateway" && strings.HasPrefix(key, "DEEPSEEK_GO_CONTROL_RPC_")
		denied = denied || name != "deepseek-worker" && strings.HasPrefix(key, "DEEPSEEK_WORKER_CONTROL_SIGNER_")
		denied = denied || name != "deepseek-worker" && strings.HasPrefix(key, "DEEPSEEK_WORKER_MANAGED_")
		denied = denied || name != "deepseek-worker" && (key == "DEEPSEEK_WORKER_TLS_CERT_FILE" || key == "DEEPSEEK_WORKER_TLS_KEY_FILE")
		denied = denied || name != "deepseekd" && key == "DEEPSEEKD_EXPECTED_WRITER_FENCE"
		denied = denied || name != "deepseekd" && key == "DEEPSEEKD_NATIVE_PROFILE_ID"

		denied = denied || name != "deepseek-worker" && name != "deepseek-gateway" && (key == "DEEPSEEK_API_KEY" || key == "TAVILY_API_KEY")
		denied = denied || name != "deepseek-gateway" && strings.HasPrefix(key, "DEEPSEEK_AGENT_CREDENTIAL_WORKER_")
		denied = denied || name != "deepseek-gateway" && strings.HasPrefix(key, "DEEPSEEK_ANDROID_PLATFORM_OCR_")
		denied = denied || name != "deepseek-worker" && name != "deepseek-gateway" && (key == "DEEPSEEK_AGENT_ARTIFACT_DIR" || key == "DEEPSEEK_AGENT_DATA_MODE")
		denied = denied || name != "deepseek-worker" && (key == "DEEPSEEK_WORKER_S3_ACCESS_KEY" || key == "DEEPSEEK_WORKER_S3_SECRET_KEY" || key == "DEEPSEEK_WORKER_S3_SESSION_TOKEN")
		if !denied {
			result = append(result, entry)
		}
	}
	return result
}

package api

import (
	"bytes"
	"crypto/hmac"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"encoding/xml"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"time"

	"github.com/leizd/DeepSeek-Infra/go/internal/policy"
	"github.com/leizd/DeepSeek-Infra/go/internal/store"
)

const (
	s3IdentityKey = "control/identity.json"
	s3HeadKey     = "control/head.json"
)

var (
	errS3Unavailable = errors.New("blocked-target-unavailable")
	errS3Conflict    = errors.New("s3-precondition-conflict")
	errS3Status      = errors.New("s3-http-error")
)

type s3Credentials struct {
	AccessKey    string
	SecretKey    string
	SessionToken string
}

type s3TargetConfig struct {
	Bucket              string
	Prefix              string
	Region              string
	ExplicitRegion      any
	EndpointOrigin      string
	EndpointBasePath    string
	ExplicitEndpointURL any
	AllowInsecure       bool
	ExpectedBucketOwner string
	CredentialProvider  map[string]any
	ProviderType        string
	ProviderProfile     string
}

type s3ObjectMeta struct {
	Size                 int64
	ETag                 string
	SHA256               string
	ProviderSHA256       string
	ProviderChecksumType string
	ServerDate           string
}

type s3Client struct {
	cfg   *s3TargetConfig
	creds *s3Credentials
	http  *http.Client
}

func firstNonEmptyEnv(names ...string) string {
	for _, name := range names {
		if val := strings.TrimSpace(os.Getenv(name)); val != "" {
			return val
		}
	}
	return ""
}

func isLoopbackHost(host string) bool {
	trimmed := strings.Trim(host, "[]")
	if strings.EqualFold(trimmed, "localhost") {
		return true
	}
	ip := net.ParseIP(trimmed)
	return ip != nil && ip.IsLoopback()
}

func allowInsecureS3EndpointEnv() bool {
	val := strings.TrimSpace(os.Getenv("DEEPSEEK_ALLOW_INSECURE_S3_ENDPOINT"))
	return val == "1" || strings.EqualFold(val, "true")
}

func readINISection(path, section string) map[string]string {
	raw, err := os.ReadFile(path)
	if err != nil {
		return nil
	}
	out := map[string]string{}
	inSection := false
	for _, line := range strings.Split(string(raw), "\n") {
		trimmed := strings.TrimSpace(line)
		if trimmed == "" || strings.HasPrefix(trimmed, "#") || strings.HasPrefix(trimmed, ";") {
			continue
		}
		if strings.HasPrefix(trimmed, "[") && strings.HasSuffix(trimmed, "]") {
			inSection = strings.TrimSpace(trimmed[1:len(trimmed)-1]) == section
			continue
		}
		if !inSection {
			continue
		}
		if k, v, ok := strings.Cut(trimmed, "="); ok {
			out[strings.ToLower(strings.TrimSpace(k))] = strings.TrimSpace(v)
		}
	}
	return out
}

func awsConfigDirFile(envName, fileName string) string {
	if explicit := firstNonEmptyEnv(envName); explicit != "" {
		return explicit
	}
	if home, err := os.UserHomeDir(); err == nil && home != "" {
		return filepath.Join(home, ".aws", fileName)
	}
	return ""
}

func parseS3TargetConfig(doc map[string]any) (*s3TargetConfig, error) {
	bucket := targetStringOr(doc["bucket"], "")
	if bucket == "" {
		return nil, errors.New("S3 bucket is required")
	}
	prefix := strings.Trim(strings.TrimSpace(targetStringOr(doc["prefix"], "")), "/")

	providerMap := map[string]any{"type": "aws-default-chain"}
	if rawProv, has := doc["credentialProvider"]; has && rawProv != nil {
		typed, ok := rawProv.(map[string]any)
		if !ok {
			return nil, errors.New("credentialProvider must be an object")
		}
		copied := make(map[string]any, len(typed))
		for k, v := range typed {
			copied[k] = v
		}
		if _, hasType := copied["type"]; !hasType {
			copied["type"] = "aws-default-chain"
		}
		providerMap = copied
	}
	providerType := targetStringOr(providerMap["type"], "aws-default-chain")
	profile := targetStringOr(providerMap["profile"], "")
	if providerType == "aws-default-chain" && profile != "" {
		providerType = "aws-profile"
		providerMap = map[string]any{"type": "aws-profile", "profile": profile}
	}
	switch providerType {
	case "aws-default-chain", "aws-profile", "environment", "instance-role", "workload-identity":
	default:
		return nil, fmt.Errorf("unsupported credential provider type: %s", providerType)
	}

	var explicitRegion any
	region := targetStringOr(doc["region"], "")
	if region != "" {
		explicitRegion = region
	} else if region = firstNonEmptyEnv("AWS_REGION", "AWS_DEFAULT_REGION", "DEEPSEEK_WORKER_S3_REGION"); region == "" {
		prof := profile
		if prof == "" {
			prof = firstNonEmptyEnv("AWS_PROFILE")
		}
		if prof == "" {
			prof = "default"
		}
		if cfgPath := awsConfigDirFile("AWS_CONFIG_FILE", "config"); cfgPath != "" {
			secName := "profile " + prof
			if prof == "default" {
				secName = "default"
			}
			region = readINISection(cfgPath, secName)["region"]
		}
		if region == "" {
			region = "us-east-1"
		}
	}

	var explicitEndpoint any
	endpointRaw := targetStringOr(doc["endpointUrl"], "")
	if endpointRaw != "" {
		explicitEndpoint = endpointRaw
	} else {
		endpointRaw = firstNonEmptyEnv("AWS_ENDPOINT_URL_S3", "AWS_ENDPOINT_URL")
	}

	origin := fmt.Sprintf("https://s3.%s.amazonaws.com", region)
	basePath := ""
	allowInsecure := false
	if endpointRaw != "" {
		parsed, err := url.Parse(endpointRaw)
		if err != nil || parsed.Host == "" {
			return nil, errors.New("S3 endpointUrl is not a valid URL")
		}
		if parsed.User != nil {
			return nil, errors.New("cloud credentials must not be stored in target registry")
		}
		if parsed.RawQuery != "" || parsed.Fragment != "" {
			return nil, errors.New("S3 endpointUrl must not include query or fragment")
		}
		if parsed.Scheme != "https" && parsed.Scheme != "http" {
			return nil, errors.New("S3 endpointUrl scheme must be http or https")
		}
		if parsed.Scheme == "http" && !isLoopbackHost(parsed.Hostname()) && !allowInsecureS3EndpointEnv() {
			return nil, errors.New("S3 endpointUrl must use https unless targeting loopback")
		}
		origin = parsed.Scheme + "://" + parsed.Host
		basePath = strings.Trim(parsed.Path, "/")
		allowInsecure = parsed.Scheme == "http"
	}

	return &s3TargetConfig{
		Bucket:              bucket,
		Prefix:              prefix,
		Region:              region,
		ExplicitRegion:      explicitRegion,
		EndpointOrigin:      origin,
		EndpointBasePath:    basePath,
		ExplicitEndpointURL: explicitEndpoint,
		AllowInsecure:       allowInsecure,
		ExpectedBucketOwner: targetStringOr(doc["expectedBucketOwner"], ""),
		CredentialProvider:  providerMap,
		ProviderType:        providerType,
		ProviderProfile:     profile,
	}, nil
}

func resolveEnvS3Credentials() *s3Credentials {
	if ak, sk := firstNonEmptyEnv("AWS_ACCESS_KEY_ID"), firstNonEmptyEnv("AWS_SECRET_ACCESS_KEY"); ak != "" && sk != "" {
		return &s3Credentials{AccessKey: ak, SecretKey: sk, SessionToken: firstNonEmptyEnv("AWS_SESSION_TOKEN")}
	}
	if ak, sk := firstNonEmptyEnv("DEEPSEEK_WORKER_S3_ACCESS_KEY"), firstNonEmptyEnv("DEEPSEEK_WORKER_S3_SECRET_KEY"); ak != "" && sk != "" {
		return &s3Credentials{AccessKey: ak, SecretKey: sk, SessionToken: firstNonEmptyEnv("DEEPSEEK_WORKER_S3_SESSION_TOKEN")}
	}
	return nil
}

func resolveProfileS3Credentials(profile string) *s3Credentials {
	credPath := awsConfigDirFile("AWS_SHARED_CREDENTIALS_FILE", "credentials")
	if credPath == "" {
		return nil
	}
	sec := readINISection(credPath, profile)
	ak, sk := sec["aws_access_key_id"], sec["aws_secret_access_key"]
	if ak == "" || sk == "" {
		return nil
	}
	return &s3Credentials{AccessKey: ak, SecretKey: sk, SessionToken: sec["aws_session_token"]}
}

func openS3Client(cfg *s3TargetConfig) (*s3Client, error) {
	var creds *s3Credentials
	switch cfg.ProviderType {
	case "aws-profile":
		prof := cfg.ProviderProfile
		if prof == "" {
			prof = firstNonEmptyEnv("AWS_PROFILE")
		}
		if prof == "" {
			prof = "default"
		}
		creds = resolveProfileS3Credentials(prof)
	case "aws-default-chain":
		if cfg.ProviderProfile != "" {
			creds = resolveProfileS3Credentials(cfg.ProviderProfile)
		}
		if creds == nil {
			creds = resolveEnvS3Credentials()
		}
		if creds == nil {
			prof := firstNonEmptyEnv("AWS_PROFILE")
			if prof == "" {
				prof = "default"
			}
			creds = resolveProfileS3Credentials(prof)
		}
	default:
		creds = resolveEnvS3Credentials()
	}
	if creds == nil {
		return nil, fmt.Errorf("%w: credential error (NoCredentials)", errS3Unavailable)
	}
	return &s3Client{
		cfg:   cfg,
		creds: creds,
		http: &http.Client{
			Timeout: 60 * time.Second,
			CheckRedirect: func(*http.Request, []*http.Request) error {
				return http.ErrUseLastResponse
			},
		},
	}, nil
}

func sha256HexBytes(data []byte) string {
	sum := sha256.Sum256(data)
	return hex.EncodeToString(sum[:])
}

func sha256Base64Bytes(data []byte) string {
	sum := sha256.Sum256(data)
	return base64.StdEncoding.EncodeToString(sum[:])
}

func hmacSHA256Bytes(key, data []byte) []byte {
	mac := hmac.New(sha256.New, key)
	_, _ = mac.Write(data)
	return mac.Sum(nil)
}

func awsEncodeComponent(raw string) string {
	const hexChars = "0123456789ABCDEF"
	var buf strings.Builder
	for i := 0; i < len(raw); i++ {
		b := raw[i]
		isSafe := (b >= 'A' && b <= 'Z') || (b >= 'a' && b <= 'z') || (b >= '0' && b <= '9') ||
			b == '-' || b == '_' || b == '.' || b == '~'
		if isSafe {
			buf.WriteByte(b)
		} else {
			buf.WriteByte('%')
			buf.WriteByte(hexChars[b>>4])
			buf.WriteByte(hexChars[b&0x0F])
		}
	}
	return buf.String()
}

func (c *s3Client) fullKey(rel string) string {
	trimmed := strings.TrimPrefix(rel, "/")
	if c.cfg.Prefix == "" {
		return trimmed
	}
	if trimmed == "" {
		return c.cfg.Prefix + "/"
	}
	return c.cfg.Prefix + "/" + trimmed
}

func (c *s3Client) sendSigned(method, objectKey string, query map[string]string, extraHeaders map[string]string, body []byte) (int, http.Header, []byte, error) {
	parsedOrigin, err := url.Parse(c.cfg.EndpointOrigin)
	if err != nil {
		return 0, nil, nil, fmt.Errorf("%w: invalid S3 endpoint origin", errS3Unavailable)
	}
	segments := make([]string, 0, 8)
	if c.cfg.EndpointBasePath != "" {
		for _, seg := range strings.Split(c.cfg.EndpointBasePath, "/") {
			if seg != "" {
				segments = append(segments, awsEncodeComponent(seg))
			}
		}
	}
	segments = append(segments, awsEncodeComponent(c.cfg.Bucket))
	if objectKey != "" {
		for _, seg := range strings.Split(objectKey, "/") {
			segments = append(segments, awsEncodeComponent(seg))
		}
	}
	canonicalURI := "/" + strings.Join(segments, "/")

	queryPairs := make([]string, 0, len(query))
	if len(query) > 0 {
		keys := make([]string, 0, len(query))
		for k := range query {
			keys = append(keys, k)
		}
		sort.Strings(keys)
		for _, k := range keys {
			queryPairs = append(queryPairs, awsEncodeComponent(k)+"="+awsEncodeComponent(query[k]))
		}
	}
	canonicalQuery := strings.Join(queryPairs, "&")
	targetURL := c.cfg.EndpointOrigin + canonicalURI
	if canonicalQuery != "" {
		targetURL += "?" + canonicalQuery
	}

	now := time.Now().UTC()
	dateStamp := now.Format("20060102")
	amzDate := now.Format("20060102T150405Z")
	payloadHash := sha256HexBytes(body)

	hdrs := map[string]string{
		"host":                 parsedOrigin.Host,
		"x-amz-date":           amzDate,
		"x-amz-content-sha256": payloadHash,
	}
	if c.cfg.ExpectedBucketOwner != "" {
		hdrs["x-amz-expected-bucket-owner"] = c.cfg.ExpectedBucketOwner
	}
	if c.creds.SessionToken != "" {
		hdrs["x-amz-security-token"] = c.creds.SessionToken
	}
	for k, v := range extraHeaders {
		hdrs[strings.ToLower(k)] = strings.TrimSpace(v)
	}

	headerNames := make([]string, 0, len(hdrs))
	for k := range hdrs {
		headerNames = append(headerNames, k)
	}
	sort.Strings(headerNames)
	var canonicalHeaders strings.Builder
	for _, k := range headerNames {
		canonicalHeaders.WriteString(k)
		canonicalHeaders.WriteByte(':')
		canonicalHeaders.WriteString(hdrs[k])
		canonicalHeaders.WriteByte('\n')
	}
	signedHeaders := strings.Join(headerNames, ";")
	canonicalReq := strings.Join([]string{method, canonicalURI, canonicalQuery, canonicalHeaders.String(), signedHeaders, payloadHash}, "\n")
	scope := fmt.Sprintf("%s/%s/s3/aws4_request", dateStamp, c.cfg.Region)
	stringToSign := strings.Join([]string{"AWS4-HMAC-SHA256", amzDate, scope, sha256HexBytes([]byte(canonicalReq))}, "\n")

	kDate := hmacSHA256Bytes([]byte("AWS4"+c.creds.SecretKey), []byte(dateStamp))
	kRegion := hmacSHA256Bytes(kDate, []byte(c.cfg.Region))
	kService := hmacSHA256Bytes(kRegion, []byte("s3"))
	kSigning := hmacSHA256Bytes(kService, []byte("aws4_request"))
	sig := hex.EncodeToString(hmacSHA256Bytes(kSigning, []byte(stringToSign)))

	var reqBody io.Reader
	if len(body) > 0 {
		reqBody = bytes.NewReader(body)
	}
	req, err := http.NewRequest(method, targetURL, reqBody)
	if err != nil {
		return 0, nil, nil, fmt.Errorf("%w: %v", errS3Unavailable, err)
	}
	req.Host = parsedOrigin.Host
	for k, v := range hdrs {
		if k != "host" {
			req.Header.Set(k, v)
		}
	}
	req.Header.Set("Authorization", fmt.Sprintf("AWS4-HMAC-SHA256 Credential=%s/%s, SignedHeaders=%s, Signature=%s", c.creds.AccessKey, scope, signedHeaders, sig))

	resp, err := c.http.Do(req)
	if err != nil {
		return 0, nil, nil, fmt.Errorf("%w: %v", errS3Unavailable, err)
	}
	defer func() { _ = resp.Body.Close() }()
	respBody, err := io.ReadAll(io.LimitReader(resp.Body, 4<<20))
	if err != nil {
		return resp.StatusCode, resp.Header, nil, fmt.Errorf("%w: %v", errS3Unavailable, err)
	}
	return resp.StatusCode, resp.Header, respBody, nil
}

func normalizeETagValue(raw string) string {
	trimmed := strings.TrimSpace(strings.TrimPrefix(strings.TrimSpace(raw), "W/"))
	if trimmed == "" {
		return ""
	}
	if strings.HasPrefix(trimmed, `"`) && strings.HasSuffix(trimmed, `"`) && len(trimmed) >= 2 {
		return trimmed
	}
	return `"` + trimmed + `"`
}

func isS3MissingKey(status int, body []byte) bool {
	if status != http.StatusNotFound {
		return false
	}
	return !strings.Contains(string(body), "NoSuchBucket")
}

func (c *s3Client) stat(relKey string) (*s3ObjectMeta, bool, error) {
	status, hdrs, body, err := c.sendSigned(http.MethodHead, c.fullKey(relKey), nil, map[string]string{
		"x-amz-checksum-mode": "ENABLED",
	}, nil)
	if err != nil {
		return nil, false, err
	}
	if status == http.StatusNotFound {
		return nil, false, nil
	}
	if status < 200 || status >= 300 {
		if status == http.StatusForbidden || status >= 500 {
			return nil, false, fmt.Errorf("%w: S3 HEAD HTTP %d", errS3Unavailable, status)
		}
		return nil, false, fmt.Errorf("%w: S3 HEAD HTTP %d: %s", errS3Status, status, string(body))
	}
	size, _ := strconv.ParseInt(strings.TrimSpace(hdrs.Get("Content-Length")), 10, 64)
	ctype := strings.TrimSpace(hdrs.Get("X-Amz-Checksum-Type"))
	providerSHA := ""
	if ctype == "FULL_OBJECT" {
		if decoded, decErr := base64.StdEncoding.DecodeString(strings.TrimSpace(hdrs.Get("X-Amz-Checksum-Sha256"))); decErr == nil && len(decoded) == 32 {
			providerSHA = hex.EncodeToString(decoded)
		}
	}
	return &s3ObjectMeta{
		Size:                 size,
		ETag:                 normalizeETagValue(hdrs.Get("ETag")),
		SHA256:               strings.TrimSpace(hdrs.Get("X-Amz-Meta-Sha256")),
		ProviderSHA256:       providerSHA,
		ProviderChecksumType: ctype,
		ServerDate:           strings.TrimSpace(hdrs.Get("Date")),
	}, true, nil
}

func (c *s3Client) getBytes(relKey, byteRange string) ([]byte, bool, error) {
	extra := map[string]string{}
	if byteRange != "" {
		extra["range"] = byteRange
	}
	status, _, body, err := c.sendSigned(http.MethodGet, c.fullKey(relKey), nil, extra, nil)
	if err != nil {
		return nil, false, err
	}
	if isS3MissingKey(status, body) {
		return nil, false, nil
	}
	if status < 200 || status >= 300 {
		return nil, false, fmt.Errorf("%w: S3 GET HTTP %d", errS3Unavailable, status)
	}
	return body, true, nil
}

func (c *s3Client) readJSON(relKey string) (map[string]any, bool, error) {
	raw, found, err := c.getBytes(relKey, "")
	if err != nil || !found {
		return nil, found, err
	}
	var doc map[string]any
	decoder := json.NewDecoder(bytes.NewReader(raw))
	decoder.UseNumber()
	if err := decoder.Decode(&doc); err != nil || doc == nil {
		return nil, false, fmt.Errorf("%w: invalid S3 JSON object %s", errS3Status, relKey)
	}
	return doc, true, nil
}

func (c *s3Client) putIfAbsent(relKey string, body []byte, contentType string) (string, bool, error) {
	digest := sha256HexBytes(body)
	status, hdrs, respBody, err := c.sendSigned(http.MethodPut, c.fullKey(relKey), nil, map[string]string{
		"if-none-match":            "*",
		"content-type":             contentType,
		"x-amz-meta-sha256":        digest,
		"x-amz-checksum-algorithm": "SHA256",
		"x-amz-checksum-sha256":    sha256Base64Bytes(body),
	}, body)
	if err != nil {
		return "", false, err
	}
	if status >= 200 && status < 300 {
		return normalizeETagValue(hdrs.Get("ETag")), true, nil
	}
	if status == http.StatusPreconditionFailed || status == http.StatusConflict {
		if meta, ok, statErr := c.stat(relKey); statErr == nil && ok {
			if meta.SHA256 == digest {
				return meta.ETag, false, nil
			}
		}
		return "", false, fmt.Errorf("%w: object %s already exists", errS3Conflict, relKey)
	}
	if status == http.StatusForbidden || status >= 500 {
		return "", false, fmt.Errorf("%w: S3 PUT HTTP %d", errS3Unavailable, status)
	}
	return "", false, fmt.Errorf("%w: S3 PUT HTTP %d: %s", errS3Status, status, string(respBody))
}

func (c *s3Client) putJSONIfAbsent(relKey string, doc map[string]any) (bool, error) {
	raw, err := json.Marshal(doc)
	if err != nil {
		return false, err
	}
	_, created, putErr := c.putIfAbsent(relKey, append(raw, '\n'), "application/json")
	return created, putErr
}

func (c *s3Client) putIfMatch(relKey string, body []byte, etag string) error {
	digest := sha256HexBytes(body)
	status, _, _, err := c.sendSigned(http.MethodPut, c.fullKey(relKey), nil, map[string]string{
		"if-match":                 normalizeETagValue(etag),
		"content-type":             "application/octet-stream",
		"x-amz-meta-sha256":        digest,
		"x-amz-checksum-algorithm": "SHA256",
		"x-amz-checksum-sha256":    sha256Base64Bytes(body),
	}, body)
	if err != nil {
		return err
	}
	if status < 200 || status >= 300 {
		return fmt.Errorf("%w: S3 conditional replace HTTP %d", errS3Status, status)
	}
	return nil
}

func (c *s3Client) deleteObject(relKey string) error {
	status, _, _, err := c.sendSigned(http.MethodDelete, c.fullKey(relKey), nil, nil, nil)
	if err != nil {
		return err
	}
	if status < 200 || status >= 300 {
		return fmt.Errorf("%w: S3 DELETE HTTP %d", errS3Status, status)
	}
	return nil
}

func (c *s3Client) listObjects(prefixRel string, maxKeys int) bool {
	status, _, _, err := c.sendSigned(http.MethodGet, "", map[string]string{
		"list-type": "2",
		"prefix":    c.fullKey(prefixRel),
		"max-keys":  strconv.Itoa(maxKeys),
	}, nil, nil)
	return err == nil && status >= 200 && status < 300
}

func (c *s3Client) detectVersioning() any {
	status, _, body, err := c.sendSigned(http.MethodGet, "", map[string]string{"versioning": ""}, nil, nil)
	if err != nil || status < 200 || status >= 300 {
		return nil
	}
	var parsed struct {
		Status string `xml:"Status"`
	}
	if xml.Unmarshal(body, &parsed) != nil {
		return false
	}
	return strings.EqualFold(strings.TrimSpace(parsed.Status), "Enabled")
}

func (c *s3Client) runMultipartProbe(mpKey string, payload []byte, payloadSHA string) (string, string, string) {
	status, _, body, err := c.sendSigned(http.MethodPost, c.fullKey(mpKey), map[string]string{"uploads": ""}, map[string]string{
		"x-amz-meta-sha256":        payloadSHA,
		"x-amz-checksum-algorithm": "SHA256",
		"x-amz-checksum-type":      "FULL_OBJECT",
	}, nil)
	if err != nil || status < 200 || status >= 300 {
		return "FAIL", "FAIL", "FAIL"
	}
	var initResp struct {
		UploadID string `xml:"UploadId"`
	}
	if xml.Unmarshal(body, &initResp) != nil || strings.TrimSpace(initResp.UploadID) == "" {
		return "FAIL", "FAIL", "FAIL"
	}
	uploadID := strings.TrimSpace(initResp.UploadID)

	b64SHA := sha256Base64Bytes(payload)
	partStatus, partHdrs, _, partErr := c.sendSigned(http.MethodPut, c.fullKey(mpKey), map[string]string{
		"partNumber": "1",
		"uploadId":   uploadID,
	}, map[string]string{
		"x-amz-checksum-algorithm": "SHA256",
		"x-amz-checksum-sha256":    b64SHA,
	}, payload)
	if partErr != nil || partStatus < 200 || partStatus >= 300 {
		return "FAIL", "FAIL", "FAIL"
	}
	partETag := normalizeETagValue(partHdrs.Get("ETag"))
	completeXML := fmt.Sprintf("<CompleteMultipartUpload><Part><PartNumber>1</PartNumber><ETag>%s</ETag><ChecksumSHA256>%s</ChecksumSHA256></Part></CompleteMultipartUpload>", partETag, b64SHA)
	compStatus, _, _, compErr := c.sendSigned(http.MethodPost, c.fullKey(mpKey), map[string]string{
		"uploadId": uploadID,
	}, map[string]string{
		"content-type":             "application/xml",
		"if-none-match":            "*",
		"x-amz-checksum-type":      "FULL_OBJECT",
		"x-amz-checksum-sha256":    b64SHA,
		"x-amz-mp-object-size":     strconv.Itoa(len(payload)),
		"x-amz-meta-sha256":        payloadSHA,
		"x-amz-checksum-algorithm": "SHA256",
	}, []byte(completeXML))
	if compErr != nil || compStatus < 200 || compStatus >= 300 {
		return "FAIL", "FAIL", "FAIL"
	}
	meta, found, statErr := c.stat(mpKey)
	_ = c.deleteObject(mpKey)
	if statErr != nil || !found {
		return "PASS", "FAIL", "FAIL"
	}
	checksumRes := "FAIL"
	if meta.Size == int64(len(payload)) && meta.SHA256 == payloadSHA {
		checksumRes = "PASS"
	}
	providerRes := "FAIL"
	if meta.Size == int64(len(payload)) && meta.ProviderChecksumType == "FULL_OBJECT" && meta.ProviderSHA256 == payloadSHA {
		providerRes = "PASS"
	}
	return "PASS", checksumRes, providerRes
}

func (c *s3Client) probeCapabilities() map[string]any {
	results := map[string]string{
		"conditional-create":        "FAIL",
		"single-provider-sha256":    "SKIP",
		"conditional-replace":       "SKIP",
		"range-get":                 "SKIP",
		"list-pagination":           "SKIP",
		"multipart-upload":          "SKIP",
		"multipart-checksum":        "SKIP",
		"multipart-provider-sha256": "SKIP",
		"delete":                    "SKIP",
		"server-date":               "FAIL",
	}
	nonce := randomPrefixedHex("", 16)
	key := "control/probe/" + nonce + ".bin"
	payload := []byte("deepseek-infra-capability-probe-v1\n")
	replacePayload := []byte("deepseek-infra-capability-probe-v1-replaced\n")
	payloadSHA := sha256HexBytes(payload)

	if etag, _, err := c.putIfAbsent(key, payload, "application/octet-stream"); err == nil {
		results["conditional-create"] = "PASS"
		if meta, ok, sErr := c.stat(key); sErr == nil && ok &&
			meta.Size == int64(len(payload)) && meta.ProviderChecksumType == "FULL_OBJECT" && meta.ProviderSHA256 == payloadSHA {
			results["single-provider-sha256"] = "PASS"
		} else {
			results["single-provider-sha256"] = "FAIL"
		}
		if c.putIfMatch(key, replacePayload, etag) == nil {
			results["conditional-replace"] = "PASS"
		} else {
			results["conditional-replace"] = "FAIL"
		}
		if ranged, found, rErr := c.getBytes(key, "bytes=0-7"); rErr == nil && found && len(ranged) > 0 {
			results["range-get"] = "PASS"
		} else {
			results["range-get"] = "FAIL"
		}
		if c.listObjects("control/probe/", 1000) {
			results["list-pagination"] = "PASS"
		} else {
			results["list-pagination"] = "FAIL"
		}
		mpUp, mpCk, mpProv := c.runMultipartProbe("control/probe/"+nonce+".mp.bin", payload, payloadSHA)
		results["multipart-upload"] = mpUp
		results["multipart-checksum"] = mpCk
		results["multipart-provider-sha256"] = mpProv
		if c.deleteObject(key) == nil {
			results["delete"] = "PASS"
		} else {
			results["delete"] = "FAIL"
		}
	}

	status, hdrs, _, err := c.sendSigned(http.MethodGet, "", map[string]string{
		"list-type": "2",
		"max-keys":  "1",
	}, nil, nil)
	if err == nil && status >= 200 && status < 500 {
		if _, parseErr := http.ParseTime(strings.TrimSpace(hdrs.Get("Date"))); parseErr == nil {
			results["server-date"] = "PASS"
		}
	}

	integrityMode := "full-readback"
	if results["single-provider-sha256"] == "PASS" && results["multipart-provider-sha256"] == "PASS" {
		integrityMode = "strong-provider-checksum"
	}
	condOK := results["conditional-create"] == "PASS" && results["conditional-replace"] == "PASS"
	mpOK := results["multipart-upload"] != "PASS" || results["multipart-checksum"] == "PASS"
	ready := condOK && mpOK
	probeStatus := "unsupported-conditional-target"
	if ready {
		probeStatus = "READY"
	} else if condOK {
		probeStatus = "object-integrity-unproven"
	}
	versioning := c.detectVersioning()
	return map[string]any{
		"status":               probeStatus,
		"scheduledBackupReady": ready,
		"results":              results,
		"capabilities": map[string]any{
			"kind":                 "s3",
			"conditionalCreate":    condOK,
			"conditionalReplace":   results["conditional-replace"] == "PASS",
			"rangeGet":             results["range-get"] == "PASS",
			"multipartUpload":      results["multipart-upload"] == "PASS",
			"multipartChecksum":    results["multipart-checksum"] == "PASS",
			"listPagination":       results["list-pagination"] == "PASS",
			"delete":               results["delete"] == "PASS",
			"serverDate":           results["server-date"] == "PASS",
			"versioning":           versioning,
			"integrityMode":        integrityMode,
			"scheduledBackupReady": ready,
		},
		"probedAt": nowISOMatchesPolicy(),
	}
}

func buildS3TargetRecord(common targetCommonFields, quota any, cfg *s3TargetConfig, targetID, incarnationID, createdAt string, gen int64, commitHash string, probeResult any) map[string]any {
	now := nowISOMatchesPolicy()
	if createdAt == "" {
		createdAt = now
	}
	if commitHash == "" {
		commitHash = targetGenesisHash
	}
	return map[string]any{
		"schemaVersion":          targetSchemaVersion,
		"targetId":               targetID,
		"kind":                   "s3",
		"label":                  common.Label,
		"bucket":                 cfg.Bucket,
		"prefix":                 cfg.Prefix,
		"region":                 cfg.ExplicitRegion,
		"endpointUrl":            cfg.ExplicitEndpointURL,
		"expectedBucketOwner":    emptyToNil(cfg.ExpectedBucketOwner),
		"failureDomain":          common.FailureDomain,
		"provider":               common.Provider,
		"jurisdiction":           common.Jurisdiction,
		"priority":               common.Priority,
		"costClass":              common.CostClass,
		"storageCostPerGiBMonth": common.StorageCost,
		"egressCostPerGiB":       common.EgressCost,
		"maxReadBytesPerSecond":  common.MaxRead,
		"maxWriteBytesPerSecond": common.MaxWrite,
		"maxConcurrentTransfers": common.MaxConcurrent,
		"quotaBytes":             quota,
		"storageTier":            "hot",
		"restoreLatencyClass":    "seconds",
		"minResidenceSeconds":    0,
		"retrievalCostPerGiB":    nil,
		"drainState":             "active",
		"credentialProvider":     cfg.CredentialProvider,
		"incarnationId":          incarnationID,
		"lastSeenGeneration":     gen,
		"lastSeenCommitHash":     commitHash,
		"createdAt":              createdAt,
		"registeredAt":           now,
		"lastProbe":              probeResult,
	}
}

func emptyToNil(s string) any {
	if s == "" {
		return nil
	}
	return s
}

func explicitRegionOr(v any, fallback string) string {
	if s, ok := v.(string); ok && s != "" {
		return s
	}
	return fallback
}

func backupTargetsCreateS3(writer http.ResponseWriter, control *store.Control, payload map[string]any) {
	if _, _, err := control.ListAuthoritativeTargets(); err != nil {
		targetStoreWriteRefusal(writer, err)
		return
	}
	cfg, err := parseS3TargetConfig(payload)
	if err != nil {
		policyWriteError(writer, http.StatusBadRequest, policy.CodeInvalidPayload, err.Error())
		return
	}
	common, err := parseTargetCommonFields(
		payload,
		"",
		explicitRegionOr(cfg.ExplicitRegion, "remote-s3"),
		"s3-compatible",
		explicitRegionOr(cfg.ExplicitRegion, "unknown"),
	)
	if err != nil {
		policyWriteError(writer, http.StatusBadRequest, policy.CodeInvalidPayload, err.Error())
		return
	}
	quota, err := parseOptionalPositiveQoS(payload["quotaBytes"], "quotaBytes")
	if err != nil {
		policyWriteError(writer, http.StatusBadRequest, policy.CodeInvalidPayload, err.Error())
		return
	}
	client, err := openS3Client(cfg)
	if err != nil {
		policyWriteError(writer, http.StatusServiceUnavailable, "invalid_request", err.Error())
		return
	}

	targetID := randomPrefixedHex("target_", 6)
	incarnationID := randomPrefixedHex("inc_", 8)
	createdAt := nowISOMatchesPolicy()
	existingIdentity, hasID, err := client.readJSON(s3IdentityKey)
	if err != nil {
		policyWriteError(writer, http.StatusServiceUnavailable, "invalid_request", err.Error())
		return
	}
	if hasID && targetStringOr(existingIdentity["targetId"], "") != "" {
		targetID = targetStringOr(existingIdentity["targetId"], targetID)
		incarnationID = targetStringOr(existingIdentity["incarnationId"], incarnationID)
		createdAt = targetStringOr(existingIdentity["createdAt"], createdAt)
	} else {
		identity := map[string]any{
			"schemaVersion":       targetSchemaVersion,
			"targetId":            targetID,
			"kind":                "s3",
			"bucket":              cfg.Bucket,
			"prefix":              cfg.Prefix,
			"incarnationId":       incarnationID,
			"ownerInstallationId": "native-go-control",
			"createdAt":           createdAt,
		}
		if _, putErr := client.putJSONIfAbsent(s3IdentityKey, identity); putErr != nil {
			if errors.Is(putErr, errS3Conflict) {
				if raced, ok, _ := client.readJSON(s3IdentityKey); ok && targetStringOr(raced["targetId"], "") != "" {
					targetID = targetStringOr(raced["targetId"], targetID)
					incarnationID = targetStringOr(raced["incarnationId"], incarnationID)
					createdAt = targetStringOr(raced["createdAt"], createdAt)
				} else {
					policyWriteError(writer, http.StatusServiceUnavailable, "invalid_request", putErr.Error())
					return
				}
			} else {
				policyWriteError(writer, http.StatusServiceUnavailable, "invalid_request", putErr.Error())
				return
			}
		}
	}

	var gen int64
	commitHash := targetGenesisHash
	head, hasHead, err := client.readJSON(s3HeadKey)
	if err != nil {
		policyWriteError(writer, http.StatusServiceUnavailable, "invalid_request", err.Error())
		return
	}
	if !hasHead {
		_, _ = client.putJSONIfAbsent(s3HeadKey, map[string]any{
			"schemaVersion":    1,
			"targetGeneration": 0,
			"latestCommitHash": targetGenesisHash,
			"incarnationId":    incarnationID,
		})
	} else {
		gen, _ = jsonInt64(head["targetGeneration"])
		commitHash = targetStringOr(head["latestCommitHash"], targetGenesisHash)
	}

	var probeResult any
	shouldProbe := true
	if rawProbe, has := payload["probe"]; has {
		if b, ok := rawProbe.(bool); ok {
			shouldProbe = b
		}
	}
	if shouldProbe {
		probeResult = client.probeCapabilities()
	}

	doc := buildS3TargetRecord(common, quota, cfg, targetID, incarnationID, createdAt, gen, commitHash, probeResult)
	var revision int64 = 1
	if existingRec, found, getErr := control.Get("target", targetID); getErr == nil && found && existingRec.State != store.TombstoneState {
		revision = existingRec.Revision + 1
	}
	saveAndWriteTarget(writer, control, targetID, revision, "ACTIVE", doc, doc)
}

func backupTargetsProbeS3(writer http.ResponseWriter, control *store.Control, rec store.Record, doc map[string]any, targetID string, blocked func(string, string)) {
	cfg, err := parseS3TargetConfig(doc)
	if err != nil {
		blocked("blocked-target-unavailable", err.Error())
		return
	}
	client, err := openS3Client(cfg)
	if err != nil {
		blocked("blocked-target-unavailable", err.Error())
		return
	}
	if idDoc, hasID, idErr := client.readJSON(s3IdentityKey); idErr != nil {
		blocked("blocked-target-unavailable", idErr.Error())
		return
	} else if hasID && targetStringOr(idDoc["targetId"], "") != "" && targetStringOr(idDoc["targetId"], "") != targetID {
		blocked("blocked-target-unavailable", "blocked-target-unavailable: target identity does not match registered target")
		return
	}

	if head, hasHead, headErr := client.readJSON(s3HeadKey); headErr == nil && hasHead {
		if hGen, ok := jsonInt64(head["targetGeneration"]); ok {
			doc["lastSeenGeneration"] = hGen
		}
		if hCommit := targetStringOr(head["latestCommitHash"], ""); hCommit != "" {
			doc["lastSeenCommitHash"] = hCommit
		}
	}

	result := client.probeCapabilities()
	doc["lastProbe"] = result
	scheduledReady, _ := result["scheduledBackupReady"].(bool)
	status, _ := result["status"].(string)
	if status == "" {
		status = "ok"
	}
	resp := map[string]any{
		"targetId":             targetID,
		"ready":                scheduledReady,
		"status":               status,
		"kind":                 "s3",
		"scheduledBackupReady": scheduledReady,
		"probe":                result,
	}
	saveAndWriteTarget(writer, control, targetID, rec.Revision+1, targetRecordState(doc), doc, resp)
}

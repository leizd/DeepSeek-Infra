//! OAuth protected resource for the MCP transport. The configured authorization
//! server makes token activity decisions; the gateway enforces its own audience,
//! base scopes, optional step-up scopes, and bounded SHA-256 keyed caching.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::{
    Json,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::{Client, Url};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub(crate) const METADATA_PATH: &str = "/.well-known/oauth-protected-resource/mcp";
pub(crate) const ROOT_METADATA_PATH: &str = "/.well-known/oauth-protected-resource";
const DEFAULT_SCOPE: &str = "mcp:access";
const DEFAULT_CACHE_TTL_SECONDS: u64 = 30;
const MAX_CACHE_TTL_SECONDS: u64 = 300;
const MAX_CACHE_ENTRIES: usize = 512;
const MAX_INTROSPECTION_BYTES: usize = 64 * 1024;

/// Verified OAuth grant attached to `/mcp` requests when OAuth is active.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OAuthGrant {
    pub(crate) scopes: HashSet<String>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) subject: Option<String>,
    pub(crate) expires_at: u64,
}

impl OAuthGrant {
    pub(crate) fn has_scope(&self, required: &str) -> bool {
        required
            .split_ascii_whitespace()
            .all(|scope| self.scopes.contains(scope))
    }
}

#[derive(Clone)]
struct CachedIntrospection {
    introspection: Introspection,
    cached_until: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct EnvKey {
    resource: String,
    issuer: String,
    introspection: String,
    client_id: String,
    client_secret: String,
    scope: String,
    write_scope: String,
    stateless_scope: String,
    ca_file: String,
    cache_ttl_raw: String,
}

impl EnvKey {
    fn from_env() -> Result<Self, ()> {
        let read = |key: &str| match std::env::var(key) {
            Ok(value) => Ok(value),
            Err(std::env::VarError::NotPresent) => Ok(String::new()),
            Err(std::env::VarError::NotUnicode(_)) => Err(()),
        };
        Ok(Self {
            resource: read("MCP_OAUTH_RESOURCE")?,
            issuer: read("MCP_OAUTH_ISSUER")?,
            introspection: read("MCP_OAUTH_INTROSPECTION_URL")?,
            client_id: read("MCP_OAUTH_CLIENT_ID")?,
            client_secret: read("MCP_OAUTH_CLIENT_SECRET")?,
            scope: read("MCP_OAUTH_SCOPE")?,
            write_scope: read("MCP_OAUTH_WRITE_SCOPE")?,
            stateless_scope: read("MCP_OAUTH_STATELESS_SCOPE")?,
            ca_file: read("MCP_OAUTH_CA_FILE")?,
            cache_ttl_raw: read("MCP_OAUTH_CACHE_TTL_SECONDS")?,
        })
    }

    fn is_unset(&self) -> bool {
        [
            &self.resource,
            &self.issuer,
            &self.introspection,
            &self.client_id,
            &self.client_secret,
            &self.scope,
            &self.write_scope,
            &self.stateless_scope,
            &self.ca_file,
        ]
        .into_iter()
        .all(String::is_empty)
    }
}

struct CachedConfig {
    key: EnvKey,
    value: Result<Option<Arc<Config>>, ()>,
}

static CONFIG_CACHE: OnceLock<Mutex<Option<CachedConfig>>> = OnceLock::new();

struct Config {
    resource: Url,
    issuer: String,
    introspection: Url,
    client_id: String,
    client_secret: String,
    required_scopes: Vec<String>,
    write_scope: Option<String>,
    stateless_scope: Option<String>,
    cache_ttl_seconds: u64,
    client: Client,
    cache: Mutex<HashMap<[u8; 32], CachedIntrospection>>,
}

fn https_url(value: &str) -> Option<Url> {
    let url = Url::parse(value).ok()?;
    (url.scheme() == "https"
        && url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none())
    .then_some(url)
}

fn valid_scope_token(scope: &str) -> bool {
    !scope.is_empty()
        && scope.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b':' | b'_' | b'-' | b'.' | b'/')
        })
}

fn parse_scope_list(raw: &str, default: Option<&str>) -> Result<Vec<String>, ()> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(default.into_iter().map(str::to_owned).collect());
    }
    let mut scopes = Vec::new();
    for token in trimmed.split_ascii_whitespace() {
        if !valid_scope_token(token) {
            return Err(());
        }
        if !scopes.iter().any(|existing| existing == token) {
            scopes.push(token.to_owned());
        }
    }
    if scopes.is_empty() {
        return Err(());
    }
    Ok(scopes)
}

fn parse_optional_scope(raw: &str) -> Result<Option<String>, ()> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let scopes = parse_scope_list(trimmed, None)?;
    Ok(Some(scopes.join(" ")))
}

fn parse_cache_ttl(raw: &str) -> Result<u64, ()> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(DEFAULT_CACHE_TTL_SECONDS);
    }
    let seconds = trimmed.parse::<u64>().map_err(|_| ())?;
    Ok(seconds.min(MAX_CACHE_TTL_SECONDS))
}

fn token_digest(token: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"deepseek-mcp-oauth-token-v1\0");
    hasher.update(token.as_bytes());
    hasher.finalize().into()
}

impl Config {
    fn configured() -> Result<Option<Arc<Self>>, ()> {
        let env_key = EnvKey::from_env()?;
        let cell = CONFIG_CACHE.get_or_init(|| Mutex::new(None));
        let mut guard = cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cached) = guard.as_ref() {
            if cached.key == env_key {
                return cached.value.clone();
            }
        }
        let value = Self::from_env_key(&env_key).map(|opt| opt.map(Arc::new));
        *guard = Some(CachedConfig {
            key: env_key,
            value: value.clone(),
        });
        value
    }

    fn from_env_key(env_key: &EnvKey) -> Result<Option<Self>, ()> {
        if env_key.is_unset() {
            return Ok(None);
        }
        let resource = https_url(env_key.resource.trim())
            .filter(|url| url.path() == "/mcp")
            .ok_or(())?;
        let issuer = env_key.issuer.trim().to_owned();
        https_url(&issuer).ok_or(())?;
        let introspection = https_url(env_key.introspection.trim()).ok_or(())?;
        let required_scopes = parse_scope_list(&env_key.scope, Some(DEFAULT_SCOPE))?;
        let write_scope = parse_optional_scope(&env_key.write_scope)?;
        let stateless_scope = parse_optional_scope(&env_key.stateless_scope)?;
        let cache_ttl_seconds = parse_cache_ttl(&env_key.cache_ttl_raw)?;
        if env_key.client_id.is_empty() || env_key.client_secret.is_empty() {
            return Err(());
        }
        Ok(Some(Self {
            resource,
            issuer,
            introspection,
            client_id: env_key.client_id.clone(),
            client_secret: env_key.client_secret.clone(),
            required_scopes,
            write_scope,
            stateless_scope,
            cache_ttl_seconds,
            client: introspection_client(&env_key.ca_file)?,
            cache: Mutex::new(HashMap::new()),
        }))
    }

    fn base_scope_header(&self) -> String {
        self.required_scopes.join(" ")
    }

    fn supported_scopes(&self) -> Vec<String> {
        let mut scopes = self.required_scopes.clone();
        for extra in [&self.write_scope, &self.stateless_scope]
            .into_iter()
            .flatten()
        {
            for token in extra.split_ascii_whitespace() {
                if !scopes.iter().any(|existing| existing == token) {
                    scopes.push(token.to_owned());
                }
            }
        }
        scopes
    }

    fn lookup_cached(&self, digest: &[u8; 32], now: u64) -> Option<Introspection> {
        if self.cache_ttl_seconds == 0 {
            return None;
        }
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match cache.get(digest) {
            Some(entry) if entry.cached_until > now => Some(entry.introspection.clone()),
            Some(_) => {
                cache.remove(digest);
                None
            }
            None => None,
        }
    }

    fn store_cached(&self, digest: [u8; 32], introspection: &Introspection, now: u64) {
        if self.cache_ttl_seconds == 0 || !introspection.active {
            return;
        }
        let Some(exp) = introspection.exp else {
            return;
        };
        if exp <= now {
            return;
        }
        let cached_until = exp.min(now.saturating_add(self.cache_ttl_seconds));
        if cached_until <= now {
            return;
        }
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cache.len() >= MAX_CACHE_ENTRIES {
            cache.retain(|_, entry| entry.cached_until > now);
            if cache.len() >= MAX_CACHE_ENTRIES {
                if let Some(oldest_key) = cache
                    .iter()
                    .min_by_key(|(_, entry)| entry.cached_until)
                    .map(|(key, _)| *key)
                {
                    cache.remove(&oldest_key);
                }
            }
        }
        cache.insert(
            digest,
            CachedIntrospection {
                introspection: introspection.clone(),
                cached_until,
            },
        );
    }

    async fn introspect(&self, token: &str) -> Result<Introspection, ()> {
        let encoded_client = utf8_percent_encode(&self.client_id, NON_ALPHANUMERIC).to_string();
        let encoded_secret = utf8_percent_encode(&self.client_secret, NON_ALPHANUMERIC).to_string();
        let encoded_token = utf8_percent_encode(token, NON_ALPHANUMERIC);
        let mut response = self
            .client
            .post(self.introspection.clone())
            .basic_auth(encoded_client, Some(encoded_secret))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(format!(
                "token={encoded_token}&token_type_hint=access_token"
            ))
            .send()
            .await
            .map_err(|error| {
                eprintln!(
                    "MCP OAuth introspection request failed: {:?}",
                    error.without_url()
                );
            })?;
        if response.status() != StatusCode::OK {
            eprintln!(
                "MCP OAuth introspection returned HTTP {}",
                response.status().as_u16()
            );
            return Err(());
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| ())? {
            if body.len().saturating_add(chunk.len()) > MAX_INTROSPECTION_BYTES {
                return Err(());
            }
            body.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&body)
            .map_err(|_| eprintln!("MCP OAuth introspection returned an invalid JSON response"))
    }

    fn documents(&self) -> Value {
        json!({
            "resource": self.resource.as_str(),
            "authorization_servers": [self.issuer.as_str()],
            "scopes_supported": self.supported_scopes(),
            "bearer_methods_supported": ["header"],
            "resource_name": "DeepSeek Infra MCP Tool Hub",
        })
    }

    fn challenge_with_scope(
        &self,
        status: StatusCode,
        error: Option<&str>,
        scope: &str,
    ) -> Response {
        let mut metadata_url = self.resource.clone();
        metadata_url.set_path(METADATA_PATH);
        let mut value = format!("Bearer resource_metadata=\"{metadata_url}\", scope=\"{scope}\"");
        if let Some(code) = error {
            value.push_str(&format!(", error=\"{code}\""));
        }
        let challenge = HeaderValue::from_str(&value).expect("validated URL and scope");
        (
            status,
            [
                (header::WWW_AUTHENTICATE, challenge),
                (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
            ],
            Json(json!({"error": error.unwrap_or("unauthorized")})),
        )
            .into_response()
    }

    fn challenge(&self, status: StatusCode, error: Option<&str>) -> Response {
        let base_scope = self.base_scope_header();
        self.challenge_with_scope(status, error, &base_scope)
    }

    fn evaluate(&self, result: Introspection, now: u64) -> Result<OAuthGrant, Denial> {
        let matches_resource = |audience: &Value| audience.as_str() == Some(self.resource.as_str());
        let audience_matches = matches_resource(&result.aud)
            || result
                .aud
                .as_array()
                .is_some_and(|audiences| audiences.iter().any(matches_resource));
        let Some(exp) = result.exp.filter(|expiration| *expiration > now) else {
            return Err(Denial::Token);
        };
        if !result.active
            || !audience_matches
            || result.iss.as_deref() != Some(self.issuer.as_str())
            || result.nbf.is_some_and(|not_before| not_before > now)
            || result
                .token_type
                .as_deref()
                .is_some_and(|kind| !kind.eq_ignore_ascii_case("bearer"))
        {
            return Err(Denial::Token);
        }
        let granted_scopes: HashSet<String> = result
            .scope
            .unwrap_or_default()
            .split_ascii_whitespace()
            .map(str::to_owned)
            .collect();
        if !self
            .required_scopes
            .iter()
            .all(|required| granted_scopes.contains(required))
        {
            return Err(Denial::Scope);
        }
        Ok(OAuthGrant {
            scopes: granted_scopes,
            subject: result.sub,
            expires_at: exp,
        })
    }

    async fn authorize(&self, headers: &HeaderMap) -> Result<OAuthGrant, Response> {
        if !crate::auth::public_host_allowed(headers) {
            return Err(StatusCode::FORBIDDEN.into_response());
        }
        let Some(token) = bearer(headers) else {
            return Err(self.challenge(StatusCode::UNAUTHORIZED, None));
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| unavailable())?
            .as_secs();
        let digest = token_digest(token);
        let (result, from_cache) = if let Some(cached) = self.lookup_cached(&digest, now) {
            (cached, true)
        } else {
            let fresh = self.introspect(token).await.map_err(|_| unavailable())?;
            (fresh, false)
        };
        let eval_copy = result.clone();
        match self.evaluate(eval_copy, now) {
            Ok(grant) => {
                if !from_cache {
                    self.store_cached(digest, &result, now);
                }
                Ok(grant)
            }
            Err(Denial::Token) => {
                Err(self.challenge(StatusCode::UNAUTHORIZED, Some("invalid_token")))
            }
            Err(Denial::Scope) => {
                Err(self.challenge(StatusCode::FORBIDDEN, Some("insufficient_scope")))
            }
        }
    }

    fn require_tool_scope(
        &self,
        grant: &OAuthGrant,
        tool_name: &str,
        is_mutating: bool,
    ) -> Result<(), Response> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(u64::MAX, |elapsed| elapsed.as_secs());
        if now >= grant.expires_at {
            return Err(self.challenge(StatusCode::UNAUTHORIZED, Some("invalid_token")));
        }
        if tool_name.starts_with("mcp__stateless__") {
            if let Some(required) = self.stateless_scope.as_deref() {
                if !grant.has_scope(required) {
                    return Err(self.challenge_with_scope(
                        StatusCode::FORBIDDEN,
                        Some("insufficient_scope"),
                        required,
                    ));
                }
            }
        }
        if is_mutating {
            if let Some(required) = self.write_scope.as_deref() {
                if !grant.has_scope(required) {
                    return Err(self.challenge_with_scope(
                        StatusCode::FORBIDDEN,
                        Some("insufficient_scope"),
                        required,
                    ));
                }
            }
        }
        Ok(())
    }

    fn status_json(&self) -> Value {
        let cache_entries = self.cache.lock().map(|guard| guard.len()).unwrap_or(0);
        json!({
            "enabled": true,
            "configured": true,
            "resource": self.resource.as_str(),
            "issuer": self.issuer.as_str(),
            "metadataPaths": [METADATA_PATH, ROOT_METADATA_PATH],
            "requiredScopes": self.required_scopes,
            "writeScope": self.write_scope,
            "statelessScope": self.stateless_scope,
            "scopesSupported": self.supported_scopes(),
            "cacheTtlSeconds": self.cache_ttl_seconds,
            "cacheEntries": cache_entries,
        })
    }
}

fn introspection_client(ca_file: &str) -> Result<Client, ()> {
    let mut builder = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(5));
    if !ca_file.is_empty() {
        let pem = std::fs::read(ca_file).map_err(|_| ())?;
        let roots = reqwest::Certificate::from_pem_bundle(&pem).map_err(|_| ())?;
        if roots.is_empty() {
            return Err(());
        }
        builder = builder.tls_built_in_root_certs(false);
        for root in roots {
            builder = builder.add_root_certificate(root);
        }
    }
    builder.build().map_err(|_| ())
}

enum Denial {
    Token,
    Scope,
}

#[derive(Clone, Deserialize)]
struct Introspection {
    active: bool,
    #[serde(default)]
    aud: Value,
    iss: Option<String>,
    sub: Option<String>,
    exp: Option<u64>,
    nbf: Option<u64>,
    scope: Option<String>,
    token_type: Option<String>,
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let first = values.next()?.to_str().ok()?;
    if values.next().is_some() {
        return None;
    }
    let (scheme, token) = first.split_once(' ')?;
    let token = token.trim_start_matches(' ');
    (scheme.eq_ignore_ascii_case("bearer")
        && (1..=8192).contains(&token.len())
        && token.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'+' | b'/' | b'=')
        }))
    .then_some(token)
}

fn unavailable() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({"error": "oauth_unavailable"})),
    )
        .into_response()
}

pub(crate) async fn authenticate(headers: &HeaderMap) -> Option<Result<OAuthGrant, Response>> {
    match Config::configured() {
        Ok(None) => None,
        Ok(Some(config)) => Some(config.authorize(headers).await),
        Err(()) => Some(Err(unavailable())),
    }
}

pub(crate) fn authorize_tool_call(
    grant: Option<&OAuthGrant>,
    tool_name: &str,
    is_mutating: bool,
) -> Result<(), Response> {
    let Some(grant) = grant else {
        return Ok(());
    };
    match Config::configured() {
        Ok(Some(config)) => config.require_tool_scope(grant, tool_name, is_mutating),
        Ok(None) => Ok(()),
        Err(()) => Err(unavailable()),
    }
}

pub(crate) async fn metadata() -> Response {
    match Config::configured() {
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Ok(Some(config)) => Json(config.documents()).into_response(),
        Err(()) => unavailable(),
    }
}

pub(crate) fn status_summary() -> Value {
    match Config::configured() {
        Ok(None) => json!({
            "enabled": false,
            "configured": false,
            "metadataPaths": [METADATA_PATH, ROOT_METADATA_PATH],
        }),
        Ok(Some(config)) => config.status_json(),
        Err(()) => json!({
            "enabled": true,
            "configured": false,
            "error": "invalid_oauth_configuration",
            "metadataPaths": [METADATA_PATH, ROOT_METADATA_PATH],
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, routing::post};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn introspection_binds_tokens_to_issuer_resource_and_scope() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let introspect = move |headers: HeaderMap, form: String| {
            let counter = counter.clone();
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                assert_eq!(headers[header::AUTHORIZATION], "Basic Y2xpZW50OnNlY3JldA==");
                let mut result = json!({
                    "active": true,
                    "sub": "user-1",
                    "aud": ["https://gateway.example/mcp"],
                    "iss": "https://identity.example",
                    "exp": SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() + 600,
                    "scope": "mcp:access",
                });
                if form.contains("token=otheraudience") {
                    result["aud"] = json!("https://another.example/mcp");
                }
                if form.contains("token=restricted") {
                    result["scope"] = json!("unrelated:access");
                }
                if form.contains("token=writer") {
                    result["scope"] = json!("mcp:access mcp:write mcp:stateless");
                }
                Json(result)
            }
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = Config {
            resource: Url::parse("https://gateway.example/mcp").unwrap(),
            issuer: "https://identity.example".into(),
            // Production config requires TLS. The test uses a loopback fixture.
            introspection: Url::parse(&format!(
                "http://{}/introspect",
                listener.local_addr().unwrap()
            ))
            .unwrap(),
            client_id: "client".into(),
            client_secret: "secret".into(),
            required_scopes: vec![DEFAULT_SCOPE.into()],
            write_scope: Some("mcp:write".into()),
            stateless_scope: Some("mcp:stateless".into()),
            cache_ttl_seconds: 30,
            client: introspection_client("").unwrap(),
            cache: Mutex::new(HashMap::new()),
        };
        assert!(https_url(config.introspection.as_str()).is_none());
        let docs = config.documents();
        assert_eq!(docs["authorization_servers"][0], "https://identity.example");
        assert_eq!(
            docs["scopes_supported"],
            json!(["mcp:access", "mcp:write", "mcp:stateless"])
        );
        let server = Router::new().route("/introspect", post(introspect));
        tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });

        let mut headers = HeaderMap::new();
        let missing = config.authorize(&headers).await.unwrap_err();
        assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);
        assert!(
            missing.headers()[header::WWW_AUTHENTICATE]
                .to_str()
                .unwrap()
                .contains("https://gateway.example/.well-known/oauth-protected-resource/mcp")
        );

        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer valid"),
        );
        let grant = config.authorize(&headers).await.unwrap();
        assert_eq!(grant.subject.as_deref(), Some("user-1"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Cached valid token avoids a second introspection round-trip.
        let cached_grant = config.authorize(&headers).await.unwrap();
        assert_eq!(cached_grant, grant);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Step-up scope enforcement rejects mutating/stateless calls without required scope.
        let write_denied = config
            .require_tool_scope(&grant, "create_pptx", true)
            .unwrap_err();
        assert_eq!(write_denied.status(), StatusCode::FORBIDDEN);
        assert!(
            write_denied.headers()[header::WWW_AUTHENTICATE]
                .to_str()
                .unwrap()
                .contains("scope=\"mcp:write\"")
        );
        let stateless_denied = config
            .require_tool_scope(&grant, "mcp__stateless__query_logs", false)
            .unwrap_err();
        assert_eq!(stateless_denied.status(), StatusCode::FORBIDDEN);
        assert!(
            stateless_denied.headers()[header::WWW_AUTHENTICATE]
                .to_str()
                .unwrap()
                .contains("scope=\"mcp:stateless\"")
        );

        // Writer token carries both base and step-up scopes.
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer writer"),
        );
        let writer_grant = config.authorize(&headers).await.unwrap();
        assert!(
            config
                .require_tool_scope(&writer_grant, "create_pptx", true)
                .is_ok()
        );
        assert!(
            config
                .require_tool_scope(&writer_grant, "mcp__stateless__query_logs", false)
                .is_ok()
        );

        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer otheraudience"),
        );
        let wrong_audience = config.authorize(&headers).await.unwrap_err();
        assert_eq!(wrong_audience.status(), StatusCode::UNAUTHORIZED);
        assert!(
            wrong_audience.headers()[header::WWW_AUTHENTICATE]
                .to_str()
                .unwrap()
                .contains("invalid_token")
        );

        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer restricted"),
        );
        let wrong_scope = config.authorize(&headers).await.unwrap_err();
        assert_eq!(wrong_scope.status(), StatusCode::FORBIDDEN);
        assert!(
            wrong_scope.headers()[header::WWW_AUTHENTICATE]
                .to_str()
                .unwrap()
                .contains("insufficient_scope")
        );
    }
}

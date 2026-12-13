//! OAuth protected resource for the MCP transport. The configured authorization
//! server makes token activity decisions; the gateway enforces its own audience and scope.

use std::sync::OnceLock;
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

pub(crate) const METADATA_PATH: &str = "/.well-known/oauth-protected-resource/mcp";
const DEFAULT_SCOPE: &str = "mcp:access";
const MAX_INTROSPECTION_BYTES: usize = 64 * 1024;

struct Config {
    resource: Url,
    issuer: String,
    introspection: Url,
    client_id: String,
    client_secret: String,
    scope: String,
    client: Client,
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

impl Config {
    fn configured() -> &'static Result<Option<Self>, ()> {
        static CONFIG: OnceLock<Result<Option<Config>, ()>> = OnceLock::new();
        CONFIG.get_or_init(Self::from_env)
    }

    fn from_env() -> Result<Option<Self>, ()> {
        let read = |key: &str| match std::env::var(key) {
            Ok(value) => Ok(value),
            Err(std::env::VarError::NotPresent) => Ok(String::new()),
            Err(std::env::VarError::NotUnicode(_)) => Err(()),
        };
        let resource = read("MCP_OAUTH_RESOURCE")?;
        let issuer = read("MCP_OAUTH_ISSUER")?;
        let introspection = read("MCP_OAUTH_INTROSPECTION_URL")?;
        let client_id = read("MCP_OAUTH_CLIENT_ID")?;
        let client_secret = read("MCP_OAUTH_CLIENT_SECRET")?;
        let scope = read("MCP_OAUTH_SCOPE")?;
        let ca_file = read("MCP_OAUTH_CA_FILE")?;
        if [
            &resource,
            &issuer,
            &introspection,
            &client_id,
            &client_secret,
            &scope,
            &ca_file,
        ]
        .into_iter()
        .all(String::is_empty)
        {
            return Ok(None);
        }
        let resource = https_url(resource.trim())
            .filter(|url| url.path() == "/mcp")
            .ok_or(())?;
        let issuer = issuer.trim().to_owned();
        https_url(&issuer).ok_or(())?;
        let introspection = https_url(introspection.trim()).ok_or(())?;
        let scope = if scope.is_empty() {
            DEFAULT_SCOPE.to_owned()
        } else {
            scope
        };
        if client_id.is_empty()
            || client_secret.is_empty()
            || !scope.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b':' | b'_' | b'-' | b'.' | b'/')
            })
        {
            return Err(());
        }
        Ok(Some(Self {
            resource,
            issuer,
            introspection,
            client_id,
            client_secret,
            scope,
            client: introspection_client(&ca_file)?,
        }))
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
            "scopes_supported": [self.scope],
            "bearer_methods_supported": ["header"],
            "resource_name": "DeepSeek Infra MCP Tool Hub",
        })
    }

    fn challenge(&self, status: StatusCode, error: Option<&str>) -> Response {
        let mut metadata_url = self.resource.clone();
        metadata_url.set_path(METADATA_PATH);
        let mut value = format!(
            "Bearer resource_metadata=\"{metadata_url}\", scope=\"{}\"",
            self.scope
        );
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

    fn evaluate(&self, result: Introspection, now: u64) -> Result<(), Denial> {
        let matches_resource = |audience: &Value| audience.as_str() == Some(self.resource.as_str());
        let audience_matches = matches_resource(&result.aud)
            || result
                .aud
                .as_array()
                .is_some_and(|audiences| audiences.iter().any(matches_resource));
        if !result.active
            || !audience_matches
            || result.iss.as_deref() != Some(self.issuer.as_str())
            || result.exp.is_none_or(|expiration| expiration <= now)
            || result.nbf.is_some_and(|not_before| not_before > now)
            || result
                .token_type
                .as_deref()
                .is_some_and(|kind| !kind.eq_ignore_ascii_case("bearer"))
        {
            return Err(Denial::Token);
        }
        if !result
            .scope
            .unwrap_or_default()
            .split_ascii_whitespace()
            .any(|scope| scope == self.scope)
        {
            return Err(Denial::Scope);
        }
        Ok(())
    }

    async fn authorize(&self, headers: &HeaderMap) -> Result<(), Response> {
        if !crate::auth::public_host_allowed(headers) {
            return Err(StatusCode::FORBIDDEN.into_response());
        }
        let Some(token) = bearer(headers) else {
            return Err(self.challenge(StatusCode::UNAUTHORIZED, None));
        };
        let result = self.introspect(token).await.map_err(|_| unavailable())?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| unavailable())?
            .as_secs();
        self.evaluate(result, now).map_err(|denial| match denial {
            Denial::Token => self.challenge(StatusCode::UNAUTHORIZED, Some("invalid_token")),
            Denial::Scope => self.challenge(StatusCode::FORBIDDEN, Some("insufficient_scope")),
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

#[derive(Deserialize)]
struct Introspection {
    active: bool,
    #[serde(default)]
    aud: Value,
    iss: Option<String>,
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

pub(crate) async fn authenticate(headers: &HeaderMap) -> Option<Result<(), Response>> {
    match Config::configured() {
        Ok(None) => None,
        Ok(Some(config)) => Some(config.authorize(headers).await),
        Err(()) => Some(Err(unavailable())),
    }
}

pub(crate) async fn metadata() -> Response {
    match Config::configured() {
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Ok(Some(config)) => Json(config.documents()).into_response(),
        Err(()) => unavailable(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, routing::post};

    #[tokio::test]
    async fn introspection_binds_tokens_to_issuer_resource_and_scope() {
        async fn introspect(headers: HeaderMap, form: String) -> Json<Value> {
            assert_eq!(headers[header::AUTHORIZATION], "Basic Y2xpZW50OnNlY3JldA==");
            let mut result = json!({
                "active": true,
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
            Json(result)
        }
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
            scope: DEFAULT_SCOPE.into(),
            client: introspection_client("").unwrap(),
        };
        assert!(https_url(config.introspection.as_str()).is_none());
        assert_eq!(
            config.documents()["authorization_servers"][0],
            "https://identity.example"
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
        assert!(config.authorize(&headers).await.is_ok());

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

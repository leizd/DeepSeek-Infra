//! Axum HTTP/HTTPS router and streaming transport layer for the native
//! Rust Federation Node (`federation/v1/*`).

use std::collections::HashMap;
use std::io::{self, BufReader, Cursor, Seek, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::{Arc, Mutex};

use deepseek_gateway::axum::body::{Body, Bytes};
use deepseek_gateway::axum::extract::{
    ConnectInfo, DefaultBodyLimit, Path as AxumPath, Query, Request, State,
};
use deepseek_gateway::axum::http::{
    HeaderMap, HeaderValue, Request as HttpRequest, StatusCode, header,
};
use deepseek_gateway::axum::middleware::{self, Next};
use deepseek_gateway::axum::response::{IntoResponse, Response};
use deepseek_gateway::axum::routing::{get, post, put};
use deepseek_gateway::axum::{Json, Router};
use deepseek_gateway::tower::ServiceExt as _;
use futures_util::StreamExt as _;
use hyper::body::Incoming;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder as HyperAutoBuilder;
use hyper_util::service::TowerToHyperService;
use rustls::ServerConfig;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use serde_json::{Value, json};
use tempfile::NamedTempFile;
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

use super::{FederationNode, FederationNodeError, constant_time_eq};

pub const MAX_FEDERATION_JSON_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_FEDERATION_COMPONENT_BYTES: u64 = 512 * 1024 * 1024;
pub const OPERATOR_TOKEN_HEADER: &str = "X-Federation-Operator-Token";

#[derive(Clone)]
pub struct FederationHttpState {
    pub node: Arc<Mutex<FederationNode>>,
    pub operator_token: Arc<String>,
}

pub fn create_federation_router(
    node: FederationNode,
    operator_token: &str,
) -> Result<Router, FederationNodeError> {
    if operator_token.len() < 16 {
        return Err(FederationNodeError::new(
            "FEDERATION_OPERATOR_TOKEN_INVALID",
        ));
    }
    let state = FederationHttpState {
        node: Arc::new(Mutex::new(node)),
        operator_token: Arc::new(operator_token.to_string()),
    };

    let json_routes = Router::new()
        .route("/federation/v1/health", get(health_handler))
        .route("/federation/v1/peer/readiness", post(readiness_handler))
        .route(
            "/federation/v1/peer/challenges/respond",
            post(respond_challenge_handler),
        )
        .route(
            "/federation/v1/peer/ingress-grants",
            post(issue_ingress_grant_handler),
        )
        .route(
            "/federation/v1/peer/transfers/:transfer_id/declaration",
            post(declare_replica_handler),
        )
        .route(
            "/federation/v1/peer/transfers/:transfer_id",
            get(reconcile_transfer_handler),
        )
        .route(
            "/federation/v1/peer/transfers/:transfer_id/commit",
            post(commit_replica_handler),
        )
        .route(
            "/federation/v1/operator/challenges",
            post(issue_challenge_handler),
        )
        .route(
            "/federation/v1/operator/challenges/verify",
            post(verify_challenge_handler),
        )
        .route(
            "/federation/v1/operator/readiness/verify",
            post(verify_readiness_handler),
        )
        .route(
            "/federation/v1/operator/transfers",
            post(propose_transfer_handler),
        )
        .route(
            "/federation/v1/operator/ingress-grants/verify",
            post(verify_ingress_grant_handler),
        )
        .route(
            "/federation/v1/operator/transfers/:transfer_id/remote-verifying",
            post(mark_remote_verifying_handler),
        )
        .route(
            "/federation/v1/operator/transfers/:transfer_id/replica-attestations/verify",
            post(verify_replica_attestation_handler),
        )
        .route(
            "/federation/v1/operator/transfers/:transfer_id/dr-drills",
            post(run_dr_drill_handler),
        )
        .route(
            "/federation/v1/operator/transfers/:transfer_id/dr-attestations/verify",
            post(verify_dr_attestation_handler),
        )
        .layer(DefaultBodyLimit::max(MAX_FEDERATION_JSON_BYTES));

    let stream_route = Router::new()
        .route(
            "/federation/v1/peer/transfers/:transfer_id/components/:component_digest",
            put(receive_component_handler),
        )
        .layer(DefaultBodyLimit::disable());

    Ok(Router::new()
        .merge(json_routes)
        .merge(stream_route)
        .layer(middleware::from_fn(security_headers_middleware))
        .with_state(state))
}

async fn security_headers_middleware(req: Request, next: Next) -> Response {
    let mut resp = next.run(req).await;
    let headers = resp.headers_mut();
    headers.insert(
        header::HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::HeaderName::from_static("referrer-policy"),
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::HeaderName::from_static("x-frame-options"),
        HeaderValue::from_static("DENY"),
    );
    headers.insert(
        header::HeaderName::from_static("content-security-policy"),
        HeaderValue::from_static(
            "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: http: https:; font-src 'self'; connect-src 'self'; object-src 'none'; base-uri 'self'; frame-ancestors 'none'",
        ),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

pub fn load_tls_acceptor(
    cert_path: &Path,
    key_path: &Path,
) -> Result<TlsAcceptor, FederationNodeError> {
    let cert_bytes = fs_read_pem(cert_path, "FEDERATION_NODE_TLS_CONFIG_INVALID")?;
    let key_bytes = fs_read_pem(key_path, "FEDERATION_NODE_TLS_CONFIG_INVALID")?;
    let mut cert_reader = BufReader::new(Cursor::new(cert_bytes));
    let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut cert_reader)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| FederationNodeError::new("FEDERATION_NODE_TLS_CONFIG_INVALID"))?;
    if certs.is_empty() {
        return Err(FederationNodeError::new(
            "FEDERATION_NODE_TLS_CONFIG_INVALID",
        ));
    }
    let mut key_reader = BufReader::new(Cursor::new(key_bytes));
    let key: PrivateKeyDer<'static> = rustls_pemfile::private_key(&mut key_reader)
        .map_err(|_| FederationNodeError::new("FEDERATION_NODE_TLS_CONFIG_INVALID"))?
        .ok_or_else(|| FederationNodeError::new("FEDERATION_NODE_TLS_CONFIG_INVALID"))?;

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| FederationNodeError::new("FEDERATION_NODE_TLS_CONFIG_INVALID"))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|_| FederationNodeError::new("FEDERATION_NODE_TLS_CONFIG_INVALID"))?;
    Ok(TlsAcceptor::from(Arc::new(config)))
}

fn fs_read_pem(path: &Path, code: &str) -> Result<Vec<u8>, FederationNodeError> {
    std::fs::read(path).map_err(|e| FederationNodeError::with_message(code, e.to_string()))
}

pub async fn serve_federation_listener(
    listener: TcpListener,
    router: Router,
    tls_acceptor: Option<TlsAcceptor>,
) -> io::Result<()> {
    if let Some(acceptor) = tls_acceptor {
        loop {
            let (stream, remote_addr) = match listener.accept().await {
                Ok(pair) => pair,
                Err(_) => continue,
            };
            let _ = stream.set_nodelay(true);
            let acceptor = acceptor.clone();
            let app = router.clone();
            tokio::spawn(async move {
                let Ok(tls_stream) = acceptor.accept(stream).await else {
                    return;
                };
                let svc = app.map_request(move |mut req: HttpRequest<Incoming>| {
                    req.extensions_mut().insert(ConnectInfo(remote_addr));
                    req.map(Body::new)
                });
                let hyper_svc = TowerToHyperService::new(svc);
                let _ = HyperAutoBuilder::new(TokioExecutor::new())
                    .serve_connection_with_upgrades(TokioIo::new(tls_stream), hyper_svc)
                    .await;
            });
        }
    } else {
        deepseek_gateway::axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
    }
}

fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

fn require_operator(
    remote: Option<&ConnectInfo<SocketAddr>>,
    headers: &HeaderMap,
    expected_token: &str,
) -> Result<(), FederationNodeError> {
    let loopback = remote.is_some_and(|ConnectInfo(addr)| is_loopback_ip(addr.ip()));
    if !loopback {
        return Err(FederationNodeError::with_status(
            "FEDERATION_OPERATOR_LOOPBACK_REQUIRED",
            403,
        ));
    }
    let supplied = headers
        .get(OPERATOR_TOKEN_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if supplied.is_empty() || !constant_time_eq(supplied.as_bytes(), expected_token.as_bytes()) {
        return Err(FederationNodeError::with_status(
            "FEDERATION_OPERATOR_AUTH_REQUIRED",
            401,
        ));
    }
    Ok(())
}

fn parse_content_length_header(headers: &HeaderMap) -> Result<Option<u64>, FederationNodeError> {
    let Some(raw) = headers.get(header::CONTENT_LENGTH) else {
        return Ok(None);
    };
    let s = raw
        .to_str()
        .map_err(|_| FederationNodeError::with_status("invalid_payload", 400))?;
    let val = s
        .trim()
        .parse::<u64>()
        .map_err(|_| FederationNodeError::with_status("invalid_payload", 400))?;
    Ok(Some(val))
}

fn parse_json_object_body(
    headers: &HeaderMap,
    bytes: &Bytes,
) -> Result<Value, FederationNodeError> {
    if let Some(cl) = parse_content_length_header(headers)? {
        if cl == 0 {
            return Err(FederationNodeError::with_status("invalid_payload", 400));
        }
        if cl as usize > MAX_FEDERATION_JSON_BYTES {
            return Err(FederationNodeError::with_status("upload_too_large", 413));
        }
    }
    if bytes.is_empty() {
        return Err(FederationNodeError::with_status("invalid_payload", 400));
    }
    if bytes.len() > MAX_FEDERATION_JSON_BYTES {
        return Err(FederationNodeError::with_status("upload_too_large", 413));
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|_| FederationNodeError::with_status("invalid_payload", 400))?;
    let val: Value = serde_json::from_str(text)
        .map_err(|_| FederationNodeError::with_status("invalid_payload", 400))?;
    if !val.is_object() {
        return Err(FederationNodeError::with_status("invalid_payload", 400));
    }
    Ok(val)
}

fn json_ok(val: Value) -> Response {
    (StatusCode::OK, Json(val)).into_response()
}

fn err_response(err: FederationNodeError) -> Response {
    let status = StatusCode::from_u16(err.http_status()).unwrap_or(StatusCode::CONFLICT);
    (status, Json(json!({"error": err.code, "code": err.code}))).into_response()
}

async fn run_node_task<F>(node: Arc<Mutex<FederationNode>>, op: F) -> Response
where
    F: FnOnce(&FederationNode) -> Result<Value, FederationNodeError> + Send + 'static,
{
    let joined = tokio::task::spawn_blocking(move || {
        let guard = node.lock().unwrap_or_else(|p| p.into_inner());
        op(&guard)
    })
    .await;
    match joined {
        Ok(Ok(val)) => json_ok(val),
        Ok(Err(err)) => err_response(err),
        Err(_) => err_response(FederationNodeError::with_status("internal", 500)),
    }
}

async fn health_handler(State(st): State<FederationHttpState>) -> Response {
    run_node_task(st.node, |n| Ok(n.health())).await
}

async fn readiness_handler(
    State(st): State<FederationHttpState>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    if let Err(err) = parse_json_object_body(&headers, &bytes) {
        return err_response(err);
    }
    run_node_task(st.node, |n| n.issue_readiness()).await
}

async fn respond_challenge_handler(
    State(st): State<FederationHttpState>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    let body = match parse_json_object_body(&headers, &bytes) {
        Ok(v) => v,
        Err(err) => return err_response(err),
    };
    run_node_task(st.node, move |n| n.respond_challenge(&body)).await
}

async fn issue_ingress_grant_handler(
    State(st): State<FederationHttpState>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    let body = match parse_json_object_body(&headers, &bytes) {
        Ok(v) => v,
        Err(err) => return err_response(err),
    };
    run_node_task(st.node, move |n| n.issue_ingress_grant(&body)).await
}

async fn declare_replica_handler(
    State(st): State<FederationHttpState>,
    AxumPath(transfer_id): AxumPath<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    let body = match parse_json_object_body(&headers, &bytes) {
        Ok(v) => v,
        Err(err) => return err_response(err),
    };
    run_node_task(st.node, move |n| n.declare_replica(&transfer_id, &body)).await
}

async fn receive_component_handler(
    State(st): State<FederationHttpState>,
    AxumPath((transfer_id, component_digest)): AxumPath<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let grant_id = query.get("grantId").cloned().unwrap_or_default();
    let write_id = query.get("writeId").cloned().unwrap_or_default();
    let tid_lookup = transfer_id.clone();
    let dig_lookup = component_digest.clone();
    let gid_lookup = grant_id.clone();
    let node_ref = st.node.clone();
    let size_res = tokio::task::spawn_blocking(move || {
        let guard = node_ref.lock().unwrap_or_else(|p| p.into_inner());
        guard.expected_component_size(&tid_lookup, &dig_lookup, &gid_lookup)
    })
    .await;
    let expected_size = match size_res {
        Ok(Ok(sz)) => sz,
        Ok(Err(err)) => return err_response(err),
        Err(_) => return err_response(FederationNodeError::with_status("internal", 500)),
    };
    if expected_size == 0 || expected_size > MAX_FEDERATION_COMPONENT_BYTES {
        return err_response(FederationNodeError::with_status(
            "FEDERATION_COMPONENT_TOO_LARGE",
            413,
        ));
    }
    let content_length = match parse_content_length_header(&headers) {
        Ok(Some(len)) => len,
        Ok(None) => 0,
        Err(err) => return err_response(err),
    };
    if content_length != expected_size {
        return err_response(FederationNodeError::new(
            "FEDERATION_COMPONENT_LENGTH_MISMATCH",
        ));
    }

    let mut tmp = match NamedTempFile::new() {
        Ok(f) => f,
        Err(_) => return err_response(FederationNodeError::with_status("internal", 500)),
    };
    let mut stream = body.into_data_stream();
    let mut observed: u64 = 0;
    while let Some(chunk_res) = stream.next().await {
        let Ok(chunk) = chunk_res else {
            return err_response(FederationNodeError::new(
                "FEDERATION_REPLICA_COMPONENT_STREAM_INVALID",
            ));
        };
        observed = observed.saturating_add(chunk.len() as u64);
        if observed > expected_size {
            return err_response(FederationNodeError::new(
                "FEDERATION_COMPONENT_LENGTH_MISMATCH",
            ));
        }
        if tmp.write_all(&chunk).is_err() {
            return err_response(FederationNodeError::new(
                "FEDERATION_REPLICA_STAGING_INVALID",
            ));
        }
    }
    if observed != expected_size {
        return err_response(FederationNodeError::new(
            "FEDERATION_COMPONENT_LENGTH_MISMATCH",
        ));
    }
    if tmp.flush().is_err() || tmp.rewind().is_err() {
        return err_response(FederationNodeError::new(
            "FEDERATION_REPLICA_STAGING_INVALID",
        ));
    }

    run_node_task(st.node, move |n| {
        n.receive_component_reader(&transfer_id, &component_digest, &grant_id, &write_id, tmp)
    })
    .await
}

async fn reconcile_transfer_handler(
    State(st): State<FederationHttpState>,
    AxumPath(transfer_id): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let grant_id = query.get("grantId").cloned().unwrap_or_default();
    run_node_task(st.node, move |n| {
        n.reconcile_transfer(&transfer_id, &grant_id)
    })
    .await
}

async fn commit_replica_handler(
    State(st): State<FederationHttpState>,
    AxumPath(transfer_id): AxumPath<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    let body = match parse_json_object_body(&headers, &bytes) {
        Ok(v) => v,
        Err(err) => return err_response(err),
    };
    run_node_task(st.node, move |n| n.commit_replica(&transfer_id, &body)).await
}

async fn issue_challenge_handler(
    State(st): State<FederationHttpState>,
    remote: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    if let Err(err) = require_operator(remote.as_ref(), &headers, &st.operator_token) {
        return err_response(err);
    }
    let body = match parse_json_object_body(&headers, &bytes) {
        Ok(v) => v,
        Err(err) => return err_response(err),
    };
    run_node_task(st.node, move |n| n.issue_challenge(&body)).await
}

async fn verify_challenge_handler(
    State(st): State<FederationHttpState>,
    remote: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    if let Err(err) = require_operator(remote.as_ref(), &headers, &st.operator_token) {
        return err_response(err);
    }
    let body = match parse_json_object_body(&headers, &bytes) {
        Ok(v) => v,
        Err(err) => return err_response(err),
    };
    run_node_task(st.node, move |n| n.verify_challenge(&body)).await
}

async fn verify_readiness_handler(
    State(st): State<FederationHttpState>,
    remote: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    if let Err(err) = require_operator(remote.as_ref(), &headers, &st.operator_token) {
        return err_response(err);
    }
    let body = match parse_json_object_body(&headers, &bytes) {
        Ok(v) => v,
        Err(err) => return err_response(err),
    };
    run_node_task(st.node, move |n| n.verify_readiness(&body)).await
}

async fn propose_transfer_handler(
    State(st): State<FederationHttpState>,
    remote: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    if let Err(err) = require_operator(remote.as_ref(), &headers, &st.operator_token) {
        return err_response(err);
    }
    let body = match parse_json_object_body(&headers, &bytes) {
        Ok(v) => v,
        Err(err) => return err_response(err),
    };
    run_node_task(st.node, move |n| n.propose_transfer(&body)).await
}

async fn verify_ingress_grant_handler(
    State(st): State<FederationHttpState>,
    remote: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    if let Err(err) = require_operator(remote.as_ref(), &headers, &st.operator_token) {
        return err_response(err);
    }
    let body = match parse_json_object_body(&headers, &bytes) {
        Ok(v) => v,
        Err(err) => return err_response(err),
    };
    run_node_task(st.node, move |n| n.verify_ingress_grant(&body)).await
}

async fn mark_remote_verifying_handler(
    State(st): State<FederationHttpState>,
    remote: Option<ConnectInfo<SocketAddr>>,
    AxumPath(transfer_id): AxumPath<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    if let Err(err) = require_operator(remote.as_ref(), &headers, &st.operator_token) {
        return err_response(err);
    }
    let body = match parse_json_object_body(&headers, &bytes) {
        Ok(v) => v,
        Err(err) => return err_response(err),
    };
    run_node_task(st.node, move |n| {
        n.mark_remote_verifying(&transfer_id, &body)
    })
    .await
}

async fn verify_replica_attestation_handler(
    State(st): State<FederationHttpState>,
    remote: Option<ConnectInfo<SocketAddr>>,
    AxumPath(transfer_id): AxumPath<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    if let Err(err) = require_operator(remote.as_ref(), &headers, &st.operator_token) {
        return err_response(err);
    }
    let body = match parse_json_object_body(&headers, &bytes) {
        Ok(v) => v,
        Err(err) => return err_response(err),
    };
    run_node_task(st.node, move |n| {
        n.verify_replica_attestation(&transfer_id, &body)
    })
    .await
}

async fn run_dr_drill_handler(
    State(st): State<FederationHttpState>,
    remote: Option<ConnectInfo<SocketAddr>>,
    AxumPath(transfer_id): AxumPath<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    if let Err(err) = require_operator(remote.as_ref(), &headers, &st.operator_token) {
        return err_response(err);
    }
    let body = match parse_json_object_body(&headers, &bytes) {
        Ok(v) => v,
        Err(err) => return err_response(err),
    };
    run_node_task(st.node, move |n| n.run_dr_drill(&transfer_id, &body)).await
}

async fn verify_dr_attestation_handler(
    State(st): State<FederationHttpState>,
    remote: Option<ConnectInfo<SocketAddr>>,
    AxumPath(transfer_id): AxumPath<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    if let Err(err) = require_operator(remote.as_ref(), &headers, &st.operator_token) {
        return err_response(err);
    }
    let body = match parse_json_object_body(&headers, &bytes) {
        Ok(v) => v,
        Err(err) => return err_response(err),
    };
    run_node_task(st.node, move |n| {
        n.verify_dr_attestation(&transfer_id, &body)
    })
    .await
}

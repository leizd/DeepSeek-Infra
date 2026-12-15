//! The browser engine client: the gateway's implementation of the policy crate's
//! [`deepseek_policy::browser_engine::BrowserEngine`] seam.
//!
//! # Why there is a worker thread
//!
//! Two shapes meet here and neither can move:
//!
//! - The policy crate is **synchronous**. Its `browser_*` branch runs inside
//!   `spawn_blocking`, alongside the data branches that take OS file locks, so the
//!   seam it declares is a blocking call.
//! - The engine is reached over **tonic**, which is asynchronous, and the generated
//!   client owns a `Channel` that wants a runtime.
//!
//! So this type owns one dedicated OS thread with its own single-threaded runtime,
//! holds the generated gRPC client there, and answers blocking calls over a channel.
//! That is the same bridge `fetch_provider` uses for the opposite reason (a blocking
//! HTTP client on an async runtime); here the blocking side is the caller.
//!
//! # What is deliberately not here
//!
//! No retry, no reconnect loop, no connection pool: the engine is a loopback sidecar
//! and a call that fails is a call that failed. `Status` is probed once at
//! construction, and a deployment whose engine is absent gets the static controller
//! rather than a retry storm.
//!
//! # Fences
//!
//! Every request carries the `ActionFence` the policy crate built from the tool
//! call. This client never invents an epoch and never advances one: a worker must not
//! promote itself because a caller sent a larger number.

use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use deepseek_policy::browser_engine::{
    AnnotatedViewOutcome, AxTreeOutcome, BrowserEngine, EngineAction, EngineDownload, EngineError,
    EngineFence, EngineLink, EngineOutcome, EngineRequest, EngineStatus,
};
use deepseek_policy::computer_use::{AxNode, SomElement, ViewportBox};
use deepseek_protocol::generated::deepseek::browser::v1::{
    AccessibilityNode as ProtoAxNode, AccessibilityTreeRequest,
    AnnotatedElement as ProtoSomElement, AnnotatedViewRequest, CloseSessionRequest,
    CoordinateClickRequest, DownloadRequest, MouseButton, OpenUrlRequest, PressKeyRequest,
    ReadPageRequest, RefActionRequest, ScreenshotRequest, ScrollRequest, SelectRequest,
    SelectorRequest, SessionRequest, StatusRequest, TypeRefRequest, TypeTextRequest,
    ViewportBox as ProtoViewportBox, WaitForSelectorRequest,
    browser_engine_client::BrowserEngineClient,
};
use deepseek_protocol::generated::deepseek::common::v1::ActionFence;
use tokio::sync::oneshot;

/// The sidecar's default loopback address, matching `deepseek-browser`'s `main`.
pub const DEFAULT_ENGINE_ADDR: &str = "http://127.0.0.1:50053";
/// Where a deployment points the gateway at its engine.
pub const ENGINE_ADDR_ENV: &str = "DEEPSEEK_BROWSER_ENGINE_ADDR";

/// One job for the worker thread: it runs on the worker's own runtime and delivers
/// its answer over its own typed oneshot channel.
type Job = Box<
    dyn FnOnce(&mut BrowserEngineClient<tonic::transport::Channel>, &mut tokio::runtime::Runtime)
        + Send,
>;

/// The engine, reached over gRPC from a dedicated runtime thread.
pub struct GrpcBrowserEngine {
    jobs: Mutex<Option<Sender<Job>>>,
    status: EngineStatus,
}

impl GrpcBrowserEngine {
    /// Connect to `addr` and probe `Status`.
    ///
    /// Returns `None` when no engine answers — the deployment that has no browser,
    /// which the policy crate reports as `playwright_available() == false` and
    /// serves with the static controller.
    ///
    /// The worker owns runtime construction, connection and the initial probe.
    /// Chat assembly may call this from an async context without nesting runtimes
    /// or silently disabling an existing sidecar. Initialisation is bounded;
    /// action deadlines and the caller's fences retain their existing semantics.
    pub fn connect(addr: &str) -> Option<Arc<Self>> {
        let endpoint = tonic::transport::Endpoint::from_shared(addr.to_string())
            .ok()?
            .connect_timeout(Duration::from_secs(2));
        let (initialised, status_receiver) = std::sync::mpsc::sync_channel(1);
        let (sender, receiver) = std::sync::mpsc::channel::<Job>();
        let handle = std::thread::Builder::new()
            .name("deepseek-browser-engine".to_string())
            .spawn(move || {
                let Ok(mut runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                let Ok(channel) = runtime.block_on(endpoint.connect()) else {
                    return;
                };
                let mut client = BrowserEngineClient::new(channel);
                // Publish only the status measured over the actual RPC. A deadline
                // is unavailable, never an inferred successful browser launch.
                let probe = runtime.block_on(async {
                    tokio::time::timeout(
                        Duration::from_secs(2),
                        client.status(StatusRequest {
                            fence: Some(proto_fence(&EngineFence::for_request("engine-status", 1))),
                        }),
                    )
                    .await
                });
                let status = match probe {
                    Ok(Ok(response)) => {
                        let response = response.into_inner();
                        EngineStatus {
                            available: response.available,
                            engine_kind: response.engine_kind,
                            chromium_revision: response.chromium_revision,
                            reason: response.reason,
                            sandbox_mode: response.sandbox_mode,
                            sandbox_enforced: response.sandbox_enforced,
                            container_detected: response.container_detected,
                            userns_available: response.userns_available,
                            dev_shm_disabled: response.dev_shm_disabled,
                        }
                    }
                    Ok(Err(status)) => EngineStatus {
                        reason: format!("the browser engine refused Status: {}", status.message()),
                        ..Default::default()
                    },
                    Err(_) => EngineStatus {
                        reason: "the browser engine Status probe timed out".to_string(),
                        ..Default::default()
                    },
                };
                if initialised.send(status).is_err() {
                    return;
                }
                // The receiver ends when the sender is dropped, which is when this
                // process stops holding the engine.
                while let Ok(job) = receiver.recv() {
                    job(&mut client, &mut runtime);
                }
            })
            .ok()?;
        let status = status_receiver.recv_timeout(Duration::from_secs(5)).ok()?;
        // The thread is detached on purpose: it owns no state a caller can observe
        // except through the channel, and it exits when that channel closes.
        drop(handle);

        Some(Arc::new(Self {
            jobs: Mutex::new(Some(sender)),
            status,
        }))
    }

    /// Connect from the server environment, defaulting to the sidecar's loopback
    /// address when the variable is unset.
    pub fn from_env() -> Option<Arc<Self>> {
        let addr = std::env::var(ENGINE_ADDR_ENV)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| DEFAULT_ENGINE_ADDR.to_string());
        Self::connect(&addr)
    }

    /// Run one typed job on the worker thread and block for its answer.
    fn dispatch_typed<T, F>(&self, work: F) -> Result<T, EngineError>
    where
        T: Send + 'static,
        F: FnOnce(
                &mut BrowserEngineClient<tonic::transport::Channel>,
                &mut tokio::runtime::Runtime,
            ) -> Result<T, EngineError>
            + Send
            + 'static,
    {
        let (reply, receiver) = oneshot::channel::<Result<T, EngineError>>();
        {
            let guard = self
                .jobs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(jobs) = guard.as_ref() else {
                return Err(EngineError::new(
                    deepseek_policy::browser_engine::ENGINE_NOT_CONFIGURED,
                    "the browser engine worker is not running",
                ));
            };
            let boxed: Job = Box::new(move |client, runtime| {
                let outcome = work(client, runtime);
                let _ = reply.send(outcome);
            });
            if jobs.send(boxed).is_err() {
                return Err(EngineError::new(
                    deepseek_policy::browser_engine::ENGINE_NOT_CONFIGURED,
                    "the browser engine worker stopped",
                ));
            }
        }
        receiver.blocking_recv().unwrap_or_else(|_| {
            Err(EngineError::new(
                deepseek_policy::browser_engine::ENGINE_NOT_CONFIGURED,
                "the browser engine worker dropped the call",
            ))
        })
    }
}

impl Drop for GrpcBrowserEngine {
    fn drop(&mut self) {
        // Closing the channel is what stops the worker thread.
        let _ = self
            .jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }
}

fn proto_fence(fence: &EngineFence) -> ActionFence {
    ActionFence {
        action_id: fence.action_id.clone(),
        execution_epoch: fence.execution_epoch,
    }
}

fn proto_viewport_box(value: Option<ProtoViewportBox>) -> Option<ViewportBox> {
    value.map(|b| ViewportBox {
        x: b.x,
        y: b.y,
        width: b.width,
        height: b.height,
    })
}

fn ax_nodes_from(nodes: Vec<ProtoAxNode>) -> Vec<AxNode> {
    nodes
        .into_iter()
        .map(|node| AxNode {
            ref_id: node.ref_id,
            role: node.role,
            name: node.name,
            value: node.value,
            description: node.description,
            backend_dom_node_id: node.backend_dom_node_id,
            focusable: node.focusable,
            focused: node.focused,
            disabled: node.disabled,
            bounds: proto_viewport_box(node.bounds),
            child_refs: node.child_refs,
            depth: node.depth,
        })
        .collect()
}

fn som_elements_from(elements: Vec<ProtoSomElement>) -> Vec<SomElement> {
    elements
        .into_iter()
        .map(|el| SomElement {
            mark_id: el.mark_id,
            ref_id: el.ref_id,
            tag: el.tag,
            role: el.role,
            name: el.name,
            selector: el.selector,
            href: el.href,
            input_type: el.input_type,
            bounds: proto_viewport_box(el.bounds).unwrap_or_default(),
            interactive: el.interactive,
        })
        .collect()
}

/// Map a tonic status onto the policy crate's engine error, keeping the code the
/// sidecar put in the metadata.
fn engine_error(status: tonic::Status) -> EngineError {
    let code = status
        .metadata()
        .get("deepseek-error-code")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_else(|| match status.code() {
            tonic::Code::InvalidArgument => deepseek_policy::app_error::codes::INVALID_PAYLOAD,
            tonic::Code::NotFound => deepseek_policy::browser_engine::ENGINE_SESSION_NOT_FOUND,
            tonic::Code::DeadlineExceeded => deepseek_policy::app_error::codes::UPSTREAM_TIMEOUT,
            _ => deepseek_policy::app_error::codes::INTERNAL,
        })
        .to_string();
    EngineError::new(code, status.message().to_string())
}

/// The `ErrorDetail` a successful envelope carries when the *action* failed, which
/// is how the sidecar reports "the element is not there" without failing the call.
fn action_error(
    error: Option<deepseek_protocol::generated::deepseek::common::v1::ErrorDetail>,
) -> Result<(), EngineError> {
    match error {
        None => Ok(()),
        Some(detail) => Err(EngineError::new(detail.code, detail.message)),
    }
}

fn outcome_from_page(
    page: deepseek_protocol::generated::deepseek::browser::v1::Page,
    engine_kind: &str,
) -> EngineOutcome {
    EngineOutcome {
        engine_kind: engine_kind.to_string(),
        url: page.url,
        title: page.title,
        text: page.text,
        html: page.html,
        selector: page.selector,
        ..Default::default()
    }
}

fn links_from(
    links: Vec<deepseek_protocol::generated::deepseek::browser::v1::Link>,
) -> Vec<EngineLink> {
    links
        .into_iter()
        .map(|link| EngineLink {
            href: link.href,
            text: link.text,
            title: link.title,
        })
        .collect()
}

impl BrowserEngine for GrpcBrowserEngine {
    fn status(&self, _fence: &EngineFence) -> Result<EngineStatus, EngineError> {
        // Measured once at construction, on the worker's own runtime. Re-probing per
        // call would make every `browser_*` action pay a round trip to learn what the
        // gateway already knows.
        Ok(self.status.clone())
    }

    fn execute(
        &self,
        fence: &EngineFence,
        request: &EngineRequest,
    ) -> Result<EngineOutcome, EngineError> {
        let engine_fence = fence.clone();
        let request = request.clone();
        self.dispatch_typed(move |client, runtime| {
            runtime.block_on(async move {
                let proto_fence = Some(proto_fence(&engine_fence));
                let session_id = request.session_id.clone();
                match request.action {
                    EngineAction::Status => {
                        let response = client
                            .status(StatusRequest { fence: proto_fence })
                            .await
                            .map_err(engine_error)?
                            .into_inner();
                        action_error(response.error)?;
                        Ok(EngineOutcome {
                            engine_kind: response.engine_kind,
                            ..Default::default()
                        })
                    }
                    EngineAction::OpenUrl => {
                        let response = client
                            .open_url(OpenUrlRequest {
                                fence: proto_fence,
                                session_id,
                                url: request.url.clone(),
                            })
                            .await
                            .map_err(engine_error)?
                            .into_inner();
                        action_error(response.error)?;
                        let page = response.page.ok_or_else(|| {
                            EngineError::new(
                                deepseek_policy::app_error::codes::INTERNAL,
                                "the engine answered OpenUrl with no page",
                            )
                        })?;
                        Ok(outcome_from_page(
                            page,
                            deepseek_policy::browser_engine::ENGINE_KIND_CDP,
                        ))
                    }
                    EngineAction::ReadPage => {
                        let response = client
                            .read_page(ReadPageRequest {
                                fence: proto_fence,
                                session_id,
                                selector: request.selector.clone(),
                            })
                            .await
                            .map_err(engine_error)?
                            .into_inner();
                        action_error(response.error)?;
                        let page = response.page.ok_or_else(|| {
                            EngineError::new(
                                deepseek_policy::app_error::codes::INTERNAL,
                                "the engine answered ReadPage with no page",
                            )
                        })?;
                        Ok(outcome_from_page(
                            page,
                            deepseek_policy::browser_engine::ENGINE_KIND_CDP,
                        ))
                    }
                    EngineAction::ExtractLinks => {
                        let response = client
                            .extract_links(SessionRequest {
                                fence: proto_fence,
                                session_id,
                            })
                            .await
                            .map_err(engine_error)?
                            .into_inner();
                        action_error(response.error)?;
                        Ok(EngineOutcome {
                            engine_kind: deepseek_policy::browser_engine::ENGINE_KIND_CDP
                                .to_string(),
                            url: response.url,
                            links: links_from(response.links),
                            ..Default::default()
                        })
                    }
                    EngineAction::Screenshot => {
                        let response = client
                            .screenshot(ScreenshotRequest {
                                fence: proto_fence,
                                session_id,
                                selector: request.selector.clone(),
                            })
                            .await
                            .map_err(engine_error)?
                            .into_inner();
                        action_error(response.error)?;
                        Ok(EngineOutcome {
                            engine_kind: deepseek_policy::browser_engine::ENGINE_KIND_CDP
                                .to_string(),
                            url: response.url,
                            mime_type: response.mime_type,
                            selector: response.selector,
                            screenshot: Some(response.data),
                            ..Default::default()
                        })
                    }
                    EngineAction::Click => {
                        let response = client
                            .click(SelectorRequest {
                                fence: proto_fence,
                                session_id,
                                selector: request.selector.clone(),
                            })
                            .await
                            .map_err(engine_error)?
                            .into_inner();
                        action_error(response.error)?;
                        Ok(EngineOutcome {
                            engine_kind: deepseek_policy::browser_engine::ENGINE_KIND_CDP
                                .to_string(),
                            url: response.url,
                            selector: response.selector,
                            ..Default::default()
                        })
                    }
                    EngineAction::TypeText => {
                        let response = client
                            .type_text(TypeTextRequest {
                                fence: proto_fence,
                                session_id,
                                selector: request.selector.clone(),
                                text: request.text.clone(),
                            })
                            .await
                            .map_err(engine_error)?
                            .into_inner();
                        action_error(response.error)?;
                        Ok(EngineOutcome {
                            engine_kind: deepseek_policy::browser_engine::ENGINE_KIND_CDP
                                .to_string(),
                            url: response.url,
                            selector: response.selector,
                            ..Default::default()
                        })
                    }
                    EngineAction::Select => {
                        let response = client
                            .select(SelectRequest {
                                fence: proto_fence,
                                session_id,
                                selector: request.selector.clone(),
                                value: request.value.clone(),
                            })
                            .await
                            .map_err(engine_error)?
                            .into_inner();
                        action_error(response.error)?;
                        Ok(EngineOutcome {
                            engine_kind: deepseek_policy::browser_engine::ENGINE_KIND_CDP
                                .to_string(),
                            url: response.url,
                            selector: response.selector,
                            selected: response.selected,
                            ..Default::default()
                        })
                    }
                    EngineAction::Scroll => {
                        let response = client
                            .scroll(ScrollRequest {
                                fence: proto_fence,
                                session_id,
                                x: request.x,
                                y: request.y,
                            })
                            .await
                            .map_err(engine_error)?
                            .into_inner();
                        action_error(response.error)?;
                        Ok(EngineOutcome {
                            engine_kind: deepseek_policy::browser_engine::ENGINE_KIND_CDP
                                .to_string(),
                            url: response.url,
                            ..Default::default()
                        })
                    }
                    EngineAction::Download => {
                        let response = client
                            .download(DownloadRequest {
                                fence: proto_fence,
                                session_id,
                                url: request.url.clone(),
                                selector: request.selector.clone(),
                            })
                            .await
                            .map_err(engine_error)?
                            .into_inner();
                        action_error(response.error)?;
                        Ok(EngineOutcome {
                            engine_kind: deepseek_policy::browser_engine::ENGINE_KIND_CDP
                                .to_string(),
                            url: response.url,
                            download: Some(EngineDownload {
                                filename: response.filename,
                                data: response.data,
                            }),
                            ..Default::default()
                        })
                    }
                    EngineAction::CloseSession => {
                        let response = client
                            .close_session(CloseSessionRequest {
                                fence: proto_fence,
                                session_id,
                            })
                            .await
                            .map_err(engine_error)?
                            .into_inner();
                        action_error(response.error)?;
                        Ok(EngineOutcome {
                            engine_kind: deepseek_policy::browser_engine::ENGINE_KIND_CDP
                                .to_string(),
                            ..Default::default()
                        })
                    }
                }
            })
        })
    }

    fn accessibility_tree(
        &self,
        fence: &EngineFence,
        session_id: &str,
        max_nodes: u32,
        max_depth: u32,
    ) -> Result<AxTreeOutcome, EngineError> {
        let engine_fence = fence.clone();
        let session_id = session_id.to_string();
        self.dispatch_typed(move |client, runtime| {
            runtime.block_on(async move {
                let response = client
                    .get_accessibility_tree(AccessibilityTreeRequest {
                        fence: Some(proto_fence(&engine_fence)),
                        session_id,
                        max_nodes,
                        max_depth,
                    })
                    .await
                    .map_err(engine_error)?
                    .into_inner();
                action_error(response.error)?;
                Ok(AxTreeOutcome {
                    url: response.url,
                    title: response.title,
                    nodes: ax_nodes_from(response.nodes),
                    truncated: response.truncated,
                })
            })
        })
    }

    fn capture_annotated_view(
        &self,
        fence: &EngineFence,
        session_id: &str,
        include_overlay: bool,
        max_elements: u32,
    ) -> Result<AnnotatedViewOutcome, EngineError> {
        let engine_fence = fence.clone();
        let session_id = session_id.to_string();
        self.dispatch_typed(move |client, runtime| {
            runtime.block_on(async move {
                let response = client
                    .capture_annotated_view(AnnotatedViewRequest {
                        fence: Some(proto_fence(&engine_fence)),
                        session_id,
                        include_overlay,
                        max_elements,
                    })
                    .await
                    .map_err(engine_error)?
                    .into_inner();
                action_error(response.error)?;
                Ok(AnnotatedViewOutcome {
                    url: response.url,
                    title: response.title,
                    mime_type: response.mime_type,
                    screenshot_data: response.screenshot_data,
                    viewport_width: response.viewport_width,
                    viewport_height: response.viewport_height,
                    elements: som_elements_from(response.elements),
                    ax_summary: ax_nodes_from(response.ax_summary),
                })
            })
        })
    }

    fn click_ref(
        &self,
        fence: &EngineFence,
        session_id: &str,
        ref_id: &str,
    ) -> Result<EngineOutcome, EngineError> {
        let engine_fence = fence.clone();
        let session_id = session_id.to_string();
        let ref_id = ref_id.to_string();
        self.dispatch_typed(move |client, runtime| {
            runtime.block_on(async move {
                let response = client
                    .click_ref(RefActionRequest {
                        fence: Some(proto_fence(&engine_fence)),
                        session_id,
                        ref_id,
                    })
                    .await
                    .map_err(engine_error)?
                    .into_inner();
                action_error(response.error)?;
                Ok(EngineOutcome {
                    engine_kind: deepseek_policy::browser_engine::ENGINE_KIND_CDP.to_string(),
                    url: response.url,
                    selector: response.selector,
                    ..Default::default()
                })
            })
        })
    }

    fn type_ref(
        &self,
        fence: &EngineFence,
        session_id: &str,
        ref_id: &str,
        text: &str,
        clear_first: bool,
        press_enter: bool,
    ) -> Result<EngineOutcome, EngineError> {
        let engine_fence = fence.clone();
        let session_id = session_id.to_string();
        let ref_id = ref_id.to_string();
        let text = text.to_string();
        self.dispatch_typed(move |client, runtime| {
            runtime.block_on(async move {
                let response = client
                    .type_ref(TypeRefRequest {
                        fence: Some(proto_fence(&engine_fence)),
                        session_id,
                        ref_id,
                        text,
                        clear_first,
                        press_enter,
                    })
                    .await
                    .map_err(engine_error)?
                    .into_inner();
                action_error(response.error)?;
                Ok(EngineOutcome {
                    engine_kind: deepseek_policy::browser_engine::ENGINE_KIND_CDP.to_string(),
                    url: response.url,
                    selector: response.selector,
                    ..Default::default()
                })
            })
        })
    }

    fn click_at(
        &self,
        fence: &EngineFence,
        session_id: &str,
        x: i32,
        y: i32,
        button: &str,
        click_count: u32,
    ) -> Result<EngineOutcome, EngineError> {
        let engine_fence = fence.clone();
        let session_id = session_id.to_string();
        let proto_button = match button.trim().to_ascii_lowercase().as_str() {
            "right" => MouseButton::Right as i32,
            "middle" => MouseButton::Middle as i32,
            _ => MouseButton::Left as i32,
        };
        self.dispatch_typed(move |client, runtime| {
            runtime.block_on(async move {
                let response = client
                    .click_at(CoordinateClickRequest {
                        fence: Some(proto_fence(&engine_fence)),
                        session_id,
                        x,
                        y,
                        button: proto_button,
                        click_count,
                    })
                    .await
                    .map_err(engine_error)?
                    .into_inner();
                action_error(response.error)?;
                Ok(EngineOutcome {
                    engine_kind: deepseek_policy::browser_engine::ENGINE_KIND_CDP.to_string(),
                    url: response.url,
                    selector: response.selector,
                    ..Default::default()
                })
            })
        })
    }

    fn press_key(
        &self,
        fence: &EngineFence,
        session_id: &str,
        key: &str,
        ctrl: bool,
        alt: bool,
        shift: bool,
        meta: bool,
    ) -> Result<EngineOutcome, EngineError> {
        let engine_fence = fence.clone();
        let session_id = session_id.to_string();
        let key = key.to_string();
        self.dispatch_typed(move |client, runtime| {
            runtime.block_on(async move {
                let response = client
                    .press_key(PressKeyRequest {
                        fence: Some(proto_fence(&engine_fence)),
                        session_id,
                        key,
                        ctrl,
                        alt,
                        shift,
                        meta,
                    })
                    .await
                    .map_err(engine_error)?
                    .into_inner();
                action_error(response.error)?;
                Ok(EngineOutcome {
                    engine_kind: deepseek_policy::browser_engine::ENGINE_KIND_CDP.to_string(),
                    url: response.url,
                    selector: response.selector,
                    ..Default::default()
                })
            })
        })
    }

    fn wait_for_selector(
        &self,
        fence: &EngineFence,
        session_id: &str,
        selector: &str,
        timeout_ms: u32,
        visible: bool,
    ) -> Result<EngineOutcome, EngineError> {
        let engine_fence = fence.clone();
        let session_id = session_id.to_string();
        let selector = selector.to_string();
        self.dispatch_typed(move |client, runtime| {
            runtime.block_on(async move {
                let response = client
                    .wait_for_selector(WaitForSelectorRequest {
                        fence: Some(proto_fence(&engine_fence)),
                        session_id,
                        selector,
                        timeout_ms,
                        visible,
                    })
                    .await
                    .map_err(engine_error)?
                    .into_inner();
                action_error(response.error)?;
                Ok(EngineOutcome {
                    engine_kind: deepseek_policy::browser_engine::ENGINE_KIND_CDP.to_string(),
                    url: response.url,
                    selector: response.selector,
                    ..Default::default()
                })
            })
        })
    }
}

/// The engine for this deployment, or `None` when none answers.
///
/// Built **once per process** and cached. `ToolRoundExecutor::from_env` runs per
/// request, so an engine constructed there would open a channel and spawn a runtime
/// thread for every chat request; caching it also makes the "no engine" line print
/// once rather than on every turn.
///
/// A failed connection is **not** fatal: a deployment with no browser is the
/// static-controller deployment, which is the behaviour this repository has shipped
/// since `browser_*` was ported.
pub fn browser_engine_from_env() -> Option<Arc<dyn BrowserEngine>> {
    static ENGINE: std::sync::OnceLock<Option<Arc<dyn BrowserEngine>>> = std::sync::OnceLock::new();
    ENGINE
        .get_or_init(|| {
            let addr = std::env::var(ENGINE_ADDR_ENV)
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| DEFAULT_ENGINE_ADDR.to_string());
            match GrpcBrowserEngine::connect(&addr) {
                Some(engine) => Some(engine as Arc<dyn BrowserEngine>),
                None => {
                    eprintln!(
                        "deepseek-gateway: no browser engine at {addr}; \
                         browser_* uses the static controller"
                    );
                    None
                }
            }
        })
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_address_is_the_sidecars_loopback_address() {
        assert_eq!(DEFAULT_ENGINE_ADDR, "http://127.0.0.1:50053");
    }

    #[test]
    fn a_status_error_keeps_the_sidecars_code_from_the_metadata() {
        let mut status = tonic::Status::not_found("Browser session not found: x");
        status.metadata_mut().insert(
            "deepseek-error-code",
            tonic::metadata::MetadataValue::from_static("browser_session_not_found"),
        );
        let error = engine_error(status);
        assert_eq!(
            error.code,
            deepseek_policy::browser_engine::ENGINE_SESSION_NOT_FOUND
        );
        assert_eq!(error.status, 404);
    }

    #[test]
    fn a_status_error_without_metadata_falls_back_to_the_grpc_code() {
        assert_eq!(
            engine_error(tonic::Status::invalid_argument("bad")).code,
            deepseek_policy::app_error::codes::INVALID_PAYLOAD
        );
        assert_eq!(
            engine_error(tonic::Status::deadline_exceeded("slow")).code,
            deepseek_policy::app_error::codes::UPSTREAM_TIMEOUT
        );
        assert_eq!(
            engine_error(tonic::Status::internal("boom")).code,
            deepseek_policy::app_error::codes::INTERNAL
        );
    }

    #[test]
    fn an_action_level_error_is_an_error_and_an_absent_one_is_not() {
        assert!(action_error(None).is_ok());
        let detail = deepseek_protocol::generated::deepseek::common::v1::ErrorDetail {
            code: "not_found".to_string(),
            category: "browser_engine".to_string(),
            message: "element_not_found: #x".to_string(),
        };
        let error = action_error(Some(detail)).expect_err("an action error must surface");
        assert_eq!(error.code, "not_found");
        assert_eq!(error.status, 404);
    }

    #[test]
    fn a_missing_engine_is_none_not_a_panic() {
        // Port 1 is reserved and nothing listens on it.
        assert!(GrpcBrowserEngine::connect("http://127.0.0.1:1").is_none());
    }
}

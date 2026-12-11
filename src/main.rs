// comfy-guard: a lightweight reverse proxy in front of llama-swap that blocks
// requests for one or more "guarded" models (e.g. flash-next) while ComfyUI is
// actively rendering, so a big LLM load can't evict / disrupt a running job.
//
// Gate signal: ComfyUI's GET /queue -> {"queue_running": [...], "queue_pending": [...]}.
// Busy == either array is non-empty.
//
// The model being requested is read from the JSON request body ("model": "..."),
// so the proxy buffers the body, inspects it, then either returns 503 or forwards
// the request (body + headers) upstream and streams the response back.

use axum::{
    body::Body,
    extract::State,
    http::{HeaderName, Method, Request, Response, StatusCode},
    response::IntoResponse,
    routing::any,
    Json, Router,
};
use std::env;
use std::sync::Arc;

#[derive(Clone)]
struct Config {
    listen_addr: String,
    upstream: String,
    comfy_queue_url: String,
    guarded_models: Vec<String>,
    fail_open: bool,
    max_body_bytes: usize,
}

#[derive(Clone)]
struct AppState {
    config: Arc<Config>,
    http: reqwest::Client,
}

fn load_config() -> Config {
    // Guard both the llama-swap config key and its useModelName, since a client may
    // reference flash-next by either (llama-swap advertises the useModelName).
    let guarded = env::var("GUARD_MODELS")
        .unwrap_or_else(|_| "flash-next,Qwen3.8 Flash Next".to_string());
    Config {
        listen_addr: env::var("GUARD_LISTEN").unwrap_or_else(|_| "127.0.0.1:8090".to_string()),
        upstream: env::var("GUARD_UPSTREAM").unwrap_or_else(|_| "http://127.0.0.1:8080".to_string()),
        comfy_queue_url: env::var("COMFY_QUEUE_URL")
            .unwrap_or_else(|_| "http://127.0.0.1:8188/queue".to_string()),
        guarded_models: guarded
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        fail_open: env::var("GUARD_FAIL_OPEN")
            .map(|v| matches!(v.as_str(), "1" | "true" | "yes"))
            .unwrap_or(true),
        max_body_bytes: 32 * 1024 * 1024,
    }
}

/// Returns Ok(true) if ComfyUI has anything running or pending.
async fn comfyui_busy(state: &AppState) -> Result<bool, String> {
    let resp = state
        .http
        .get(&state.config.comfy_queue_url)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let json: serde_json::Value = resp.json().await.map_err(|e| e.to_string())?;
    let nonempty = |key: &str| {
        json.get(key)
            .and_then(|v| v.as_array())
            .map(|a| !a.is_empty())
            .unwrap_or(false)
    };
    Ok(nonempty("queue_running") || nonempty("queue_pending"))
}

fn extract_model(body: &[u8]) -> Option<String> {
    let json: serde_json::Value = serde_json::from_slice(body).ok()?;
    json.get("model")?.as_str().map(str::to_string)
}

fn json_error(status: StatusCode, msg: &str) -> Response<Body> {
    (
        status,
        Json(serde_json::json!({"error": {"message": msg, "type": "comfy_guard"}})),
    )
        .into_response()
}

/// Hop-by-hop / recomputed headers we must not blindly forward.
fn is_hop_by_hop(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "host"
            | "content-length"
            | "connection"
            | "transfer-encoding"
            | "keep-alive"
            | "upgrade"
            | "proxy-connection"
            | "te"
            | "trailer"
    )
}

async fn proxy_handler(State(state): State<AppState>, req: Request<Body>) -> Response<Body> {
    let (parts, body) = req.into_parts();

    // Buffer the body: we need it both to inspect the model and to re-send upstream.
    let body_bytes = match axum::body::to_bytes(body, state.config.max_body_bytes).await {
        Ok(b) => b,
        Err(_) => return json_error(StatusCode::BAD_REQUEST, "could not read request body"),
    };

    // Gate: only POST bodies carry a model for chat/completion endpoints.
    if parts.method == Method::POST {
        if let Some(model) = extract_model(&body_bytes) {
            if state.config.guarded_models.iter().any(|g| *g == model) {
                match comfyui_busy(&state).await {
                    Ok(true) => {
                        eprintln!("[guard] BLOCKED model='{model}' (ComfyUI queue busy)");
                        return json_error(
                            StatusCode::SERVICE_UNAVAILABLE,
                            "ComfyUI is busy rendering; this model is blocked to protect the running job. Retry shortly.",
                        );
                    }
                    Ok(false) => {} // idle -> proceed
                    Err(e) => {
                        eprintln!("[guard] ComfyUI queue check failed: {e}");
                        if !state.config.fail_open {
                            return json_error(
                                StatusCode::SERVICE_UNAVAILABLE,
                                "ComfyUI state unknown; request blocked (fail-closed).",
                            );
                        }
                        // fail-open: proceed despite the check failing
                    }
                }
            }
        }
    }

    // Forward upstream, preserving path + query and non-hop-by-hop headers.
    let path = parts.uri.path_and_query().map(|p| p.as_str()).unwrap_or("/");
    let url = format!("{}{}", state.config.upstream.trim_end_matches('/'), path);

    let mut builder = state.http.request(parts.method.clone(), &url);
    for (name, value) in parts.headers.iter() {
        if !is_hop_by_hop(name) {
            if let Ok(v) = value.to_str() {
                builder = builder.header(name.clone(), v);
            }
        }
    }

    let upstream = match builder.body(body_bytes).send().await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[guard] upstream request failed: {e}");
            return json_error(StatusCode::BAD_GATEWAY, "upstream (llama-swap) unreachable");
        }
    };

    // Rebuild the response, streaming the body back to the client.
    //
    // NOTE: `content-encoding` and the body are forwarded verbatim. That is only
    // consistent because reqwest's compression features (gzip/brotli/deflate/zstd)
    // are deliberately NOT enabled, so reqwest passes the body through untouched and
    // the compressed bytes still match the content-encoding header. If those features
    // were ever enabled, reqwest would transparently decompress the body and clients
    // would fail to decode the (still-advertised) compressed response.
    let mut rb = Response::builder().status(upstream.status());
    if let Some(h) = rb.headers_mut() {
        for (name, value) in upstream.headers().iter() {
            if !is_hop_by_hop(name) {
                h.append(name.clone(), value.clone());
            }
        }
    }
    rb.body(Body::from_stream(upstream.bytes_stream()))
        .unwrap_or_else(|_| json_error(StatusCode::BAD_GATEWAY, "failed to build response"))
}

#[tokio::main]
async fn main() {
    let config = load_config();
    eprintln!(
        "[guard] listen={} upstream={} guard={:?} fail_open={}",
        config.listen_addr, config.upstream, config.guarded_models, config.fail_open
    );

    let state = AppState {
        config: Arc::new(config.clone()),
        http: reqwest::Client::builder()
            .pool_idle_timeout(None)
            .build()
            .expect("failed to build http client"),
    };

    let app = Router::new()
        .fallback(any(proxy_handler))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(&config.listen_addr)
        .await
        .expect("failed to bind");
    axum::serve(listener, app).await.expect("server error");
}
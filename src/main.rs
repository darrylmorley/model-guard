// model-guard: a lightweight reverse proxy in front of llama-swap (or any
// OpenAI-compatible server) that blocks requests for "guarded" models while
// one or more conditions hold — e.g. ComfyUI is actively rendering, or system
// memory available is below a threshold — so a big LLM load can't evict /
// disrupt a running job.
//
// Configuration comes from either:
//   1. a JSON config file (GUARD_CONFIG=path), hot-reloaded on change, or
//   2. environment variables (GUARD_MODELS / GUARD_RULES / COMFY_QUEUE_URL /
//      GUARD_MEM_MIN_GIB / GUARD_FAIL_OPEN) as a fallback.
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
mod setup;

use serde_json::Value;
use std::collections::HashMap;
use std::env;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

/// A single busy condition. A model is blocked if ANY of its conditions is busy.
#[derive(Clone, Debug)]
enum Condition {
    /// ComfyUI-style queue endpoint: busy if queue_running/queue_pending non-empty.
    ComfyQueue(String),
    /// Busy if MemAvailable in /proc/meminfo is below this many GiB.
    MemAvailableBelowGib(u64),
    /// Always busy (unconditional guard).
    Always,
}

impl Condition {
    fn describe(&self) -> String {
        match self {
            Condition::ComfyQueue(_) => "ComfyUI queue is busy".to_string(),
            Condition::MemAvailableBelowGib(g) => {
                format!("system memory available is below {g} GiB")
            }
            Condition::Always => "unconditional guard".to_string(),
        }
    }
}

/// A guard rule: block `model` (a glob pattern) while any of `conditions` holds.
#[derive(Clone)]
struct Rule {
    pattern: String,
    conditions: Vec<Condition>,
}

#[derive(Clone)]
struct Config {
    listen_addr: String,
    upstream: String,
    fail_open: bool,
    max_body_bytes: usize,
    rules: Vec<Rule>,
}

#[derive(Clone)]
struct AppState {
    config: Arc<RwLock<Arc<Config>>>,
    http: reqwest::Client,
}

/// Simple glob matcher supporting `*` (any run of chars) and `?` (one char).
/// Exact strings (no wildcards) match exactly, so old GUARD_MODELS values keep
/// working unchanged.
fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let mut pi = 0usize;
    let mut ti = 0usize;
    let mut star: Option<usize> = None;
    let mut star_t = 0usize;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            star_t = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn parse_condition(v: &Value) -> Result<Condition, String> {
    let kind = v
        .get("kind")
        .and_then(|k| k.as_str())
        .ok_or("condition missing 'kind'")?;
    match kind {
        "comfyui_queue" => Ok(Condition::ComfyQueue(
            v.get("url")
                .and_then(|u| u.as_str())
                .unwrap_or("http://127.0.0.1:8188/queue")
                .to_string(),
        )),
        "mem_available_below_gib" => {
            let gib = v
                .get("gib")
                .and_then(|g| g.as_u64())
                .ok_or("'mem_available_below_gib' needs a 'gib' number")?;
            Ok(Condition::MemAvailableBelowGib(gib))
        }
        "always" => Ok(Condition::Always),
        other => Err(format!("unknown condition kind '{other}'")),
    }
}

/// Parse the JSON config file. Returns (fail_open, rules).
///
/// Schema:
/// {
///   "fail_open": true,
///   "conditions": {
///     "comfy":   [{"kind": "comfyui_queue", "url": "http://127.0.0.1:8188/queue"}],
///     "low_ram": [{"kind": "mem_available_below_gib", "gib": 20}]
///   },
///   "rules": [
///     {"model": "flash-next", "conditions": ["comfy"]},
///     {"model": "*-35b-*",    "conditions": ["comfy", "low_ram"]},
///     {"model": "gemma*",     "conditions": ["always"]}
///   ]
/// }
fn parse_config_file(text: &str) -> Result<(bool, Vec<Rule>), String> {
    let v: Value = serde_json::from_str(text).map_err(|e| format!("invalid JSON: {e}"))?;

    let fail_open = v
        .get("fail_open")
        .and_then(|f| f.as_bool())
        .unwrap_or(true);

    let mut named: HashMap<String, Vec<Condition>> = HashMap::new();
    if let Some(conds) = v.get("conditions").and_then(|c| c.as_object()) {
        for (name, list) in conds {
            let arr = list.as_array().ok_or_else(|| {
                format!("condition set '{name}' must be an array")
            })?;
            let mut parsed = Vec::new();
            for item in arr {
                parsed.push(parse_condition(item)?);
            }
            if parsed.is_empty() {
                return Err(format!("condition set '{name}' is empty"));
            }
            named.insert(name.clone(), parsed);
        }
    }

    let rules_arr = v
        .get("rules")
        .and_then(|r| r.as_array())
        .ok_or("config needs a 'rules' array")?;

    let mut rules = Vec::new();
    for rule in rules_arr {
        let pattern = rule
            .get("model")
            .and_then(|m| m.as_str())
            .ok_or("rule missing 'model'")?
            .to_string();
        let names = rule
            .get("conditions")
            .and_then(|c| c.as_array())
            .ok_or_else(|| format!("rule '{pattern}' missing 'conditions' array"))?;
        let mut conditions = Vec::new();
        for name in names {
            let name = name
                .as_str()
                .ok_or_else(|| format!("rule '{pattern}': condition name must be a string"))?;
            // Built-in condition names usable without defining them in
            // "conditions": "always" (block unconditionally) and "comfy"
            // (default ComfyUI queue URL). "low_ram" needs a threshold, so it
            // must always be defined explicitly.
            match named.get(name) {
                Some(conds) => conditions.extend(conds.iter().cloned()),
                None => match name {
                    "always" => conditions.push(Condition::Always),
                    "comfy" => conditions.push(Condition::ComfyQueue(
                        "http://127.0.0.1:8188/queue".to_string(),
                    )),
                    _ => {
                        return Err(format!(
                            "rule '{pattern}': unknown condition set '{name}'"
                        ))
                    }
                },
            }
        }
        if conditions.is_empty() {
            return Err(format!("rule '{pattern}' has no conditions"));
        }
        rules.push(Rule { pattern, conditions });
    }

    if rules.is_empty() {
        return Err("config has no rules".to_string());
    }
    Ok((fail_open, rules))
}

fn bool_env(name: &str, default: bool) -> bool {
    env::var(name)
        .map(|v| matches!(v.as_str(), "1" | "true" | "yes"))
        .unwrap_or(default)
}

/// Build a Config from environment variables (fallback when no config file).
///
/// GUARD_RULES (optional, takes precedence over GUARD_MODELS):
///   "model_glob=cond1|cond2;other_glob=cond3"
/// where condition names are: comfy (queue), low_ram (if GUARD_MEM_MIN_GIB set),
/// always.
/// GUARD_MODELS: comma-separated globs, each guarded by the comfy queue
/// condition plus low_ram if GUARD_MEM_MIN_GIB is set.
fn load_env_config() -> Config {
    let comfy_url = env::var("COMFY_QUEUE_URL")
        .unwrap_or_else(|_| "http://127.0.0.1:8188/queue".to_string());
    let mem_gib = env::var("GUARD_MEM_MIN_GIB").ok().and_then(|v| v.parse::<u64>().ok());

    let mut rules = Vec::new();
    if let Ok(spec) = env::var("GUARD_RULES") {
        for entry in spec.split(';') {
            let entry = entry.trim();
            if entry.is_empty() {
                continue;
            }
            let (pattern, conds) = entry.split_once('=').unwrap_or((entry, ""));
            let mut conditions = Vec::new();
            for name in conds.split('|').map(str::trim).filter(|s| !s.is_empty()) {
                match name {
                    "comfy" => conditions.push(Condition::ComfyQueue(comfy_url.clone())),
                    "low_ram" => match mem_gib {
                        Some(g) => conditions.push(Condition::MemAvailableBelowGib(g)),
                        None => eprintln!(
                            "[guard] GUARD_RULES references 'low_ram' but GUARD_MEM_MIN_GIB is not set; ignoring"
                        ),
                    },
                    "always" => conditions.push(Condition::Always),
                    other => eprintln!(
                        "[guard] GUARD_RULES: unknown condition '{other}' for model '{pattern}'; ignoring"
                    ),
                }
            }
            if conditions.is_empty() {
                conditions.push(Condition::ComfyQueue(comfy_url.clone()));
            }
            rules.push(Rule {
                pattern: pattern.trim().to_string(),
                conditions,
            });
        }
    } else {
        let guarded = env::var("GUARD_MODELS").unwrap_or_default();
        for pattern in guarded.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()) {
            let mut conditions = vec![Condition::ComfyQueue(comfy_url.clone())];
            if let Some(g) = mem_gib {
                conditions.push(Condition::MemAvailableBelowGib(g));
            }
            rules.push(Rule {
                pattern: pattern.to_string(),
                conditions,
            });
        }
    }

    Config {
        listen_addr: env::var("GUARD_LISTEN").unwrap_or_else(|_| "127.0.0.1:8090".to_string()),
        upstream: env::var("GUARD_UPSTREAM").unwrap_or_else(|_| "http://127.0.0.1:8080".to_string()),
        fail_open: bool_env("GUARD_FAIL_OPEN", true),
        max_body_bytes: 32 * 1024 * 1024,
        rules,
    }
}

/// Returns Ok(true) if the ComfyUI-style queue endpoint shows work.
async fn comfyui_busy(state: &AppState, url: &str) -> Result<bool, String> {
    let resp = state.http.get(url).send().await.map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("queue endpoint returned {}", resp.status()));
    }
    let json: Value = resp.json().await.map_err(|e| e.to_string())?;
    let nonempty = |key: &str| {
        json.get(key)
            .and_then(|v| v.as_array())
            .map(|a| !a.is_empty())
            .unwrap_or(false)
    };
    Ok(nonempty("queue_running") || nonempty("queue_pending"))
}

/// Returns Ok(true) if MemAvailable is below the threshold.
fn mem_available_busy(gib: u64) -> Result<bool, String> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").map_err(|e| e.to_string())?;
    for line in meminfo.lines() {
        if let Some(rest) = line.strip_prefix("MemAvailable:") {
            let kib: u64 = rest
                .trim()
                .split_whitespace()
                .next()
                .and_then(|v| v.parse().ok())
                .ok_or("could not parse MemAvailable")?;
            return Ok(kib < gib.saturating_mul(1024 * 1024));
        }
    }
    Err("MemAvailable not found in /proc/meminfo".to_string())
}

async fn condition_busy(state: &AppState, cond: &Condition) -> Result<bool, String> {
    match cond {
        Condition::ComfyQueue(url) => comfyui_busy(state, url).await,
        Condition::MemAvailableBelowGib(gib) => mem_available_busy(*gib),
        Condition::Always => Ok(true),
    }
}

fn extract_model(body: &[u8]) -> Option<String> {
    let json: serde_json::Value = serde_json::from_slice(body).ok()?;
    json.get("model")?.as_str().map(str::to_string)
}

fn json_error(status: StatusCode, msg: &str) -> Response<Body> {
    (
        status,
        Json(serde_json::json!({"error": {"message": msg, "type": "model_guard"}})),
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
    let cfg = state.config.read().expect("config lock").clone();

    // Buffer the body: we need it both to inspect the model and to re-send upstream.
    let body_bytes = match axum::body::to_bytes(body, cfg.max_body_bytes).await {
        Ok(b) => b,
        Err(_) => return json_error(StatusCode::BAD_REQUEST, "could not read request body"),
    };

    // Gate: only POST bodies carry a model for chat/completion endpoints.
    if parts.method == Method::POST {
        if let Some(model) = extract_model(&body_bytes) {
            let matching: Vec<&Rule> = cfg
                .rules
                .iter()
                .filter(|r| glob_match(&r.pattern, &model))
                .collect();
            if !matching.is_empty() {
                let mut blocked: Option<String> = None;
                let mut check_failed = false;
                'outer: for rule in &matching {
                    for cond in &rule.conditions {
                        match condition_busy(&state, cond).await {
                            Ok(true) => {
                                blocked = Some(cond.describe());
                                break 'outer;
                            }
                            Ok(false) => {}
                            Err(e) => {
                                eprintln!(
                                    "[guard] condition check failed ({}): {e}",
                                    cond.describe()
                                );
                                check_failed = true;
                            }
                        }
                    }
                }
                if let Some(reason) = blocked {
                    eprintln!("[guard] BLOCKED model='{model}' ({reason})");
                    return json_error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        &format!(
                            "model-guard: {reason}; request blocked to protect the running job. Retry shortly."
                        ),
                    );
                }
                if check_failed && !cfg.fail_open {
                    return json_error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "model-guard: guard state unknown; request blocked (fail-closed).",
                    );
                }
                // otherwise: idle (or fail-open past a failed check) -> proceed
            }
        }
    }

    // Forward upstream, preserving path + query and non-hop-by-hop headers.
    let path = parts.uri.path_and_query().map(|p| p.as_str()).unwrap_or("/");
    let url = format!("{}{}", cfg.upstream.trim_end_matches('/'), path);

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

fn file_mtime(path: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Poll the config file for changes and hot-swap the parsed config.
/// Also picks up the file if it appears after startup.
async fn config_watcher(path: PathBuf, config: Arc<RwLock<Arc<Config>>>) {
    let mut last_mtime = file_mtime(&path);
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let mtime = file_mtime(&path);
        if mtime == last_mtime {
            continue;
        }
        last_mtime = mtime;
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("[guard] could not read config {}: {e}", path.display());
                continue;
            }
        };
        let (fail_open, rules) = match parse_config_file(&text) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("[guard] rejecting invalid config {}: {e}", path.display());
                continue;
            }
        };
        let mut guard = config.write().expect("config lock");
        let mut new = (**guard).clone();
        new.fail_open = fail_open;
        new.rules = rules;
        *guard = Arc::new(new);
        eprintln!(
            "[guard] reloaded {} ({} rules, fail_open={})",
            path.display(),
            guard.rules.len(),
            fail_open
        );
    }
}

fn describe_rules(rules: &[Rule]) -> String {
    rules
        .iter()
        .map(|r| {
            let conds: Vec<&str> = r
                .conditions
                .iter()
                .map(|c| match c {
                    Condition::ComfyQueue(_) => "comfy",
                    Condition::MemAvailableBelowGib(_) => "low_ram",
                    Condition::Always => "always",
                })
                .collect();
            format!("{}[{}]", r.pattern, conds.join("+"))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Parse `model-guard setup [--upstream URL] [--comfy-url URL] [--output PATH]
/// [--scan-dir DIR]...` into Options.
fn parse_setup_args(args: &[String]) -> Result<setup::Options, String> {
    let mut upstream = env::var("GUARD_UPSTREAM")
        .unwrap_or_else(|_| "http://127.0.0.1:8080".to_string());
    let mut comfy_url = env::var("COMFY_QUEUE_URL")
        .unwrap_or_else(|_| "http://127.0.0.1:8188/queue".to_string());
    let mut output = PathBuf::from("model-guard.json");
    let mut scan_dirs: Vec<PathBuf> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--upstream" => {
                i += 1;
                upstream = args.get(i).cloned().ok_or("--upstream needs a value")?;
            }
            "--comfy-url" => {
                i += 1;
                comfy_url = args.get(i).cloned().ok_or("--comfy-url needs a value")?;
            }
            "--output" => {
                i += 1;
                output = PathBuf::from(args.get(i).cloned().ok_or("--output needs a value")?);
            }
            "--scan-dir" => {
                i += 1;
                scan_dirs.push(PathBuf::from(args.get(i).cloned().ok_or("--scan-dir needs a value")?));
            }
            other => return Err(format!("unknown setup option '{other}'")),
        }
        i += 1;
    }
    if scan_dirs.is_empty() {
        scan_dirs = setup::default_scan_dirs();
    }
    Ok(setup::Options { upstream, comfy_url, output, scan_dirs })
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.first().map(|s| s.as_str()) == Some("setup") {
        let opts = match parse_setup_args(&args[1..]) {
            Ok(o) => o,
            Err(e) => {
                eprintln!("model-guard setup: {e}");
                std::process::exit(2);
            }
        };
        match setup::run(&opts).await {
            Ok(()) => {}
            Err(e) => {
                eprintln!("model-guard setup: {e}");
                std::process::exit(1);
            }
        }
        return;
    }

    let mut config = load_env_config();
    let config_path = env::var("GUARD_CONFIG").ok().map(PathBuf::from);

    // If a config file is configured (and exists), it overrides the env-derived
    // rules/fail_open. listen/upstream always come from the environment.
    if let Some(path) = &config_path {
        match std::fs::read_to_string(path) {
            Ok(text) => match parse_config_file(&text) {
                Ok((fail_open, rules)) => {
                    eprintln!("[guard] loaded config {}", path.display());
                    config.fail_open = fail_open;
                    config.rules = rules;
                }
                Err(e) => {
                    eprintln!("[guard] invalid config {}: {e}; using env config", path.display());
                }
            },
            Err(e) => {
                eprintln!(
                    "[guard] config {} unreadable ({e}); using env config (will watch for the file)",
                    path.display()
                );
            }
        }
    }

    if config.rules.is_empty() {
        eprintln!(
            "[guard] WARNING: no guard rules configured — all requests will be forwarded. \
             Set GUARD_MODELS / GUARD_RULES / GUARD_CONFIG, or run 'model-guard setup'."
        );
    }
    eprintln!(
        "[guard] listen={} upstream={} rules=[{}] fail_open={}",
        config.listen_addr,
        config.upstream,
        describe_rules(&config.rules),
        config.fail_open
    );

    let state = AppState {
        config: Arc::new(RwLock::new(Arc::new(config.clone()))),
        http: reqwest::Client::builder()
            .pool_idle_timeout(None)
            .build()
            .expect("failed to build http client"),
    };

    if let Some(path) = config_path {
        tokio::spawn(config_watcher(path, state.config.clone()));
    }

    let app = Router::new()
        .fallback(any(proxy_handler))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(&config.listen_addr)
        .await
        .expect("failed to bind");
    axum::serve(listener, app).await.expect("server error");
}
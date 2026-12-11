// Interactive guided setup for comfy-guard.
//
// Detects:
//   - models advertised by the OpenAI-compatible upstream (GET /v1/models)
//   - model files (.gguf / .safetensors) in common directories
//   - whether a ComfyUI-style queue endpoint is reachable
//
// Then walks the user through selecting models and conditions, and writes a
// JSON config file compatible with GUARD_CONFIG.

use reqwest::Client;
use serde_json::{json, Value};
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub struct Options {
    pub upstream: String,
    pub comfy_url: String,
    pub output: PathBuf,
    pub scan_dirs: Vec<PathBuf>,
}

fn prompt(line: &str) -> io::Result<String> {
    print!("{line}");
    io::stdout().flush()?;
    let mut s = String::new();
    io::stdin().read_line(&mut s)?;
    Ok(s.trim().to_string())
}

/// Fetch model ids from an OpenAI-compatible /v1/models endpoint.
async fn detect_api_models(client: &Client, upstream: &str) -> Vec<String> {
    let url = format!("{}/v1/models", upstream.trim_end_matches('/'));
    match client.get(&url).send().await {
        Ok(resp) if resp.status().is_success() => match resp.json::<Value>().await {
            Ok(v) => v
                .get("data")
                .and_then(|d| d.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|m| m.get("id").and_then(|i| i.as_str()))
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
            Err(_) => vec![],
        },
        Ok(resp) => {
            eprintln!(
                "  note: {url} returned {} — the endpoint may need an API key;",
                resp.status()
            );
            eprintln!("        you can still type model names/globs manually below.");
            vec![]
        }
        Err(e) => {
            eprintln!("  note: could not reach {url}: {e}");
            vec![]
        }
    }
}

/// Scan directories for model files, returning (display name, path).
fn scan_model_files(dirs: &[PathBuf]) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    for dir in dirs {
        let rd = match std::fs::read_dir(dir) {
            Ok(rd) => rd,
            Err(_) => continue,
        };
        for entry in rd.flatten() {
            let p = entry.path();
            let is_model = p
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("gguf") || e.eq_ignore_ascii_case("safetensors"))
                .unwrap_or(false);
            if is_model {
                if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                    out.push((stem.to_string(), p));
                }
            }
        }
    }
    out.sort();
    out.dedup_by(|a, b| a.0 == b.0);
    out
}

async fn comfyui_reachable(client: &Client, url: &str) -> bool {
    client
        .get(url)
        .timeout(Duration::from_secs(3))
        .send()
        .await
        .map(|r| r.status().is_success())
        .unwrap_or(false)
}

pub async fn run(opts: &Options) -> Result<(), String> {
    if !io::stdin().is_terminal() {
        return Err(
            "setup is interactive — run 'model-guard setup' in a terminal.\n\
             See model-guard.example.json for the config format."
                .into(),
        );
    }

    let client = Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| e.to_string())?;

    println!("model-guard setup");
    println!("==================\n");

    // ---- 1. Detection ----------------------------------------------------
    println!("[1/5] Detecting environment...");
    let api_models = detect_api_models(&client, &opts.upstream).await;
    if api_models.is_empty() {
        println!("  - upstream {}: no models listed", opts.upstream);
    } else {
        println!("  - upstream {}: {} model(s):", opts.upstream, api_models.len());
        for (i, m) in api_models.iter().enumerate() {
            println!("      {:>2}. {m}", i + 1);
        }
    }

    let comfy_ok = comfyui_reachable(&client, &opts.comfy_url).await;
    println!(
        "  - ComfyUI queue endpoint {}: {}",
        opts.comfy_url,
        if comfy_ok { "reachable" } else { "NOT reachable" }
    );

    let files = scan_model_files(&opts.scan_dirs);
    if files.is_empty() {
        println!("  - no .gguf/.safetensors files found in scanned directories");
    } else {
        println!("  - model files found:");
        for (name, path) in &files {
            println!("      - {name}  ({})", path.display());
        }
    }
    println!();

    // ---- 2. Model selection ----------------------------------------------
    // Candidate list: API models first, then file stems not already listed.
    let mut candidates: Vec<String> = api_models.clone();
    for (name, _) in &files {
        if !candidates.contains(name) {
            candidates.push(name.clone());
        }
    }

    println!("[2/5] Which models should be guarded?");
    if !candidates.is_empty() {
        for (i, m) in candidates.iter().enumerate() {
            println!("      {:>2}. {m}", i + 1);
        }
    }
    println!("      Enter numbers (comma-separated), 'all', and/or extra");
    println!("      globs/names (e.g. '*-35b-*', 'my-model'). Blank = none.");

    let selected: Vec<String> = loop {
        let answer = prompt("> ").map_err(|e| e.to_string())?;
        if answer.is_empty() {
            return Err("no models selected — nothing to do".into());
        }
        if answer.eq_ignore_ascii_case("all") {
            if candidates.is_empty() {
                println!("      no models were detected — type model names or globs manually");
                continue;
            }
            break candidates.clone();
        }
        let mut sel = Vec::new();
        let mut valid = true;
        for token in answer.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if let Ok(idx) = token.parse::<usize>() {
                match candidates.get(idx.wrapping_sub(1)) {
                    Some(m) => sel.push(m.clone()),
                    None => {
                        println!("      invalid number: {token}");
                        valid = false;
                        break;
                    }
                }
            } else {
                sel.push(token.to_string());
            }
        }
        if valid && !sel.is_empty() {
            break sel;
        }
        println!("      please try again");
    };
    println!();

    // ---- 3. Conditions ----------------------------------------------------
    println!("[3/5] Block the selected models when...");
    let mut cond_options: Vec<(String, String)> = Vec::new(); // (name, description)
    if comfy_ok {
        cond_options.push(("comfy".into(), "ComfyUI queue is busy".into()));
    }
    cond_options.push(("low_ram".into(), "system memory available is low".into()));
    cond_options.push(("always".into(), "always (unconditional block)".into()));
    for (i, (name, desc)) in cond_options.iter().enumerate() {
        println!("      {:>2}. {name} — {desc}", i + 1);
    }

    let mut chosen: Vec<String> = Vec::new();
    let mut mem_gib: Option<u64> = None;
    loop {
        let answer = prompt("> ").map_err(|e| e.to_string())?;
        let mut valid = true;
        for token in answer.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            match token.parse::<usize>() {
                Ok(idx) => match cond_options.get(idx.wrapping_sub(1)) {
                    Some((name, _)) => {
                        if !chosen.contains(name) {
                            chosen.push(name.clone());
                        }
                    }
                    None => {
                        println!("      invalid number: {token}");
                        valid = false;
                        break;
                    }
                },
                Err(_) => {
                    println!("      please enter numbers only");
                    valid = false;
                    break;
                }
            }
        }
        if !valid {
            continue;
        }
        if chosen.is_empty() {
            println!("      pick at least one condition");
            continue;
        }
        break;
    }
    if chosen.contains(&"low_ram".to_string()) {
        loop {
            let answer = prompt("      low_ram threshold in GiB [20]: ")
                .map_err(|e| e.to_string())?;
            let answer = if answer.is_empty() { "20".to_string() } else { answer };
            match answer.parse::<u64>() {
                Ok(g) if g > 0 => {
                    mem_gib = Some(g);
                    break;
                }
                _ => println!("      please enter a positive whole number"),
            }
        }
    }
    println!();

    // ---- 4. Fail-open ------------------------------------------------------
    let fail_open = loop {
        let answer = prompt("[4/5] If a condition check fails, forward the request? [Y/n] ")
            .map_err(|e| e.to_string())?;
        match answer.to_ascii_lowercase().as_str() {
            "" | "y" | "yes" => break true,
            "n" | "no" => break false,
            _ => println!("      please answer y or n"),
        }
    };
    println!();

    // ---- 5. Write config ---------------------------------------------------
    let mut conditions = serde_json::Map::new();
    if chosen.contains(&"comfy".to_string()) {
        conditions.insert(
            "comfy".into(),
            json!([{ "kind": "comfyui_queue", "url": opts.comfy_url }]),
        );
    }
    if let Some(g) = mem_gib {
        conditions.insert(
            "low_ram".into(),
            json!([{ "kind": "mem_available_below_gib", "gib": g }]),
        );
    }

    let rules: Vec<Value> = selected
        .iter()
        .map(|m| json!({ "model": m, "conditions": chosen }))
        .collect();

    let config = json!({
        "fail_open": fail_open,
        "conditions": conditions,
        "rules": rules,
    });

    println!("[5/5] Writing config...");
    if opts.output.exists() {
        let answer = prompt(&format!(
            "      {} already exists — overwrite? [y/N] ",
            opts.output.display()
        ))
        .map_err(|e| e.to_string())?;
        if !matches!(answer.to_ascii_lowercase().as_str(), "y" | "yes") {
            return Err("aborted; existing config left untouched".into());
        }
    }
    std::fs::write(&opts.output, serde_json::to_string_pretty(&config).unwrap() + "\n")
        .map_err(|e| format!("could not write {}: {e}", opts.output.display()))?;

    println!();
    println!("Wrote {}.", opts.output.display());
    println!();
    println!("Next steps:");
    println!("  1. Review the file — rules can be edited per-model at any time.");
    println!("  2. Point the guard at it, e.g. add to your env file:");
    println!("       GUARD_CONFIG={}", opts.output.display());
    println!("  3. Restart the guard (or, if it is already running with this");
    println!("     config, changes hot-reload within ~2 seconds).");
    Ok(())
}

/// Default scan directories for model files.
pub fn default_scan_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(home) = std::env::var("HOME") {
        let home = Path::new(&home);
        dirs.push(home.join("models"));
        dirs.push(home.join(".cache").join("llama.cpp"));
        dirs.push(home.join("src").join("ComfyUI").join("models").join("diffusion_models"));
    }
    dirs
}
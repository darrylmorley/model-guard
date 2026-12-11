# model-guard

A tiny (~500-line, 5 MB) Rust reverse proxy that sits in front of any
OpenAI-compatible model server (llama-swap, llama.cpp, vLLM, Ollama, …) and
blocks requests for **any** model — while **any** condition you define holds.

It is model-agnostic and workload-agnostic by design:

- **Any model**: guard by exact name or glob (`flash-next`, `*-35b-*`, `qwen*`,
  or `*` for everything).
- **Any condition**: a job queue being non-empty (ComfyUI is the built-in
  example, but any endpoint exposing `queue_running`/`queue_pending` works),
  system memory dropping below a threshold, or unconditionally.
- **Any upstream**: anything that speaks the OpenAI chat/completions API.

The typical use: a machine that shares one pool of GPU memory between several
workloads (image generation, LLM serving, …), where starting the wrong model
at the wrong time evicts or disrupts a job that's already running. The guard
enforces one rule — *"don't start that load right now"* — and otherwise stays
completely out of the way.

## Origin story: ComfyUI + llama-swap on one APU

ComfyUI is the *example* condition, not a dependency — but it's where this
tool came from. It was built for a single-APU box (AMD Radeon 8060S, 128 GB
unified memory, ROCm) that serves two workloads from the same pool of RAM/VRAM:

- **ComfyUI** running FLUX.2 image generation (~15 GiB resident, managed by
  [comfy-aimdo](https://github.com/Rattusx/ComfyUI-AIMDO) for dynamic
  offloading)
- **llama-swap** managing several llama.cpp-family models on demand, including
  a ~94 GiB MoE ("flash-next") that only fits when ComfyUI is out of the way

The two modes are mutually exclusive by memory arithmetic: the big model
simply does not fit alongside a warm ComfyUI. llama-swap and ComfyUI each
handle their *own* memory pressure reasonably well, but neither knows about
the other. The failure mode was: someone (or some client) requests the big
model mid-render, llama-swap starts loading ~94 GiB, memory pressure spikes,
and ComfyUI's offloader pages out or evicts the FLUX.2 weights — the running
job stalls or restarts, and the user loses minutes of work.

llama-swap has no pre-load hook or "don't start this model right now" gate
(checked v279: `checkEndpoint` is a post-load health check, hooks are
`on_startup` only, and the capacity router can't see ComfyUI's queue). So the
guard sits in the middle and enforces the one rule neither tool can express:

> **Don't load a guarded model while the guard conditions say the machine is
> busy.**

Everything ComfyUI-specific in the tool is confined to one optional condition
kind (`comfyui_queue`) and its default URL. Strip it out and you have a
plain memory-pressure / job-queue guard for any workload on any Linux box.

## What it does

```
clients ──> model-guard  :8080  ──> any OpenAI-compatible server
              (this)                (llama-swap, llama.cpp, vLLM, ...)
                │
                └── condition checks (job queues, /proc/meminfo, ...)
```

- Only **POST** bodies are inspected; GETs (`/v1/models`, etc.) always pass
  through.
- If the request's `model` field matches a guard rule (glob pattern) **and**
  any of that rule's conditions is busy, the request is rejected with HTTP 503:

  ```json
  {"error":{"message":"model-guard: ComfyUI queue is busy; request blocked to protect the running job. Retry shortly.","type":"model_guard"}}
  ```

- Otherwise the request is forwarded untouched — including the `Authorization`
  header, so llama-swap's own auth still applies end-to-end.
- **Fail open** (default): if a condition check itself fails (endpoint down,
  non-2xx response, unparseable body), the request is forwarded. A broken
  condition source should not take the model API down with it. Set
  `fail_open: false` (or `GUARD_FAIL_OPEN=false`) to block when the machine
  state is unknown.
- Streaming responses (SSE token streams) are proxied through as a byte
  stream; request bodies are buffered up to 32 MiB just to read the `model`
  field.

## Guard rules and conditions

A **rule** pairs a model glob pattern with one or more **conditions**. A model
is blocked if any matching rule has any busy condition.

Model patterns support `*` (any run of characters) and `?` (one character);
plain strings match exactly, so `flash-next` behaves as before.

Built-in condition kinds:

| Kind | Busy when | Notes |
|---|---|---|
| `comfyui_queue` | `queue_running` or `queue_pending` is non-empty | `url` optional, defaults to `http://127.0.0.1:8188/queue`. Despite the name, works with **any** endpoint exposing that JSON shape — ComfyUI, or your own job queue behind a tiny shim |
| `mem_available_below_gib` | `MemAvailable` in `/proc/meminfo` is below `gib` | works on any Linux box, no ComfyUI needed |
| `always` | never idle | unconditional block |

### Config file (recommended)

Set `GUARD_CONFIG=/path/to/config.json`. The file is **hot-reloaded** on
change (polled every 2 s): invalid edits are rejected and the last valid
config stays in effect; deleting the file also keeps the last valid config
(deliberately fail-safe — re-creating it reloads). See
`model-guard.example.json`:

```json
{
  "fail_open": true,
  "conditions": {
    "comfy":   [{ "kind": "comfyui_queue", "url": "http://127.0.0.1:8188/queue" }],
    "low_ram": [{ "kind": "mem_available_below_gib", "gib": 20 }]
  },
  "rules": [
    { "model": "flash-next", "conditions": ["comfy"] },
    { "model": "*-35b-*",    "conditions": ["comfy", "low_ram"] },
    { "model": "gemma*",     "conditions": ["always"] }
  ]
}
```

Rules may reference named condition sets from `conditions`, or the built-ins
`always` and `comfy` (default URL) directly. `low_ram` needs a threshold, so
it must be defined explicitly.

### Environment variables (fallback / simple cases)

Used when `GUARD_CONFIG` is unset, or as the base that a config file
overrides (`rules` and `fail_open` only; `listen`/`upstream` always come from
the environment):

| Variable | Default | Meaning |
|---|---|---|
| `GUARD_LISTEN` | `127.0.0.1:8090` | Where the guard listens |
| `GUARD_UPSTREAM` | `http://127.0.0.1:8080` | llama-swap or any OpenAI-compatible server |
| `COMFY_QUEUE_URL` | `http://127.0.0.1:8188/queue` | Busy signal endpoint |
| `GUARD_MODELS` | *(empty)* | Comma-separated globs to guard (comfy condition, plus low_ram if set). Empty = no rules, everything forwarded |
| `GUARD_RULES` | — | Per-model rules: `"glob=cond1\|cond2;glob2=cond3"` where conds are `comfy`, `low_ram`, `always`. Takes precedence over `GUARD_MODELS` |
| `GUARD_MEM_MIN_GIB` | — | Threshold for the `low_ram` condition in env mode |
| `GUARD_FAIL_OPEN` | `true` | Forward on condition-check failure |

**Important:** if you guard by llama-swap model name, cover *both* the config
key and its `useModelName`, because clients may use either — or use a glob
that matches both.

## What it suits

- **Single-machine, multi-workload GPU boxes** where an image/video generator,
  an LLM server, or several of them share unified memory or a small VRAM
  budget, and you want *some* workload to always win.
- **Shared machines** where you can't trust every client to check "is the
  renderer busy?" before requesting a 90 GiB model — the guard makes the rule
  enforcement server-side.
- **llama-swap users** who want a pre-load gate without patching llama-swap.
  It's a pure passthrough proxy: any OpenAI-compatible client works unchanged.
- **Plain memory-pressure guards**: with just the `mem_available_below_gib`
  condition it protects *any* workload on any Linux box — training runs, video
  generation, a resident model you never want evicted — with no ComfyUI or
  image tooling involved at all.
- **Job-queue guards**: point `comfyui_queue` at anything that reports a
  non-empty queue (with a few lines of shim if it doesn't speak that JSON
  shape) and guard model loads behind it.

It is *not* a memory manager, scheduler, or VRAM optimizer — it enforces
configurable binary rules and otherwise stays out of the way. If your box has
enough memory for everything concurrently, you don't need it.

## Build & run

Requires Rust (tested on 1.88.0). No other dependencies.

```sh
cargo build --release
GUARD_LISTEN=127.0.0.1:8090 \
GUARD_UPSTREAM=http://127.0.0.1:8081 \
GUARD_CONFIG=./model-guard.example.json \
./target/release/model-guard
```

## Guided setup

`model-guard setup` is an interactive wizard that detects your environment
and writes a config file for you:

```sh
./target/release/model-guard setup \
    --upstream http://127.0.0.1:8081 \
    --output ./model-guard.json
```

It will:

1. **Detect** models advertised by the upstream's `/v1/models` endpoint,
   `.gguf`/`.safetensors` files in common directories (`~/models`,
   `~/.cache/llama.cpp`, ComfyUI's `models/diffusion_models`; add more with
   `--scan-dir`), and whether a ComfyUI queue endpoint is reachable.
2. **Ask which models to guard** — pick from the detected list by number,
   type `all`, or add your own globs/names.
3. **Ask which conditions** apply (ComfyUI queue busy, low RAM with a
   threshold you choose, or always).
4. **Ask about fail-open** behaviour.
5. **Write the JSON config** (refusing to overwrite an existing file without
   confirmation), ready to use via `GUARD_CONFIG=...`.

Options: `--upstream URL`, `--comfy-url URL`, `--output PATH`,
`--scan-dir DIR` (repeatable). Defaults come from `GUARD_UPSTREAM` /
`COMFY_QUEUE_URL` if set in the environment.

## Deployment (systemd)

`model-guard.service` runs it as a non-root user with `Restart=on-failure`,
ordered `After=llama-swap.service` with `Wants=llama-swap.service`. Note there
is deliberately **no `ProtectHome=`** if your binary/env file live under a
home directory.

The unit file in the repo is a **template**: `__USER__` and `__HOME__` are
placeholders for the service user and home directory. `deploy.sh` substitutes
them (defaulting to the current user and `$HOME`, overridable via
`GUARD_USER`/`GUARD_HOME`) and installs the result.

`deploy.sh` performs the one-time cutover used on the original deployment:
install the unit, move llama-swap's `--listen` from `:8080` to
`127.0.0.1:8081` (in both the main unit *and* any drop-in that overrides
`ExecStart` — the drop-in is the effective one), then start and enable the
guard. The llama-swap steps are specific to that layout; adapt or skip them
for your own setup.

### Reverting

```sh
sudo systemctl disable --now model-guard
sudo rm /etc/systemd/system/model-guard.service
sudo sed -i 's|--listen 127\.0\.0\.1:8081|--listen 0.0.0.0:8080|' \
    /etc/systemd/system/llama-swap.service \
    /etc/systemd/system/llama-swap.service.d/watch-config.conf
sudo systemctl daemon-reload
sudo systemctl restart llama-swap
# verify: only :8080 should be listening, owned by llama-swap
ss -tlnp | grep -E ':(8080|8081)\b'
```

## Testing notes (gotchas we hit)

- **ComfyUI caches identical workflows.** Resubmitting the same JSON (same
  seed) yields `execution_cached` and completes in ~2 ms, so the queue never
  shows busy. Change the seed to force real work when testing the busy path.
- A 60-step FLUX.2 klein render takes roughly 5–10 s; poll the queue quickly
  if you're racing the busy window.
- `pkill -f model-guard` matches its own shell command line and kills the
  invoking shell — kill by PID instead.
- To test the guard without loading a huge model, point `GUARD_UPSTREAM` at a
  throwaway fake upstream and check that blocked requests get 503 while
  forwarded ones reach the fake.

## Verified behaviour

| Machine state | Request | Result |
|---|---|---|
| idle | POST guarded model | forwarded (upstream auth applies) |
| **busy** | POST guarded model | **503 blocked** |
| idle again | POST guarded model | forwarded |
| any | POST unguarded model | always forwarded |
| any | GET `/v1/models` | always forwarded |
| any | POST model matching a glob (`qwen*`, `*-35b-*`) | guarded per rule |
| any | condition check fails, fail-open | forwarded |
| any | condition check fails, fail-closed | 503 blocked |
| config file edited | — | hot-reloaded within ~2 s; invalid edits rejected |
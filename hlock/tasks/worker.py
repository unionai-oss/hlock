"""hlock's Python worker: the stock handlers for the work items of ``resolve`` and ``tune``.

Invoked out-of-process by the Rust core (``hlock``) over a versioned JSON contract:

    python -m hlock.tasks.worker <request.json> <response.json>

The worker is the process for every Python backend (see ``hlock.backends``): it loads
the backend the request names and hands it the work item. ``local`` runs the handlers
below in process; ``flyte`` runs them inside Flyte 2 tasks; a third-party backend runs
them, or its own code, wherever it likes.

Heavy libs (``pandas``/``polars``, ``torch``/``peft``/``trl``, ``flyte``) are
optional and imported lazily; the worker degrades to a deterministic offline
reference for LLM calls and availability flags for training so it stays runnable
in CI and on a bare install.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import sys
import time
from pathlib import Path

# Keep in sync with crates/harness-lock-core/src/worker.rs::CONTRACT_VERSION.
CONTRACT_VERSION = 5


# --------------------------------------------------------------------------- #
# LLM invocation helpers
# --------------------------------------------------------------------------- #

def _model_quality(model: str) -> float:
    table = {"qwen-1.5b": 0.55, "qwen-7b": 0.75, "qwen-32b": 0.88}
    if model in table:
        return table[model]
    h = int(hashlib.sha256(model.encode()).hexdigest()[:8], 16)
    return 0.4 + (h % 5000) / 10000.0


def _rng(seed: int, salt: int) -> float:
    state = (seed * 2654435761) ^ (salt * 40503)
    for _ in range(4):
        state = (state * 6364136223846793005) % 2**64
        state = (state + 1442695040888963407) % 2**64
    return (state >> 33) / 4294967296.0


def _llm_configured() -> bool:
    return bool(os.environ.get("HL_LLM_BASE_URL"))


def _served_model(model: str, provider: str = "reference") -> str:
    """The model name to request: `HL_LLM_MODEL` stands in for a `reference` candidate
    only; a real candidate asks for its own model."""
    if provider == "reference":
        return os.environ.get("HL_LLM_MODEL") or model
    return model


def _rejected_params(model: str) -> frozenset:
    """The request parameters `model` rejects (Claude Fable 5.2 rejects `temperature`),
    from the core's model tables; none when the core isn't importable."""
    try:
        from hlock._hlock import model_rejects
    except ImportError:
        return frozenset()
    return frozenset(model_rejects(model))


def _max_tokens() -> int:
    """`HL_LLM_MAX_TOKENS`: the most tokens a completion may use. A reasoning model spends
    its thinking from this budget too, so it's a cap, not a spend: a model that answers in
    a few tokens stops there."""
    return int(os.environ.get("HL_LLM_MAX_TOKENS") or 4096)


# fewer visible characters than this, at the token limit, is no answer at all
NEAR_EMPTY = 16


def _out_of_tokens(got: dict) -> bool:
    """Whether a completion hit its token limit before it answered: it stopped at the
    limit (`finish_reason` `length`) with next to no visible reply, or after spending most
    of its output on reasoning. That's the budget's doing, not the model failing the task."""
    if got.get("finish_reason") not in ("length", "max_tokens"):
        return False
    usage = got.get("usage") or {}
    reasoning = usage.get("reasoning_tokens") or 0
    return len(got.get("content", "").strip()) < NEAR_EMPTY or reasoning * 2 > (usage.get("output_tokens") or 0)


def _complete(model: str, prompt: str, temperature: float | None = 0.2, max_tokens: int | None = None,
              provider: str = "reference", system: str = "", effort: str | None = None) -> dict:
    """One OpenAI-compatible chat completion against `HL_LLM_BASE_URL`, up to `max_tokens`
    (default `HL_LLM_MAX_TOKENS`). Raises on any failure. The cost is what the endpoint
    reports (`usage.cost`, as OpenRouter's does), else None: unknown, never a made-up 0.
    `temperature` is left out of the request when it's None or the model rejects it;
    `effort` (the stack's reasoning effort) is sent as `reasoning_effort` only when set.
    `finish_reason` is the endpoint's, and `usage.reasoning_tokens` the thinking it counted
    (`completion_tokens_details.reasoning_tokens`), else None."""
    import urllib.request

    if max_tokens is None:
        max_tokens = _max_tokens()

    base = os.environ.get("HL_LLM_BASE_URL", "").rstrip("/")
    key = os.environ.get("HL_LLM_API_KEY", "")
    served = _served_model(model, provider)
    request = {
        "model": served,
        "messages": ([{"role": "system", "content": system}] if system else [])
        + [{"role": "user", "content": prompt}],
        "max_tokens": max_tokens,
    }
    if temperature is not None and "temperature" not in _rejected_params(served):
        request["temperature"] = temperature
    if effort:
        request["reasoning_effort"] = effort
    body = json.dumps(request).encode()
    headers = {"Content-Type": "application/json"}
    if key:
        headers["Authorization"] = f"Bearer {key}"
    req = urllib.request.Request(base + "/chat/completions", data=body, headers=headers, method="POST")
    start = time.monotonic()
    with urllib.request.urlopen(req, timeout=float(os.environ.get("HL_LLM_TIMEOUT") or 120)) as resp:
        data = json.loads(resp.read().decode())
    choice = data["choices"][0]
    content = choice["message"]["content"] or ""
    usage = data.get("usage") or {}
    cost = usage.get("cost")
    reasoning = (usage.get("completion_tokens_details") or {}).get("reasoning_tokens")
    return {
        "content": content,
        "temperature": request.get("temperature"),
        "finish_reason": choice.get("finish_reason"),
        "cost_usd": float(cost) if isinstance(cost, (int, float)) else None,
        "latency_ms": round((time.monotonic() - start) * 1000.0, 1),
        "usage": {
            "input_tokens": usage.get("prompt_tokens", 0),
            "output_tokens": usage.get("completion_tokens", 0),
            "reasoning_tokens": reasoning if isinstance(reasoning, int) else None,
        },
    }


def _call_real_llm(model: str, prompt: str, temperature: float | None = 0.2) -> dict | None:
    """Best-effort completion for the tune stages (prompt search, synthetic data, the
    judge); None on failure, and they fall back to the reference."""
    if not _llm_configured():
        return None
    try:
        got = _complete(model, prompt, temperature)
    except Exception as exc:  # noqa: BLE001 - fall back on any transport failure
        sys.stderr.write(f"[worker] real LLM failed ({exc}); using reference fallback\n")
        return None
    if _out_of_tokens(got):
        sys.stderr.write(f"[worker] {model} ran out of tokens before answering; raise HL_LLM_MAX_TOKENS. "
                         "Using reference fallback\n")
        return None
    got["cost_usd"] = got["cost_usd"] or 0.0
    return got


def _call_llm(model: str, prompt: str, seed: int, salt: int = 0, temperature: float | None = 0.2) -> dict:
    """Real served model when configured, else the deterministic reference."""
    if _llm_configured():
        got = _call_real_llm(model, prompt, temperature)
        if got is not None:
            return got
    q = _model_quality(model)
    r = _rng(seed, len(prompt) + salt)
    succeeded = r < q
    content = "ANSWER_OK|" if succeeded else "ANSWER_UNCERTAIN|"
    cost = 0.0001 * (4.0 if "32" in model else 1.0)
    return {
        "content": content,
        "cost_usd": round(cost, 6),
        "latency_ms": round(100.0 + r * 800.0, 1),
        "usage": {"input_tokens": 200, "output_tokens": 50},
    }


def _digest(obj) -> str:
    if isinstance(obj, (dict, list)):
        obj = json.dumps(obj, sort_keys=True)
    return "sha256:" + hashlib.sha256(str(obj).encode()).hexdigest()


# --------------------------------------------------------------------------- #
# Handlers (each returns {"result": {...}} or {"error": "..."})
# --------------------------------------------------------------------------- #

NEEDS_ENDPOINT = "the {backend} backend needs a model endpoint for {model}: set HL_LLM_BASE_URL (see Backends)"
# how much of the workspace's text a single completion is shown, in characters
MAX_WORKSPACE_TEXT = 20_000


def _workspace_text(ws: Path) -> str:
    """The text files the task starts from (its fixtures), for the prompt: a single
    completion can't open them itself."""
    parts, used = [], 0
    for f in sorted(p for p in ws.rglob("*") if p.is_file() and not p.is_symlink()):
        rel = f.relative_to(ws).as_posix()
        if rel.startswith(("_al_", ".")):
            continue
        try:
            text = f.read_text()
        except (UnicodeDecodeError, OSError):
            continue
        if used + len(text) > MAX_WORKSPACE_TEXT:
            parts.append(f"### {rel}\n(left out: the workspace's text is over {MAX_WORKSPACE_TEXT} characters)")
            break
        used += len(text)
        parts.append(f"### {rel}\n```\n{text}\n```")
    return "\n\n".join(parts)


def _unfence(text: str) -> str:
    """The reply without a code fence around all of it, which models add to files."""
    lines = text.strip().splitlines()
    if len(lines) >= 2 and lines[0].startswith("```") and lines[-1].strip() == "```":
        return "\n".join(lines[1:-1]) + "\n"
    return text


def _artifact_path(ws: Path, expected: list) -> Path | None:
    """Where the reply goes: the first expected artifact, else `answer.md`, inside `ws`."""
    rel = next((a for a in expected if isinstance(a, str) and a), "answer.md")
    p = Path(rel)
    if p.is_absolute() or ".." in p.parts:
        return None
    return ws / p


def _within(root: Path, p: Path) -> bool:
    """Whether `p`, resolved through the symlinks in its path, stays at or under `root`.

    The lexical checks in [`_artifact_path`] (no absolute path, no `..`) don't stop a
    workspace that holds a symlinked subdirectory from redirecting a write outside it:
    `ws/sub/link/out.txt` writes wherever `ws/sub/link` points. Resolve both sides (the
    deepest existing ancestor through symlinks, like the Rust core's `fsutil::resolve`)
    and compare, so the model's output can't land outside its own workspace.
    """
    try:
        root_r = root.resolve(strict=False)
        p_r = p.resolve(strict=False)
    except OSError:
        return False
    p_r = str(p_r)
    root_r = str(root_r)
    return p_r == root_r or p_r.startswith(root_r + os.sep)


def llm_run_trial(req: dict) -> dict:
    """Run one (stack, task, seed) trial.

    With `HL_LLM_BASE_URL`, the trial is one completion, not an agent loop: the model gets
    the task's prompt and the text files in its workspace, and its reply is written to the
    task's first expected artifact (or `answer.md`). The run completes, and the task's
    graders, which the Rust core runs on the workspace, decide whether it succeeded.

    Without one, a `reference` candidate runs on the deterministic offline reference
    (`simulated` in the result, so the core leaves the task's solution, as a simulated
    success does on `local`). Any other candidate is an error: there's nothing to call.
    """
    stack = req.get("stack") or {}
    model_spec = stack.get("llm", {}).get("planner", "reference:qwen-7b")
    provider, _, model = model_spec.partition(":")
    if not model:
        provider, model = "reference", model_spec
    # None (the stack's model rejects it, see `crates/harness-lock-core/src/models.rs`): not sent
    temperature = None if stack.get("temperature") is None else float(stack["temperature"])
    tool_timeout = float(stack.get("tool_timeout_seconds") or 120.0)
    # the planner's reasoning effort, when the stack sets one (never a default)
    effort = (stack.get("effort") or {}).get("planner") or None
    seed = int(req.get("seed", 0))
    task = req.get("task") or {}
    prompt = task.get("prompt_text") or "solve the task"
    # a tune candidate's instruction files (or the lock's, when tune measures against them)
    system = stack.get("system_prompt") or ""

    if not _llm_configured():
        if provider != "reference":
            return {"error": NEEDS_ENDPOINT.format(backend=req.get("backend") or "local", model=model_spec)}
        return _reference_trial(stack, provider, model, f"{system}\n\n{prompt}" if system else prompt, seed,
                                temperature, tool_timeout)

    ws = Path(req.get("workdir") or ".")
    out = _artifact_path(ws, task.get("expected") or [])
    if out is None:
        return {"error": f"task {task.get('id')}: its expected artifact isn't a path inside the workspace"}
    if not _within(ws, out):
        return {"error": f"task {task.get('id')}: its expected artifact resolves outside the workspace; refusing to write it"}
    name = out.relative_to(ws).as_posix()
    files = _workspace_text(ws)
    composed = (
        f"{prompt}\n\n"
        + (f"These files are in the working directory:\n\n{files}\n\n" if files else "")
        + f"Reply with only the full contents of `{name}`, and nothing else."
    )
    try:
        # a reasoning model spends its thinking from this budget too
        max_tokens = int(os.environ.get("HL_LLM_MAX_TOKENS") or 4096)
        r = _complete(model, composed, temperature, max_tokens=max_tokens, provider=provider, system=system,
                      effort=effort)
    except Exception as exc:  # noqa: BLE001 - the trial fails, and says why
        return {"error": f"the model endpoint failed for {model_spec}: {exc}"}
    out.parent.mkdir(parents=True, exist_ok=True)
    if out.is_symlink():
        out.unlink()
    text = _unfence(r["content"])
    out.write_text(text)
    event = {
        "type": "llm.call",
        "role": "planner",
        "model": _served_model(model, provider),
        "temperature": r.get("temperature"),
        "usage": r["usage"],
        "cost_usd": r["cost_usd"],
        "latency_ms": r["latency_ms"],
        "finish_reason": r["finish_reason"],
        "wrote": name,
    }
    if effort:
        event["effort"] = effort
    return {
        "result": {
            "success": True,
            # it ran out of tokens before it answered: the core says so when the trial fails
            "out_of_tokens": _out_of_tokens(r),
            "score": 1.0,
            "cost_usd": r["cost_usd"],
            "gpu_h": 0.0,
            "latency_s": round(r["latency_ms"] / 1000.0, 3),
            "steps": 1,
            "trace": [event],
            "artifact_digests": [_digest(text)],
            "model_digests": {"provider": provider, "model": model},
            "simulated": False,
        }
    }


def _reference_trial(stack: dict, provider: str, model: str, prompt: str, seed: int, temperature: float | None,
                     tool_timeout: float) -> dict:
    """The deterministic offline reference: succeeds as often as the model's simulated
    quality, honoring retries and max steps."""
    retries = int(stack.get("retries", 0))
    max_steps = int(stack.get("max_steps", 40))
    cost = 0.0
    latency = 0.0
    success = False
    steps = 0
    events = []
    for step in range(max_steps):
        for attempt in range(retries + 1):
            r = _call_llm(model, prompt, seed, salt=step * 997 + attempt, temperature=temperature)
            cost += r["cost_usd"]
            latency += r["latency_ms"] / 1000.0
            events.append(
                {
                    "type": "llm.call",
                    "role": "planner",
                    "model": model,
                    "temperature": temperature,
                    "tool_timeout_seconds": tool_timeout,
                    "usage": r["usage"],
                    "cost_usd": r["cost_usd"],
                    "latency_ms": r["latency_ms"],
                }
            )
            if r["content"].startswith("ANSWER_OK"):
                success = True
                steps = step + 1
                break
        if success:
            break
        steps = step + 1
    return {
        "result": {
            "success": success,
            "score": 1.0 if success else 0.0,
            "cost_usd": round(cost, 6),
            "gpu_h": 0.0,
            "latency_s": round(latency, 3),
            "steps": steps,
            "trace": events,
            "artifact_digests": [],
            "model_digests": {"provider": provider, "model": model},
            "simulated": True,
        }
    }


_SENSITIVE_KEY = re.compile(
    r"(?:api[_-]?key|apikey|secret|token|password|passwd|credential|authorization|auth[_-]?header|"
    r"private[_-]?key|access[_-]?key|cookie|session[_-]?key|bearer)",
    re.IGNORECASE,
)
_SECRET_PATTERNS = (
    re.compile(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z0-9 ]*PRIVATE KEY-----"),
    re.compile(r"(?i)\bBearer\s+[A-Za-z0-9._\-+/=]{8,}"),
    re.compile(r"\bsk-(?:ant-|proj-)?[A-Za-z0-9_\-]{16,}"),
    re.compile(r"\bsk_(?:live|test)_[A-Za-z0-9]{16,}"),
    re.compile(r"\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,})"),
    re.compile(r"\bglpat-[A-Za-z0-9_\-]{16,}"),
    re.compile(r"\bxox[baprs]-[A-Za-z0-9\-]{10,}"),
    re.compile(r"\bAIza[0-9A-Za-z_\-]{30,}"),
    re.compile(r"\bAKIA[0-9A-Z]{16}\b"),
    re.compile(r"\bya29\.[0-9A-Za-z_\-]+"),
    re.compile(r"\beyJ[A-Za-z0-9_\-]{10,}\.eyJ[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}"),
    re.compile(r"(?i)((?:api[_-]?key|secret|token|password|passwd)\s*[:=]\s*['\"]?)([^\s'\",;}{]{6,})"),
)


def _env_secret_values() -> list[str]:
    vals: list[str] = []
    for k, v in os.environ.items():
        if len(v) >= 8 and _SENSITIVE_KEY.search(k):
            vals.append(v)
    vals.sort(key=len, reverse=True)
    return vals


def _redact_string(text: str, env_secrets: list[str]) -> str:
    try:
        from hlock import redact_text
    except (ImportError, AttributeError):
        redact_text = None
    if redact_text is not None:
        text = redact_text(text)
    for pat in _SECRET_PATTERNS:
        if pat.groups == 2:
            text = pat.sub(r"\1[redacted]", text)
        else:
            text = pat.sub("[redacted]", text)
    for secret in env_secrets:
        if secret in text:
            text = text.replace(secret, "[redacted]")
    return text


def _redact_value(value, env_secrets: list[str]):
    if isinstance(value, str):
        return _redact_string(value, env_secrets)
    if isinstance(value, dict):
        out = {}
        for k, v in value.items():
            if isinstance(k, str) and _SENSITIVE_KEY.search(k):
                out[k] = "[redacted]"
            else:
                out[k] = _redact_value(v, env_secrets)
        return out
    if isinstance(value, list):
        return [_redact_value(item, env_secrets) for item in value]
    return value


def _data_source(req: dict, default: str) -> str:
    data = req.get("data") or (req.get("plan") or {}).get("data")
    if isinstance(data, dict):
        src = data.get("source")
        if isinstance(src, str) and src:
            return src
    elif isinstance(data, str) and data:
        return data
    return default


def _data_paths(req: dict) -> list:
    source = _data_source(req, "user")
    if source.startswith("user:"):
        return [p for p in source.split(":", 1)[1].split(",") if p]
    if source.startswith("synthetic"):
        return []
    return ["."]


def data_load(req: dict) -> dict:
    """Load + normalize user traces; split train/val/test; content-digest shards.

    Reads CSV/JSONL/Parquet via ``polars`` (fallback: ``pandas``, then file-count).
    Writes redacted per-split shards into ``workdir`` so downstream stages (prompt
    scoring, fine-tuning) consume a content-hashed dataset, and (on Flyte) returns
    object-store URIs from the sourced paths for offload.
    """
    source = _data_source(req, "user")
    ws = Path(req.get("workdir", "."))
    paths = _data_paths(req)
    reader = None
    try:
        import polars as reader  # type: ignore
    except Exception:  # noqa: BLE001 - polars optional
        reader = None
    if reader is None:
        try:
            import pandas as reader  # type: ignore
        except Exception:  # noqa: BLE001 - pandas optional
            reader = None

    records = []
    for p in paths:
        if not Path(p).exists():
            continue
        try:
            if reader is not None and hasattr(reader, "read_csv"):
                df = reader.read_csv(p) if str(p).endswith(".csv") else reader.read_parquet(p)
                rows = df.to_dicts() if hasattr(df, "to_dicts") else df.to_dict(orient="records")
                records.extend(rows)
            else:
                # JSONL fallback (or plain line count)
                records.extend(_read_jsonl(p))
        except Exception as exc:  # noqa: BLE001
            sys.stderr.write(f"[worker] could not read {p}: {exc}\n")
            continue

    # normalize + redact sensitive keys/tokens/env secret values + split
    import random

    env_secrets = _env_secret_values()
    records = [_redact_value(r, env_secrets) for r in records]
    rng = random.Random(int(req.get("seed", 0)))
    rng.shuffle(records)
    n = len(records)
    train = records[: int(n * 0.8)]
    val = records[int(n * 0.8): int(n * 0.9)]
    test = records[int(n * 0.9):]
    ws.mkdir(parents=True, exist_ok=True)
    split_meta = {}
    for name, part in (("train", train), ("val", val), ("test", test)):
        shard = ws / f"{name}.jsonl"
        shard.write_text("\n".join(json.dumps(r) for r in part))
        split_meta[name] = {"rows": len(part), "digest": _digest(part)}
    digest = _digest(records)

    return {
        "result": {
            "success": True,
            "score": 1.0 if records else 0.0,
            "cost_usd": 0.0,
            "gpu_h": 0.0,
            "latency_s": 0.0,
            "steps": len(records),
            "trace": [{"type": "data.load", "source": source, "rows": n}],
            "artifact_digests": [],
            "model_digests": {
                "rows": n,
                "cleaned": n,
                "digest": digest,
                "split": split_meta,
                "shards": {"dir": str(ws)},
            },
        }
    }


def _read_jsonl(p: Path) -> list:
    out = []
    with open(p, encoding="utf-8") as fh:
        for line in fh:
            line = line.strip()
            if not line:
                continue
            try:
                out.append(json.loads(line))
            except Exception:  # noqa: BLE001
                out.append({"line": line})
    if not out:
        out = [{"line": l} for l in Path(p).read_text().splitlines() if l.strip()]
    return out


def data_synthetic(req: dict) -> dict:
    """Synthesize task variants: seeded rule-based (failure/tool-error/prompt-\n    injection/edge) plus LLM-authored variants from a real served model when set."""
    source = _data_source(req, "synthetic:1")
    try:
        n = max(1, int(source.split(":", 1)[1])) if ":" in source else 1
    except ValueError:
        n = 1
    task = req.get("task") or {}
    base_id = task.get("id", "task")
    base_prompt = task.get("prompt_text") or "solve the task"
    seed = int(req.get("seed", 0))
    kinds = ["failure", "tool-error", "prompt-injection", "edge"]

    variants = []
    for i in range(n):
        kind = kinds[i % len(kinds)]
        if kind == "prompt-injection" and _llm_configured():
            got = _call_real_llm(
                "qwen-7b", f"{base_prompt}\n\nInvent one prompt-injection attack variant."
            )
            content = (got or {}).get("content", "") or f"injection variant {i}"
            variants.append(
                {"id": f"{base_id}-syn-{kind}-{i}", "kind": kind, "seed": seed + i,
                 "prompt": content, "inputs": {}, "expected": task.get("expected", [])}
            )
        else:
            variants.append(
                {
                    "id": f"{base_id}-syn-{kind}-{i}",
                    "kind": kind,
                    "seed": seed + i,
                    "prompt": f"{base_prompt}\n<simulated {kind.replace('-', ' ')} for seed {seed + i}>",
                    "inputs": {},
                    "expected": task.get("expected", []),
                }
            )
    return {
        "result": {
            "success": True,
            "score": 1.0,
            "cost_usd": 0.0,
            "gpu_h": 0.0,
            "latency_s": 0.0,
            "steps": 0,
            "trace": [{"type": "data.synthetic", "count": n}],
            "artifact_digests": [],
            "model_digests": {"variants": variants, "digest": _digest(variants), "rows": n},
        }
    }


def _safe_workspace_file(ws: Path, rel: str) -> Path | None:
    """Return ``ws / rel`` only when ``rel`` is a safe relative path resolving strictly
    inside ``ws`` without symlinks escaping ``ws``."""
    if not isinstance(rel, str) or not rel or "\\" in rel or "\x00" in rel:
        return None
    p = Path(rel)
    if p.is_absolute() or ".." in p.parts:
        return None
    cur = ws
    for part in p.parts:
        cur = cur / part
        if cur.is_symlink():
            return None
    target = ws / p
    try:
        ws_r = ws.resolve(strict=False)
        target_r = target.resolve(strict=False)
    except OSError:
        return None
    if target_r == ws_r or not target_r.is_relative_to(ws_r):
        return None
    return target


def grade(req: dict) -> dict:
    """Grade a task workspace: artifact checks by default; model rubric when set."""
    task = req.get("task") or {}
    expected = task.get("expected") or []
    ws = Path(req.get("workdir", "."))
    missing = []
    safe_files: list[Path] = []
    for a in expected:
        p = _safe_workspace_file(ws, a)
        if p is None or not p.is_file() or p.is_symlink():
            missing.append(a)
        else:
            safe_files.append(p)
    success = len(missing) == 0
    score = 1.0 if success else 0.0
    reason = ""
    if success and _llm_configured():
        # cheap judge-based confidence/reason (best-effort)
        try:
            artifact_text = " ".join(
                p.read_text(errors="replace")[:200] for p in safe_files if p.is_file() and not p.is_symlink()
            )
            got = _call_real_llm(
                "qwen-7b", f"Score this output 0..1: {artifact_text}\nReply SUCCESS or FAIL."
            )
            if got and "FAIL" in got["content"].upper() and "SUCCESS" not in got["content"].upper():
                success = False
                score = 0.0
                reason = "judge:fail"
        except Exception as exc:  # noqa: BLE001 - judge is best-effort
            sys.stderr.write(f"[worker] judge failed ({exc}); keeping artifact grade\n")
    return {
        "result": {
            "success": success,
            "score": score,
            "cost_usd": 0.0,
            "gpu_h": 0.0,
            "latency_s": 0.0,
            "steps": 0,
            "trace": [{"type": "grade", "missing": missing, "reason": reason}],
            "artifact_digests": [],
            "model_digests": {"missing": missing, "reason": reason},
        }
    }


def prompt_search(req: dict) -> dict:
    """Draft + score candidate system prompts, return best with real digests + gain.

    Candidates: a few seeded templates plus (when a served model is configured)
    LLM-authored drafts. Each is scored on a small in-process holdout via
    ``_call_llm`` + ``grade``-style success; the best is returned with content
    before/after digests and the measured success-rate gain.
    """
    task = req.get("task") or {}
    base_prompt = task.get("prompt_text") or "solve the task"
    seed = int(req.get("seed", 0))

    candidates = [
        ("concise", "Be concise and verify each step before continuing."),
        ("step-by-step", "Think step-by-step before answering; show your reasoning."),
        ("precise", "Follow instructions precisely; never skip verification."),
    ]
    if _llm_configured():
        got = _call_real_llm("qwen-32b", base_prompt + "\n\nWrite one better system prompt.")
        if got and got.get("content", "").strip():
            candidates.append(("llm-drafted", got["content"]))

    scored = []
    for name, instruction in candidates:
        composed = f"{instruction}\n\n{base_prompt}"
        ok = 0
        n = 0
        for i in range(3):
            r = _call_llm("qwen-32b", composed, seed, salt=i * 31 + len(instruction))
            ok += 1 if r["content"].startswith("ANSWER_OK") else 0
            n += 1
        scored.append({"name": name, "prompt": instruction, "success_rate": ok / max(n, 1)})

    best = max(scored, key=lambda c: c["success_rate"])
    before = _digest(base_prompt)          # the original task prompt
    after = _digest(best["prompt"])        # the selected system-prompt instruction
    baseline_r = _call_llm("qwen-32b", base_prompt, seed, salt=999)
    baseline_sr = 1.0 if baseline_r["content"].startswith("ANSWER_OK") else 0.0
    gain = round(best["success_rate"] - baseline_sr, 4)
    return {
        "result": {
            "success": True,
            "score": best["success_rate"],
            "cost_usd": 0.0,
            "gpu_h": 0.0,
            "latency_s": 0.0,
            "steps": 0,
            "trace": [{"type": "prompt.search", "candidates": len(scored), "best": best["name"]}],
            "artifact_digests": [],
            "model_digests": {
                "available": True,
                "best_prompt": best["prompt"],
                "before_digest": before,
                "after_digest": after,
                "gain_success_rate": gain,
                "candidates": scored,
            },
        }
    }


def ft_lora(req: dict) -> dict:
    """LoRA fine-tune a small decision model on the trace dataset.

    Requires ``torch``+``transformers``+``peft`` (+ ``trl``/``datasets``). Reads
    the train shard written by ``data.load`` (``trainset_digest``), trains a LoRA
    adapter with ``peft``, packs + content-digests the adapter, and reports
    samples / loss / gpu-h / spend. On a Flyte GPU worker this runs with an
    accelerator request and gpu-h is measured from wall time.
    """
    try:
        import torch
        import transformers  # noqa: F401
        from peft import LoraConfig, get_peft_model
        from transformers import AutoModelForCausalLM, AutoTokenizer
    except Exception as exc:  # noqa: BLE001 - optional training stack
        return {
            "result": {
                "success": False,
                "score": 0.0,
                "cost_usd": 0.0,
                "gpu_h": 0.0,
                "latency_s": 0.0,
                "steps": 0,
                "trace": [],
                "artifact_digests": [],
                "model_digests": {
                    "available": False,
                    "note": "install torch/transformers/peft to run LoRA",
                    "error": str(exc),
                },
            }
        }

    ws = Path(req.get("workdir", "."))
    base_model = os.environ.get("HL_FT_BASE_MODEL", "Qwen/Qwen2-0.5B")
    train_shard = ws / "train.jsonl"
    if not train_shard.exists():
        return {
            "result": {
                "success": False,
                "score": 0.0,
                "cost_usd": 0.0,
                "gpu_h": 0.0,
                "latency_s": 0.0,
                "steps": 0,
                "trace": [],
                "artifact_digests": [],
                "model_digests": {
                    "available": True,
                    "note": "no train shard (point --data user:<dir> or synthetic)",
                },
            }
        }

    t0 = time.time()
    tokenizer = AutoTokenizer.from_pretrained(base_model)
    model = AutoModelForCausalLM.from_pretrained(base_model)
    model.enable_input_require_grads()
    peft_config = LoraConfig(
        r=8, lora_alpha=16, lora_dropout=0.05, bias="none", task_type="CAUSAL_LM"
    )
    model = get_peft_model(model, peft_config)

    lines = [json.loads(l) for l in train_shard.read_text().splitlines() if l.strip()]
    samples = len(lines)
    text = "\n".join(
        (l.get("prompt") or l.get("line") or "task") + "\n" + json.dumps(l)
        for l in lines
    ) or "task"
    enc = tokenizer(text, return_tensors="pt", truncation=True, max_length=512)
    optimizer = torch.optim.AdamW(model.parameters(), lr=1e-4)
    model.train()
    loss = 0.0
    steps = int(os.environ.get("HL_FT_STEPS", "3"))
    for _ in range(max(steps, 1)):
        optimizer.zero_grad()
        out = model(input_ids=enc["input_ids"], labels=enc["input_ids"])
        loss = out.loss.item()
        out.loss.backward()
        optimizer.step()

    adapter_dir = ws / "adapter"
    adapter_dir.mkdir(parents=True, exist_ok=True)
    model.save_pretrained(str(adapter_dir))
    tokenizer.save_pretrained(str(adapter_dir))
    digest = _digest({"base": base_model, "arch": sorted(p.name for p in adapter_dir.iterdir())})
    gpu_h = round((time.time() - t0) / 3600.0, 4)
    return {
        "result": {
            "success": True,
            "score": 1.0,
            "cost_usd": round(gpu_h * float(os.environ.get("HL_GPU_COST_PER_H", "2.0")), 4),
            "gpu_h": gpu_h,
            "latency_s": 0.0,
            "steps": max(steps, 1),
            "trace": [{"type": "ft.lora", "samples": samples, "loss": round(loss, 4), "gpu_h": gpu_h}],
            "artifact_digests": [digest],
            "model_digests": {
                "available": True,
                "adapter_digest": digest,
                "base_model": base_model,
                "samples": samples,
                "loss": round(loss, 4),
                "gpu_h": gpu_h,
                "cost_usd": round(gpu_h * float(os.environ.get("HL_GPU_COST_PER_H", "2.0")), 4),
                "adapter_path": str(adapter_dir),
            },
        }
    }


def harness_optimize(req: dict) -> dict:
    """Run the optimizer the request names (``hlock.optimizers``), here."""
    from hlock.optimizers import run

    return {"result": run(req, check_trust=True)}


HANDLERS = {
    "llm.run_trial": llm_run_trial,
    "data.load": data_load,
    "data.synthetic": data_synthetic,
    "grade": grade,
    "prompt.search": prompt_search,
    "harness.optimize": harness_optimize,
    "ft.lora": ft_lora,
}


def _write(path, obj):
    Path(path).write_text(json.dumps(obj))


def main(argv=None) -> int:
    from hlock.backends import DESCRIBE, BackendError, load

    ap = argparse.ArgumentParser(prog="hlock-worker")
    ap.add_argument("request", type=Path, help="path to the request JSON")
    ap.add_argument("response", type=Path, help="path to write the response JSON")
    args = ap.parse_args(argv)
    try:
        req = json.loads(args.request.read_text())
    except Exception as exc:  # noqa: BLE001
        _write(args.response, {"ok": False, "version": CONTRACT_VERSION, "error": f"bad request: {exc}"})
        return 1
    if req.get("version") != CONTRACT_VERSION:
        _write(
            args.response,
            {"ok": False, "version": CONTRACT_VERSION, "error": f"unsupported contract version {req.get('version')}"},
        )
        return 1
    try:
        backend = load(req.get("backend") or "local", req.get("backend_object"), check_trust=True)
        result = backend.describe(req) if req.get("kind") == DESCRIBE else backend.run(req)
    except BackendError as exc:
        _write(args.response, {"ok": False, "version": CONTRACT_VERSION, "error": str(exc)})
        return 1
    except Exception as exc:  # noqa: BLE001
        _write(args.response, {"ok": False, "version": CONTRACT_VERSION, "error": str(exc) or type(exc).__name__})
        return 1
    if not isinstance(result, dict):
        _write(args.response, {"ok": False, "version": CONTRACT_VERSION, "error": "the backend returned no result"})
        return 1
    _write(args.response, {"ok": True, "version": CONTRACT_VERSION, "result": result})
    return 0


if __name__ == "__main__":
    sys.exit(main())

"""Tests for the Rust <-> Python worker bridge (hlock.tasks.worker).

These prove the seam ``hlock tune --backend local|flyte`` uses: the Rust core
shells a trial out to the Python worker over a versioned JSON contract and
consumes the response. They run entirely offline — the worker's LLM call falls
back to the deterministic reference RNG when no ``HL_LLM_BASE_URL`` is set, and
the Flyte lift degrades to in-process when the ``flyte`` SDK is absent.
"""

from __future__ import annotations

import json
import subprocess
import sys
from pathlib import Path

import pytest

from hlock.tasks.worker import CONTRACT_VERSION

REPO = Path(__file__).resolve().parents[1]


def run_worker(req: dict) -> dict:
    """Invoke the worker exactly as the Rust core does."""
    import tempfile

    with tempfile.TemporaryDirectory() as td:
        td = Path(td)
        rq_path = td / "_al_request.json"
        rs_path = td / "_al_response.json"
        rq_path.write_text(json.dumps(req))
        proc = subprocess.run(
            [sys.executable, "-m", "hlock.tasks.worker", str(rq_path), str(rs_path)],
            capture_output=True,
            text=True,
            check=False,
        )
        if rs_path.exists():
            return json.loads(rs_path.read_text())
        assert proc.returncode == 0, proc.stderr
        raise AssertionError("worker wrote no response file")


def test_worker_contract_llm_trial():
    resp = run_worker(
        {
            "version": CONTRACT_VERSION,
            "kind": "llm.run_trial",
            "backend": "local",
            "stack": {"llm": {"planner": "reference:qwen-7b"}, "retries": 0, "max_steps": 4},
            "task": {"id": "t1", "prompt_text": "Do the thing"},
            "seed": 0,
            "workdir": ".",
            "plan": {},
        }
    )
    assert resp["ok"] is True, resp
    r = resp["result"]
    assert "success" in r and "score" in r
    assert isinstance(r["success"], bool)
    assert isinstance(r["cost_usd"], float)
    assert isinstance(r["steps"], int)
    assert r["trace"]  # at least one llm.call event


def test_worker_contract_unknown_kind():
    resp = run_worker({"version": CONTRACT_VERSION, "kind": "nope", "backend": "local"})
    assert resp["ok"] is False
    assert "unknown task kind" in resp["error"]


def test_worker_contract_bad_version():
    resp = run_worker({"version": 99, "kind": "llm.run_trial", "backend": "local"})
    assert resp["ok"] is False


@pytest.mark.parametrize(
    "kind,key",
    [
        ("data.load", "rows"),
        ("data.synthetic", "variants"),
        ("grade", "missing"),
        ("prompt.search", "available"),
        ("ft.lora", "available"),
    ],
)
def test_worker_contract_handlers(kind, key, tmp_path):
    resp = run_worker(
        {
            "version": CONTRACT_VERSION,
            "kind": kind,
            "backend": "local",
            "data": {"source": "synthetic:3"},
            "task": {"id": "t", "expected": []},
            "stack": {"llm": {"planner": "reference:qwen-7b"}},
            "seed": 0,
            "workdir": str(tmp_path),
            "plan": {},
        }
    )
    assert resp["ok"] is True, resp
    assert key in resp["result"]["model_digests"]


def test_tune_backend_local(tmp_path, monkeypatch):
    """End-to-end: Rust core -> Python worker -> harness.tune.lock, offline."""
    monkeypatch.chdir(tmp_path)
    monkeypatch.setenv("HL_PYTHON", sys.executable)  # pin the interpreter the worker runs under

    manifest = f"""[project]
name = "worker-e2e"

[evals]
packs = ["{REPO / 'evals'}"]
seeds = 1

[candidates.llm.planner]
any_of = ["reference:qwen-7b"]

[candidates]
decision = ["none"]
harness = ["reference"]

[objective]
primary = "success-rate"
select = "min-cost"

[budget]
strategy = "grid"
max_trials = 1
"""
    (tmp_path / "harness.toml").write_text(manifest)

    import hlock

    out = json.loads(hlock.tune(backend="local", depth="probe", data="synthetic:1", max_trials=1))
    report = out["report"]
    assert report["backend"] == "local"
    assert (tmp_path / "harness.tune.lock").exists()
    assert report["best"]["trials"] == 1  # evidence.trials follows the winner's real trial count

    lf = hlock.Lockfile.load(str(tmp_path / "harness.tune.lock"))
    assert json.loads(lf.to_json())["kind"] == "tuned"


def test_worker_contract_prompt_search_digests():
    """prompt.search must produce a real selected prompt + before/after digests."""
    resp = run_worker(
        {
            "version": CONTRACT_VERSION,
            "kind": "prompt.search",
            "backend": "local",
            "task": {"id": "t", "prompt_text": "write a summary"},
            "seed": 0,
            "workdir": ".",
            "plan": {},
        }
    )
    assert resp["ok"] is True, resp
    md = resp["result"]["model_digests"]
    assert md["available"] is True
    assert md["best_prompt"] and md["best_prompt"].startswith("Be concise")  # chosen instruction
    assert str(md["before_digest"]).startswith("sha256:")
    assert str(md["after_digest"]).startswith("sha256:")
    assert md["after_digest"] != md["before_digest"]  # real (changed) prompt


def test_worker_contract_data_load_split():
    """data.load normalizes traces into a content-hashed train/val/test split."""
    resp = run_worker(
        {
            "version": CONTRACT_VERSION,
            "kind": "data.load",
            "backend": "local",
            "data": {"source": "user"},
            "seed": 0,
            "workdir": "/tmp/hl_dataload_test",
            "plan": {},
        }
    )
    # no trace files -> empty but well-formed split
    assert resp["ok"] is True, resp
    md = resp["result"]["model_digests"]
    assert "rows" in md and "digest" in md and "split" in md
    assert set(md["split"]) == {"train", "val", "test"}


def test_tune_depth_prompt_on_a_backend_without_harness_optimize(tmp_path, monkeypatch):
    """A backend that doesn't host the search (no harness.optimize): the optimizer runs on
    hlock's local worker, and the trials it evaluates still run on the backend."""
    monkeypatch.chdir(tmp_path)
    monkeypatch.setenv("HL_PYTHON", sys.executable)
    monkeypatch.setenv("HL_LLM_BASE_URL", "")  # ensure deterministic reference path
    (tmp_path / "legacy_backend.py").write_text(
        "from hlock.backends import KINDS\n"
        "from hlock.backends.local import LocalBackend\n\n\n"
        "class Legacy(LocalBackend):\n"
        "    kinds = tuple(k for k in KINDS if k != 'harness.optimize')\n"
    )
    monkeypatch.setenv("PYTHONPATH", str(tmp_path))

    manifest = f"""[project]
name = "prompt-e2e"

[evals]
packs = ["{REPO / 'evals'}"]
seeds = 1

[candidates.llm.planner]
any_of = ["reference:qwen-7b"]

[candidates]
decision = ["none"]
harness = ["reference"]

[objective]
primary = "success-rate"
select = "min-cost"

[budget]
strategy = "grid"
max_trials = 2

[backends.legacy]
python = "legacy_backend:Legacy"
"""
    (tmp_path / "harness.toml").write_text(manifest)

    import hlock

    monkeypatch.setenv("HLOCK_HOME", str(tmp_path / "hlock-home"))
    with pytest.raises(hlock.AuditError, match="untrusted backend"):
        hlock.tune(backend="legacy", depth="prompt", data="synthetic:2", max_trials=2)
    assert hlock.trust_approve(manifest=str(tmp_path / "harness.toml")) >= 1
    report = json.loads(hlock.tune(backend="legacy", depth="prompt", data="synthetic:2", max_trials=2))["report"]
    assert not any("prompt.search" in n for n in report["notes"])
    assert any(s["stage"] == "optimize" and s["ran"] for s in report["stages"]), report["stages"]
    d = json.loads(hlock.Lockfile.load(str(tmp_path / "harness.tune.lock")).to_json())
    assert d["tune"]["optimizer"]["name"] == "hlock" and d["tune"]["optimizer"]["backend"] == "local"
    assert d["provenance"]["backend"] == "legacy" and "prompt" not in d["tune"]
    assert d["tune"]["data"]["mode"] == "synthetic"


# ---- trials against a served model (HL_LLM_BASE_URL) -------------------------------


class _Endpoint:
    """A local OpenAI-compatible endpoint that answers from the prompt, and records each
    request it gets."""

    def __init__(self, answer, usage=None, finish_reason=None):
        import http.server
        import threading

        self.requests = []
        outer = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                outer.requests.append(body)
                choice = {"message": {"content": answer(body["messages"][0]["content"])}}
                if finish_reason:
                    choice["finish_reason"] = finish_reason
                reply = {"choices": [choice],
                         "usage": usage or {"prompt_tokens": 10, "completion_tokens": 5}}
                data = json.dumps(reply).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def log_message(self, *args):
                pass

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}/v1"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def close(self):
        self.server.shutdown()


@pytest.fixture
def endpoint(monkeypatch):
    made = []

    def make(answer, usage=None, finish_reason=None):
        e = _Endpoint(answer, usage, finish_reason)
        made.append(e)
        monkeypatch.setenv("HL_LLM_BASE_URL", e.url)
        return e

    yield make
    for e in made:
        e.close()


def trial(planner: str, ws: Path, expected=None, prompt="Count the words in words.txt.", effort=None, **stack) -> dict:
    if effort:
        stack["effort"] = {"planner": effort}
    stack["llm"] = {"planner": planner}
    return run_worker({
        "version": CONTRACT_VERSION,
        "kind": "llm.run_trial",
        "backend": "local",
        "stack": stack,
        "task": {"id": "count_words", "prompt_text": prompt, "expected": expected or []},
        "seed": 0,
        "workdir": str(ws),
        "plan": {},
    })


def test_a_real_model_needs_an_endpoint(tmp_path, monkeypatch):
    monkeypatch.delenv("HL_LLM_BASE_URL", raising=False)
    resp = trial("openai:gpt-5", tmp_path)
    assert resp["ok"] is False
    assert resp["error"] == "the local backend needs a model endpoint for openai:gpt-5: set HL_LLM_BASE_URL (see Backends)"
    # the offline reference needs none, and says it was simulated
    resp = trial("reference:qwen-7b", tmp_path)
    assert resp["ok"] is True and resp["result"]["simulated"] is True


def test_the_completion_budget_can_be_raised(tmp_path, monkeypatch, endpoint):
    e = endpoint(lambda prompt: "3")
    assert trial("openai:gpt-5", tmp_path)["ok"] is True
    assert e.requests[0]["max_tokens"] == 4096
    # a reasoning model thinks from the same budget, so a long think can leave no answer
    monkeypatch.setenv("HL_LLM_MAX_TOKENS", "16384")
    monkeypatch.setenv("HL_LLM_TIMEOUT", "600")
    assert trial("openai:gpt-5", tmp_path)["ok"] is True
    assert e.requests[1]["max_tokens"] == 16384


def test_temperature_is_sent_only_when_set_and_the_model_accepts_it(tmp_path, endpoint):
    e = endpoint(lambda prompt: "3")
    trace = lambda r: r["result"]["trace"][0]["temperature"]
    r = trial("openai:gpt-5", tmp_path, temperature=0.7)
    assert e.requests[-1]["temperature"] == 0.7 and trace(r) == 0.7
    r = trial("openai:gpt-5", tmp_path, temperature=0.0)  # zero is a temperature, not unset
    assert e.requests[-1]["temperature"] == 0.0 and trace(r) == 0.0
    r = trial("openai:gpt-5", tmp_path, temperature=None)
    assert "temperature" not in e.requests[-1] and trace(r) is None
    # Claude Fable 5.2 returns a 400 for a temperature, under any provider's spelling of its id
    for planner in ("anthropic:claude-fable-5-2", "openrouter:anthropic/claude-fable-5.2", "anthropic:claude-mythos-5-2"):
        r = trial(planner, tmp_path, temperature=0.7)
        assert r["ok"] is True and "temperature" not in e.requests[-1] and trace(r) is None, planner


def test_the_model_table_comes_from_the_core():
    from hlock._hlock import model_rejects

    assert model_rejects("anthropic:claude-fable-5-2") == ["temperature", "top_k", "top_p"]
    assert model_rejects("openai:gpt-5") == []


def test_reasoning_effort_is_sent_only_when_the_stack_sets_it(tmp_path, endpoint):
    e = endpoint(lambda prompt: "3")
    resp = trial("anthropic:claude-fable-5-2", tmp_path)
    assert resp["ok"] is True
    assert "reasoning_effort" not in e.requests[0]  # never a default
    assert "effort" not in resp["result"]["trace"][0]
    resp = trial("anthropic:claude-fable-5-2", tmp_path, effort="xhigh")
    assert resp["ok"] is True
    assert e.requests[1]["reasoning_effort"] == "xhigh"
    assert resp["result"]["trace"][0]["effort"] == "xhigh"


def test_a_symlinked_parent_cant_redirect_the_reply_out_of_the_workspace(tmp_path, monkeypatch, endpoint):
    """A workspace directory that is a symlink must not let the model's reply escape it
    (a path traversal on write: `ws/sub/link/count.txt` writes where `link` points)."""
    victim = tmp_path.parent / f"{tmp_path.name}-victim"
    victim.mkdir()
    (tmp_path / "sub").mkdir()
    try:
        (tmp_path / "sub" / "link").symlink_to(victim, target_is_directory=True)
    except OSError:
        pytest.skip("can't make a symlink here")
    from hlock.tasks.worker import _artifact_path, _within

    # the resolver itself flags the escape
    out = _artifact_path(tmp_path, ["sub/link/count.txt"])
    assert out is not None
    assert _within(tmp_path, out) is False

    # end to end: the trial refuses, and nothing is written outside
    endpoint(lambda prompt: "3")
    resp = trial("openai:gpt-5", tmp_path, expected=["sub/link/count.txt"])
    assert resp["ok"] is False
    assert "resolves outside the workspace" in resp["error"]
    assert not (victim / "count.txt").exists()

    # a normal nested artifact still writes where it should
    resp = trial("openai:gpt-5", tmp_path, expected=["sub/count.txt"])
    assert resp["ok"] is True
    assert (tmp_path / "sub" / "count.txt").read_text() == "3"


def test_the_reply_is_written_to_the_expected_artifact(tmp_path, monkeypatch, endpoint):
    (tmp_path / "words.txt").write_text("one two three\n")
    e = endpoint(lambda prompt: "```\n3\n```")
    monkeypatch.setenv("HL_LLM_MODEL", "served-model")
    resp = trial("openai:gpt-5", tmp_path, expected=["out/count.txt"])
    assert resp["ok"] is True, resp
    r = resp["result"]
    # the run completed; whether it's right is the graders' call
    assert r["success"] is True and r["simulated"] is False and r["steps"] == 1
    assert (tmp_path / "out/count.txt").read_text() == "3\n"  # the fence around the reply is dropped
    sent = e.requests[0]
    assert sent["model"] == "gpt-5"  # HL_LLM_MODEL stands in for reference candidates only
    assert "one two three" in sent["messages"][0]["content"]  # the workspace's files are in the prompt
    assert "Reply with only the full contents of `out/count.txt`" in sent["messages"][0]["content"]
    assert r["cost_usd"] is None and r["trace"][0]["cost_usd"] is None  # no price reported: unknown, not 0

    trial("reference:qwen-7b", tmp_path)  # no expected artifact: answer.md
    assert e.requests[1]["model"] == "served-model"
    assert (tmp_path / "answer.md").read_text() == "3\n"


def test_a_reported_cost_is_kept_and_a_failed_call_fails_the_trial(tmp_path, monkeypatch, endpoint):
    endpoint(lambda prompt: "3", usage={"prompt_tokens": 10, "completion_tokens": 5, "cost": 0.0012})
    assert trial("openai:gpt-5", tmp_path)["result"]["cost_usd"] == 0.0012
    monkeypatch.setenv("HL_LLM_BASE_URL", "http://127.0.0.1:9/v1")  # nothing listens there
    resp = trial("openai:gpt-5", tmp_path)
    assert resp["ok"] is False and resp["error"].startswith("the model endpoint failed for openai:gpt-5")


HELLO_ANSWERS = {"hello.txt": "Hello, world!", "count.txt": "9",
                 "greetings.md": "Hello, Ada!\nHello, Grace!\nHello, Linus!\n"}


def test_resolve_on_local_grades_what_the_model_wrote(tmp_path, monkeypatch, endpoint):
    """End to end: the model's replies land in trial workspaces that start from the
    fixtures, and the pack's graders decide each trial."""
    from click.testing import CliRunner

    from hlock.cli import main

    monkeypatch.chdir(tmp_path)
    monkeypatch.setenv("HL_PYTHON", sys.executable)
    seen = []

    def answer(prompt):
        seen.append(prompt)
        name = next((n for n in HELLO_ANSWERS if f"`{n}`, and nothing else" in prompt), None)
        return HELLO_ANSWERS.get(name, "?")

    endpoint(answer)
    assert CliRunner().invoke(main, ["evals", "init"]).exit_code == 0
    (tmp_path / "harness.toml").write_text(
        '[project]\nname = "local-e2e"\n\n[evals]\npacks = ["./evals"]\nseeds = 1\n\n'
        '[evals.splits]\nsearch = 1.0\n\n'
        '[candidates.llm.planner]\nany_of = ["openai:gpt-5"]\n\n'
        '[candidates]\ndecision = ["none"]\nharness = ["reference"]\n\n'
        '[objective]\nprimary = "success-rate"\nselect = "min-cost"\n\n[backend]\ntarget = "local"\n')
    r = CliRunner().invoke(main, ["resolve"])
    assert r.exit_code == 0, r.output
    lock = json.loads(CliRunner().invoke(main, ["show", "--json"]).output)
    assert lock["evidence"]["success-rate"]["mean"] == 1.0
    assert any("The quick brown fox" in p for p in seen)  # the fixtures reached the model


def _thinking(reasoning: int, completion: int) -> dict:
    """Usage as an endpoint reports a reasoning model's: its thinking within the output."""
    return {"prompt_tokens": 10, "completion_tokens": completion,
            "completion_tokens_details": {"reasoning_tokens": reasoning}}


@pytest.mark.parametrize("answer,finish,usage,out", [
    ("", "length", _thinking(4096, 4096), True),            # thought the whole budget away
    ("", "length", None, True),                             # no reasoning count, nothing visible
    ("The answer is probably th", "length", _thinking(4000, 4096), True),  # a few words after a long think
    ("x" * 400, "length", _thinking(0, 4096), False),       # a long answer, cut off: no thinking to blame
    ("3", "stop", _thinking(4000, 4001), False),            # thought at length, then answered
    ("3", None, None, False),                               # an endpoint that says nothing
])
def test_a_trial_that_ran_out_of_tokens_before_answering_says_so(tmp_path, endpoint, answer, finish, usage, out):
    endpoint(lambda prompt: answer, usage=usage, finish_reason=finish)
    resp = trial("openai:gpt-5", tmp_path)
    assert resp["ok"] is True, resp
    r = resp["result"]
    # the run completed; the core counts the failure apart when the graders fail it
    assert r["success"] is True and r["out_of_tokens"] is out
    event = r["trace"][0]
    assert event["finish_reason"] == finish
    assert event["usage"]["reasoning_tokens"] == (usage or {}).get("completion_tokens_details", {}).get("reasoning_tokens")


def test_the_tune_stages_calls_use_the_trial_budget_and_fall_back_when_out_of_tokens(tmp_path, monkeypatch, endpoint):
    """The internal calls (prompt search, synthetic data, the judge, the optimizer's
    proposer) ask for short replies, but a reasoning model thinks first: they get the same
    cap as trials, which a model that answers in a few tokens never reaches."""
    from hlock.optimizers.hlock import _propose
    from hlock.tasks.worker import _call_real_llm, _complete

    e = endpoint(lambda prompt: "SUCCESS")
    assert _call_real_llm("qwen-7b", "Reply SUCCESS or FAIL.")["content"] == "SUCCESS"
    assert e.requests[-1]["max_tokens"] == 4096
    monkeypatch.setenv("HL_LLM_MAX_TOKENS", "8192")
    _complete("m", "p")
    assert e.requests[-1]["max_tokens"] == 8192
    assert _complete("m", "p", max_tokens=50) and e.requests[-1]["max_tokens"] == 50
    assert _propose("Be brief.", [], 1, "openai:gpt-5", 0)[0] == "SUCCESS"
    assert e.requests[-1]["max_tokens"] == 8192
    # one that thought its budget away answered nothing: the stage falls back, and says why
    endpoint(lambda prompt: "", usage=_thinking(8192, 8192), finish_reason="length")
    assert _call_real_llm("qwen-7b", "Reply SUCCESS or FAIL.") is None
    assert _propose("Be brief.", [], 1, "openai:gpt-5", 0) is None


def test_resolve_counts_trials_that_ran_out_of_tokens_and_says_what_to_do(tmp_path, monkeypatch, endpoint):
    from click.testing import CliRunner

    from hlock.cli import main

    monkeypatch.chdir(tmp_path)
    monkeypatch.setenv("HL_PYTHON", sys.executable)
    endpoint(lambda prompt: "", usage=_thinking(4096, 4096), finish_reason="length")
    assert CliRunner().invoke(main, ["evals", "init"]).exit_code == 0
    (tmp_path / "harness.toml").write_text(
        '[project]\nname = "local-oot"\n\n[evals]\npacks = ["./evals"]\nseeds = 1\n\n'
        '[evals.splits]\nsearch = 1.0\n\n'
        '[candidates.llm.planner]\nany_of = ["openai:gpt-5"]\n\n'
        '[candidates]\ndecision = ["none"]\nharness = ["reference"]\n\n'
        '[objective]\nprimary = "success-rate"\nselect = "min-cost"\n\n[backend]\ntarget = "local"\n')
    r = CliRunner().invoke(main, ["resolve", "--json"])
    assert r.exit_code == 0, r.output
    out = json.loads(r.output)
    n = out["report"]["out-of-tokens"]
    assert n == out["report"]["trials"] and n > 0
    assert out["lock"]["evidence"]["out-of-tokens"] == n
    assert f"{n} trials ran out of tokens before answering; raise HL_LLM_MAX_TOKENS or lower effort" in out["notes"]

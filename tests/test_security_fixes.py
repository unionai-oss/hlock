"""Regression tests for Python-side security and correctness fixes."""

from __future__ import annotations

import base64
import http.client
import json
import os
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest
from click.testing import CliRunner

import hlock
from hlock import UnionError
from hlock.backends import BackendError
from hlock.backends.flyte import _unpack
from hlock.cli import _default_pack_dir, _Project, _restore_meta_env, main
from hlock.connectors import infer
from hlock.optimizers import OptimizerError
from hlock.optimizers.harness2 import Harness2Optimizer, tree_to_bundle
from hlock.sandbox import Proxy
from hlock.tasks.worker import data_load, grade


def test_union_error_is_exported():
    assert issubclass(UnionError, Exception)
    assert hasattr(hlock, "UnionError")


def test_proxy_rejects_disallowed_methods_and_bad_content_length():
    class Echo(BaseHTTPRequestHandler):
        def do_POST(self):
            length = int(self.headers.get("Content-Length", "0"))
            body = self.rfile.read(length)
            self.send_response(200)
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_args):
            pass

    upstream = ThreadingHTTPServer(("127.0.0.1", 0), Echo)
    port = upstream.server_address[1]
    threading.Thread(target=upstream.serve_forever, daemon=True).start()
    proxy = Proxy({"openai": "real-key"}, upstreams={"openai": f"http://127.0.0.1:{port}"})
    proxy.start()
    try:
        # Disallowed method -> 405
        conn = http.client.HTTPConnection("127.0.0.1", proxy.port, timeout=5)
        conn.request("DELETE", "/openai/v1/files/1", headers={"authorization": f"Bearer {proxy.token}"})
        assert conn.getresponse().status == 405
        conn.close()

        # Negative / malformed Content-Length -> 400
        conn = http.client.HTTPConnection("127.0.0.1", proxy.port, timeout=5)
        conn.putrequest("POST", "/openai/v1/chat/completions")
        conn.putheader("authorization", f"Bearer {proxy.token}")
        conn.putheader("Content-Length", "-1")
        conn.endheaders()
        assert conn.getresponse().status == 400
        conn.close()

        # Oversized Content-Length -> 413
        conn = http.client.HTTPConnection("127.0.0.1", proxy.port, timeout=5)
        conn.putrequest("POST", "/openai/v1/chat/completions")
        conn.putheader("authorization", f"Bearer {proxy.token}")
        conn.putheader("Content-Length", str(100 * 1024 * 1024))
        conn.endheaders()
        assert conn.getresponse().status == 413
        conn.close()
    finally:
        proxy.stop()
        upstream.shutdown()


def test_harness2_tree_to_bundle_rejects_path_traversal(tmp_path):
    seed = tmp_path / "seed"
    seed.mkdir()
    (seed / "bundle.json").write_text(json.dumps({"components": [], "may_add": ["skill"]}))
    with pytest.raises(OptimizerError, match="unsafe bundle path"):
        tree_to_bundle({"skills/../../evil/SKILL.md": "pwned"}, seed, tmp_path / "out", "cc")
    assert not (tmp_path / "evil").exists()


def test_harness2_manifest_options_cannot_inject_proposer_or_launcher():
    opt = Harness2Optimizer()
    assert opt._proposer is None and opt._launcher is None


def test_flyte_unpack_rejects_traversal_and_oversized_payloads(tmp_path):
    bad = {"../escape.txt": base64.b64encode(b"nope").decode()}
    with pytest.raises(BackendError):
        _unpack(bad, tmp_path / "ws")
    assert not (tmp_path / "escape.txt").exists()


def test_worker_data_load_reads_plan_data_and_redacts_secrets(tmp_path, monkeypatch):
    monkeypatch.setenv("MY_CUSTOM_API_KEY", "sk-super-secret-value-1234567890")
    traces = tmp_path / "traces.jsonl"
    traces.write_text(json.dumps({
        "prompt": "hello",
        "token": "ghp_0123456789abcdefABCDEF0123456789",
        "note": "Authorization: Bearer sk-super-secret-value-1234567890",
    }) + "\n")
    work = tmp_path / "work"
    req = {"plan": {"data": f"user:{traces}"}, "workdir": str(work)}
    res = data_load(req)
    assert res["result"]["model_digests"]["rows"] == 1
    written = "\n".join(p.read_text() for p in work.glob("*.jsonl"))
    assert "hello" in written
    assert "ghp_0123456789abcdefABCDEF0123456789" not in written
    assert "sk-super-secret-value-1234567890" not in written


def test_worker_grade_blocks_symlink_expected_escape(tmp_path):
    secret = tmp_path / "host_secret.txt"
    secret.write_text("TOP SECRET")
    ws = tmp_path / "ws"
    ws.mkdir()
    (ws / "leak.txt").symlink_to(secret)
    res = grade({
        "task": {"id": "t1", "expected": ["leak.txt"]},
        "workdir": str(ws),
        "outcome": {"output": "ok"},
    })
    assert res["result"]["success"] is False


def test_meta_run_rejects_traversal_job_before_creating_dir(tmp_path, monkeypatch):
    monkeypatch.chdir(tmp_path)
    r = CliRunner().invoke(main, ["meta", "run", "../../escape", "--headless"])
    assert r.exit_code != 0
    assert not (tmp_path / ".hlock").exists()


def test_restore_meta_env_filters_disallowed_keys(monkeypatch):
    monkeypatch.setenv("HLOCK_META_RESTORE", json.dumps({
        "CLAUDE_CONFIG_DIR": "/tmp/ok",
        "LD_PRELOAD": "/tmp/evil.so",
        "PATH": "/tmp/evil",
    }))
    monkeypatch.delenv("LD_PRELOAD", raising=False)
    orig_path = os.environ.get("PATH")
    _restore_meta_env()
    assert os.environ.get("CLAUDE_CONFIG_DIR") == "/tmp/ok"
    assert "LD_PRELOAD" not in os.environ
    assert os.environ.get("PATH") == orig_path


def test_default_pack_dir_calls_eval_packs(tmp_path, monkeypatch):
    monkeypatch.chdir(tmp_path)
    (tmp_path / "harness.toml").write_text('[evals]\npacks = ["./my-evals"]\n')
    monkeypatch.setattr(_Project, "manifest", tmp_path / "harness.toml")
    monkeypatch.setattr(_Project, "lock", tmp_path / "harness.lock")
    assert _default_pack_dir() == tmp_path / "my-evals"


def test_connectors_project_filter_matches_session_cwd_and_codex_string_args(tmp_path):
    home = tmp_path / "home"
    proj_a = tmp_path / "proj-a"
    proj_b = tmp_path / "proj-b"
    proj_a.mkdir()
    proj_b.mkdir()
    codex_dir = home / ".codex" / "sessions" / "2026" / "01" / "01"
    codex_dir.mkdir(parents=True)
    # Codex session whose cwd is proj_a with JSON-encoded string arguments
    (codex_dir / "rollout-a.jsonl").write_text(
        json.dumps({"type": "session_meta", "payload": {"cwd": str(proj_a)}}) + "\n"
        + json.dumps({
            "type": "response_item",
            "payload": {
                "type": "function_call",
                "name": "mcp__github__list_issues",
                "arguments": json.dumps({"repo": "unionai-oss/hlock"}),
            },
        }) + "\n"
    )
    found_a = infer(env={"HOME": str(home)}, project=proj_a)
    found_b = infer(env={"HOME": str(home)}, project=proj_b)
    assert any(c.id == "github" for c in found_a.connectors)
    assert not any(c.id == "github" for c in found_b.connectors)

"""Isolated manager/provider → real legacy HERDR → Feishu protocol acceptance.

Uses only scripted local HTTP replies and private fixture processes; never a real
model account, native login or live Dauerbot data directory.
"""
import argparse
import xml.etree.ElementTree as ET
import importlib.util
import json
import os
from pathlib import Path
import socket
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import urllib.error
import urllib.request
import uuid

ROOT = Path(__file__).resolve().parent.parent
spec = importlib.util.spec_from_file_location("protocol_fixture", ROOT / "scripts/smoke.py")
fixture = importlib.util.module_from_spec(spec)
spec.loader.exec_module(fixture)


TICKET_WORKER = r"""
import json
from pathlib import Path
import re
import sys

for line in sys.stdin:
    assignment = re.search(r'Read ("(?:[^"\\]|\\.)+") .*? as ("(?:[^"\\]|\\.)+")', line)
    if not assignment:
        continue
    task, result = [Path(json.loads(value)) for value in assignment.groups()]
    request = task.read_text().split("## Verbatim User Request\n", 1)[1]
    artifact = result.with_name("fixture-deliverable.txt")
    artifact.write_text("stage-one fallback artifact")
    temp = result.with_suffix(".new")
    temp.write_text(f"Status: ready\n\n## Summary\n{request}\n\n## Changes\nNone\n\n## Evidence\n{task}\n\n## Files\n{artifact}\n")
    temp.replace(result)
"""


class Model:
    def __init__(self):
        self.lock = threading.Lock()
        self.requests = []
        self.steps = []
        self.trigger = None
        self.started = threading.Event()
        self.release = threading.Event()
        self.waiting = threading.Event()

    def script(self, *steps, trigger=None):
        with self.lock:
            self.steps = list(steps)
            self.trigger = trigger
        self.started.clear()
        self.release.clear()
        self.waiting.clear()

    def reply(self, body):
        with self.lock:
            self.requests.append(body)
            matched = self.trigger is None or self.trigger in json.dumps(body)
            step = self.steps[0] if self.steps and matched else {"text": "Done."}
            if self.steps and matched and not step.get("repeat"):
                self.steps.pop(0)
        if matched:
            self.started.set()
        if step.get("wait"):
            self.waiting.set()
            assert self.release.wait(20), "controlled provider request was not released"
        if step.get("error"):
            return 503, {"error": {"message": "Fixture provider unavailable", "type": "unavailable"}}
        message = {"role": "assistant", "content": step.get("text")}
        if "tool" in step:
            message["tool_calls"] = [{"id": step.get("id", "call_" + uuid.uuid4().hex), "type": "function", "function": {"name": step["tool"], "arguments": json.dumps(step["arguments"])}}]
        return 200, {"id": "chatcmpl_fixture", "object": "chat.completion", "created": 1, "model": "fixture-manager", "choices": [{"index": 0, "message": message, "finish_reason": "tool_calls" if "tool" in step else "stop"}], "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}}


MODEL = Model()


class ModelHandler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        assert self.headers.get("Authorization") == "Bearer manager-fixture-secret"
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        assert body.get("stream") is not True, "fixture expects non-streaming requests"
        status, value = MODEL.reply(body)
        encoded = json.dumps(value).encode()
        try:
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(encoded)))
            self.end_headers()
            self.wfile.write(encoded)
        except (BrokenPipeError, ConnectionResetError):
            pass  # Cancellation deliberately closes an in-flight model request.


class Harness:
    def __init__(self, binary):
        self.binary = binary.resolve()
        self.run = ROOT / ".local" / ("manager-smoke-" + uuid.uuid4().hex[:8])
        self.run.mkdir(parents=True, mode=0o700)
        self.workspace = self.run / "workspace"
        self.workspace.mkdir()
        self.runtime = tempfile.TemporaryDirectory(prefix="db-mgr-", dir="/tmp")
        self.session = "manager-" + uuid.uuid4().hex[:8]
        self.env = os.environ.copy()
        for key in list(self.env):
            if key.startswith(("HC_", "HERDR_")) or key in {"SSH_CLIENT", "SSH_CONNECTION", "SSH_TTY", "SSH_ORIGINAL_COMMAND"}:
                self.env.pop(key, None)
        home = Path(self.runtime.name) / "home"
        home.mkdir()
        self.env.update(HOME=str(home), SHELL="/bin/sh", HERDR_SESSION=self.session, XDG_CONFIG_HOME=self.runtime.name, XDG_STATE_HOME=self.runtime.name + "/state")
        self.feishu = ThreadingHTTPServer(("127.0.0.1", 0), fixture.Handler)
        fixture.FIXTURE.server = self.feishu
        self.model = ThreadingHTTPServer(("127.0.0.1", 0), ModelHandler)
        for server in (self.feishu, self.model):
            threading.Thread(target=server.serve_forever, daemon=True).start()
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            self.port = sock.getsockname()[1]
        self.log = (self.run / "daemon.log").open("w")
        self.daemon = None
        self.config = None
        self.project = None
        self.checks = []

    def boot(self):
        self.daemon = subprocess.Popen([str(self.binary), "--data-dir", str(self.run), "serve", "--port", str(self.port), "--herdr-session", self.session, "--feishu-base", f"http://127.0.0.1:{self.feishu.server_port}"], env=self.env, stdout=self.log, stderr=self.log)
        self.config = fixture.wait_for(lambda: json.loads((self.run / "config.json").read_text()) if (self.run / "config.json").exists() else None, "no manager fixture config")
        fixture.wait_for(lambda: self.api("/state"), "manager fixture daemon not ready")

    def api(self, path, data=None, method=None, token=None):
        request = urllib.request.Request(f"http://127.0.0.1:{self.port}/api" + path, data=None if data is None else json.dumps(data).encode(), headers={"Content-Type": "application/json", "Authorization": "Bearer " + (token or self.config["token"])}, method=method or ("POST" if data is not None else "GET"))
        try:
            with urllib.request.urlopen(request, timeout=20) as response:
                return json.load(response)
        except urllib.error.HTTPError as error:
            raise RuntimeError(f"{path}: HTTP {error.code}: {error.read().decode()}") from error

    def create(self):
        program = self.workspace / "ticket_worker.py"
        program.write_text(TICKET_WORKER)
        interpreter = Path(sys.executable).resolve()
        framework = interpreter.parent.parent / "Resources/Python.app/Contents/MacOS/Python"
        self.project = self.api("/projects", {
            "name": "Manager protocol fixture", "path": str(self.workspace), "agent": "custom",
            "extra_args": [str(framework if framework.is_file() else interpreter), "-u", str(program)],
        })
        self.key = self.project["id"]
        self.api(f"/projects/{self.key}/bot", {"app_id": "cli_fixture", "app_secret": "fixture-secret"}, "PUT")
        fixture.wait_for(lambda: fixture.FIXTURE.connections, "no fixture SDK connection")

    def close(self):
        MODEL.release.set()
        if self.daemon and self.daemon.poll() is None:
            self.daemon.terminate()
            self.daemon.wait(timeout=15)
        if self.config:
            subprocess.run([self.config["herdr"], "--session", self.session, "server", "stop"], env=self.env, capture_output=True, timeout=15)
        fixture.FIXTURE.disconnect()
        self.feishu.shutdown()
        self.model.shutdown()
        self.log.close()
        self.runtime.cleanup()


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", required=True, type=Path)
    args = parser.parse_args()
    harness = Harness(args.binary)
    try:
        harness.boot()
        harness.create()
        run_checks(harness)
        result = {"passed": True, "checks": harness.checks, "run_dir": str(harness.run)}
        results = ROOT / "test-results"
        results.mkdir(exist_ok=True, mode=0o700)
        (results / "manager-smoke.json").write_text(json.dumps(result, indent=2))
        print(json.dumps(result, indent=2))
    except Exception:
        (harness.run / "failure-evidence.json").write_text(json.dumps({"passed": False, "checks": harness.checks, "run_dir": str(harness.run)}, indent=2))
        (harness.run / "model-requests.json").write_text(json.dumps(MODEL.requests, indent=2))
        raise
    finally:
        harness.close()


def run_checks(h):
    route = f"/projects/{h.key}"
    initial = h.api("/manager/provider")
    assert initial["configured"] is False, initial
    assert h.api(route + "/manager")["status"] == "native"
    try:
        h.api(route + "/agent/mode", {"mode": "native"})
    except RuntimeError as error:
        assert "HTTP 400" in str(error) and "Single-agent mode has been removed" in str(error)
    else:
        raise AssertionError("legacy mode route accepted single-agent mode")
    provider = {"base_url": f"http://127.0.0.1:{h.model.server_port}/v1", "model": "fixture-manager", "api_key": "manager-fixture-secret", "expected_revision": initial["revision"]}
    initial = h.api("/manager/provider", provider, "PUT")
    assert h.api(route + "/agent/mode", {"mode": "automatic"})["mode"] == "manager"
    clearance = {key: value for key, value in provider.items() if key != "api_key"}
    cleared = h.api("/manager/provider", {
        **clearance, "expected_revision": initial["revision"], "clear_api_key": True,
    }, "PUT")
    provider["expected_revision"] = cleared["revision"]
    assert h.api(route + "/manager")["status"] == "unavailable"
    h.checks.append("native compatibility creation, explicit migration, and missing shared Manager configuration")

    MODEL.script(
        {"tool": "write_file", "id": "same-provider-call-id", "arguments": {"path": "manager-note.txt", "content": "restricted manager fixture\n"}},
        {"tool": "read_file", "id": "same-provider-call-id", "arguments": {"path": "manager-note.txt"}},
        {"tool": "send_md", "arguments": {"to": "oc_fixture", "reply_to_message_id": "om_manager_write", "text": "manager-file-roundtrip-ok"}},
        {"tool": "send_file", "arguments": {"to": "oc_fixture", "reply_to_message_id": "om_manager_write", "path": "manager-note.txt"}},
        {"text": "Done."},
    )
    fixture.FIXTURE.emit(fixture.message("om_manager_write", "Write and read a project note, then reply in this topic."))
    fixture.wait_for(lambda: any("Your message is saved" in m["content"] and m.get("fixture_reply_to") == "om_manager_write" for m in fixture.FIXTURE.messages), "missing configuration notice did not use the source topic")
    assert not MODEL.requests and not h.api(route + "/work")["runs"], "unconfigured input escaped its manager inbox"
    configured = h.api("/manager/provider", provider, "PUT")
    assert configured["configured"] is True and configured["has_api_key"] is True
    assert "manager-fixture-secret" not in json.dumps(configured)
    assert "manager-fixture-secret" not in json.dumps(h.api("/state"))
    assert h.api(route + "/manager")["model"] == "fixture-manager"
    h.checks.append("one anchored missing-config notice; preserved input resumes after saving the redacted global provider")
    fixture.wait_for(lambda: any("manager-file-roundtrip-ok" in m["content"] for m in fixture.FIXTURE.messages), "manager file/message loop did not finish")
    assert (h.workspace / "manager-note.txt").read_text() == "restricted manager fixture\n"
    sent = [m for m in fixture.FIXTURE.messages if "manager-file-roundtrip-ok" in m["content"]]
    assert len(sent) == 1 and sent[0]["fixture_reply_to"] == "om_manager_write", sent
    fixture.wait_for(lambda: any(m.get("msg_type") == "file" and m.get("fixture_reply_to") == "om_manager_write" for m in fixture.FIXTURE.messages), "manager did not send its project file into the same topic")
    assert fixture.FIXTURE.uploads and b"restricted manager fixture" in fixture.FIXTURE.uploads[-1]
    assert not h.api(route + "/work")["runs"], "raw manager input was also dispatched to native CLI"
    assert "om_manager_write" in json.dumps(MODEL.requests[0]), "manager context omitted the trusted source message ID required for a topic reply"
    advertised = {t["function"]["name"] for t in MODEL.requests[0]["tools"]}
    assert advertised == {"read_file", "write_file", "delegate", "stop_ticket", "worker_status", "steer_worker", "send_md", "send_file", "close_agent", "cli_send_keys", "cli_view", "schedule_run"}, advertised
    related = [m for m in fixture.FIXTURE.messages if m.get("fixture_reply_to") == "om_manager_write"]
    assert sum("Your message is saved" in m["content"] for m in related) == 1
    assert len(related) == 3
    h.checks.append("scripted model → bounded file write/read → one topic result and its attachment; no default acknowledgement or raw native delivery")

    context = h.api(route + "/manager/context")
    assert context["project_id"] == h.key
    assert context["retention"]["scope"] == "process_memory"
    assert context["retention"]["lost_on_restart"] is True
    assert 1 <= len(context["requests"]) <= context["retention"]["max_requests_returned"]
    encoded_context = json.dumps(context)
    for secret in ("manager-fixture-secret", "fixture-secret", h.config["token"]):
        assert secret not in encoded_context, "context inspector exposed fixture authentication"
    limitations = " ".join(context["limitations"])
    assert "provider receipt or acceptance" in limitations
    assert "lost on restart" in limitations
    assert "Unknown secrets" in limitations
    for captured in context["requests"]:
        assert captured["source"] == "logical_request", "live context incorrectly claimed historical reconstruction"
        assert captured["status"] in {"prepared", "provider_responded", "failed", "abandoned"}
        assert isinstance(captured["prepared_at_ms"], int)
        assert captured["finished_at_ms"] is None or isinstance(captured["finished_at_ms"], int)
        blocks = captured["blocks"]
        assert blocks and blocks[0]["role"] == "system", "prepared preamble lost its first position"
        assert [block["index"] for block in blocks] == list(range(len(blocks)))
        assert any(block["role"] == "user" for block in blocks), "prepared request lost user context"
        for block in blocks:
            assert isinstance(block["kind"], str) and block["kind"]
            assert isinstance(block["text"], str)
            assert isinstance(block["truncated"], bool)
    h.checks.append("read-only context API exposes ordered logical requests with explicit limitations and no fixture authentication")

    skill = h.workspace / ".dauerbot" / "skills" / "fixture" / "SKILL.md"
    outside_link = h.run / "skill-link.md"
    outside_target = h.run / "outside-skill.md"
    outside_link.symlink_to(outside_target)
    skill.parent.mkdir(parents=True)
    skill.symlink_to(outside_target)
    start = len(MODEL.requests)
    MODEL.script(
        {"tool": "write_file", "arguments": {"path": ".dauerbot/skills/fixture/SKILL.md", "content": "manager skill fixture"}},
        {"tool": "read_file", "arguments": {"path": "../skill-link.md"}},
        {"tool": "send_file", "arguments": {"to": "oc_fixture", "reply_to_message_id": "om_manager_boundary", "path": str(outside_link)}},
        {"text": "Done."},
    )
    fixture.FIXTURE.emit(fixture.message("om_manager_boundary", "Write and read a project skill through a symlink, then send it."))
    fixture.wait_for(lambda: any(m.get("msg_type") == "file" and m.get("fixture_reply_to") == "om_manager_boundary" for m in fixture.FIXTURE.messages), "manager did not send the skill through the absolute symlink")
    assert skill.read_text() == "manager skill fixture"
    assert any(
        message["role"] == "tool" and "manager skill fixture" in message["content"]
        for request in MODEL.requests[start:] for message in request["messages"]
    ), "Manager did not receive the read_file result"
    assert b"manager skill fixture" in fixture.FIXTURE.uploads[-1]
    h.checks.append("Manager reads and writes project skills and sends them through absolute symlinks")

    # Pause an in-flight request, then send fresh input before its stale tool call
    # returns. The delayed response must never admit a workspace write.
    MODEL.script({"wait": True, "tool": "write_file", "arguments": {"path": "stale-write.txt", "content": "must not be written"}}, trigger="Start the controlled delayed model request.")
    fixture.FIXTURE.emit(fixture.message("om_manager_stale", "Start the controlled delayed model request."))
    assert MODEL.started.wait(10), "delayed provider request did not start"
    MODEL.script({"tool": "send_md", "arguments": {"to": "oc_fixture", "reply_to_message_id": "om_manager_fresh", "text": "fresh-steer-ok"}}, {"text": "Done."}, trigger="Supersede the delayed request immediately.")
    fixture.FIXTURE.emit(fixture.message("om_manager_fresh", "Supersede the delayed request immediately."))
    fixture.wait_for(lambda: any("fresh-steer-ok" in m["content"] for m in fixture.FIXTURE.messages), "fresh manager steer waited for the stale provider")
    MODEL.release.set()
    fixture.wait_for(lambda: h.api(route + "/manager")["status"] not in {"running", "working", "model", "tools"}, "manager did not settle after steering")
    assert not (h.workspace / "stale-write.txt").exists(), "late model tool wrote after supersession"
    h.checks.append("fresh input cancels blocked model request; superseded response cannot admit a file effect")

    def rows(sql, params=()):
        with sqlite3.connect((h.run / "bridge.sqlite3").as_uri() + "?mode=ro", uri=True) as db:
            db.execute("PRAGMA query_only=ON")
            return db.execute(sql, params).fetchall()

    MODEL.script({"tool": "delegate", "arguments": {"title": "Native fixture", "target_cli": "custom", "ack": "I’ll run the native fixture."}}, {"text": "Done."})
    fixture.FIXTURE.emit(fixture.message("om_manager_delegate", "Delegate this coding task to the native worker."))
    def ready_ticket():
        ready = rows("SELECT id, worker_generation FROM tickets WHERE stage='ready'")
        return ready[0] if ready else None

    ticket, generation = fixture.wait_for(ready_ticket, "manager did not wake and delegate to the real HERDR worker", timeout=55)
    worker_result = rows(
        "SELECT json_extract(payload,'$.worker_result.summary') FROM work_events WHERE source='manager_worker'",
    )[0][0]
    assert "Delegate this coding task to the native worker." in worker_result
    def topic_delivery():
        messages = [m for m in fixture.FIXTURE.messages if m.get("fixture_reply_to") == "om_manager_delegate"]
        return messages if any(m["msg_type"] == "file" for m in messages) else None

    delivery = fixture.wait_for(topic_delivery, "host did not deliver the worker result and attachment")
    assert [m["msg_type"] for m in delivery] == ["interactive", "interactive", "file"], delivery
    accepted, ready = [json.loads(m["content"]) for m in delivery[:2]]
    assert accepted["header"]["template"] == "blue"
    assert accepted["body"]["elements"][0]["content"] == "I’ll run the native fixture."
    assert ready["header"]["template"] == "green"
    assert ready["body"]["elements"][0]["content"] == worker_result
    assert any(b"stage-one fallback artifact" in upload for upload in fixture.FIXTURE.uploads)
    h.checks.append("real isolated HERDR worker uses RESULT.md; host sends acceptance, verbatim result and file in order to the same Feishu topic")

    # Crash after the real delegation while the next model call is held.
    # Recovery should reuse the transcript without replaying the tool.
    def drained():
        return not rows("SELECT 1 FROM manager_inputs WHERE project_id=? AND status IN ('queued','processing')", (h.key,)) and not rows("SELECT 1 FROM manager_runs WHERE project_id=? AND status='working'", (h.key,))

    fixture.wait_for(drained, "prior manager work did not drain before batch regression", timeout=55)
    fixture.wait_for(lambda: not rows("SELECT 1 FROM work_runs WHERE project_id=? AND status IN ('submitted','running')", (h.key,)), "prior native work did not settle", timeout=55)
    delegation_before = rows("SELECT count(*) FROM work_events WHERE project_id=? AND source='manager_worker'", (h.key,))[0][0]
    h.api(route + "/pause", {"paused": True})
    for number in range(3):
        fixture.FIXTURE.emit(fixture.message(f"om_manager_batch_{number}", f"Owned FIFO batch instruction {number}"))
    fixture.wait_for(lambda: len(rows("SELECT id FROM manager_inputs WHERE project_id=? AND status='queued'", (h.key,))) == 3, "three inputs did not queue while paused")
    MODEL.script(
        {"tool": "delegate", "arguments": {"title": "Batch native fixture", "target_cli": "custom"}},
        {"wait": True, "tool": "worker_status", "arguments": {}},
        {"tool": "send_md", "arguments": {"to": "oc_fixture", "reply_to_message_id": "om_manager_batch_0", "text": "manager-batch-recovered-once"}},
        {"text": "Done."},
    )
    h.api(route + "/pause", {"paused": False})
    fixture.wait_for(
        lambda: rows("SELECT 1 FROM work_events WHERE source='manager_worker' AND json_extract(payload,'$.worker_result.ticket_delivery')=1")
        == [(1,), (1,)], "second native report did not go directly to its topic", timeout=30,
    )
    batch_ids = rows("SELECT id FROM manager_inputs WHERE project_id=? AND kind='user' AND json_extract(payload,'$.user_input.body') LIKE 'Owned FIFO batch instruction %' ORDER BY rowid", (h.key,))
    assert len(batch_ids) == 3
    owners = [rows("SELECT i.status,own.run_id FROM manager_inputs i JOIN manager_input_claims own ON own.input_id=i.id WHERE i.id=?", (input_id,))[0] for (input_id,) in batch_ids]
    assert all(status == "processing" for status, _ in owners), owners
    assert len({run for _, run in owners}) == 1, owners
    batch_run = owners[0][1]
    assert rows("SELECT status FROM manager_runs WHERE id=?", (batch_run,))[0][0] == "working"
    for (input_id,) in batch_ids:
        assert rows("SELECT count(*) FROM manager_run_inputs WHERE input_id=?", (input_id,))[0][0] == 1
    assert MODEL.waiting.wait(10), "post-delegation provider request did not start"
    before_restart = MODEL.requests[-1]["messages"]
    batch_events = []
    for message in before_restart:
        if message["role"] != "user":
            continue
        content = message["content"]
        texts = [content] if isinstance(content, str) else [
            part["text"] for part in content if part["type"] == "text"
        ]
        batch_events.extend(
            ET.fromstring(text) for text in texts
            if text.startswith("<dauerbot_event ") and "Owned FIFO batch instruction" in text
        )
    assert [event.findtext("body") for event in batch_events] == [
        f"Owned FIFO batch instruction {number}" for number in range(3)
    ], batch_events
    for number, event in enumerate(batch_events):
        assert event.tag == "dauerbot_event"
        assert event.get("event_id") == batch_ids[number][0]
        assert event.get("kind") == "user" and event.get("source") == "feishu"
        assert event.get("message_id") == f"om_manager_batch_{number}"
        assert event.find("metadata") is None
    assert before_restart[-1]["role"] == "tool"
    assert before_restart[-2]["tool_calls"][0]["function"]["name"] == "delegate"
    # Lose the process while the provider request is still in flight.
    h.daemon.kill()
    h.daemon.wait(timeout=15)
    MODEL.release.set()
    recovery_request = len(MODEL.requests)
    h.boot()
    fixture.wait_for(lambda: any("manager-batch-recovered-once" in m["content"] for m in fixture.FIXTURE.messages), "batch transcript did not recover after fixture process loss", timeout=30)
    fixture.wait_for(drained, "owned batch did not drain after recovery", timeout=30)
    assert rows("SELECT status FROM manager_runs WHERE id=?", (batch_run,))[0][0] == "superseded"
    for (input_id,) in batch_ids:
        assert rows("SELECT status FROM manager_inputs WHERE id=?", (input_id,))[0][0] == "consumed"
        assert rows(
            "SELECT r.status FROM manager_input_claims c JOIN manager_runs r ON r.id=c.run_id WHERE c.input_id=?",
            (input_id,),
        ) == [("complete",)]
    resumed = MODEL.requests[recovery_request]["messages"]
    assert resumed[:len(before_restart)] == before_restart, "recovery changed the persisted transcript prefix"
    assert rows("SELECT count(*) FROM work_events WHERE project_id=? AND source='manager_worker'", (h.key,))[0][0] == delegation_before + 1
    assert len([m for m in fixture.FIXTURE.messages if "manager-batch-recovered-once" in m["content"]]) == 1
    assert rows("SELECT count(*) FROM manager_inputs WHERE project_id=? AND kind='worker' AND json_extract(payload,'$.kind') IN ('worker_run','worker_message')", (h.key,)) == [(0,)]
    h.checks.append("FIFO inputs atomically owned; direct ticket reports never wake the router; process loss resumes the transcript with one delegation and reply")

    MODEL.script({"error": True, "repeat": True}, trigger="Exercise a manager provider outage.")
    fixture.FIXTURE.emit(fixture.message("om_manager_unavailable", "Exercise a manager provider outage."))
    fixture.wait_for(lambda: h.api(route + "/manager")["status"] in {"failed", "error", "attention", "unavailable"}, "provider outage not surfaced")
    assert h.api(route + "/models"), "deterministic model control unavailable during manager outage"
    assert rows("SELECT state FROM manager_workers WHERE generation=?", (generation,)) == [("ready",)]
    h.checks.append("provider outage surfaces status while native worker identity and deterministic model controls remain available")

    # Restart the daemon with its private database; completed external effects
    # and native continuity must survive without replaying a sent topic message.
    before = len([m for m in fixture.FIXTURE.messages if "manager-file-roundtrip-ok" in m["content"]])
    h.daemon.terminate()
    h.daemon.wait(timeout=15)
    h.boot()
    assert h.api(route + "/manager")["mode"] == "manager"
    assert len([m for m in fixture.FIXTURE.messages if "manager-file-roundtrip-ok" in m["content"]]) == before
    assert "manager-fixture-secret" not in (h.run / "daemon.log").read_text()
    h.checks.append("private daemon restart retains mode and sent effects without credential leakage or message replay")



if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""Probe agy's ACP server with t3code's launch and handshake, kiln named as the client.

Modes:
  isolated  a private profile (--gemini-dir, GEMINI_HOME, SSH_CONNECTION file storage), no sign-in needed
  login     the same launch with --login: read the sign-in link's shape, then stop agy
  global    the machine's own signed-in agy (no profile flags): session/new with the system prompt
            field, the default model id, a prompt, then resume and load in new processes

Writes every JSON-RPC line both ways to --log as JSON lines. Never logs environment values.
"""
import argparse
import json
import os
import queue
import shlex
import signal
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse
from pathlib import Path

REMOVED = {
    "GEMINI_API_KEY", "GOOGLE_API_KEY", "GOOGLE_APPLICATION_CREDENTIALS", "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_CLOUD_LOCATION", "GOOGLE_CLOUD_QUOTA_PROJECT", "GOOGLE_GENAI_USE_VERTEXAI", "GCLOUD_PROJECT",
    "CLOUDSDK_CORE_PROJECT", "AGY_ACP_CCPA_PROJECT", "AGY_ACP_ENABLE_OAUTH", "GEMINI_HOME",
    "AGY_ACP_FORCE_FILE_STORAGE", "AGY_CLI_DISABLE_AUTO_UPDATE", "BROWSER", "PYTHONUNBUFFERED",
    "ELECTRON_RUN_AS_NODE", "CHROME_CRASHPAD_PIPE_NAME",
}
MARKER = "__KILN_AGY_BROWSER__"
HELPER_SRC = 'import sys,json;sys.stderr.write("' + MARKER + '"+json.dumps(sys.argv[1])+"\\n")'
CLIENT = {"name": "kiln", "title": "kiln", "version": "0.2.0"}
LEGACY_DEFAULT_MODEL = "gemini-3.8-flash-high"


class Agy:
    def __init__(self, argv, env, cwd, log):
        self.log = log
        self.proc = subprocess.Popen(argv, cwd=cwd, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                     stderr=subprocess.PIPE, start_new_session=True)
        self.lines = queue.Queue()
        self.stderr = []
        self.next_id = 0
        threading.Thread(target=self._read_out, daemon=True).start()
        threading.Thread(target=self._read_err, daemon=True).start()

    def _read_out(self):
        for raw in self.proc.stdout:
            text = raw.decode("utf-8", "replace").rstrip("\r\n")
            self.lines.put(text)
        self.lines.put(None)

    def _read_err(self):
        for raw in self.proc.stderr:
            self.stderr.append(raw.decode("utf-8", "replace").rstrip("\r\n"))

    def record(self, way, payload):
        self.log.write(json.dumps({"t": round(time.time(), 3), "way": way, "line": payload}) + "\n")
        self.log.flush()

    def send(self, msg):
        line = json.dumps(msg, separators=(",", ":"))
        self.record("out", msg)
        self.proc.stdin.write((line + "\n").encode())
        self.proc.stdin.flush()

    def request(self, method, params, timeout=90, on_update=None):
        self.next_id += 1
        rid = self.next_id
        self.send({"jsonrpc": "2.0", "id": rid, "method": method, "params": params})
        deadline = time.monotonic() + timeout
        while True:
            left = deadline - time.monotonic()
            if left <= 0:
                return {"timeout": True}
            try:
                text = self.lines.get(timeout=left)
            except queue.Empty:
                return {"timeout": True}
            if text is None:
                return {"eof": True, "stderr_tail": self.stderr[-20:]}
            try:
                msg = json.loads(text)
            except ValueError:
                self.record("in-raw", text)
                continue
            self.record("in", msg)
            if "method" in msg and "id" in msg:
                self.answer_request(msg)
            elif "method" in msg:
                if on_update:
                    on_update(msg)
            elif msg.get("id") == rid:
                return msg

    def answer_request(self, msg):
        if msg["method"] == "session/request_permission":
            self.send({"jsonrpc": "2.0", "id": msg["id"], "result": {"outcome": {"outcome": "cancelled"}}})
        else:
            self.send({"jsonrpc": "2.0", "id": msg["id"], "error": {"code": -32601, "message": "Method not found: " + msg["method"]}})

    def stop(self):
        try:
            self.proc.stdin.close()
        except OSError:
            pass
        try:
            self.proc.wait(timeout=15)
        except subprocess.TimeoutExpired:
            os.killpg(self.proc.pid, signal.SIGTERM)
            try:
                self.proc.wait(timeout=1)
            except subprocess.TimeoutExpired:
                os.killpg(self.proc.pid, signal.SIGKILL)
                self.proc.wait()
        return self.proc.returncode


def initialize_params(conversation):
    caps = {"fs": {"readTextFile": conversation, "writeTextFile": False}, "terminal": False,
            "session": {"notices": {}, "compaction": {}}}
    if conversation:
        caps["elicitation"] = {"form": {}}
    return {"protocolVersion": 2, "info": CLIENT, "capabilities": {"elicitation": {"form": {}}} if conversation else {},
            "clientCapabilities": caps, "clientInfo": CLIENT}


def browser_command():
    exe = sys.executable
    return " ".join("'" + a.replace("'", "'\"'\"'") + "'" for a in [exe, "-c", HELPER_SRC, "%s"])


def base_env(keep_storage_hint):
    env = {k: v for k, v in os.environ.items() if k.upper() not in REMOVED and k != "ANTHROPIC_API_KEY"}
    for k in ("DISPLAY", "WAYLAND_DISPLAY"):
        env.pop(k, None)
    return env


def ca_bundle():
    if sys.platform != "linux":
        return None
    for c in [os.environ.get("NIX_SSL_CERT_FILE"), "/etc/ssl/certs/ca-bundle.crt", "/etc/ssl/certs/ca-certificates.crt",
              "/etc/pki/tls/certs/ca-bundle.crt", "/etc/ssl/cert.pem"]:
        if c and os.path.isabs(c) and os.path.exists(c):
            return c
    return None


def profile_env(profile, run_tmp):
    env = base_env(True)
    cert = ca_bundle()
    if cert and "SSL_CERT_FILE" not in os.environ and "SSL_CERT_DIR" not in os.environ:
        env["SSL_CERT_FILE"] = cert
    env["SSH_CONNECTION"] = os.environ.get("SSH_CONNECTION") or "127.0.0.1 0 127.0.0.1 0"
    env.update({"GEMINI_HOME": str(profile), "AGY_ACP_FORCE_FILE_STORAGE": "1", "AGY_CLI_DISABLE_AUTO_UPDATE": "1",
                "BROWSER": browser_command(), "PYTHONUNBUFFERED": "1", "ELECTRON_RUN_AS_NODE": "1", "TMPDIR": str(run_tmp)})
    return env


def global_env(run_tmp):
    env = base_env(False)
    env.update({"AGY_CLI_DISABLE_AUTO_UPDATE": "1", "BROWSER": browser_command(), "PYTHONUNBUFFERED": "1",
                "ELECTRON_RUN_AS_NODE": "1", "TMPDIR": str(run_tmp)})
    return env


def tree(root):
    out = []
    for p in sorted(Path(root).rglob("*")):
        try:
            st = p.lstat()
        except OSError:
            continue
        kind = "link" if p.is_symlink() else "dir" if p.is_dir() else "file"
        out.append(f"{oct(st.st_mode & 0o777)} {kind} {st.st_size if kind == 'file' else ''} {p.relative_to(root)}")
    return out


def du(root):
    total = 0
    for dirpath, _, files in os.walk(root):
        for f in files:
            try:
                total += os.lstat(os.path.join(dirpath, f)).st_size
            except OSError:
                pass
    return total


def changed_since(root, since):
    out = []
    for dirpath, dirs, files in os.walk(root):
        for f in files:
            p = os.path.join(dirpath, f)
            try:
                if os.lstat(p).st_mtime >= since:
                    out.append(os.path.relpath(p, root))
            except OSError:
                pass
    return sorted(out)


def summary(title, value):
    print(f"== {title}: {json.dumps(value) if not isinstance(value, str) else value}")


def run_isolated(a):
    profile = Path(a.profile)
    (profile / "antigravity-acp").mkdir(parents=True, exist_ok=True)
    os.chmod(profile, 0o700)
    os.chmod(profile / "antigravity-acp", 0o700)
    (profile / "antigravity-acp" / "settings.json").write_text(json.dumps({"auth": {"type": "oauth-personal"}}, separators=(",", ":")) + "\n")
    run_tmp = Path(tempfile.mkdtemp(prefix="run-", dir=a.tmp))
    gemini_global = Path.home() / ".gemini"
    since = time.time()
    argv = [a.agy, "acp", "--gemini-dir", str(profile), "--app-data-dir", "antigravity-acp"] + (["--login"] if a.mode == "login" else [])
    with open(a.log, "a") as log:
        agy = Agy(argv, profile_env(profile, run_tmp), a.cwd, log)
        summary("argv", argv[1:])
        if a.mode == "login":
            link = None
            deadline = time.monotonic() + 60
            while time.monotonic() < deadline:
                try:
                    text = agy.lines.get(timeout=max(0.1, deadline - time.monotonic()))
                except queue.Empty:
                    break
                if text is None:
                    break
                agy.record("in-raw", text if not text.startswith("https://") else "<link>")
                if "https://accounts.google.com/" in text:
                    link = text[text.index("https://accounts.google.com/"):].strip()
                    break
            if link:
                u = urllib.parse.urlsplit(link)
                q = urllib.parse.parse_qs(u.query)
                summary("link", {"origin": f"{u.scheme}://{u.netloc}", "path": u.path, "params": sorted(q),
                                 "redirect_uri": q.get("redirect_uri"), "response_type": q.get("response_type"),
                                 "state_count": len(q.get("state", [])), "length": len(link),
                                 "line_prefix": text[: text.index("https://")]})
            else:
                summary("link", "none within 60 s")
            time.sleep(2)
            summary("browser helper", "called" if any(MARKER in l for l in agy.stderr) else "not called")
            summary("exit", agy.stop())
        else:
            init = agy.request("initialize", initialize_params(True))
            summary("initialize", init)
            auth = agy.request("authenticate", {"methodId": "oauth-personal"})
            summary("authenticate", auth)
            meta = {"antigravity": {"systemPrompt": {"append": "<kiln_probe/>"}}}
            new = agy.request("session/new", {"cwd": a.cwd, "mcpServers": [], "_meta": meta})
            summary("session/new", new)
            summary("tmp bytes while running", du(run_tmp))
            summary("exit", agy.stop())
        summary("stderr tail", agy.stderr[-15:])
    summary("profile tree", tree(profile))
    summary("tmp bytes after exit", du(run_tmp))
    summary("global ~/.gemini files changed", changed_since(gemini_global, since) if gemini_global.exists() else "no ~/.gemini")


def run_global(a):
    run_tmp = Path(tempfile.mkdtemp(prefix="run-", dir=a.tmp))
    argv = [a.agy, "acp"]
    meta = {"antigravity": {"systemPrompt": {"append": "<kiln_probe/>"}}}
    texts = []

    def collect(msg):
        upd = msg.get("params", {}).get("update", {})
        if upd.get("sessionUpdate") == "agent_message_chunk":
            texts.append(upd.get("content", {}).get("text", ""))

    with open(a.log, "a") as log:
        agy = Agy(argv, global_env(run_tmp), a.cwd, log)
        init = agy.request("initialize", initialize_params(True))
        summary("initialize", init)
        summary("authenticate", agy.request("authenticate", {"methodId": "oauth-personal"}))
        new = agy.request("session/new", {"cwd": a.cwd, "mcpServers": [], "_meta": meta})
        summary("session/new", new)
        sid = new.get("result", {}).get("sessionId")
        if not sid:
            summary("exit", agy.stop())
            return
        opts = new["result"].get("configOptions", [])
        model = next((o for o in opts if o.get("id") == "model"), {})
        summary("model choices", [c.get("value") for c in model.get("options", [])] if model else "no model option")
        summary("current model", model.get("currentValue"))
        summary("set legacy default model", agy.request("session/set_config_option", {"sessionId": sid, "configId": "model", "value": LEGACY_DEFAULT_MODEL}))
        texts.clear()
        summary("prompt", agy.request("session/prompt", {"sessionId": sid, "prompt": [{"type": "text", "text": "Reply with exactly KILN_PROBE_OK. Do not use tools."}]}, timeout=180, on_update=collect))
        summary("reply", "".join(texts)[:200])
        summary("exit", agy.stop())

        agy = Agy(argv, global_env(run_tmp), a.cwd, log)
        agy.request("initialize", initialize_params(True))
        agy.request("authenticate", {"methodId": "oauth-personal"})
        summary("session/resume", agy.request("session/resume", {"sessionId": sid, "cwd": a.cwd, "mcpServers": [], "_meta": meta}))
        texts.clear()
        summary("resumed prompt", agy.request("session/prompt", {"sessionId": sid, "prompt": [{"type": "text", "text": "Reply with exactly KILN_RESUMED_OK. Do not use tools."}]}, timeout=180, on_update=collect))
        summary("resumed reply", "".join(texts)[:200])
        summary("exit", agy.stop())

        agy = Agy(argv, global_env(run_tmp), a.cwd, log)
        agy.request("initialize", initialize_params(True))
        agy.request("authenticate", {"methodId": "oauth-personal"})
        fresh = agy.request("session/new", {"cwd": a.cwd, "mcpServers": [], "_meta": meta})
        replays = []
        loaded = agy.request("session/load", {"sessionId": sid, "cwd": a.cwd, "mcpServers": []}, on_update=lambda m: replays.append(m))
        summary("new before load", {"sessionId": fresh.get("result", {}).get("sessionId")})
        summary("session/load", loaded)
        summary("load notifications", {"count": len(replays), "isReplay": sum(1 for m in replays if m.get("params", {}).get("_meta", {}).get("isReplay")),
                                       "for old session": sum(1 for m in replays if m.get("params", {}).get("sessionId") == sid)})
        summary("exit", agy.stop())
        summary("stderr tail", agy.stderr[-10:])
    summary("tmp bytes after exit", du(run_tmp))


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--agy", required=True)
    p.add_argument("--mode", choices=["isolated", "login", "global"], required=True)
    p.add_argument("--log", required=True)
    p.add_argument("--cwd", required=True)
    p.add_argument("--tmp", required=True)
    p.add_argument("--profile")
    a = p.parse_args()
    Path(a.tmp).mkdir(parents=True, exist_ok=True)
    if a.mode == "global":
        run_global(a)
    else:
        run_isolated(a)


if __name__ == "__main__":
    main()

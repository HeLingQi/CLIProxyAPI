"""Proxy integration check against a local fake upstream.

usage: proxy_check.py <binary> <go-kv.db-with-pricing>
"""
import base64, json, os, socket, stat, urllib.parse, subprocess, sys, tempfile, threading, time, urllib.error, urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

binary, kv = Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve()
seen = []  # (path, authorization, body, headers)

USAGE_CHAT = {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
USAGE_RESP = {"input_tokens": 10, "output_tokens": 5, "total_tokens": 15}
COMPLETED = {"id": "resp_1", "object": "response", "model": "gpt-up", "status": "completed", "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "hi"}]}], "usage": USAGE_RESP}


class Upstream(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def send(self, status, body, ctype="application/json", extra=()):
        data = body if isinstance(body, bytes) else json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(data)))
        for k, v in extra:
            self.send_header(k, v)
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        if self.path == "/basellm.json":
            return self.send(200, {"success": True, "data": {"billing_expr": {"Fixture": 'tier("standard", p * 2 + c * 4)', "unserved": "p"}}})
        self.send(503, b"<html>unavailable</html>", "text/html")

    def do_POST(self):
        raw = self.rfile.read(int(self.headers["Content-Length"]))
        if self.path == "/oauth/token":
            form = urllib.parse.parse_qs(raw.decode())
            seen.append((self.path, "", form, {}))
            if form.get("refresh_token") != ["rt-1"] or form.get("client_id") != ["app_EMoamEEZ73f0CkXaXp7hrann"]:
                return self.send(400, {"error": "invalid_grant"})
            claims = base64.urlsafe_b64encode(json.dumps({"email": "a@b.c", "https://api.openai.com/auth": {"chatgpt_account_id": "acct-2"}}).encode()).decode().rstrip("=")
            return self.send(200, {"access_token": "new-access", "refresh_token": "rt-2", "id_token": f"h.{claims}.s", "expires_in": 864000})
        body = json.loads(raw)
        auth = self.headers.get("Authorization", "")
        seen.append((self.path, auth, body, {k.lower(): v for k, v in self.headers.items()}))
        if auth == "Bearer bad-key":
            return self.send(429, {"error": {"message": "slow down"}}, extra=[("Retry-After", "600")])
        if "ctx_overflow" in json.dumps(body):
            return self.send(400, {"error": {"message": "context_length_exceeded"}}) if auth == "Bearer good-key" else self.send(200, {"id": "c1", "object": "chat.completion", "model": body["model"], "choices": [], "usage": USAGE_CHAT})
        if "trigger400" in json.dumps(body):
            return self.send(400, {"error": {"message": "context_length_exceeded"}})
        if "slow" in json.dumps(body):
            time.sleep(2.5)
        if self.path == "/v1/chat/completions":
            if body.get("stream"):
                chunks = [{"id": "c1", "model": body["model"], "choices": [{"delta": {"content": "hi"}}]},
                          {"id": "c1", "model": body["model"], "choices": [], "usage": USAGE_CHAT}]
                sse = "".join(f"data: {json.dumps(c)}\n\n" for c in chunks) + "data: [DONE]\n\n"
                return self.send(200, sse.encode(), "text/event-stream")
            return self.send(200, {"id": "c1", "object": "chat.completion", "model": body["model"],
                                   "choices": [{"message": {"role": "assistant", "content": "hi"}}], "usage": USAGE_CHAT},
                             extra=[("X-Upstream-Trace", "t1"), ("Set-Cookie", "a=b"), ("X-Litellm-Cost", "1")])
        if self.path == "/codex/responses":
            events = [{"type": "response.created", "response": {"id": "resp_1"}},
                      {"type": "response.output_text.delta", "delta": "hi"},
                      {"type": "response.completed", "response": COMPLETED}]
            sse = "".join(f"event: {e['type']}\ndata: {json.dumps(e)}\n\n" for e in events)
            return self.send(200, sse.encode(), "text/event-stream")
        self.send(404, {"error": {"message": "no route"}})


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


upstream = ThreadingHTTPServer(("127.0.0.1", 0), Upstream)
threading.Thread(target=upstream.serve_forever, daemon=True).start()
base = f"http://127.0.0.1:{upstream.server_address[1]}"
port = free_port()

with tempfile.TemporaryDirectory() as folder:
    os.chdir(folder)
    Path("config.yaml").write_text(f"""config-version: 8
server: {{host: 127.0.0.1, port: {port}}}
management: {{secret-key: test-only}}
access: {{api-keys: [client-test-key]}}
oauth: {{auth-dir: auths}}
requests: {{passthrough-headers: true}}
routing: {{strategy: fill-first, retry: {{request-retry: 1, max-retry-interval: 0}}}}
api-keys:
  openai-compatibility:
    - name: OpenAI
      base-url: {base}/v1
      keys: [{{api-key: bad-key}}, {{api-key: good-key}}]
      models: [{{name: fixture-up, alias: fixture}}]
      request-scoped-errors: [{{status: 400, match-regexr: ['^\\{{.*context_length'], action: continue}}]
  codex:
    - base-url: {base}/codex
      keys: [{{api-key: codex-key}}]
      models: [{{name: gpt-up, alias: gpt-test}}]
""")
    os.mkdir("auths")
    auth_file = Path("auths/codex-test.json")
    soon = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(time.time() + 3600))
    auth_file.write_text(json.dumps({"type": "codex", "access_token": "old-access", "refresh_token": "rt-1", "account_id": "acct-1",
                                     "email": "a@b.c", "expired": soon, "base_url": f"{base}/codex", "extra_field": "keep"}))
    subprocess.run([binary, "--import-bbolt", kv], check=True, stdout=subprocess.DEVNULL)
    server = subprocess.Popen([binary], env={**os.environ, "CLIPROXY_TEST_CODEX_TOKEN_URL": f"{base}/oauth/token", "CLIPROXY_TEST_BASELLM_URL": f"{base}/basellm.json"})

    def call(path, body=None, key="client-test-key", raw=False, headers=None):
        req = urllib.request.Request(f"http://127.0.0.1:{port}{path}", method="POST" if body is not None else "GET",
                                     data=None if body is None else json.dumps(body).encode(),
                                     headers={"Authorization": f"Bearer {key}", "Content-Type": "application/json", **(headers or {})})
        try:
            with urllib.request.urlopen(req, timeout=10) as r:
                data = r.read()
                return r.status, data if raw else json.loads(data)
        except urllib.error.HTTPError as e:
            return e.code, json.loads(e.read())

    try:
        for _ in range(100):
            try:
                urllib.request.urlopen(f"http://127.0.0.1:{port}/healthz", timeout=1)
                break
            except OSError:
                time.sleep(0.05)

        # OAuth: a token expiring within 96h is refreshed at startup and the rotation is persisted.
        for _ in range(100):
            saved = json.loads(auth_file.read_text())
            if saved["refresh_token"] == "rt-2":
                break
            time.sleep(0.05)
        assert saved["access_token"] == "new-access" and saved["account_id"] == "acct-2" and saved["extra_field"] == "keep", saved
        assert saved["expired"] > soon and stat.S_IMODE(auth_file.stat().st_mode) == 0o600
        seen.clear()

        assert call("/v1/models", key="")[0] == 401
        assert call("/v1/models", key="wrong")[0] == 401
        ids = {m["id"] for m in call("/v1/models")[1]["data"]}
        assert {"fixture", "gpt-test"} <= ids, ids

        # Failover: the first key answers 429, the second serves; upstream sees the mapped model.
        status, body = call("/v1/chat/completions", {"model": "fixture", "messages": []})
        assert status == 200 and body["usage"] == USAGE_CHAT, body
        assert [s[1] for s in seen] == ["Bearer bad-key", "Bearer good-key"], seen
        assert seen[-1][2]["model"] == "fixture-up"

        # The 429 key is now cooling (Retry-After 600), so only the good key is used.
        seen.clear()
        assert call("/v1/chat/completions", {"model": "fixture", "messages": []})[0] == 200
        assert [s[1] for s in seen] == ["Bearer good-key"], seen

        # Streaming passthrough asks the upstream to include usage.
        seen.clear()
        status, raw = call("/v1/chat/completions", {"model": "fixture", "stream": True, "messages": []}, raw=True)
        assert status == 200 and raw.endswith(b"data: [DONE]\n\n"), raw
        assert seen[0][2]["stream_options"] == {"include_usage": True}

        # Response header passthrough uses Go's filter.
        req = urllib.request.Request(f"http://127.0.0.1:{port}/v1/chat/completions", data=json.dumps({"model": "fixture", "messages": []}).encode(),
                                     headers={"Authorization": "Bearer client-test-key", "Content-Type": "application/json"})
        with urllib.request.urlopen(req) as r:
            assert r.headers["X-Upstream-Trace"] == "t1" and r.headers["Set-Cookie"] is None and r.headers["X-Litellm-Cost"] is None, dict(r.headers)

        # Request faults return at once: no failover, no cooldown.
        seen.clear()
        status, body = call("/v1/chat/completions", {"model": "fixture", "messages": [{"content": "trigger400"}]})
        assert status == 400 and body["error"]["message"] == "context_length_exceeded" and len(seen) == 1

        # Codex: thinking suffix maps to reasoning.effort, cloaked headers, non-stream aggregation.
        seen.clear()
        status, body = call("/v1/responses", {"model": "gpt-test(high)", "input": "hi"})
        assert status == 200 and body == COMPLETED, body
        path, auth, sent, headers = seen[0]
        assert path == "/codex/responses" and auth == "Bearer codex-key"
        assert sent["stream"] is True and sent["reasoning"] == {"effort": "high"} and sent["model"] == "gpt-up"
        # As in Go: the client's UA wins over the official default; API keys get no default Originator or account header.
        assert "originator" not in headers and "chatgpt-account-id" not in headers and headers["user-agent"].startswith("Python-urllib/")
        status, raw = call("/v1/responses", {"model": "gpt-test", "input": "hi", "stream": True}, raw=True)
        assert status == 200 and b"response.completed" in raw

        # OAuth credential serves catalog models with the refreshed token and account header.
        seen.clear()
        status, body = call("/v1/responses", {"model": "gpt-5.5", "input": "hi"})
        assert status == 200 and body == COMPLETED, body
        _, auth, _, headers = seen[0]
        assert auth == "Bearer new-access" and headers["chatgpt-account-id"] == "acct-2" and headers["originator"] == "codex-tui", headers

        # Cross-protocol: Chat client → Codex upstream, both modes.
        seen.clear()
        status, body = call("/v1/chat/completions", {"model": "gpt-test", "messages": [{"role": "user", "content": "hi"}]})
        assert status == 200 and body["object"] == "chat.completion" and body["choices"][0]["message"]["content"] == "hi", body
        assert body["usage"]["prompt_tokens"] == 10 and seen[0][2]["store"] is False and seen[0][2]["input"][0]["role"] == "user"
        status, raw = call("/v1/chat/completions", {"model": "gpt-test", "stream": True, "messages": [{"role": "user", "content": "hi"}]}, raw=True)
        frames = [l[6:] for l in raw.decode().split("\n") if l.startswith("data: ")]
        assert status == 200 and frames[-1] == "[DONE]", raw
        chunks = [json.loads(f) for f in frames[:-1]]
        assert "".join(c["choices"][0]["delta"].get("content", "") for c in chunks) == "hi" and chunks[-1]["choices"][0]["finish_reason"] == "stop"

        # Cross-protocol: Responses client → Chat upstream, both modes.
        seen.clear()
        status, body = call("/v1/responses", {"model": "fixture", "input": "hi", "instructions": "be brief"})
        assert status == 200 and body["object"] == "response" and body["output"][0]["content"][0]["text"] == "hi", body
        assert body["usage"]["input_tokens"] == 10 and seen[0][2]["messages"][0] == {"role": "system", "content": "be brief"}
        status, raw = call("/v1/responses", {"model": "fixture", "input": "hi", "stream": True}, raw=True)
        events = [l[7:] for l in raw.decode().split("\n") if l.startswith("event: ")]
        assert status == 200 and events[0] == "response.created" and events[-1] == "response.completed", events
        assert seen[-1][2]["stream_options"] == {"include_usage": True}

        assert call("/v1/chat/completions", {"model": "missing"})[0] == 404

        # Usage lands in SQLite and is priced like Go: alias "fixture" → 10×1.234567 + 5×5 = 37 micro-USD.
        time.sleep(0.5)
        req = urllib.request.Request(f"http://127.0.0.1:{port}/v8/management/observability/usage/events?limit=20",
                                     headers={"Authorization": "Bearer test-only"})
        items = json.loads(urllib.request.urlopen(req).read())["items"]
        fresh = [e for e in items if e.get("auth_type") == "apikey"]
        assert len(fresh) == 11, [(e["model"], e["failed"]) for e in fresh]
        ok_chat = [e for e in fresh if e.get("alias") == "fixture" and not e["failed"]]
        assert len(ok_chat) == 6 and all(e["effective_cost_usd_micros"] == 37 and e["total_tokens"] == 15 for e in ok_chat), ok_chat
        assert all(e["api_key_masked"] == "clie...-key" for e in fresh)
        failed = [e for e in fresh if e["failed"]]
        assert len(failed) == 1 and failed[0]["failure_status_code"] == 400
        codex = [e for e in fresh if e["provider"] == "codex"]
        assert len(codex) == 4 and all(e["input_tokens"] == 10 and e["response_model"] == "gpt-up" for e in codex), codex
        # A price written through management applies to the next request (expression pricing).
        put = urllib.request.Request(f"http://127.0.0.1:{port}/v8/management/observability/pricing/models", method="PUT",
                                     data=json.dumps({"revision": 1, "provider": "openai", "model": "fixture", "expression": "fixed(1) + c*0"}).encode(),
                                     headers={"Authorization": "Bearer test-only", "Content-Type": "application/json"})
        assert json.loads(urllib.request.urlopen(put).read())["revision"] == 2
        assert call("/v1/chat/completions", {"model": "fixture", "messages": []})[0] == 200
        time.sleep(0.5)
        newest = json.loads(urllib.request.urlopen(req).read())["items"][0]
        assert newest["effective_cost_usd_micros"] == 1_000_000 and newest["pricing_revision"] == 2, newest
        # BaseLLM sync: a stale revision conflicts; a current one replaces served models the source knows (case-insensitive).
        def sync(revision):
            r = urllib.request.Request(f"http://127.0.0.1:{port}/v8/management/observability/pricing/models/sync", method="POST",
                                       data=json.dumps({"revision": revision}).encode(),
                                       headers={"Authorization": "Bearer test-only", "Content-Type": "application/json"})
            try:
                return 200, json.loads(urllib.request.urlopen(r).read())
            except urllib.error.HTTPError as e:
                return e.code, json.loads(e.read())
        assert sync(1) == (409, {"error": {"code": "pricing_revision_conflict", "message": "Pricing catalog changed; reload and retry"}})
        status, synced = sync(2)
        assert status == 200 and synced["revision"] == 3 and synced["sync"]["matched"] == 1 == synced["sync"]["updated"], synced
        assert {"provider": "codex", "model": "gpt-test"} in synced["sync"]["unmatched"] and synced["sync"]["source"].startswith("https://basellm.github.io/"), synced["sync"]
        priced = [m for m in synced["models"] if (m["provider"], m["model"]) == ("openai", "fixture")]
        assert priced[0]["expression"] == 'tier("standard", p * 2 + c * 4)' and priced[0]["source"] == synced["sync"]["source"], priced
        assert call("/v1/chat/completions", {"model": "fixture", "messages": []})[0] == 200
        time.sleep(0.5)
        newest = json.loads(urllib.request.urlopen(req).read())["items"][0]
        assert newest["effective_cost_usd_micros"] == 40 and newest["pricing_revision"] == 3, newest
        # Hot reload: a new alias appears, the 429 cooldown on bad-key survives, invalid YAML keeps the old config.
        cfg = Path("config.yaml")
        original = cfg.read_text()
        cfg.write_text(original.replace("models: [{name: fixture-up, alias: fixture}]", "models: [{name: fixture-up, alias: fixture}, {name: fixture-up, alias: fixture2}]"))
        def wait_for(pred):
            for _ in range(60):
                if pred():
                    return True
                time.sleep(0.1)
            return False
        assert wait_for(lambda: "fixture2" in {m["id"] for m in call("/v1/models")[1]["data"]}), "reload did not add fixture2"
        seen.clear()
        assert call("/v1/chat/completions", {"model": "fixture2", "messages": []})[0] == 200
        assert [s[1] for s in seen] == ["Bearer good-key"], seen
        cfg.write_text("routing: [broken")
        time.sleep(3)
        assert "fixture2" in {m["id"] for m in call("/v1/models")[1]["data"]}
        cfg.write_text(original)
        assert wait_for(lambda: "fixture2" not in {m["id"] for m in call("/v1/models")[1]["data"]})
        # An operator replacing an auth file's tokens is picked up without restart.
        replaced = json.loads(auth_file.read_text())
        replaced.update(access_token="ext-access", refresh_token="rt-ext")
        auth_file.write_text(json.dumps(replaced))
        def uses_ext():
            seen.clear()
            call("/v1/responses", {"model": "gpt-5.5", "input": "hi"})
            return seen and seen[0][1] == "Bearer ext-access"
        assert wait_for(uses_ext), seen

        # Payload rules: an override selected by the client alias and a query-path filter reach the upstream.
        cfg.write_text(original.replace("requests: {passthrough-headers: true}", """requests:
  passthrough-headers: true
  payload:
    override: [{models: [{name: fixture, protocol: openai}], params: {temperature: 0.25}}]
    filter: [{models: [{name: gpt-up}], params: ['tools.#(type=="web_search")#']}]"""))
        def overridden():
            seen.clear()
            call("/v1/chat/completions", {"model": "fixture", "temperature": 1, "messages": []})
            return seen and seen[-1][2].get("temperature") == 0.25
        assert wait_for(overridden), "payload override did not apply"
        seen.clear()
        tools = [{"type": "web_search"}, {"type": "function", "name": "f", "parameters": {}}]
        assert call("/v1/responses", {"model": "gpt-test", "input": "hi", "tools": tools})[0] == 200
        assert [t["type"] for t in seen[-1][2]["tools"]] == ["function"], seen[-1][2]

        # Session affinity (round-robin) and non-stream keepalive after another reload.
        cfg.write_text(original.replace("strategy: fill-first", "strategy: round-robin, session-affinity: true")
                       .replace("keys: [{api-key: bad-key}, {api-key: good-key}]", "keys: [{api-key: good-key}, {api-key: good-key-2}]")
                       .replace("requests: {passthrough-headers: true}", "requests: {passthrough-headers: true, nonstream-keepalive-interval: 1}"))
        def keys_for(n, session):
            used = []
            for i in range(n):
                seen.clear()
                call("/v1/chat/completions", {"model": "fixture", "messages": [{"role": "user", "content": f"q{i}-{time.time()}"}]},
                     headers={"X-Session-ID": session} if session else None)
                used.append(seen[0][1])
            return used
        assert wait_for(lambda: "Bearer good-key-2" in keys_for(2, None)), "reload with round-robin did not happen"
        assert len(set(keys_for(4, "s1"))) == 1
        assert set(keys_for(4, None)) == {"Bearer good-key", "Bearer good-key-2"}
        # request-scoped-errors "continue": good-key's matching 400 fails over to good-key-2 instead of returning.
        paths = []
        for i in range(2):
            seen.clear()
            status, _ = call("/v1/chat/completions", {"model": "fixture", "messages": [{"role": "user", "content": f"ctx_overflow {i}"}]})
            assert status == 200, (status, seen)
            paths.append([s[1] for s in seen])
        assert ["Bearer good-key", "Bearer good-key-2"] in paths, paths
        status, raw = call("/v1/chat/completions", {"model": "fixture", "messages": [{"role": "user", "content": "slow"}]}, raw=True)
        assert status == 200 and raw.startswith(b"\n") and json.loads(raw)["object"] == "chat.completion", raw[:80]
        cfg.write_text(original)

        oauth = [e for e in items if e.get("auth_type") == "oauth"]
        assert len(oauth) == 1 and oauth[0]["auth_id"] == "codex-test.json", oauth
        print("proxy: BaseLLM price sync, payload rules, request-scoped-errors, session affinity, header passthrough, keepalive, hot reload, oauth refresh and rotation, auth, models, failover, cooldown, streaming, codex aggregation, cross-protocol translation, request faults, usage, base and expression pricing: OK")
    finally:
        server.terminate()
        server.wait(timeout=5)
        upstream.shutdown()

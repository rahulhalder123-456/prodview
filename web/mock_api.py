"""prodview mock API: answers every outside-API call made inside the simulation.

Runs inside the isolated network. HTTP on :18080 (env-configured base URLs are
rewritten to http://127.0.0.1:18080/__ext/<host>/...) and HTTPS on :443 for SDKs with
built-in hosts (api.stripe.com, api.openai.com …), which resolve to 127.0.0.1 inside the
network. Nothing real is ever contacted. Each call is logged as one JSON line; faults
(latency / error rate per API) are read from /faults/faults.json on every request.
"""
import json
import os
import random
import ssl
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

FAULTS = "/faults/faults.json"
counter = 0
lock = threading.Lock()


def faults_for(api):
    try:
        with open(FAULTS) as f:
            data = json.load(f)
        if data.get("until", 0) and time.time() > data["until"]:
            return {}
        return data.get(api) or data.get("*") or {}
    except Exception:
        return {}


def body_for(api, path, payload):
    global counter
    with lock:
        counter += 1
        n = counter
    p = path.lower()
    if "chat/completions" in p or p.endswith("/completions"):
        return {"id": f"chatcmpl-mock{n}", "object": "chat.completion", "created": int(time.time()), "model": (payload or {}).get("model", "mock"),
                "choices": [{"index": 0, "message": {"role": "assistant", "content": "Simulated reply from the prodview mock."}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 12, "completion_tokens": 8, "total_tokens": 20}}
    if "anthropic" in api or p.endswith("/v1/messages"):
        return {"id": f"msg_mock{n}", "type": "message", "role": "assistant", "model": (payload or {}).get("model", "mock"),
                "content": [{"type": "text", "text": "Simulated reply from the prodview mock."}], "stop_reason": "end_turn",
                "usage": {"input_tokens": 12, "output_tokens": 8}}
    if "embeddings" in p:
        return {"object": "list", "data": [{"object": "embedding", "index": 0, "embedding": [0.0] * 8}], "model": "mock"}
    if "stripe" in api:
        return {"id": f"mock_{n}", "object": p.strip("/").split("/")[-1].rstrip("s") or "object", "livemode": False, "status": "succeeded", "data": [], "has_more": False}
    if "razorpay" in api:
        return {"id": f"mock_{n}", "entity": p.strip("/").split("/")[-1].rstrip("s") or "entity", "status": "created", "items": [], "count": 0}
    return {"id": f"mock_{n}", "object": "mock", "status": "ok", "ok": True, "success": True, "data": [], "items": [], "results": []}


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def handle_any(self):
        start = time.time()
        host = (self.headers.get("Host") or "").split(":")[0]
        path = self.path
        if path.startswith("/__ext/"):
            rest = path[len("/__ext/"):]
            host, _, tail = rest.partition("/")
            path = "/" + tail
        api = host or "unknown"
        length = int(self.headers.get("Content-Length") or 0)
        raw = self.rfile.read(length) if length else b""
        try:
            payload = json.loads(raw) if raw else None
        except Exception:
            payload = None
        f = faults_for(api)
        if f.get("latency_ms"):
            time.sleep(f["latency_ms"] / 1000.0)
        status = 200
        if f.get("error_rate") and random.random() * 100 < f["error_rate"]:
            status = int(f.get("status", 503))
            body = {"error": {"message": "prodview chaos: injected outside-API failure", "type": "api_error"}}
        else:
            body = body_for(api, path, payload)
        data = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(data)
        print(json.dumps({"ts": int(time.time() * 1000), "api": api, "method": self.command, "path": path.split("?")[0][:120],
                          "status": status, "ms": round((time.time() - start) * 1000, 1)}), flush=True)

    do_GET = do_POST = do_PUT = do_PATCH = do_DELETE = do_HEAD = do_OPTIONS = handle_any


def serve_http():
    ThreadingHTTPServer(("0.0.0.0", 18080), Handler).serve_forever()


def serve_https():
    cert, key = "/certs/cert.pem", "/certs/key.pem"
    if not (os.path.exists(cert) and os.path.exists(key)):
        return
    srv = ThreadingHTTPServer(("0.0.0.0", 443), Handler)
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    ctx.load_cert_chain(cert, key)
    srv.socket = ctx.wrap_socket(srv.socket, server_side=True)
    srv.serve_forever()


threading.Thread(target=serve_https, daemon=True).start()
print(json.dumps({"ts": int(time.time() * 1000), "api": "prodview", "method": "START", "path": "mock ready", "status": 0, "ms": 0}), flush=True)
serve_http()

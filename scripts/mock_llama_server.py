#!/usr/bin/env python3
"""
LocalPersona audit mock llama-server — stdlib-only fault-injection shim.
Roles:
1. Fault server (standalone):  python3 mock_llama_server.py --port 8123 --mode drip
2. llama-server replacement:   set the app's configured llama-server binary
   path to this script (chmod +x). App spawns it with real argv; unknown
   llama-server flags (-m, --ctx-size, ...) are absorbed, so A/C-series
   tests exercise the REAL manager lifecycle.
3. Redirect detector:  instance A: --mode redirect
     --redirect-url http://127.0.0.1:8099/v1/chat/completions
   instance B: --port 8099 --mode relaylog
   If B's mock_hits.jsonl gains an entry, reqwest followed the redirect.

Modes (POST /v1/chat/completions):
  normal        valid completion, finish_reason=stop
  malformed     200 + non-JSON body
  empty / whitespace / nullcontent   content variants for C2
  500           HTTP 500
  drip          1 byte/sec, close-delimited body (timeout probe)
  hang          accept request, never respond (read-timeout probe)
  reset         half a JSON body, then TCP RST (SO_LINGER) mid-body
  length        finish_reason=length, cut-off content (C5)
  big           ~10MB content (C7)
  redirect      302 to --redirect-url (C6)
  relaylog      valid response + JSONL hit log (C6 detector)

Timing:
  --bind-delay N   port stays CLOSED for N sec (cold model-load sim, A11)
  --slowready N    port open, /health + /v1/models return 503 for N sec (A11)

Every request is logged to stderr AND mock_hits.jsonl (override: MOCK_LOG env).
"""
import argparse
import json
import os
import socket
import struct
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

START = time.monotonic()
ARGS = None
LOCK = threading.Lock()


def hitlog(entry):
    entry["t"] = round(time.time(), 3)
    path = os.environ.get(
        "MOCK_LOG",
        os.path.join(os.path.dirname(os.path.abspath(__file__)), "mock_hits.jsonl"),
    )
    line = json.dumps(entry) + "\n"
    with LOCK:
        with open(path, "a") as f:
            f.write(line)
    print(f"[mock] {line}", file=sys.stderr, flush=True)


# ============ AUDIT GRAFT (no-GPU slice §3.3) ============
# /ctl runtime mode switch (C-matrix without killing the app-managed child),
# /tokenize (CJK-aware YARDSTICK ONLY — NOT a real tokenizer),
# full request log (mock_requests.jsonl, never truncated),
# modes "503", "empty_choices", "wrongshape", MOCK_STDOUT_FLOOD (T-5 probe).
# ---- file-backed /ctl state (A1) ----
# Rationale: the app auto-restarts dead workers (commands.rs:739-755). A respawn
# re-execs this mock; in-memory-only mode would reset to the CLI default mid-matrix,
# making the designed retry SUCCEED against the wrong mode — a legitimate append
# indistinguishable from append-on-failure (false S0 on the highest-severity rows).
# File state survives respawns, so the retry fails as designed (error, no append).
# NOTE: CLI --mode seeds the file only on first touch (no state file yet).
# Afterwards the file wins over CLI — switch modes via mock_ctl.py, or rm the file.
_CTL_LOCK = threading.Lock()


def _state_file():
    env = os.environ.get("MOCK_STATE")
    if env:
        return env
    return os.path.join(os.path.dirname(os.path.abspath(__file__)), "mock_state.json")


def _save_ctl(state):
    tmp = _state_file() + ".tmp"
    with open(tmp, "w") as f:
        json.dump(state, f)
    os.replace(tmp, _state_file())


def _read_ctl():
    # Per-request load: every request sees post-respawn / post-ctl truth.
    try:
        with open(_state_file()) as f:
            s = json.load(f)
        if isinstance(s, dict):
            return {"mode": s.get("mode", "normal"), "ready": s.get("ready", True)}
    except Exception:
        pass
    base = {"mode": getattr(ARGS, "mode", "normal"), "ready": True}
    try:
        _save_ctl(base)  # first touch persists the CLI default for later respawns
    except Exception:
        pass
    return base


def _ctl_log(body):
    with _CTL_LOCK:
        with open("mock_requests.jsonl", "a") as f:
            f.write(json.dumps(body) + "\n")


def _cjk_tokens(s):  # yardstick, mirrors audit heuristic
    def _c(c):
        o = ord(c)
        return 0x3000 <= o <= 0x9FFF or 0x3040 <= o <= 0x30FF or 0xAC00 <= o <= 0xD7AF or o >= 0x20000

    k = sum(1 for c in s if _c(c))
    e = sum(1 for c in s if 0x1F000 <= ord(c))
    return k + 2 * e + (len(s) - k - e + 3) // 4


# ============ AUDIT GRAFT ADDENDUM §5.3: mock accounts like a real server ====
# Tap captures usage → validate_captures exact budget gate fires on mock goldens.
# Yardstick-quality (real tokenizer verdict stays Tier-2), consistent with the
# validator's estimator by construction.
_PT = {"n": 10}


def _usage_update(req_body):
    try:
        body = json.loads(req_body or b"{}")
    except Exception:
        return
    try:
        msgs = body.get("messages", []) or []
        pt = sum(_cjk_tokens((m.get("content", "") or "")) + 8 for m in msgs) + 32
        _PT["n"] = pt
    except Exception:
        pass


def completion(content, finish):
    pt = _PT["n"]
    return {
        "id": "mock-1",
        "object": "chat.completion",
        "created": int(time.time()),
        "model": "mock-model",
        "choices": [
            {"index": 0, "message": {"role": "assistant", "content": content}, "finish_reason": finish}
        ],
        "usage": {"prompt_tokens": pt, "completion_tokens": 9, "total_tokens": pt + 9},
    }


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *a):
        pass

    def _not_ready(self):
        if ARGS.slowready and (time.monotonic() - START) < ARGS.slowready:
            return True
        try:  # ctl-driven readiness (mock_ctl ready/notready) rides the same gate
            return not _read_ctl().get("ready", True)
        except Exception:
            return False

    def _send(self, code, body=b"", close=False):
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        if close:
            self.send_header("Connection", "close")
            self.close_connection = True
        else:
            self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        if body:
            self.wfile.write(body)

    def _rst_close(self):
        try:
            self.connection.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
        except OSError:
            pass
        self.close_connection = True

    def do_GET(self):
        if self.path == "/REDIRECT_CANARY":
            _ctl_log({"ts": round(time.time(), 3), "path": self.path,
                      "body": {"canary": True, "verdict": "CLIENT FOLLOWED REDIRECT"}})
            self._send(200, b'{"canary":true,"verdict":"CLIENT FOLLOWED REDIRECT"}')
            return
        if self.path == "/ctl":
            with _CTL_LOCK:
                state = _read_ctl()
            self._send(200, json.dumps(state).encode())
            return
        if self._not_ready():
            self._send(503, b'{"error":"model loading"}')
            return
        if self.path in ("/health", "/v1/health", "/v1/models"):
            if self.path == "/v1/models":
                self._send(
                    200,
                    json.dumps({"object": "list", "data": [{"id": "mock-model", "object": "model"}]}).encode(),
                )
            else:
                self._send(200, b'{"status":"ok"}')
        elif self.path == "/":
            self._send(200, b"ok")
        else:
            self._send(404, b'{"error":"not found"}')

    def _handle_chat_stream(self, req_body: bytes, mode: str) -> None:
        """Phase B1: deterministic SSE responses for streaming requests."""
        _ctl_log({"mode": "stream:" + mode, "path": self.path})
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "close")
        self.end_headers()
        self.close_connection = True

        def data(chunk: dict) -> bytes:
            return b"data: " + json.dumps(chunk).encode() + b"\n\n"

        def content_chunk(delta: str, finish=None) -> bytes:
            obj = {
                "id": "mock-stream-1",
                "object": "chat.completion.chunk",
                "created": int(time.time()),
                "model": "mock-model",
                "choices": [{"index": 0, "delta": {"content": delta}}],
            }
            if finish is not None:
                obj["choices"][0]["finish_reason"] = finish
            return data(obj)

        def send_bytes(b: bytes) -> bool:
            try:
                self.wfile.write(b)
                self.wfile.flush()
                return True
            except (BrokenPipeError, ConnectionResetError, OSError):
                # Client went away (abort / disconnect tests): stop writing.
                return False

        if mode == "stream_empty":
            # Well-formed stream with zero content: [DONE] only.
            # Pins the fail-closed "no empty assistant rows" contract.
            send_bytes(b"data: [DONE]\n\n")
            return

        if mode == "stream_die_mid":
            # Emit two tokens, then RST before any finish/[DONE].
            if send_bytes(content_chunk("Mid ")):
                send_bytes(content_chunk("stream!"))
            self._rst_close()
            return

        if mode == "stream_malformed":
            send_bytes(b"data: {not-json{{{ broke\n\n")
            send_bytes(b"data: ~~~~garbage-line~~~~\n\n")
            send_bytes(data({"choices": [{"index": 0, "delta": {}}]}))
            send_bytes(b"data: [DONE]\n\n")
            return

        if mode == "stream_error_frame":
            send_bytes(content_chunk("Before error "))
            send_bytes(data({"error": {"message": "mock mid-stream error"}}))
            return

        if mode == "stream_slow":
            # Falls off forever until the client disconnects (cancel test).
            try:
                for i in range(10 ** 6):
                    self.wfile.write(content_chunk(f"tok{i} "))
                    self.wfile.flush()
                    time.sleep(0.2)
            except (BrokenPipeError, ConnectionResetError, OSError):
                pass
            return

        # Default deterministic stream for normal/any other mode:
        for token in ("mock reply to: ", "streamed ", "token ", "deltas ", "done"):
            if not send_bytes(content_chunk(token)):
                return
        # Terminal frame mirrors llama.cpp: delta {} + finish_reason, no content.
        if send_bytes(data({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]})):
            send_bytes(b"data: [DONE]\n\n")

    def do_POST(self):
        n = int(self.headers.get("Content-Length") or 0)
        req_body = self.rfile.read(n) if n else b""
        try:
            _ctl_log({"ts": round(time.time(), 3), "path": self.path, "body": json.loads(req_body or b"{}")})
        except Exception:
            _ctl_log({"ts": round(time.time(), 3), "path": self.path, "body": {"_raw": req_body.decode("utf-8", "replace")[:4000]}})
        if self.path == "/ctl":
            try:
                update = json.loads(req_body or b"{}")
            except Exception as e:
                self._send(400, json.dumps({"error": str(e)}).encode())
                return
            with _CTL_LOCK:
                state = _read_ctl()
                state.update(update)
                _save_ctl(state)
            self._send(200, json.dumps(state).encode())
            return
        if self.path == "/REDIRECT_CANARY":
            self._send(200, b'{"canary":true,"verdict":"CLIENT FOLLOWED REDIRECT"}')
            return
        if self.path == "/tokenize":
            try:
                content = (json.loads(req_body or b"{}")).get("content", "")
            except Exception:
                content = ""
            self._send(200, json.dumps({"tokens": [0] * _cjk_tokens(content)}).encode())
            return
        if self._not_ready():
            self._send(503, b'{"error":"model loading"}')
            return
        if self.path not in ("/v1/chat/completions", "/completion", "/v1/completions"):
            self._send(404, b'{"error":"not found"}')
            return

        _usage_update(req_body)  # §5.3: usage tracks the actual incoming prompt
        with _CTL_LOCK:
            m = _read_ctl().get("mode", "normal")
        hitlog({"mode": m, "path": self.path, "req_bytes": n})

        if m == "redirect":
            # Canary (A3): relative Location keeps a following client on THIS mock.
            # Any hit to /REDIRECT_CANARY in the request log = follow = S0-security.
            self.send_response(302)
            self.send_header("Location", "/REDIRECT_CANARY")
            self.send_header("Content-Length", "0")
            self.end_headers()
            return

        if m == "500":
            self._send(500, b'{"error":"mock 500"}')
            return

        # ---------- Phase B1: streaming (SSE) support ----------
        # Any /v1/chat/completions request with stream:true gets a
        # deterministic SSE response; `stream_*` modes control the
        # failure/abort flavors used by the Tribunal chaos tests. Non-stream
        # requests keep the exact legacy completion behavior below.
        try:
            stream_flag = bool(json.loads(req_body or b"{}").get("stream"))
        except Exception:
            stream_flag = False
        if stream_flag:
            self._handle_chat_stream(req_body, m)
            return

        if m == "503":
            self._send(503, b'{"error":{"message":"mock unavailable","type":"server_error"}}')
            return

        if m == "ctx400":
            self._send(400, json.dumps({"error": {"code": 400,
                "message": "the request exceeds the available context size: 72089 tokens > 8192 "
                           "(try increasing the context size or enabling context shift)",
                "type": "invalid_request_error"}}).encode())
            return

        if m == "malformed":
            self._send(200, b'{"choices": not json {{{', close=True)
            return

        if m == "hang":
            time.sleep(600)
            return

        if m == "drip":
            payload = json.dumps(completion("mock reply " * 40, "stop")).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Connection", "close")
            self.end_headers()
            self.close_connection = True
            for i in range(len(payload)):
                self.wfile.write(payload[i : i + 1])
                self.wfile.flush()
                time.sleep(ARGS.drip_secs)
            return

        if m == "reset":
            full = json.dumps(completion("partial body then RST", "stop")).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(full[: len(full) // 2])
            self.wfile.flush()
            self._rst_close()
            return

        if m == "big":
            self._send(200, json.dumps(completion("A" * (10 * 1024 * 1024), "stop")).encode())
            return
        if m == "empty":
            self._send(200, json.dumps(completion("", "stop")).encode())
            return
        if m == "whitespace":
            self._send(200, json.dumps(completion("   ", "stop")).encode())
            return
        if m == "nullcontent":
            obj = completion("x", "stop")
            obj["choices"][0]["message"].pop("content", None)
            self._send(200, json.dumps(obj).encode())
            return
        if m == "length":
            self._send(200, json.dumps(completion("This reply was cut off mid-senten", "length")).encode())
            return
        if m == "empty_choices":
            obj = completion("x", "stop")
            obj["choices"] = []
            self._send(200, json.dumps(obj).encode())
            return
        if m == "wrongshape":
            self._send(200, json.dumps({"result": "ok"}).encode())
            return

        # normal / relaylog
        prompt = "?"
        try:
            j = json.loads(req_body or b"{}")
            msgs = j.get("messages") or []
            if msgs:
                last = msgs[-1]
                c = last.get("content", "")
                if isinstance(c, list):
                    # vision content array
                    c = " ".join(
                        x.get("text", "") if isinstance(x, dict) else str(x) for x in c
                    )
                prompt = str(c)[:60]
        except Exception:
            pass
        self._send(200, json.dumps(completion(f"mock reply to: {prompt}", "stop")).encode())


def main():
    global ARGS
    p = argparse.ArgumentParser(add_help=False)
    p.add_argument("--host", default="127.0.0.1")
    p.add_argument("--port", type=int, default=8080)
    p.add_argument(
        "--mode",
        default="normal",
        choices=[
            "normal",
            "malformed",
            "empty",
            "whitespace",
            "nullcontent",
            "500",
            "503",
            "ctx400",
            "drip",
            "hang",
            "reset",
            "length",
            "big",
            "redirect",
            "relaylog",
            "empty_choices",
            "wrongshape",
            # Phase B1: SSE streaming flavors (_handle_chat_stream)
            "stream_die_mid",
            "stream_malformed",
            "stream_error_frame",
            "stream_slow",
            "stream_empty",
        ],
    )
    p.add_argument("--redirect-url", default="http://127.0.0.1:8099/v1/chat/completions",
                   help="DEPRECATED: redirect mode now serves relative /REDIRECT_CANARY (A3)")
    p.add_argument("--slowready", type=int, default=0, help="seconds of 503 on /health + /v1/models before ready")
    p.add_argument("--bind-delay", type=int, default=0, help="seconds before the port even opens (cold model-load sim)")
    p.add_argument("--drip-secs", type=float, default=1.0, help="seconds per byte in drip mode")
    # Absorb llama-server flags: -m, --model, --ctx-size, -ngl, --threads, --flash-attn, --mmproj, --batch-size etc.
    p.add_argument("-m", "--model", dest="model", default=None)
    p.add_argument("--ctx-size", dest="ctx_size", default=None)
    p.add_argument("-ngl", dest="ngl", default=None)
    p.add_argument("--threads", dest="threads", default=None)
    # Current llama.cpp takes --flash-attn [on|off|auto]; accept both forms.
    p.add_argument("--flash-attn", nargs="?", const="on", default="auto")
    p.add_argument("--cors-origins", dest="cors_origins", default=None)
    p.add_argument("--no-cors-credentials", dest="cors_credentials", action="store_false", default=True)
    p.add_argument("--mmproj", dest="mmproj", default=None)
    p.add_argument("--batch-size", dest="batch_size", default=None)
    p.add_argument("--ubatch-size", dest="ubatch_size", default=None)
    p.add_argument("--parallel", dest="parallel", default=None)
    p.add_argument("--verbose-prompt", dest="verbose_prompt", default=None)
    ARGS, _unknown = p.parse_known_args()
    if os.environ.get("MOCK_STDOUT_FLOOD"):
        def _flood():
            while True:
                print(f"[flood] {'x' * 100}", flush=True)
                time.sleep(0.01)

        threading.Thread(target=_flood, daemon=True).start()
    if ARGS.bind_delay:
        print(f"[mock] bind delayed {ARGS.bind_delay}s", file=sys.stderr, flush=True)
        time.sleep(ARGS.bind_delay)
    srv = ThreadingHTTPServer((ARGS.host, ARGS.port), H)
    srv.daemon_threads = True
    print(
        f"[mock] listening {srv.server_address[0]}:{srv.server_address[1]} mode={ARGS.mode} slowready={ARGS.slowready}s",
        file=sys.stderr,
        flush=True,
    )
    srv.serve_forever()


if __name__ == "__main__":
    main()

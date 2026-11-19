"""JSON-RPC 2.0 over a child's stdio, framed either as LSP (Content-Length headers)
or as MCP stdio (one JSON object per line)."""

import json
import threading
import time


class RpcError(Exception):
    def __init__(self, error):
        super().__init__(f"{error.get('code')}: {error.get('message')}")
        self.error = error


class Rpc:
    def __init__(self, proc, framing, on_request=None, on_notification=None, name="server"):
        assert framing in ("lsp", "line")
        self.proc = proc
        self.framing = framing
        self.name = name
        self.on_request = on_request or (lambda method, params: None)
        self.on_notification = on_notification or (lambda method, params: None)
        self._next = 0
        self._pending = {}
        self._lock = threading.Lock()
        self._write_lock = threading.Lock()
        self.closed = threading.Event()
        self.unparsed = []
        self._reader = threading.Thread(target=self._read_loop, daemon=True)
        self._reader.start()

    def _send(self, message):
        body = json.dumps(message, separators=(",", ":")).encode("utf-8")
        with self._write_lock:
            if self.framing == "lsp":
                self.proc.stdin.write(b"Content-Length: %d\r\n\r\n" % len(body) + body)
            else:
                self.proc.stdin.write(body + b"\n")
            self.proc.stdin.flush()

    def _read_message(self):
        stream = self.proc.stdout
        if self.framing == "line":
            while True:
                line = stream.readline()
                if not line:
                    return None
                line = line.strip()
                if not line:
                    continue
                try:
                    return json.loads(line)
                except json.JSONDecodeError:
                    self.unparsed.append(line[:500])
        length = None
        while True:
            line = stream.readline()
            if not line:
                return None
            line = line.strip()
            if not line:
                if length is not None:
                    break
                continue
            key, _, value = line.decode("ascii", "replace").partition(":")
            if key.lower() == "content-length":
                length = int(value.strip())
        body = b""
        while len(body) < length:
            chunk = stream.read(length - len(body))
            if not chunk:
                return None
            body += chunk
        return json.loads(body)

    def _read_loop(self):
        try:
            while True:
                msg = self._read_message()
                if msg is None:
                    break
                if "method" in msg and "id" in msg:
                    threading.Thread(target=self._answer, args=(msg,), daemon=True).start()
                elif "method" in msg:
                    self.on_notification(msg["method"], msg.get("params"))
                elif "id" in msg:
                    with self._lock:
                        slot = self._pending.pop(msg["id"], None)
                    if slot is not None:
                        slot["msg"] = msg
                        slot["at"] = time.perf_counter()
                        slot["event"].set()
        finally:
            self.closed.set()
            with self._lock:
                pending = list(self._pending.values())
                self._pending.clear()
            for slot in pending:
                slot["event"].set()

    def _answer(self, msg):
        try:
            result = self.on_request(msg["method"], msg.get("params"))
            reply = {"jsonrpc": "2.0", "id": msg["id"], "result": result}
        except RpcError as e:
            reply = {"jsonrpc": "2.0", "id": msg["id"], "error": e.error}
        try:
            self._send(reply)
        except OSError:
            pass

    def notify(self, method, params=None):
        msg = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            msg["params"] = params
        self._send(msg)

    def request(self, method, params=None, timeout=600.0):
        """Returns (result, seconds from send to the response being read)."""
        with self._lock:
            self._next += 1
            rid = self._next
            slot = {"event": threading.Event(), "msg": None}
            self._pending[rid] = slot
        msg = {"jsonrpc": "2.0", "id": rid, "method": method}
        if params is not None:
            msg["params"] = params
        start = time.perf_counter()
        self._send(msg)
        if not slot["event"].wait(timeout):
            with self._lock:
                self._pending.pop(rid, None)
            raise TimeoutError(f"{self.name}: {method} did not answer within {timeout} s")
        if slot["msg"] is None:
            raise ConnectionError(f"{self.name} closed its output during {method}")
        elapsed = slot["at"] - start
        if "error" in slot["msg"]:
            raise RpcError(slot["msg"]["error"])
        return slot["msg"].get("result"), elapsed

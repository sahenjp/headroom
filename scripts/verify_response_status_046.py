"""Offline HTTP/WS regression for Responses tool-output status guards.

No credentials, models, external workers or provider requests. The extra
malformed-status guards are local protections, not a v0.46.0 parity claim.
"""

import argparse
import base64
import hashlib
import http.client
import json
import os
import socket
from pathlib import Path
import runpy

PROSE = runpy.run_path(str(Path(__file__).with_name("verify_prose_046.py")))
WIRE = PROSE["WIRE"]
TEXT = "".join(f"Record {i} describes topic {i % 7} and the fallback route for the delivery. "
               for i in range(90))
PATH = "/v1/responses"


def stages(mode):
    if mode == "pending":
        return ["added"]
    if mode == "reused":
        return ["done", "added"]
    return ["added", "done"]


class Events(WIRE["Echo"]):
    """Send an intermediate producer, then a final event where applicable."""
    def do_GET(self):
        self.check()
        assert self.path == PATH and self.headers["Upgrade"].lower() == "websocket"
        value = self.headers["Sec-WebSocket-Key"] + WIRE["HANDSHAKE"]
        self.send_response(101)
        self.send_header("Upgrade", "websocket")
        self.send_header("Connection", "Upgrade")
        self.send_header("Sec-WebSocket-Accept", base64.b64encode(hashlib.sha1(value.encode()).digest()).decode())
        self.end_headers()
        mode = json.loads(WIRE["read_frame"](self.rfile, True))["instructions"]
        call = WIRE["responses"](TEXT)["input"][0]
        for stage in stages(mode):
            status = "in_progress" if stage == "added" else ("completed" if mode == "reused" else mode)
            item = {**call, "status": status, "arguments": "" if stage == "added" else "{}"}
            event = {"type": f"response.output_item.{stage}", "item": item}
            WIRE["send_frame"](self.connection, json.dumps(event).encode(), False)
        result = WIRE["read_frame"](self.rfile, True)
        WIRE["send_frame"](self.connection, result, False)
        self.close_connection = True


def continuation(port, mode):
    with socket.create_connection((WIRE["HOST"], port), timeout=35) as sock, sock.makefile("rb") as fp:
        nonce = base64.b64encode(os.urandom(16)).decode()
        request = (f"GET {PATH} HTTP/1.1\r\nHost: {WIRE['HOST']}:{port}\r\n"
                   f"Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {nonce}\r\n"
                   f"Sec-WebSocket-Version: 13\r\nX-Headroom-Token: {WIRE['LISTENER']}\r\n"
                   "Authorization: Bearer provider-test\r\n\r\n")
        sock.sendall(request.encode())
        assert fp.readline(2048).startswith(b"HTTP/1.1 101 ")
        accept = hashlib.sha1((nonce + WIRE["HANDSHAKE"]).encode()).digest()
        assert http.client.parse_headers(fp)["Sec-WebSocket-Accept"] == base64.b64encode(accept).decode()
        initial = {"type": "response.create", "instructions": mode, "input": [
            {"role": "user", "content": "A synthetic initial prompt. " * 6}]}
        WIRE["send_frame"](sock, json.dumps(initial).encode(), True)
        for stage in stages(mode):
            event = json.loads(WIRE["read_frame"](fp, False))
            assert event["type"] == f"response.output_item.{stage}"
        later = {"type": "response.create", "input": WIRE["responses"](TEXT)["input"][1:]}
        raw = json.dumps(later, indent=1).encode()
        WIRE["send_frame"](sock, raw, True)
        actual = WIRE["read_frame"](fp, False)
        if mode == "completed":
            key = hashlib.sha256(TEXT.encode()).hexdigest()[:24]
            edited = json.loads(actual)
            assert edited["input"][0]["output"].endswith(f"Retrieve more: hash={key}]")
            edited["input"][0]["output"] = TEXT
            assert edited == later
        else:
            assert raw == actual, mode


def history(binary, upstream, native):
    with WIRE["proxy"](binary, upstream, {"HEADROOM_RESPONSES_NATIVE_WIRE": native}) as (port, _):
        for mode in ("pending", "failed", "reused", "completed"):
            continuation(port, mode)
            count = WIRE["local_status"](port, "/v1/retrieve/stats")["entries"]
            assert count == int(mode == "completed")
        print(f"Native wire={native}: pending, failed and reused WS IDs protected, completed active.")


def requests():
    # Cover both the slot itself and a malformed late part that follows
    # otherwise eligible text. Do not leave a partial replacement behind.
    for key, value in [("status", "failed"), ("is_error", True), ("is_error", "true"),
                       ("error", {"message": "failed"}), ("status", {"code": "failed"})]:
        for position in ("producer", "output", "part", "sibling"):
            request = WIRE["responses"](TEXT)
            producer, output = request["input"][:2]
            if position == "producer":
                producer[key] = value
            elif position == "output":
                output[key] = value
            else:
                parts = [{"type": "output_text", "text": TEXT},
                         {"type": "output_text", "text": "other"}]
                parts[int(position == "sibling")][key] = value
                output["output"] = parts
            yield (position, key, type(value).__name__), request


def verify(binary, upstream, native):
    def exchanges(request):
        raw = json.dumps(request, indent=1).encode()
        yield "http", raw, WIRE["post"](port, PATH, raw)
        yield "ws", raw, WIRE["websocket"](port, raw)

    with WIRE["proxy"](binary, upstream, {"HEADROOM_RESPONSES_NATIVE_WIRE": native}) as (port, _):
        protected = 0
        for label, request in requests():
            for protocol, raw, actual in exchanges(request):
                assert raw == actual, (native, protocol, label)
                protected += 1
        assert protected == 40
        assert WIRE["local_status"](port, "/v1/retrieve/stats")["entries"] == 0

        # Do not pass just by disabling compression or the entire call family.
        ok = WIRE["responses"](TEXT)
        ok["input"][0]["status"] = "completed"
        ok["input"][1].update(is_error=False, error=None, status="completed")
        key = hashlib.sha256(TEXT.encode()).hexdigest()[:24]
        for protocol, raw, actual in exchanges(ok):
            assert len(actual) < len(raw), (native, protocol)
            got = json.loads(actual)
            text = got["input"][1]["output"]
            assert text.endswith(f"Retrieve more: hash={key}]"), (native, protocol)
            got["input"][1]["output"] = TEXT
            assert got == ok
            recovered = json.loads(WIRE["post"](port, "/v1/retrieve", key.encode()))
            assert recovered["found"] and recovered["original_content"] == TEXT
        print(f"Native wire={native}: {protected} protected HTTP/WS requests byte-exact; "
              "2 positive selections recovered.")


def mixed_request(kind, texts, denial=None):
    # The input_text and output_text slots have identical copies outside
    # their editable spans. A substring replacement would corrupt them.
    parts = [
        "raw-opaque-sentinel",
        {"type": "refusal", "text": TEXT, "metadata": {"raw": "preserve-me"}},
        {"type": "input_text", "text": texts[0], "metadata": {"offset": 3}},
        {"type": "output_text", "text": texts[1], "annotations": [{"type": "other"}]},
        {"type": "input_image", "image_url": "data:image/png;base64,AA==", "text": TEXT},
    ]
    payload = WIRE["responses"](parts)
    original, result = payload["input"][:2]
    original["status"] = "completed"
    result.update(error=None, is_error=False, status="completed")
    if denial == "array":
        parts.append([{"status": "failed"}])
    elif denial == "duplicate":
        parts.append({"status": "ambiguous-status"})
    elif denial is not None:
        index, field, value = denial
        (original, result, parts[2], parts[3], parts[4])[index][field] = value
    if kind == "wrapped":
        payload = {"type": "response.create", "response": payload}
    elif kind == "flat":
        payload["type"] = "response.create"
    raw = json.dumps(payload, ensure_ascii=False, indent=1).encode()
    # Noncanonical scalars, an alternate escape spelling and a null. Use
    # the same raw representation when building the expected edited wire.
    raw = raw.replace(b'"raw-opaque-sentinel"', br'"opa\u0071ue", null, 1.2300e+2, true, false, 123')
    raw = raw.replace(b'"preserve-me"', br'"preserve\u002dme"')
    if denial == "duplicate":
        raw = raw.replace(b'"ambiguous-status"', b'"failed","status":"completed"')
    return raw


def mixed(binary, upstream, native):
    texts = [TEXT, TEXT.replace("topic", "subject")]
    bad = [
        ("status", "failed"), ("status", "in_progress"),
        ("status", {"code": "failed"}), ("status", None),
        ("is_error", True), ("is_error", "false"), ("is_error", None),
        ("error", {"message": "failure"}), ("error", False),
    ]
    blocked = [(index, field, value) for index in range(5) for field, value in bad]
    blocked.extend(["array", "duplicate"])
    with WIRE["proxy"](binary, upstream, {"HEADROOM_RESPONSES_NATIVE_WIRE": native}) as (port, _):
        def send(kind, data):
            if kind == "http":
                return WIRE["post"](port, PATH, data)
            return WIRE["websocket"](port, data)

        kinds = ("http", "flat", "wrapped")
        for kind in kinds:
            for denial in blocked:
                raw = mixed_request(kind, texts, denial)
                assert send(kind, raw) == raw, (native, kind, denial)
        assert WIRE["local_status"](port, "/v1/retrieve/stats")["entries"] == 0
        for kind in kinds:
            raw = mixed_request(kind, texts)
            edited = send(kind, raw)
            if native == "1":
                # Native wire only admits direct strings, not multipart slots.
                assert edited == raw, kind
                continue
            assert len(edited) < len(raw), (kind, "no multipart edits")
            payload = json.loads(edited)
            if kind == "wrapped":
                payload = payload["response"]
            parts = payload["input"][1]["output"]
            selected = [part["text"] for part in parts if isinstance(part, dict)
                        and part.get("type") in ("input_text", "output_text")]
            assert len(selected) == 2 and edited == mixed_request(kind, selected), kind
            for before, after in zip(texts, selected):
                key = hashlib.sha256(before.encode()).hexdigest()[:24]
                assert after.endswith(f"Retrieve more: hash={key}]"), kind
                restored = json.loads(WIRE["post"](port, "/v1/retrieve", key.encode()))
                assert restored["found"] and restored["original_content"] == before
        print(f"Mixed wire={native}: {len(blocked) * len(kinds)} protected requests; "
              + ("3 raw multipart passes." if native == "1" else "6 slots restored; siblings exact."))


def main():
    if not __debug__:
        raise RuntimeError("verification requires assertions")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--candidate", required=True, type=Path)
    binary = parser.parse_args().candidate.resolve(strict=True)
    assert 5120 < len(TEXT.encode()) < 32000
    print("port CLI SHA256", hashlib.sha256(binary.read_bytes()).hexdigest())
    with PROSE["loopback"](WIRE["Echo"]) as server:
        for native in ("0", "1"):
            verify(binary, f"http://127.0.0.1:{server.server_port}", native)
            mixed(binary, f"http://127.0.0.1:{server.server_port}", native)
    with PROSE["loopback"](Events) as server:
        for native in ("0", "1"):
            history(binary, f"http://127.0.0.1:{server.server_port}", native)


if __name__ == "__main__":
    main()

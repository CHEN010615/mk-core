"""Serve only the loopback provider in chat.json while a real contract run is active."""
import hashlib
import json
import os
from pathlib import Path
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import subprocess
import sys
import threading
import time
from urllib.parse import urlsplit

MODEL = "https://huggingface.co/ggml-org/models/resolve/499bc8821c6b12b4e53c5bffcb21ec206f212d81/tinyllamas/stories260K.gguf"
DIGEST = "270cba1bd5109f42d03350f60406024560464db173c0e387d91f0426d3bd256d"
target = json.loads(Path("crates/api/fixtures/chat.json").read_text())["config"]["target"]
base = urlsplit(target["base_url"])


class Provider(BaseHTTPRequestHandler):
    def log_message(self, format, *args):
        # Request data never belongs in the test report.
        pass

    def do_POST(self):
        prompt = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if (self.path != base.path + "/chat/completions" or
                prompt["model"] != target["model_name"] or not prompt["stream"]):
            self.send_error(400)
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        try:
            # Leave the stream open across the stop, reattach and busy operations.
            for text in ["检索", "能够", "找到", "相关", "的", "资料", "片段", "。", "[1]"]:
                time.sleep(0.08)
                payload = json.dumps({"choices": [{"delta": {"content": text}}]})
                self.wfile.write(f"data: {payload}\n\n".encode())
            self.wfile.write(b"data: [DONE]\n\n")
        except (ConnectionResetError, BrokenPipeError):
            return  # The cancellation cases close the connection early.


def main():
    if base.hostname != "127.0.0.1" or base.scheme != "http":
        raise ValueError("Expected a loopback contract fixture")
    directory = Path(os.getenv("MK_EMBED_MODELS_DIR", "target/contract-models"))
    directory.mkdir(parents=True, exist_ok=True)
    path = directory.resolve() / "stories260k.gguf"
    if not path.exists():
        subprocess.run(["curl", "-qfsSL", "--proto", "=https", MODEL, "-o", str(path)], check=True)
    if hashlib.sha256(path.read_bytes()).hexdigest() != DIGEST:
        raise ValueError("GGUF checksum mismatch")
    with ThreadingHTTPServer((base.hostname, base.port), Provider) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            return subprocess.run(sys.argv[1:], env={**os.environ, "MK_CONTRACT_GGUF": str(path)}).returncode
        finally:
            server.shutdown()


if __name__ == "__main__":
    sys.exit(main())

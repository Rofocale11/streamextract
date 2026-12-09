#!/usr/bin/env python3
"""Range-capable static server with fault injection.

Usage: range_server.py <file> <port> <logfile> [drop_every_n]
Every drop_every_n-th range request is truncated mid-body and the
connection closed -- simulating the connection dying mid-download.
Writes one log line per request: bytes_served (actually written).
"""
import sys, socketserver, threading
from http.server import BaseHTTPRequestHandler

FILE = sys.argv[1]
PORT = int(sys.argv[2])
LOG = sys.argv[3]
DROP_EVERY = int(sys.argv[4]) if len(sys.argv) > 4 else 0
data = open(FILE, "rb").read()
counter = {"n": 0}
lock = threading.Lock()
logf = open(LOG, "a", buffering=1)

class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *a): pass
    def do_HEAD(self):
        self.send_response(200)
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Accept-Ranges", "bytes")
        self.end_headers()
    def do_GET(self):
        rng = self.headers.get("Range")
        with lock:
            counter["n"] += 1
            n = counter["n"]
        if rng and rng.startswith("bytes=") and "-" in rng:
            s, e = rng[6:].split("-", 1)
            start = int(s) if s else 0
            end = int(e) if e else len(data) - 1
            end = min(end, len(data) - 1)
            body = data[start:end+1]
            drop = DROP_EVERY and n % DROP_EVERY == 0
            self.send_response(206)
            self.send_header("Content-Range", f"bytes {start}-{end}/{len(data)}")
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Accept-Ranges", "bytes")
            self.end_headers()
            if drop and len(body) > 4:
                cut = max(1, len(body)//2)
                self.wfile.write(body[:cut]); self.wfile.flush()
                logf.write(f"DROP req={n} range={start}-{end} wrote={cut}\n")
                self.connection.shutdown(socketserver.socket.SHUT_RDWR)
                self.connection.close()
                return
            self.wfile.write(body)
            logf.write(f"req={n} range={start}-{end} wrote={len(body)}\n")
        else:
            self.send_response(200)
            self.send_header("Content-Length", str(len(data)))
            self.send_header("Accept-Ranges", "bytes")
            self.end_headers()
            self.wfile.write(data)
            logf.write(f"req={n} full wrote={len(data)}\n")

class S(socketserver.ThreadingTCPServer):
    daemon_threads = True
    allow_reuse_address = True

S(("127.0.0.1", PORT), H).serve_forever()

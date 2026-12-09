#!/usr/bin/env python3
"""E2E: build a ZIP64 zip, serve it with a Range server that drops
connections mid-body, extract with streamextract, verify hashes,
then re-run and assert almost no compressed data is re-downloaded."""
import hashlib, os, random, shutil, subprocess, sys, time, zipfile, signal

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BIN = os.path.join(ROOT, "target/release/streamextract")
WORK = "/tmp/opencode/streamextract-e2e"
shutil.rmtree(WORK, ignore_errors=True)
os.makedirs(WORK + "/tree/sub/deep")

rng = random.Random(42)
expect = {}
def add(name, data, method):
    p = os.path.join(WORK, "tree", name)
    os.makedirs(os.path.dirname(p), exist_ok=True)
    open(p, "wb").write(data)
    expect[name] = (hashlib.sha256(data).hexdigest(), method)

add("hello.txt", b"hello streamextract\n" * 100, zipfile.ZIP_DEFLATED)
add("stored.bin", bytes(rng.randrange(256) for _ in range(300_000)), zipfile.ZIP_STORED)
add("sub/big.bin", (b"ABCD1234" * 400_000) + bytes(rng.randrange(256) for _ in range(200_000)), zipfile.ZIP_DEFLATED)
add("sub/deep/empty", b"", zipfile.ZIP_DEFLATED)
for i in range(60):
    add(f"many/file-{i:03d}.txt", (f"file {i}\n" * 500).encode(), zipfile.ZIP_DEFLATED)

zip_path = WORK + "/game.zip"
with zipfile.ZipFile(zip_path, "w", allowZip64=True) as z:
    for name, (_h, method) in expect.items():
        zi = zipfile.ZipInfo(name)
        zi.compress_type = method
        with z.open(zi, mode="w", force_zip64=True) as fh:
            fh.write(open(os.path.join(WORK, "tree", name), "rb").read())
print(f"zip: {os.path.getsize(zip_path)} bytes, {len(expect)} entries")

def free_port():
    import socket
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]

def start_server(drop_every):
    port = free_port()
    log = WORK + f"/server-{port}.log"
    open(log, "w").close()
    p = subprocess.Popen([sys.executable, ROOT + "/tests/range_server.py", zip_path, str(port), log, str(drop_every)],
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    for _ in range(50):
        try:
            import urllib.request
            req = urllib.request.Request(f"http://127.0.0.1:{port}/game.zip", headers={"Range": "bytes=0-0"})
            urllib.request.urlopen(req, timeout=1).read(1)
            break
        except Exception:
            time.sleep(0.1)
    return p, log, port

def served_bytes(log):
    total = 0
    for line in open(log):
        if "wrote=" in line:
            total += int(line.rsplit("wrote=", 1)[1])
    return total

def check_tree(dest):
    bad = []
    for name, (h, _m) in expect.items():
        p = os.path.join(dest, name)
        if not os.path.exists(p):
            bad.append(name + " MISSING"); continue
        got = hashlib.sha256(open(p, "rb").read()).hexdigest()
        if got != h:
            bad.append(name + " HASH MISMATCH")
    leftovers = []
    for dp, _dn, fn in os.walk(dest):
        for f in fn:
            if f.endswith(".part-streamextract"):
                leftovers.append(os.path.join(dp, f))
    return bad, leftovers

# --- run 1: hostile server, every 5th request dropped mid-body ---
srv, log, port = start_server(5)
try:
    dest1 = WORK + "/out1"
    r = subprocess.run([BIN, f"http://127.0.0.1:{port}/game.zip", dest1, "--jobs", "4", "--chunk-mib", "1"],
                       capture_output=True, text=True, timeout=300)
    print(r.stdout[-500:], r.stderr[-1500:])
    assert r.returncode == 0, f"run1 exit {r.returncode}"
    drops = open(log).read().count("DROP")
    bad, left = check_tree(dest1)
    print(f"run1: drops injected={drops}, bad={bad}, leftovers={left}")
    assert drops > 0, "fault injection never fired -- test is meaningless"
    assert not bad and not left
    served1 = served_bytes(log)
finally:
    srv.send_signal(signal.SIGTERM); srv.wait(timeout=5)

# --- run 2: resume against fresh server; must skip verified files ---
srv, log2, port = start_server(0)
try:
    r = subprocess.run([BIN, f"http://127.0.0.1:{port}/game.zip", dest1, "--jobs", "4"],
                       capture_output=True, text=True, timeout=300)
    print(r.stdout[-500:], r.stderr[-800:])
    assert r.returncode == 0, f"run2 exit {r.returncode}"
    served2 = served_bytes(log2)
    bad, left = check_tree(dest1)
    print(f"run2: served={served2} bytes (run1 served {served1}), bad={bad}, leftovers={left}")
    assert not bad and not left
    assert served2 < os.path.getsize(zip_path) // 4, \
        f"resume re-downloaded too much: {served2} bytes to skip {len(expect)} files"
finally:
    srv.send_signal(signal.SIGTERM); srv.wait(timeout=5)

# --- run 3: --force against non-zip endpoint must fail cleanly? (download mode) ---
# Serve a tar instead and exercise --mode download end-to-end (small).
print("ALL E2E PASS")

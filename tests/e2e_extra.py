#!/usr/bin/env python3
"""Extra e2e: (1) synthetic ZIP64-EOCD archive -- the shape an 80GB zip
actually has; (2) --mode download with a .tar, incl. temp cleanup."""
import hashlib, os, signal, struct, subprocess, sys, tarfile, time, urllib.request, shutil

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BIN = ROOT + "/target/release/streamextract"
WORK = "/tmp/opencode/streamextract-extra"
shutil.rmtree(WORK, ignore_errors=True); os.makedirs(WORK)

def free_port():
    import socket
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0)); return s.getsockname()[1]

def start_server(path, drop=0):
    port = free_port()
    log = WORK + f"/srv{port}.log"; open(log, "w").close()
    p = subprocess.Popen([sys.executable, ROOT + "/tests/range_server.py", path, str(port), log, str(drop)],
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    for _ in range(50):
        try:
            req = urllib.request.Request(f"http://127.0.0.1:{port}/x", headers={"Range": "bytes=0-0"})
            urllib.request.urlopen(req, timeout=1).read(1); break
        except Exception: time.sleep(0.1)
    return p, port

# ---------- 1. synthetic ZIP64 ----------
entries = [("a.txt", b"hello zip64\n" * 50), ("dir/b.bin", bytes(range(256)) * 20)]
local = b""; central = b""
import binascii
local = b""; central = b""; off = 0
for name, data in entries:
    nb = name.encode(); crc = binascii.crc32(data)
    local += struct.pack("<IHHHHHIIIHH", 0x04034B50, 45, 0, 0, 0, 0, crc, len(data), len(data), len(nb), 0) + nb + data
    # ZIP64 extra (tag 1): uncompressed, compressed, local offset -- all three
    # fixed fields in the central header below carry the 0xFFFFFFFF sentinel.
    extra = struct.pack("<HHQQQ", 1, 24, len(data), len(data), off)
    central += struct.pack("<IHHHHHHIIIHHHHHII", 0x02014B50, 45, 45, 0, 0, 0, 0, crc,
                           0xFFFFFFFF, 0xFFFFFFFF, len(nb), len(extra), 0, 0, 0, 0, 0xFFFFFFFF) + nb + extra
    off = len(local)
cd_off = len(local); cd_size = len(central)
z64_off = cd_off + cd_size
z64 = struct.pack("<IQHHIIQQQQ", 0x06064B50, 44, 45, 45, 0, 0, len(entries), len(entries), cd_size, cd_off)
loc = struct.pack("<IIQI", 0x07064B50, 0, z64_off, 1)
eocd = struct.pack("<IHHHHIIH", 0x06054B50, 0xFFFF, 0xFFFF, 0xFFFF, 0xFFFF, 0xFFFFFFFF, 0xFFFFFFFF, 0)
zip64_path = WORK + "/z64.zip"
open(zip64_path, "wb").write(local + central + z64 + loc + eocd)
# sanity: python zipfile must read it too
import zipfile
assert zipfile.ZipFile(zip64_path).namelist() == [n for n, _ in entries], zipfile.ZipFile(zip64_path).namelist()
print("synthetic zip64 readable by python zipfile:", zipfile.ZipFile(zip64_path).namelist())

srv, port = start_server(zip64_path, drop=3)
try:
    r = subprocess.run([BIN, f"http://127.0.0.1:{port}/z64.zip", WORK + "/out64", "--jobs", "2"],
                       capture_output=True, text=True, timeout=300)
    print(r.stdout[-300:], r.stderr[-600:])
    assert r.returncode == 0
    for name, data in entries:
        got = open(os.path.join(WORK, "out64", name), "rb").read()
        assert got == data, name
    print("ZIP64 EOCD: PASS")
finally:
    srv.send_signal(signal.SIGTERM); srv.wait(timeout=5)

# ---------- 2. download mode (.tar) ----------
payload = (b"0123456789abcdef" * 65536) * 20  # ~20 MiB repetitive
tar_path = WORK + "/game.tar"
with tarfile.open(tar_path, "w") as t:
    info = tarfile.TarInfo("big.dat"); info.size = len(payload)
    import io; t.addfile(info, io.BytesIO(payload))
    info = tarfile.TarInfo("small.txt"); sb = b"small\n"; info.size = len(sb)
    t.addfile(info, io.BytesIO(sb))
srv, port = start_server(tar_path, drop=2)
try:
    dest = WORK + "/outtar"
    r = subprocess.run([BIN, f"http://127.0.0.1:{port}/game.tar", dest, "--mode", "download", "--jobs", "4"],
                       capture_output=True, text=True, timeout=300)
    print(r.stdout[-300:], r.stderr[-800:])
    assert r.returncode == 0, r.returncode
    assert open(dest + "/small.txt", "rb").read() == b"small\n"
    assert hashlib.sha256(open(dest + "/big.dat", "rb").read()).hexdigest() == hashlib.sha256(payload).hexdigest()
    assert not os.path.exists(dest + ".partial-archive"), "temp archive not cleaned up"
    assert not os.path.exists(dest + ".partial-archive.bitmap"), "bitmap not cleaned up"
    print("download mode (.tar): PASS")
finally:
    srv.send_signal(signal.SIGTERM); srv.wait(timeout=5)

# ---------- 3. stream mode (.tar.gz, auto-detected, hostile server) ----------
tgz_path = WORK + "/game.tar.gz"
with tarfile.open(tgz_path, "w:gz") as t:
    import io
    info = tarfile.TarInfo("big.dat"); info.size = len(payload)
    t.addfile(info, io.BytesIO(payload))
    info = tarfile.TarInfo("small.txt"); sb = b"streamed\n"; info.size = len(sb)
    t.addfile(info, io.BytesIO(sb))
srv, port = start_server(tgz_path, drop=3)
try:
    dest = WORK + "/outstream"
    r = subprocess.run([BIN, f"http://127.0.0.1:{port}/game.tar.gz", dest, "--jobs", "4"],
                       capture_output=True, text=True, timeout=300)
    print(r.stdout[-300:], r.stderr[-800:])
    assert r.returncode == 0, r.returncode
    assert open(dest + "/small.txt", "rb").read() == b"streamed\n"
    assert hashlib.sha256(open(dest + "/big.dat", "rb").read()).hexdigest() == hashlib.sha256(payload).hexdigest()
    assert not os.path.exists(dest + ".partial-archive"), "stream mode must not store the archive"
    print("stream mode (auto, .tar.gz): PASS")
finally:
    srv.send_signal(signal.SIGTERM); srv.wait(timeout=5)

print("ALL EXTRA PASS")

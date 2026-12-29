import http.server
import json
import os
import pathlib
import select
import sqlite3
import signal
import struct
import subprocess
import sys
import tempfile
import threading
import time
import uuid

release = pathlib.Path(sys.argv[1]).resolve()
payload = b"Snatch release smoke test\n" * 512
with tempfile.TemporaryDirectory(prefix="snatch-release-smoke-") as temp:
    root = pathlib.Path(temp)
    state = root / "data" / "snatch-dl"
    downloads = root / "downloads"
    for folder in (state, downloads, root/"runtime", root/"config", root/"cache"):
        folder.mkdir(parents=True, mode=0o700)
    (state/"settings.json").write_text(json.dumps({
        "download": {"verify-downloads": False, "categorise": False, "split": 1,
                     "connections-per-server": 1, "extract-archives": False},
        "interface": {"download-dir": str(downloads), "watch-clipboard": False, "notify-on-finish": False},
        "tools": {"auto-update": False},
        "torrent": {"enable-dht": False, "accept-incoming": False},
    }))

    class Fixture(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            if self.path != "/snatch-smoke.bin":
                self.send_error(404)
                return
            self.send_response(200)
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

        def log_message(self, *_):
            pass

    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Fixture) as fixture, (root/"gui.log").open("w") as log:
        threading.Thread(target=fixture.serve_forever, daemon=True).start()
        xvfb = subprocess.Popen(["Xvfb", "-displayfd", "1",
                                "-screen", "0", "1280x800x24", "-nolisten", "tcp"],
                                stdout=subprocess.PIPE, stderr=log)
        gui = None
        try:
            if not select.select([xvfb.stdout], [], [], 10)[0]:
                raise RuntimeError("Xvfb did not initialize")
            display = xvfb.stdout.readline().decode().strip()
            assert display.isdigit(), "Xvfb did not provide a display"
            env = {**os.environ, "DISPLAY": f":{display}", "GDK_BACKEND": "x11", "GSK_RENDERER": "cairo",
                   "GTK_A11Y": "none", "XDG_RUNTIME_DIR": str(root/"runtime"), "XDG_CONFIG_HOME": str(root/"config"),
                   "XDG_CACHE_HOME": str(root/"cache"), "XDG_DATA_HOME": str(root/"data")}
            gui = subprocess.Popen([release/"snatch-gui"], env=env, stdout=log, stderr=log)

            def until(predicate, reason, seconds=20):
                cutoff = time.monotonic() + seconds
                while time.monotonic() < cutoff:
                    if predicate():
                        return
                    if gui.poll() is not None:
                        raise RuntimeError(f"GUI stopped early ({gui.returncode})")
                    time.sleep(.1)
                raise RuntimeError(reason)

            until(lambda: "is ready on port" in (root/"gui.log").read_text(), "aria2 startup timed out")
            request = json.dumps({"url": f"http://127.0.0.1:{fixture.server_port}/snatch-smoke.bin",
                                  "filename": "snatch-smoke.bin", "handoff_id": str(uuid.uuid4())}).encode()
            encoded = struct.pack("<I", len(request)) + request
            replies = []
            for _ in range(2):
                native = subprocess.run([release/"snatch-nmh"], env=env, input=encoded,
                                        capture_output=True, timeout=20, check=True)
                assert struct.unpack("<I", native.stdout[:4])[0] == len(native.stdout) - 4
                replies.append(json.loads(native.stdout[4:]))
            assert replies[0]["ok"], replies[0]
            assert replies[1] == replies[0], replies
            written = downloads/"snatch-smoke.bin"
            until(lambda: written.is_file() and written.read_bytes() == payload, "download did not complete")
            assert len(list(downloads.glob("*.bin"))) == 1
            planned = json.dumps({
                "url": f"http://127.0.0.1:{fixture.server_port}/snatch-smoke.bin",
                "filename": "scheduled.bin",
                "start_at": int(time.time()) + 600,
                "handoff_id": str(uuid.uuid4()),
            }).encode()
            native = subprocess.run([release/"snatch-nmh"], env=env,
                                    input=struct.pack("<I", len(planned)) + planned,
                                    capture_output=True, timeout=20, check=True)
            scheduled = json.loads(native.stdout[4:])
            assert scheduled["ok"], scheduled
            with sqlite3.connect(state/"snatch.sqlite") as database:
                rows = database.execute("select gid, filename from scheduled_starts").fetchall()
                assert len(rows) == 1 and rows[0][1] == "scheduled.bin", rows
            assert not (downloads/"scheduled.bin").exists()
            gui.send_signal(signal.SIGTERM)
            assert gui.wait(timeout=30) == 0
            assert not (state/"snatch.sock").exists()
            print("GTK → aria2 transfer, native host acknowledgement replay, durable scheduled admission, and orderly shutdown passed.")
        except Exception:
            print((root/"gui.log").read_text()[-5000:], file=sys.stderr)
            raise
        finally:
            for process in (gui, xvfb):
                if process is not None and process.poll() is None:
                    process.kill()
                    process.wait()
            fixture.shutdown()

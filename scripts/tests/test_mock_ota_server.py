"""The mock update server serves update files, never the keys beside them."""
import contextlib
import functools
import http.client
import http.server
import importlib.util
import io
import os
import tempfile
import threading
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]


class MockOtaServer(unittest.TestCase):
    def setUp(self):
        spec = importlib.util.spec_from_file_location(
            "mock_ota_server", REPO / "firmware/scripts/mock_ota_server.py")
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)

        # The real logger runs (it once crashed on every error response).
        out = contextlib.redirect_stdout(io.StringIO())
        out.__enter__()
        self.addCleanup(out.__exit__, None, None, None)

        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        for name in ("manifest.json", "fw.bin", "changelog.html", "releaser-dev.pem", "key.pem", "notes"):
            (Path(tmp.name) / name).write_text(name, encoding="utf-8")
        os.symlink("releaser-dev.pem", Path(tmp.name) / "sneaky.bin")
        self.server = http.server.ThreadingHTTPServer(
            ("127.0.0.1", 0), functools.partial(mod.OTARequestHandler, directory=tmp.name))
        self.addCleanup(self.server.server_close)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.addCleanup(self.server.shutdown)

    def status(self, path, method="GET"):
        conn = http.client.HTTPConnection(*self.server.server_address, timeout=5)
        self.addCleanup(conn.close)
        conn.request(method, path)
        return conn.getresponse().status

    def test_update_files_are_served(self):
        for path in ("/manifest.json", "/fw.bin", "/changelog.html", "/fw.bin?x=1"):
            with self.subTest(path=path):
                self.assertEqual(self.status(path), 200)

    def test_keys_are_refused(self):
        for path in ("/releaser-dev.pem", "/key.pem", "/key%2Epem", "/key.pem?x=.bin",
                     "/key.pem#.bin", "/./key.pem", "/sneaky.bin", "/notes"):
            for method in ("GET", "HEAD"):
                with self.subTest(path=path, method=method):
                    self.assertEqual(self.status(path, method), 404)


if __name__ == "__main__":
    unittest.main()

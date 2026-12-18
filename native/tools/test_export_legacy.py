import base64
import hashlib
from contextlib import closing
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import unittest

from export_legacy import export, read_theme

ROOT = Path(__file__).resolve().parents[2]
SCHEMA = (ROOT / "src-tauri/src/storage_sqlite.rs").read_text(encoding="utf-8").split('const SCHEMA_SQL: &str = r#"', 1)[1].split('"#;', 1)[0]
FAKE_SECRET = "SYNTHETIC-DO-NOT-EXPORT"
KEY = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAABAgMEBQYHCAkKCwwNDg8QERITFBUWFxgZGhscHR4f"
FINGERPRINT = "SHA256:" + base64.b64encode(hashlib.sha256(
    base64.b64decode(KEY.split()[1])).digest()).decode().rstrip("=")


class ExportTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.backup = self.root / "mxterm.db"
        db = sqlite3.connect(self.backup)
        try:
            db.executescript(SCHEMA)
            db.execute("INSERT INTO schema_migrations VALUES (4, '')")
            db.execute("INSERT INTO app_settings VALUES ('fixture', ?, '')", (json.dumps(FAKE_SECRET),))
            db.execute("""INSERT INTO credentials
                (id,name,username,kind,private_key_path,created_at,updated_at)
                VALUES ('saved','save','ignored','private_key','C:/test-local/key','','')""")
            def conn(name, *, host="host.example", port=2222, protocol="ssh",
                     mode="inline", kind="private_key", cred=None, secret=None, slot=None, identity="C:/test-local/inline",
                     proxy="none", jump="none", x11=False, encoding="utf-8", connect=30_000):
                db.execute("""INSERT INTO connections
                    (id,name,protocol,host,port,username,credential_mode,credential_id,inline_auth_kind,
                    inline_private_key_path,inline_secret_ref,inline_secret_slot_id,proxy_json,jump_json,
                    advanced_json,notes,created_at,updated_at)
                    VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)""",
                    (name,name,protocol,host,port,'tester',mode,cred,kind,identity,
                     secret,slot,json.dumps({"kind":proxy,"password": FAKE_SECRET}),
                     json.dumps({"kind":jump}),json.dumps({"x11_forwarding":x11,"terminal_encoding":encoding,"connect_timeout_ms":connect}),
                     FAKE_SECRET,'',''))
            conn("inline", host="HOST.Example")
            conn("saved", mode="saved", cred="saved")
            conn("password", kind="password", secret=FAKE_SECRET)
            conn("slot", slot=FAKE_SECRET)
            conn("not-a-path", identity=FAKE_SECRET)
            conn("prompt", mode="prompt")
            conn("vnc", protocol="vnc")
            conn("proxy", proxy="socks5")
            conn("jump", jump="ssh_jump")
            conn("x11", x11=True)
            conn("encoding", encoding="gb18030")
            conn("timeout", connect=45_000)
            conn("other-port", port=22)
            conn("ambiguous", host="two.example")
            for host, algo in [("host.example", "ssh-ed25519"), ("two.example", "ssh-ed25519"),
                               ("two.example", "ssh-rsa")]:
                db.execute("INSERT INTO known_hosts VALUES (?,2222,?,?,?,'','')",
                           (host, algo, FINGERPRINT, KEY))
            db.commit()
        finally:
            db.close()

    def test_allowlist_and_old_store_unchanged(self):
        before = self.backup.read_bytes()
        result = export(self.backup, "dark")
        self.assertNotIn(FAKE_SECRET.encode(), result)
        data = json.loads(result)
        self.assertEqual(data["theme"], "dark")
        self.assertEqual(data["skipped"], 12)
        self.assertEqual([(r["label"],r["host"],r["identity"],r["user"])
                          for r in data["connections"]], [
            ("inline", "host.example", "C:/test-local/inline", "tester"),
            ("saved", "host.example", "C:/test-local/key", "tester"),
        ])
        self.assertEqual(before, self.backup.read_bytes())
        self.assertEqual(set(self.root.iterdir()), {self.backup})

    def test_refuses_wal_and_unknown_schema(self):
        wal = self.root / "mxterm.db-wal"
        wal.write_bytes(b"fixture")
        with self.assertRaises(ValueError):
            export(self.backup)
        self.assertEqual(wal.read_bytes(), b"fixture")
        wal.unlink()
        with closing(sqlite3.connect(self.backup)) as db:
            db.execute("INSERT INTO schema_migrations VALUES (5, '')")
            db.commit()
        with self.assertRaises(ValueError):
            export(self.backup)

    def test_exclusive_cli_output_and_settings_allowlist(self):
        settings = self.root / "settings.json"
        settings.write_text(json.dumps({"appearance":{"themeMode":"system"}, "token":FAKE_SECRET}),
                            encoding="utf-8")
        self.assertEqual(read_theme(settings), "system")
        output = self.root / "export.json"
        args = [sys.executable, str(Path(__file__).with_name("export_legacy.py")), str(self.backup),
                str(output), "--settings-json", str(settings)]
        result = subprocess.run(args, capture_output=True)
        self.assertEqual(result.returncode, 0, result.stderr[:1024])
        before = output.read_bytes()
        self.assertNotIn(FAKE_SECRET.encode(), before)
        self.assertEqual(json.loads(before)["theme"], "system")
        self.assertNotEqual(subprocess.run(args, capture_output=True).returncode, 0)
        self.assertEqual(output.read_bytes(), before)
        # 即使把旧数据库指定为输出，也不允许覆盖。
        original = self.backup.read_bytes()
        args[3] = str(self.backup)
        self.assertNotEqual(subprocess.run(args, capture_output=True).returncode, 0)
        self.assertEqual(self.backup.read_bytes(), original)

    def test_cli_under_redirected_cp1252(self):
        output = self.root / "redirected.json"
        args = [sys.executable, "-B", str(Path(__file__).with_name("export_legacy.py")),
                str(self.backup), str(output)]
        env = {**os.environ, "PYTHONIOENCODING": "cp1252"}
        before = self.backup.read_bytes()
        first = subprocess.run(args, capture_output=True, env=env)
        self.assertEqual(first.returncode, 0, first.stderr[:1024])
        self.assertIn(b"Created migration JSON", first.stdout)
        receipt = output.read_bytes()
        self.assertEqual(len(json.loads(receipt)["connections"]), 2)
        again = subprocess.run(args, capture_output=True, env=env)
        self.assertEqual(again.returncode, 1, again.stderr[:1024])
        self.assertIn(b"Output already exists", again.stderr)
        self.assertEqual(output.read_bytes(), receipt)
        output.unlink()
        wal = self.root / "mxterm.db-wal"
        wal.write_bytes(b"fixture")
        refused = subprocess.run(args, capture_output=True, env=env)
        self.assertEqual(refused.returncode, 1, refused.stderr[:1024])
        self.assertIn(b"Export refused", refused.stderr)
        self.assertFalse(output.exists())
        self.assertEqual(self.backup.read_bytes(), before)


if __name__ == "__main__":
    unittest.main()

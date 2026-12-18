"""Export non-secret NexaTerm settings from an offline Tauri SQLite backup."""
import argparse
from contextlib import closing
import json
import os
from pathlib import Path, PurePosixPath, PureWindowsPath
import sqlite3
import sys
import unicodedata

MAX_BYTES = 4 * 1024 * 1024
MAX_ROWS = 10_000
THEMES = ("light", "dark", "system")
QUERY = """
    SELECT c.name, c.host, c.port, c.username, c.protocol, c.credential_mode,
           c.inline_auth_kind, c.inline_private_key_path, (c.inline_secret_ref IS NOT NULL OR c.inline_secret_slot_id IS NOT NULL),
           s.kind, s.private_key_path, (s.secret_ref IS NOT NULL OR s.secret_slot_id IS NOT NULL),
           json_extract(c.proxy_json, '$.kind'), json_extract(c.jump_json, '$.kind'),
           json_extract(c.advanced_json, '$.terminal_encoding'),
           json_extract(c.advanced_json, '$.x11_forwarding'),
           json_extract(c.advanced_json, '$.connect_timeout_ms'),
           json_extract(c.advanced_json, '$.auth_timeout_ms'),
           json_extract(c.advanced_json, '$.keepalive_interval_ms')
    FROM connections c LEFT JOIN credentials s ON c.credential_id = s.id AND c.credential_mode = 'saved'
    ORDER BY c.id LIMIT ?
"""


def reject_sidecars(path):
    for suffix in ("-wal", "-shm", "-journal"):
        sidecar = path.with_name(path.name + suffix)
        if sidecar.exists() or sidecar.is_symlink():
            raise ValueError("备份有 SQLite 日志文件。请退出旧版后重新备份完整数据库。")


def local_identity(value):
    if (not isinstance(value, str) or "PRIVATE KEY-----" in value
            or any(unicodedata.category(c) == "Cc" for c in value)):
        return False
    if value.startswith("/") and not value.startswith("//"):
        return bool(PurePosixPath(value).name)
    candidate = PureWindowsPath(value)
    return (candidate.is_absolute() and len(candidate.drive) == 2
            and bool(candidate.name) and ":" not in value[2:])


def export(backup, theme=None):
    backup = backup.resolve(strict=True)
    if not backup.is_file():
        raise ValueError("请选择离线的 mxterm.db 备份文件。")
    reject_sidecars(backup)
    before = backup.stat()
    if theme is not None and theme not in THEMES:
        raise ValueError("不支持的主题。")
    with closing(sqlite3.connect(backup.as_uri() + "?mode=ro&immutable=1", uri=True)) as db:
        db.execute("PRAGMA trusted_schema=OFF")
        db.execute("PRAGMA query_only=ON")
        schema = db.execute("SELECT max(version) FROM schema_migrations").fetchone()[0]
        if schema != 4:
            raise ValueError("此工具只支持 NexaTerm SQLite schema 4。")
        keys = {}
        for index, (host, port, algorithm, fingerprint, public_key) in enumerate(db.execute(
            "SELECT host, port, key_algorithm, fingerprint_sha256, public_key FROM known_hosts LIMIT ?",
            (MAX_ROWS + 1,),
        )):
            if index >= MAX_ROWS:
                raise ValueError("主机公钥条目过多。")
            endpoint = (host, port)
            group = keys.setdefault(endpoint, [])
            # 原生使用单一 pin；多条记录时仅需两条即可明确拒绝该端点。
            if len(group) < 2:
                group.append({"algorithm": algorithm, "fingerprint": fingerprint, "public_key": public_key})
        rows = []
        skipped = 0
        for index, row in enumerate(db.execute(QUERY, (MAX_ROWS + 1,))):
            if index >= MAX_ROWS:
                raise ValueError("连接条目过多。")
            (label, host, port, user, protocol, mode, inline_kind, inline_path, inline_phrase,
             saved_kind, saved_path, saved_phrase, proxy, jump, encoding, x11, connect, auth, keepalive) = row
            if mode == "inline":
                kind, identity, has_phrase = inline_kind, inline_path, inline_phrase
            elif mode == "saved":
                kind, identity, has_phrase = saved_kind, saved_path, saved_phrase
            else:
                kind, identity, has_phrase = None, None, True
            endpoint = (host.strip().lower(), port) if isinstance(host, str) else (None, port)
            pins = keys.get(endpoint, [])
            if (protocol != "ssh" or kind != "private_key" or not local_identity(identity) or has_phrase
                    or proxy != "none" or jump != "none" or encoding not in ("utf-8", None)
                    or x11 not in (0, None) or len(pins) != 1 or connect not in (None, 30_000)
                    or auth not in (None, 45_000) or keepalive not in (None, 20_000)):
                skipped += 1
                continue
            rows.append({"label": label, "host": endpoint[0], "port": port, "user": user,
                         "identity": identity, "key": pins[0]})
    reject_sidecars(backup)
    after = backup.stat()
    if (before.st_dev, before.st_ino, before.st_size, before.st_mtime_ns) != (
            after.st_dev, after.st_ino, after.st_size, after.st_mtime_ns):
        raise ValueError("读取期间备份发生变化，未生成导出。")
    data = json.dumps({"format": "nexaterm-native-migration", "version": 1, "theme": theme,
                       "skipped": skipped, "connections": rows}, ensure_ascii=False).encode("utf-8")
    if len(data) > MAX_BYTES:
        raise ValueError("迁移文件超过 4 MiB。")
    return data


def read_theme(path):
    with path.open("rb") as source:
        blob = source.read(MAX_BYTES + 1)
    if len(blob) > MAX_BYTES:
        raise ValueError("设置备份超过 4 MiB。")
    try:
        value = json.loads(blob)["appearance"]["themeMode"]
    except (KeyError, TypeError, ValueError):
        raise ValueError("设置备份不含有效的 appearance.themeMode。") from None
    if value not in THEMES:
        raise ValueError("不支持的主题。")
    return value


def write_status(stream, localized, fallback):
    # Windows 的重定向管道可能仍使用旧代码页。确认可编码后再写，避免
    # JSON 已成功生成但状态输出异常导致进程报告失败。
    try:
        localized.encode(stream.encoding or "utf-8")
    except UnicodeEncodeError:
        localized = fallback
    print(localized, file=stream)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("backup", type=Path, help="offline mxterm.db backup")
    parser.add_argument("output", type=Path, help="new migration JSON path (never overwrite)")
    theme = parser.add_mutually_exclusive_group()
    theme.add_argument("--theme", choices=THEMES, help="theme reviewed in the previous app")
    theme.add_argument("--settings-json", type=Path, help="optional legacy settings JSON backup")
    args = parser.parse_args()
    try:
        mode = read_theme(args.settings_json) if args.settings_json else args.theme
        data = export(args.backup, mode)
        # 原子预约新名字，绝不打开已有文件写入。
        with open(args.output, "xb", opener=lambda path, flags: os.open(path, flags, 0o600)) as out:
            out.write(data)
    except FileExistsError:
        write_status(sys.stderr, "导出目标已存在，请使用新文件名。", "Output already exists; choose a new filename.")
        return 1
    except sqlite3.Error:
        write_status(sys.stderr, "旧版数据库备份不可读取或结构不符合 schema 4。",
                     "Cannot read the backup or the database does not match schema 4.")
        return 1
    except OSError:
        write_status(sys.stderr, "备份读取或导出写入失败，请检查路径和权限。",
                     "Backup read or export write failed; check paths and permissions.")
        return 1
    except ValueError as error:
        write_status(sys.stderr, str(error), "Export refused; check the offline backup, its schema and settings.")
        return 1
    write_status(sys.stdout, "已生成迁移文件。仅含连接元数据、公钥、指纹和可选主题，请妥善保管。",
                 "Created migration JSON. Keep its connection metadata and host pins private.")
    return 0


if __name__ == "__main__":
    sys.exit(main())

"""GitHub Actions RC and optional app-backend checks against a loopback S3 fixture.

Usage: test-s3-empty-directories.py CORE [-- APP_TEST_EXE [LIBTEST_ARGS ...]]
Pass the built Rust test executable, not the desktop app or a build command.
"""

from contextlib import contextmanager
from hashlib import md5
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Thread
import time
from urllib.parse import parse_qs, unquote, urlsplit
from xml.etree.ElementTree import Element, ParseError, SubElement, fromstring, tostring


LAST_MODIFIED = "2020-01-01T00:00:00.000Z"
LAST_MODIFIED_HTTP = "Wed, 01 Jan 2020 00:00:00 GMT"
PAYLOAD = b"rcgui S3 fixture\n"
S3_XML_NS = "http://s3.amazonaws.com/doc/2006-03-01/"
APP_BUCKET = "markers-off"
APP_FOLDER = "rcgui-app-empty"


def equal(label, actual, expected):
    if actual != expected:
        raise AssertionError(f"{label}: expected {expected!r}, got {actual!r}")


def etag(body):
    return f'"{md5(body, usedforsecurity=False).hexdigest()}"'


class S3Handler(BaseHTTPRequestHandler):
    """Unpaged ListObjectsV2 and minimal Head/Put/DeleteObject on two fixed buckets.

    DeleteObjects is limited to the app's single test marker. Store only actual
    object keys: PUT never creates parents and listing derives common prefixes
    from keys, not from a directory tree.
    """

    def log_message(self, *args):
        pass

    def reply(self, status, body=b"", headers=None):
        self.send_response(status)
        if not headers or "Content-Length" not in headers:
            self.send_header("Content-Length", str(len(body)))
        for name, value in (headers or {}).items():
            self.send_header(name, value)
        self.end_headers()
        if self.command != "HEAD" and body:
            self.wfile.write(body)

    def list_objects(self, bucket, objects, query):
        prefix = query.get("prefix", [""])[0]
        delimiter = query.get("delimiter", [""])[0]
        result = Element("ListBucketResult", xmlns=S3_XML_NS)
        for name, value in (("Name", bucket), ("Prefix", prefix), ("IsTruncated", "false")):
            SubElement(result, name).text = value
        if delimiter:
            SubElement(result, "Delimiter").text = delimiter
        common = set()
        count = 0
        for key, (body, _) in sorted(objects.items()):
            if not key.startswith(prefix):
                continue
            suffix = key[len(prefix):]
            if delimiter and delimiter in suffix:
                common.add(prefix + suffix.split(delimiter, 1)[0] + delimiter)
                continue
            item = SubElement(result, "Contents")
            for name, value in (("Key", key), ("LastModified", LAST_MODIFIED),
                                ("ETag", etag(body)), ("Size", str(len(body))),
                                ("StorageClass", "STANDARD")):
                SubElement(item, name).text = value
            count += 1
        for name in sorted(common):
            SubElement(SubElement(result, "CommonPrefixes"), "Prefix").text = name
        SubElement(result, "KeyCount").text = str(count + len(common))
        self.reply(200, tostring(result, encoding="utf-8"), {"Content-Type": "application/xml"})

    def delete_app_marker(self, objects):
        try:
            size = int(self.headers.get("Content-Length", "0"))
            if not 0 < size <= 4096 or "Transfer-Encoding" in self.headers:
                return self.unexpected()
            body = self.rfile.read(size)
            if len(body) != size or b"<!" in body:
                return self.unexpected()
            request = fromstring(body)
        except (ValueError, ParseError):
            return self.unexpected()

        ns = f"{{{S3_XML_NS}}}" if request.tag.startswith("{") else ""
        if request.tag != f"{ns}Delete":
            return self.unexpected()
        items = request.findall(f"{ns}Object")
        quiet = request.findall(f"{ns}Quiet")
        marker = f"{APP_FOLDER}/"
        if (len(items) != 1 or len(quiet) > 1 or len(request) != len(items) + len(quiet)
                or len(items[0]) != 1 or items[0].findtext(f"{ns}Key") != marker
                or (quiet and quiet[0].text not in ("true", "false"))):
            return self.unexpected()

        objects.pop(marker, None)
        result = Element("DeleteResult", xmlns=S3_XML_NS)
        if not quiet or quiet[0].text == "false":
            SubElement(SubElement(result, "Deleted"), "Key").text = marker
        self.reply(200, tostring(result, encoding="utf-8"), {"Content-Type": "application/xml"})

    def dispatch(self):
        url = urlsplit(self.path)
        bucket, _, key = unquote(url.path).lstrip("/").partition("/")
        query = parse_qs(url.query, keep_blank_values=True)
        # Never record headers or query values that could contain credentials.
        self.server.requests.append(f"{self.command} {url.path} ({', '.join(sorted(query))})")
        objects = self.server.buckets.get(bucket)
        if (objects is None or "Authorization" in self.headers
                or any(name.lower().startswith("x-amz-") for name in query)):
            return self.unexpected()
        if self.command == "GET" and not key and query.get("list-type") == ["2"]:
            return self.list_objects(bucket, objects, query)
        if (self.command == "POST" and bucket == APP_BUCKET and not key
                and query in ({"delete": [""]}, {"delete": [""], "x-id": ["DeleteObjects"]})):
            return self.delete_app_marker(objects)
        # AWS SDK v2 adds an operation name to PutObject and DeleteObject.
        operation = {"PUT": "PutObject", "DELETE": "DeleteObject"}.get(self.command)
        if key and (not query or (operation and query == {"x-id": [operation]})):
            if self.command == "PUT":
                size = int(self.headers.get("Content-Length", "0"))
                if not 0 <= size <= 4096 or "Transfer-Encoding" in self.headers:
                    return self.unexpected()
                body = self.rfile.read(size)
                if len(body) != size:
                    return self.unexpected()
                metadata = {name: value for name, value in self.headers.items()
                            if name.lower().startswith("x-amz-meta-")}
                objects[key] = (body, metadata)
                return self.reply(200, headers={"ETag": etag(body)})
            if self.command == "HEAD":
                if key not in objects:
                    return self.reply(404)
                body, metadata = objects[key]
                return self.reply(200, headers={"Content-Length": str(len(body)),
                                               "ETag": etag(body),
                                               "Last-Modified": LAST_MODIFIED_HTTP,
                                               **metadata})
            if self.command == "DELETE":
                objects.pop(key, None)
                return self.reply(204)
        return self.unexpected()

    def unexpected(self):
        self.server.unexpected.append(f"{self.command} {urlsplit(self.path).path}")
        self.reply(400)

    do_GET = do_PUT = do_HEAD = do_DELETE = do_POST = dispatch


def rc_call(port, method, params, *, expected_status=200):
    conn = HTTPConnection("127.0.0.1", port, timeout=15)
    try:
        conn.request("POST", "/" + method, json.dumps(params), {"Content-Type": "application/json"})
        response = conn.getresponse()
        body = json.loads(response.read())
        equal(f"{method} {params!r}: HTTP status ({body!r})", response.status, expected_status)
        return body
    finally:
        conn.close()


def fixture_env():
    env = {key: value for key, value in os.environ.items()
           if not key.upper().startswith(("RCLONE_", "AWS_", "RCGUI_S3_TEST_"))
           and not key.upper().endswith("_PROXY")}
    env.update(AWS_EC2_METADATA_DISABLED="true", NO_PROXY="127.0.0.1")
    return env


@contextmanager
def owned_rc(exe, scratch, config):
    log_path = scratch / "rclone.log"
    with log_path.open("wb") as log:
        process = subprocess.Popen(
            [str(exe), "rcd", "--config", str(config), "--rc-addr", "127.0.0.1:0", "--rc-no-auth",
             "--contimeout", "3s", "--timeout", "5s", "--retries", "1", "--low-level-retries", "1"],
            cwd=scratch, env=fixture_env(), stdin=subprocess.DEVNULL, stdout=log,
            stderr=subprocess.STDOUT,
        )
        try:
            # Read the actual bound port from our child's startup message; no port probe/handoff.
            deadline = time.monotonic() + 20
            while time.monotonic() < deadline and process.poll() is None:
                match = re.search(r"Serving remote control on http://127\.0\.0\.1:(\d+)/",
                                  log_path.read_text(encoding="utf-8", errors="replace"))
                if match:
                    yield int(match[1])
                    return
                time.sleep(0.05)
            raise RuntimeError("rclone did not start its loopback RC listener")
        finally:
            if process.poll() is None:
                process.kill()
            process.wait(timeout=5)


def check_mode(port, s3, src, empty, name, markers):
    bucket = f"markers-{name}"
    fs = f"{name}:{bucket}"

    def listing(remote, expected):
        rows = rc_call(port, "operations/list", {"fs": fs, "remote": remote})["list"]
        equal(f"{fs}/{remote}: listed names and kinds",
              sorted((row["Name"], row["IsDir"]) for row in rows), sorted(expected))

    def objects(expected):
        actual = {key: body for key, (body, _) in s3.buckets[bucket].items()}
        equal(f"{fs}: raw keys and bytes", actual, expected)

    def copy(source, dest):
        rc_call(port, "sync/copy", {"srcFs": str(source), "dstFs": f"{fs}/{dest}",
                                  "createEmptySrcDirs": True})

    def rmdir(remote):
        rc_call(port, "operations/rmdir", {"fs": fs, "remote": remote})

    objects({})
    listing("", [])
    if not markers:
        # A successful default/off copy of an entirely empty folder writes no key at all.
        copy(empty, "empty-upload")
        objects({})
        listing("", [])
        listing("empty-upload", [])  # An empty result does not prove the prefix exists.

    # Copy a populated folder with a nested empty sibling, using the Files page's RC payload.
    copy(src, "upload")
    expected = {"upload/payload.txt": PAYLOAD}
    if markers:
        expected.update({"upload/": b"", "upload/empty-child/": b""})
    objects(expected)  # No invented placeholder files in either mode.
    listing("", [("upload", True)])
    listing("upload", [("payload.txt", False)] + ([("empty-child", True)] if markers else []))
    listing("upload/empty-child", [])
    rmdir("upload/empty-child")
    expected.pop("upload/empty-child/", None)
    objects(expected)
    listing("upload", [("payload.txt", False)])

    rc_call(port, "operations/mkdir", {"fs": fs, "remote": "explicit-empty"})
    if markers:
        expected["explicit-empty/"] = b""
    objects(expected)
    listing("", [("upload", True)] + ([("explicit-empty", True)] if markers else []))
    listing("explicit-empty", [])
    rmdir("explicit-empty")
    expected.pop("explicit-empty/", None)
    objects(expected)
    listing("", [("upload", True)])
    if markers:
        result = rc_call(port, "operations/list", {"fs": fs, "remote": "explicit-empty"},
                         expected_status=404)
        if not result["error"].endswith("directory not found"):
            raise AssertionError(f"{fs}: expected directory not found, got {result!r}")
    else:
        listing("explicit-empty", [])
    print(f"Passed: directory markers {name}", flush=True)


def check_app_backend(command, port, s3, config):
    name = "off"
    fs = f"{name}:"
    remote = {"name": name}
    parent = {"fs": fs, "remote": APP_BUCKET}
    child = {"fs": fs, "remote": f"{APP_BUCKET}/{APP_FOLDER}"}
    original_objects = {"upload/payload.txt": PAYLOAD}
    before = rc_call(port, "config/get", remote)
    saved_before = config.read_bytes()
    equal("off starts with the default directory marker setting",
          before.get("directory_markers"), None)

    def unchanged_config():
        equal("off RC configuration unchanged", rc_call(port, "config/get", remote) == before, True)
        equal("on-disk configuration unchanged", config.read_bytes() == saved_before, True)

    def objects(expected):
        actual = {key: body for key, (body, _) in s3.buckets[APP_BUCKET].items()}
        equal(f"{APP_BUCKET}: raw keys and bytes", actual, expected)

    def listed(expected):
        rows = rc_call(port, "operations/list", parent)["list"]
        equal(f"{fs}{APP_BUCKET}: listed names and kinds",
              sorted((row["Name"], row["IsDir"]) for row in rows), sorted(expected))

    env = fixture_env()
    env.update(RCGUI_S3_TEST_RC=f"http://127.0.0.1:{port}", RCGUI_S3_TEST_REMOTE=name)
    subprocess.run(command, cwd=config.parent, env=env, stdin=subprocess.DEVNULL,
                   check=True, timeout=120)
    unchanged_config()

    # Ordinary RC requests see the per-request marker but do not inherit the override.
    rc_call(port, "operations/mkdir", {"fs": fs, "remote": f"{APP_BUCKET}/ordinary-empty"})
    objects({**original_objects, f"{APP_FOLDER}/": b""})
    listed([(APP_FOLDER, True), ("upload", True)])
    equal(f"{child['remote']}: is empty", rc_call(port, "operations/list", child)["list"], [])

    # The Files page purges directories using the unchanged named remote and full path.
    rc_call(port, "operations/purge", child)
    objects(original_objects)
    listed([("upload", True)])
    unchanged_config()
    print("Passed: app backend creates a listable and purgeable S3 empty folder", flush=True)


def main():
    if os.environ.get("GITHUB_ACTIONS") != "true":
        raise SystemExit("This integration test is for GitHub Actions only")
    if len(sys.argv) < 2 or (len(sys.argv) > 2 and (sys.argv[2] != "--" or len(sys.argv) < 4)):
        raise SystemExit(f"Usage: {sys.argv[0]} CORE [-- APP_TEST_EXE [LIBTEST_ARGS ...]]")
    exe = Path(sys.argv[1]).resolve(strict=True)
    app_test = None
    if len(sys.argv) > 2:
        app_test = [str(Path(sys.argv[3]).resolve(strict=True)), *sys.argv[4:]]
    with TemporaryDirectory(prefix="rcgui-s3-test-", dir=os.environ["RUNNER_TEMP"]) as temp:
        scratch = Path(temp)
        src = scratch / "upload-source"
        (src / "empty-child").mkdir(parents=True)
        (src / "payload.txt").write_bytes(PAYLOAD)
        empty = scratch / "empty-source"
        empty.mkdir()
        with ThreadingHTTPServer(("127.0.0.1", 0), S3Handler) as s3:
            s3.buckets = {"markers-off": {}, "markers-on": {}}
            s3.requests = []
            s3.unexpected = []
            options = (f"type = s3\nprovider = Other\nenv_auth = false\n"
                       f"endpoint = http://127.0.0.1:{s3.server_port}\nregion = us-east-1\n"
                       "force_path_style = true\nno_check_bucket = true\nlist_version = 2\n"
                       "list_url_encode = false\nuse_data_integrity_protections = false\n")
            config = scratch / "rclone.conf"
            config.write_text(f"[off]\n{options}\n[on]\n{options}directory_markers = true\n",
                              encoding="utf-8")
            thread = Thread(target=s3.serve_forever, daemon=True)
            thread.start()
            try:
                with owned_rc(exe, scratch, config) as port:
                    rc_call(port, "core/version", {})
                    check_mode(port, s3, src, empty, "off", False)
                    check_mode(port, s3, src, empty, "on", True)
                    if app_test is not None:
                        check_app_backend(app_test, port, s3, config)
                    equal("unexpected fixture requests", s3.unexpected, [])
            except Exception:
                print("S3 fixture requests:\n" + "\n".join(s3.requests), file=sys.stderr)
                print((scratch / "rclone.log").read_text(encoding="utf-8", errors="replace"),
                      file=sys.stderr)
                raise
            finally:
                s3.shutdown()
                thread.join()


if __name__ == "__main__":
    main()

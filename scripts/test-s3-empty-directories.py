"""GitHub Actions contract test for rclone RC, not an RCGUI or real S3 test."""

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
from xml.etree.ElementTree import Element, SubElement, tostring


LAST_MODIFIED = "2020-01-01T00:00:00.000Z"
LAST_MODIFIED_HTTP = "Wed, 01 Jan 2020 00:00:00 GMT"
PAYLOAD = b"rcgui S3 fixture\n"


def equal(label, actual, expected):
    if actual != expected:
        raise AssertionError(f"{label}: expected {expected!r}, got {actual!r}")


def etag(body):
    return f'"{md5(body, usedforsecurity=False).hexdigest()}"'


class S3Handler(BaseHTTPRequestHandler):
    """Unpaged ListObjectsV2 and minimal Head/Put/DeleteObject on two fixed buckets.

    Store only actual object keys. In particular, PUT never creates parents and
    listing derives common prefixes from keys, not from a directory tree.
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
        result = Element("ListBucketResult", xmlns="http://s3.amazonaws.com/doc/2006-03-01/")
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


@contextmanager
def owned_rc(exe, scratch, config):
    log_path = scratch / "rclone.log"
    env = {key: value for key, value in os.environ.items()
           if not key.upper().startswith(("RCLONE_", "AWS_")) and not key.upper().endswith("_PROXY")}
    env.update(AWS_EC2_METADATA_DISABLED="true", NO_PROXY="127.0.0.1")
    with log_path.open("wb") as log:
        process = subprocess.Popen(
            [str(exe), "rcd", "--config", str(config), "--rc-addr", "127.0.0.1:0", "--rc-no-auth",
             "--contimeout", "3s", "--timeout", "5s", "--retries", "1", "--low-level-retries", "1"],
            cwd=scratch, env=env, stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT,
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


def main():
    if os.environ.get("GITHUB_ACTIONS") != "true":
        raise SystemExit("This integration test is for GitHub Actions only")
    exe = Path(sys.argv[1]).resolve(strict=True)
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

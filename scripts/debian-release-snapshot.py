#!/usr/bin/env python3
"""Serve the historical signed APT inputs for the MemoryD v0.1.2 proof."""

import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import shutil
from urllib.error import HTTPError, URLError
from urllib.parse import unquote, urlsplit
from urllib.request import HTTPRedirectHandler, ProxyHandler, build_opener

SNAPSHOT = "20261129T125800Z"
SNAPSHOT_ORIGIN = "https://snapshot.debian.org"


def snapshot_url(target):
    parsed = urlsplit(target)
    if parsed.scheme != "http" or parsed.netloc != "deb.debian.org" or parsed.query or parsed.fragment:
        raise ValueError("request outside the Debian archive")
    parts = unquote(parsed.path).split("/")
    if (len(parts) < 4 or parts[1] not in {"debian", "debian-security"}
            or parts[2] not in {"dists", "pool"} or any(part in {".", ".."} for part in parts)):
        raise ValueError("request outside the Debian archive")
    suffix = parsed.path.split("/", 2)[2]
    return f"{SNAPSHOT_ORIGIN}/archive/{parts[1]}/{SNAPSHOT}/{suffix}"


class SnapshotRedirect(HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        target = urlsplit(newurl)
        if target.scheme != "https" or target.netloc != "snapshot.debian.org":
            raise URLError("redirect outside the Debian snapshot")
        return super().redirect_request(req, fp, code, msg, headers, newurl)


class SnapshotProxy(BaseHTTPRequestHandler):
    def do_GET(self):
        try:
            target = snapshot_url(self.path)
        except ValueError:
            self.send_error(403)
            return
        # Ignore inherited proxy settings and client headers.
        try:
            response = build_opener(ProxyHandler({}), SnapshotRedirect()).open(target, timeout=45)
        except HTTPError as error:
            error.close()
            self.send_error(error.code)
            return
        except (OSError, URLError):
            self.send_error(502)
            return
        with response:
            self.send_response(response.status)
            for header in ("Content-Length", "Content-Type", "Last-Modified"):
                if header in response.headers:
                    self.send_header(header, response.headers[header])
            self.end_headers()
            shutil.copyfileobj(response, self.wfile)

    def log_message(self, fmt, *args):
        pass


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--port-file", type=Path, required=True)
    args = parser.parse_args()
    with ThreadingHTTPServer(("127.0.0.1", 0), SnapshotProxy) as server:
        args.port_file.write_text(str(server.server_port))
        server.serve_forever()


if __name__ == "__main__":
    main()

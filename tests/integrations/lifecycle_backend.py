import json
import sys

from http.server import BaseHTTPRequestHandler, HTTPServer


class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path.startswith("/echo"):
            body = json.dumps({
                "path": self.path,
                "headers": self.headers.get_all("X-Repeated", []),
            }).encode()
        else:
            body = b"network-ok\n"
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("X-Tproxy-Test", self.headers.get("X-Tproxy-Test", "direct"))
        self.end_headers()
        self.wfile.write(body)


port = int(sys.argv[1]) if len(sys.argv) > 1 else 18080
HTTPServer(("0.0.0.0", port), Handler).serve_forever()

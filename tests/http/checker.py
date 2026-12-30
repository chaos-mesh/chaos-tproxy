import json
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, HTTPServer


class HttpHandler(BaseHTTPRequestHandler):
    def do_POST(self):
        length = self.headers.get("Content-Length")
        if self.path != "/set-body" or length is None:
            self.send_response(HTTPStatus.BAD_REQUEST)
        else:
            json.loads(self.rfile.read(int(length)))
            self.send_response(HTTPStatus.OK)
        self.end_headers()


if __name__ == '__main__':
    server = HTTPServer(('localhost', 8080), HttpHandler)
    server.serve_forever()

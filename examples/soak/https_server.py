import argparse
import base64
import ssl
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path == "/basic":
            expected = "Basic " + base64.b64encode(b"soak:secret").decode()
            authorized = self.headers.get("Authorization") == expected
        elif self.path == "/bearer":
            authorized = self.headers.get("Authorization") == "Bearer soak-token"
        elif self.path == "/tls":
            authorized = True
        else:
            self.send_response(404)
            self.end_headers()
            return
        if not authorized:
            self.send_response(401)
            self.end_headers()
            return
        body = b'{"ok":true}\n'
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_):
        pass


parser = argparse.ArgumentParser()
parser.add_argument("--port", type=int, default=5443)
parser.add_argument("--cert", required=True)
parser.add_argument("--key", required=True)
args = parser.parse_args()
server = ThreadingHTTPServer(("127.0.0.1", args.port), Handler)
context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
context.minimum_version = ssl.TLSVersion.TLSv1_2
context.load_cert_chain(args.cert, args.key)
server.socket = context.wrap_socket(server.socket, server_side=True)
server.serve_forever()

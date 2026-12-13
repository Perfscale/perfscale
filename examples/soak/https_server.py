import argparse
import base64
import ssl
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


class Handler(BaseHTTPRequestHandler):
    # Keep-alive: one TLS connection per VU for the whole soak, as a real
    # server would. HTTP/1.0 (the default) closed every connection after one
    # response, turning a 25-VU soak into a reconnect storm.
    protocol_version = "HTTP/1.1"

    def setup(self):
        # The TLS handshake runs here, on the connection's own thread — not in
        # accept() on the server's single listening thread (see TLSServer).
        try:
            self.request.do_handshake()
        except (ssl.SSLError, OSError):
            self.request.close()
            raise
        super().setup()

    def do_GET(self):
        if self.path == "/basic":
            expected = "Basic " + base64.b64encode(b"soak:secret").decode()
            authorized = self.headers.get("Authorization") == expected
        elif self.path == "/bearer":
            authorized = self.headers.get("Authorization") == "Bearer soak-token"
        elif self.path == "/tls":
            authorized = True
        else:
            self.respond(404, b"")
            return
        if not authorized:
            self.respond(401, b"")
            return
        self.respond(200, b'{"ok":true}\n', "application/json")

    def respond(self, status, body, content_type=None):
        self.send_response(status)
        if content_type:
            self.send_header("Content-Type", content_type)
        # Every response carries a length so the connection can be reused.
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        if body:
            self.wfile.write(body)

    def log_message(self, *_):
        pass


class TLSServer(ThreadingHTTPServer):
    daemon_threads = True
    # socketserver's default backlog is 5: under 25 VUs reconnecting, the
    # kernel dropped SYNs and clients waited 1s/3s/7s retransmits into the
    # 10s request timeout.
    request_queue_size = 1024

    def __init__(self, address, handler, context):
        super().__init__(address, handler)
        self.context = context

    def get_request(self):
        sock, address = self.socket.accept()
        # Wrap without handshaking: wrapping the listening socket made
        # accept() do every handshake serially on this thread.
        wrapped = self.context.wrap_socket(sock, server_side=True, do_handshake_on_connect=False)
        return wrapped, address


parser = argparse.ArgumentParser()
parser.add_argument("--port", type=int, default=5443)
parser.add_argument("--cert", required=True)
parser.add_argument("--key", required=True)
args = parser.parse_args()
context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
context.minimum_version = ssl.TLSVersion.TLSv1_2
context.load_cert_chain(args.cert, args.key)
TLSServer(("127.0.0.1", args.port), Handler, context).serve_forever()

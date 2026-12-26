"""Stands in for the Starlink site and for a payment, for the test
`a_real_browser_does_what_the_fake_one_does`. See docs/STARLINK.md.

Usage: python site.py CERTIFICATE KEY [PORT]
"""

import http.server
import ssl
import sys

PAGE = """<!doctype html><html><head><title>{title}</title></head><body>
<button>Pay</button>
<a id="bills" target="_blank" href="/account/bills">Bills</a>
<a id="other" href="https://www.example.com/">Elsewhere</a>
<input id="mail" type="email">
<div>{boxes}</div>
<iframe src="https://js.stripe.com/card" width="300" height="80"></iframe>
<p style="height:3000px">Text</p>
<script>addEventListener('message', e => {{ window.framed = e.data; }});
window.codes = [];
const boxes = [...document.querySelectorAll('.box')];
boxes.forEach((b, n) => b.addEventListener('input', () => {{
  if (boxes[n + 1]) {{ boxes[n + 1].focus(); }}
  else {{ window.codes.push(boxes.map(b => b.value).join('')); }}
}}));</script>
</body></html>"""

CARD = """<!doctype html><input id="card" value="old">
<script>
const card = document.querySelector('#card');
addEventListener('message', () => card.focus());
card.addEventListener('input', () => parent.postMessage(card.value, '*'));
</script>"""

BOX = '<input class="box" maxlength="1" size="1">'

TITLES = {"/account": "Account", "/account/bills": "Bills", "/account/plan": "Plan"}


class Site(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path == "/down":
            self.connection.close()
            return
        if self.path == "/card":
            body = CARD
        else:
            body = PAGE.format(title=TITLES.get(self.path, "Unknown"), boxes=BOX * 6)
        body = body.encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_):
        pass


if __name__ == "__main__":
    port = int(sys.argv[3]) if len(sys.argv) > 3 else 8443
    server = http.server.ThreadingHTTPServer(("127.0.0.1", port), Site)
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(sys.argv[1], sys.argv[2])
    server.socket = context.wrap_socket(server.socket, server_side=True)
    server.serve_forever()

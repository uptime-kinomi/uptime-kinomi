#!/bin/sh
# Generate the data directory of an old release for the upgrade test
# (tests/compat.rs): run the release for about a minute with
# monitors that produce every kind of log line and state the release knows
# (UP, WARN, FAIL/PENDING, DOWN, MAINT, NOTIFY ok=true/false, cert_expires,
# disabled), then keep its log and state files in
# testdata/compat/<version>/.
#
# Usage: testdata/compat/generate.sh <path to an uptime-kinomi binary>
#
# Download and verify the binary first, e.g. for 0.6.0:
#   base=https://github.com/uptime-kinomi/uptime-kinomi/releases/download/v0.6.0
#   curl -fsSLO $base/uptime-kinomi-x86_64 -O $base/SHA256SUMS -O $base/SHA256SUMS.minisig
#   minisign -Vm SHA256SUMS -p keys/uptime-kinomi-primary.pub && sha256sum --ignore-missing -c SHA256SUMS
#
# Needs python3 (local web, webhook and HTTPS servers), openssl and curl.
# No internet access.
set -eu

bin=$(realpath "$1")
version=$("$bin" version | sed -n 's/^uptime-kinomi \([0-9.]*\) .*/\1/p')
[ -n "$version" ] || { echo "cannot read the version of $bin" >&2; exit 1; }
out=$(cd "$(dirname "$0")" && pwd)/$version
work=$(mktemp -d)
trap 'kill $web $kinomi 2>/dev/null || true; rm -rf "$work"' EXIT

# at_least X.Y.Z: the release is X.Y.Z or newer.
at_least() {
  [ "$(printf '%s\n%s\n' "$1" "$version" | sort -t. -k1,1n -k2,2n -k3,3n | head -n 1)" = "$1" ]
}

# Local servers: the web page (http, tcp monitors), a webhook receiver
# (POST /ok: 204, POST /fail: 500) and HTTPS with a certificate that
# expires in 10 days (a WARN with the default tls_expiry_warn of 14 days).
web_port=18081
tls_port=18083
openssl req -x509 -newkey rsa:2048 -nodes -days 10 -subj /CN=127.0.0.1 \
  -keyout "$work/key.pem" -out "$work/cert.pem" >/dev/null 2>&1
cat > "$work/servers.py" <<'EOF'
import http.server, ssl, sys, threading
class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        body = b"Welcome\n"
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def do_POST(self):
        self.rfile.read(int(self.headers.get("Content-Length", 0)))
        self.send_response(204 if self.path == "/ok" else 500)
        self.send_header("Content-Length", "0")
        self.end_headers()
    def log_message(self, *args):
        pass
web_port, tls_port, cert, key = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3], sys.argv[4]
web = http.server.ThreadingHTTPServer(("127.0.0.1", web_port), Handler)
tls = http.server.ThreadingHTTPServer(("127.0.0.1", tls_port), Handler)
context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
context.load_cert_chain(cert, key)
tls.socket = context.wrap_socket(tls.socket, server_side=True)
threading.Thread(target=tls.serve_forever, daemon=True).start()
web.serve_forever()
EOF
python3 -I "$work/servers.py" $web_port $tls_port "$work/cert.pem" "$work/key.pem" >/dev/null 2>&1 &
web=$!
kinomi_port=18082
token=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa

cfg=$work/config
mkdir -p "$cfg/monitors" "$cfg/pages"
cat > "$cfg/kinomi.toml" <<EOF
config_version = 1
[server]
listen = "127.0.0.1:$kinomi_port"
hostnames = ["127.0.0.1"]
[pages]
output_dir = "$work/www-out"
timezone = "UTC"
[storage]
data_dir = "$work/data"
log_dir = "$work/log"
flush_interval = "1s"
[defaults]
interval = "10s"
timeout = "5s"
retries = 0
EOF
cat > "$cfg/pages/home.toml" <<EOF
config_version = 1
title = "Home"
public = true
[[groups]]
name = "All"
monitors = ["*"]
EOF
cat > "$cfg/monitors/web.toml" <<EOF
config_version = 1
type = "http"
name = "Web"
[http]
url = "http://127.0.0.1:$web_port/"
keyword = "Welcome"
EOF
cat > "$cfg/monitors/port.toml" <<EOF
config_version = 1
type = "tcp"
name = "Open port"
[tcp]
host = "127.0.0.1"
port = $web_port
EOF
# Nothing listens on port 1: DOWN.
cat > "$cfg/monitors/closed.toml" <<EOF
config_version = 1
type = "tcp"
name = "Closed port"
[tcp]
host = "127.0.0.1"
port = 1
EOF
cat > "$cfg/monitors/old.toml" <<EOF
config_version = 1
type = "tcp"
name = "Disabled"
enabled = false
[tcp]
host = "127.0.0.1"
port = 1
EOF
# A certificate that expires soon: WARN, with cert_expires.
cat > "$cfg/monitors/secure.toml" <<EOF
config_version = 1
type = "http"
name = "Secure"
[http]
url = "https://127.0.0.1:$tls_port/"
tls_verify = false
EOF
# Fails, but not often enough for DOWN: FAIL results, PENDING, last_error.
cat > "$cfg/monitors/flaky.toml" <<EOF
config_version = 1
type = "tcp"
name = "Flaky"
retries = 10
[tcp]
host = "127.0.0.1"
port = 1
EOF
# Push monitors, notifiers and maintenance windows exist from 0.3.0 on.
if at_least 0.3.0; then
  mkdir -p "$cfg/notifications" "$cfg/maintenance"
  for n in ok fail; do
    cat > "$cfg/notifications/hook-$n.toml" <<EOF
config_version = 1
type = "webhook"
[webhook]
url = "http://127.0.0.1:$web_port/$n"
EOF
  done
  # "closed" goes DOWN at once: one delivered and one failed down message.
  sed -i 's/^name = "Closed port"$/name = "Closed port"\nnotifications = ["hook-ok", "hook-fail"]/' \
    "$cfg/monitors/closed.toml"
  cat > "$cfg/monitors/maint.toml" <<EOF
config_version = 1
type = "tcp"
name = "In maintenance"
[tcp]
host = "127.0.0.1"
port = $web_port
EOF
  cat > "$cfg/maintenance/now.toml" <<EOF
config_version = 1
title = "Now"
monitors = ["maint"]
schedule = "once"
start = "$(date -u -d '-1 min' +%Y-%m-%dT%H:%M:00)"
duration = "1h"
EOF
  cat > "$cfg/monitors/job.toml" <<EOF
config_version = 1
type = "push"
name = "Job"
interval = "1h"
[push]
token = "$token"
EOF
fi
chmod -R go-rwx "$cfg"
"$bin" check-config --config-dir "$cfg" >/dev/null

"$bin" run --config-dir "$cfg" &
kinomi=$!
sleep 15
if [ -f "$cfg/monitors/job.toml" ]; then
  curl -fsS "http://127.0.0.1:$kinomi_port/push/$token"
  sleep 2
  curl -fsS "http://127.0.0.1:$kinomi_port/push/$token?status=down"
fi
sleep 45
kill -TERM $kinomi
wait $kinomi || true

rm -rf "$out"
mkdir -p "$out"
cp -r "$work/log" "$out/log"
cp -r "$work/data/state" "$out/state"
echo "$out:"
ls -R "$out"

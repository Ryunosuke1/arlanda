#!/bin/bash
# Railway entrypoint: simulation-only guard + health endpoint + arlanda.
# Never broadcasts: execution vars are forcibly unset regardless of
# dashboard variables.
set -u
cd /app
unset ARBITRAGE_ROUTER PRIVATE_KEY SUBMIT_TX E2E_TESTNET MEMPOOL_BACKRUN \
      BG_ROUTE_LOOP LIQUIDATIONS REVM_DRAGON PROFIT_TOKEN PROFIT_TOKEN_USD

# Railway healthcheck / keepalive target on $PORT. Worker would deploy
# without it, but free-plan serverless sleep cannot be disabled, so an
# HTTP endpoint lets an external ping wake/keep the service.
python3 - <<'PY' &
import os
from http.server import BaseHTTPRequestHandler, HTTPServer

class H(BaseHTTPRequestHandler):
    def do_GET(self):
        body = b"ok\n"
        self.send_response(200)
        self.send_header("Content-Type", "text/plain")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def log_message(self, *a):
        pass

HTTPServer(("0.0.0.0", int(os.environ.get("PORT", "8080"))), H).serve_forever()
PY
HEALTH_PID=$!

echo "START $(date -u +%FT%TZ) profile=unichain-weth chain=${CHAIN:-} cap=${MAX_CANDIDATES:-} budget=${SEARCH_BUDGET:-} workers=${REVM_PARALLEL_WORKERS:-} simulation-only"
./arlanda &
ARLANDA_PID=$!

# Exit (so Railway restarts) if either process dies.
wait -n "$HEALTH_PID" "$ARLANDA_PID"
echo "railway-run: a child exited, shutting down" >&2
kill "$HEALTH_PID" "$ARLANDA_PID" 2>/dev/null
exit 1

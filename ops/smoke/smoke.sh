#!/usr/bin/env bash
# Smoke suite for a running Scanpay API (G0 evidence; docs/engineering/g0-evidence.md).
#
# Usage: ops/smoke/smoke.sh <base-url>     e.g. https://scanpayzambia.com
#
# Every request here changes nothing and sends no SMS: no sign-in code is
# requested for a real phone, and no token is used. It checks that the
# deployment is up, mounts the documented routes, refuses unauthenticated
# callers with the documented code, validates input at the edge, keeps the
# request-id rules, and does not serve the API docs outside local and dev.
# It runs in CI against the container stack and, on demand, against staging.
# One run makes one sign-in and one refresh request, well inside the
# per-address quotas (30 and 120 in ten minutes).
set -u

base="${1:?usage: smoke.sh <base-url>}"
base="${base%/}"
failed=0
passed=0
body="$(mktemp)"
headers="$(mktemp)"
trap 'rm -f "$body" "$headers"' EXIT

# request METHOD PATH [JSON] [EXTRA-HEADER] -> sets $status; body and headers in files
request() {
  local args=(-s -o "$body" -D "$headers" -w '%{http_code}' -X "$1" --max-time 20)
  [ -n "${3:-}" ] && args+=(-H 'content-type: application/json' --data "$3")
  [ -n "${4:-}" ] && args+=(-H "$4")
  status="$(curl "${args[@]}" "$base$2")" || status="000"
}

check() { # check NAME CONDITION...
  local name="$1"; shift
  if "$@"; then passed=$((passed + 1)); echo "ok    $name"
  else failed=$((failed + 1)); echo "FAIL  $name (status $status: $(head -c 200 "$body"))"; fi
}

is_status() { [ "$status" = "$1" ]; }
has_code() { [ "$status" = "$1" ] && grep -q "\"code\":\"$2\"" "$body"; }
header_is() { tr -d '\r' < "$headers" | grep -qi "^$1: $2\$"; }
header_matches() { tr -d '\r' < "$headers" | grep -Eqi "^$1: $2\$"; }

request GET /health
check "health answers ok" is_status 200
check "health body is ok" grep -qx ok "$body"

request GET /health "" "x-request-id: smoke-$$"
check "a valid request id is kept" header_is x-request-id "smoke-$$"
request GET /health "" "x-request-id: not valid!"
check "an invalid request id is replaced with a UUID" \
  header_matches x-request-id '[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}'

request GET /docs
check "the API docs are not served" is_status 404
request GET /no-such-route
check "an unknown route is 404" is_status 404

# Every token-taking list or current-state read refuses a caller with no token.
for path in /v1/tills /v1/products /v1/sales /v1/devices /v1/members /v1/approvals \
  /v1/invitations /v1/me/invitations /v1/cashier-sessions /v1/till-sessions/current; do
  request GET "$path"
  check "GET $path without a token is 401 unauthenticated" has_code 401 unauthenticated
done
request POST /v1/sales '{}'
check "POST /v1/sales without a token is 401 unauthenticated" has_code 401 unauthenticated
request DELETE /v1/cashier-sessions/current
check "DELETE /v1/cashier-sessions/current without a token is 401 unauthenticated" has_code 401 unauthenticated

request POST /v1/auth/otp '{"phone":"not-a-phone"}'
check "a malformed phone is refused before any SMS" has_code 400 invalid_phone
request POST /v1/sessions/refresh '{"refresh_token":"smoke-not-a-token"}'
check "an unknown refresh token is 401 unauthenticated" has_code 401 unauthenticated

echo "$passed passed, $failed failed against $base"
[ "$failed" -eq 0 ]

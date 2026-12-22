#!/usr/bin/env bash
# Hardened-container smoke test for Castellan Core.
# Usage: scripts/container-smoke.sh <image>
# Generates a throwaway bootstrap secret; never prints it.
set -euo pipefail

IMAGE="${1:?usage: container-smoke.sh <image>}"
if [ -n "${CONTAINER_ENGINE:-}" ]; then
  ENGINE="$CONTAINER_ENGINE"
elif command -v docker >/dev/null 2>&1; then
  ENGINE=docker
elif command -v podman >/dev/null 2>&1; then
  ENGINE=podman
else
  echo "docker or podman required" >&2
  exit 1
fi
WORK="$(mktemp -d)"
chmod 700 "$WORK"
PWFILE="$WORK/admin-pw"
openssl rand -hex 24 | tr -d '\n' > "$PWFILE"
chmod 644 "$PWFILE" # container uid 10001 must read it; $WORK itself is 0700

JAR="$WORK/cookies.txt"
BASE="http://127.0.0.1:18181"
NAME="castellan-smoke-$$"

cleanup() {
  "$ENGINE" rm -f "$NAME" >/dev/null 2>&1 || true
  rm -rf "$WORK"
}
trap cleanup EXIT

"$ENGINE" run -d --name "$NAME" \
  -p 127.0.0.1:18181:8080 \
  --read-only --cap-drop ALL --security-opt no-new-privileges \
  --tmpfs /tmp:rw,noexec,nosuid,size=16m --pids-limit 100 --memory 256m \
  -e CASTELLAN_ADMIN_USERNAME=owner \
  -e CASTELLAN_ADMIN_PASSWORD_FILE=/run/secrets/admin_pw \
  -e CASTELLAN_COOKIE_SECURE=false \
  -e CASTELLAN_ALLOWED_HOSTS=castellan.example,127.0.0.1 \
  -e CASTELLAN_TOKEN_ENVS=HA_SMOKE_TOKEN \
  -v "$PWFILE":/run/secrets/admin_pw:ro \
  "$IMAGE" >/dev/null

for _ in $(seq 1 40); do
  if curl -fsS "$BASE/healthz" >/dev/null 2>&1; then break; fi
  sleep 0.5
done

health=$(curl -fsS "$BASE/healthz")
echo "$health" | grep -q '"ok":true'
if echo "$health" | grep -q '"version"'; then
  echo "FAIL: /healthz discloses a version" >&2
  exit 1
fi
# Configured reverse-proxy Host is accepted; unknown Host is rejected; the
# healthcheck subcommand probes with the first allowed host.
curl -fsS -H 'Host: castellan.example' "$BASE/healthz" | grep -q '"ok":true'
status=$(curl -s -o /dev/null -w '%{http_code}' -H 'Host: evil.example' "$BASE/healthz")
[ "$status" = "403" ]
"$ENGINE" exec "$NAME" /usr/local/bin/castellan healthcheck

status=$(curl -s -o /dev/null -w '%{http_code}' "$BASE/api/v1/users")
[ "$status" = "401" ]

jq -n --arg u owner --rawfile p "$PWFILE" '{username:$u,password:$p}' \
  | curl -fsS -c "$JAR" -H 'content-type: application/json' -d @- "$BASE/api/v1/auth/login" \
  | jq -e '.user.username == "owner" and (.user | has("password_hash") | not)' >/dev/null
grep -q 'castellan_session' "$JAR"

curl -fsS -b "$JAR" "$BASE/api/v1/auth/me" | jq -e '.is_admin == true' >/dev/null
curl -fsS -b "$JAR" -X POST "$BASE/api/v1/auth/logout" -o /dev/null
status=$(curl -s -o /dev/null -w '%{http_code}' -b "$JAR" "$BASE/api/v1/auth/me")
[ "$status" = "401" ]

"$ENGINE" logs "$NAME" > "$WORK/container.log" 2>&1
if grep -F -f "$PWFILE" "$WORK/container.log" >/dev/null; then
  echo "FAIL: bootstrap password found in container logs" >&2
  exit 1
fi

echo "container smoke OK"

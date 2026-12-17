#!/usr/bin/env bash
# Throwaway OpenCloud server for end-to-end tests (data in RAM, gone on stop).
#
#   testenv/opencloud-test.sh start    # start (or reuse) and wait until ready
#   testenv/opencloud-test.sh stop     # remove the container and all its data
#   testenv/opencloud-test.sh restart  # fresh, empty server
#   testenv/opencloud-test.sh status
#
# Server: https://localhost:${OC_TEST_PORT:-9200} (self-signed certificate), basic auth admin/admin (+ demo users).
# Never expose this container: self-signed TLS, basic auth, fixed admin password.
set -euo pipefail

NAME="${OC_TEST_CONTAINER:-opencloud-rs-test}"
PORT="${OC_TEST_PORT:-9200}"
IMAGE="${OC_TEST_IMAGE:-opencloudeu/opencloud-rolling:latest}"
URL="https://localhost:${PORT}"

ready() {
  [ "$(curl -sk -m 3 -o /dev/null -w '%{http_code}' -u admin:admin "${URL}/graph/v1.0/me/drives")" = "200" ]
}

start() {
  if docker ps --format '{{.Names}}' | grep -qx "$NAME"; then
    if ready; then echo "OpenCloud test server already running at ${URL}"; return 0; fi
  else
    docker rm -f "$NAME" >/dev/null 2>&1 || true
    # Host networking: with WSL "mirrored" networking, published ports are not reachable
    # from Windows, while the host network is shared with Windows (localhost works).
    docker run -d --name "$NAME" --network host \
      --tmpfs /var/lib/opencloud:rw,size=4g,uid=1000,gid=1000 \
      --tmpfs /etc/opencloud:rw,uid=1000,gid=1000 \
      -e OC_URL="${URL}" \
      -e OC_INSECURE=true \
      -e PROXY_ENABLE_BASIC_AUTH=true \
      -e IDM_ADMIN_PASSWORD=admin \
      -e IDM_CREATE_DEMO_USERS=true \
      -e OC_LOG_LEVEL=warn \
      -e PROXY_HTTP_ADDR="127.0.0.1:${PORT}" \
      --entrypoint /bin/sh "$IMAGE" \
      -c 'opencloud init --insecure true >/dev/null; exec opencloud server' >/dev/null
  fi
  local t0; t0=$(date +%s%N)
  for _ in $(seq 1 120); do
    if ! docker ps --format '{{.Names}}' | grep -qx "$NAME"; then break; fi
    if ready; then
      echo "OpenCloud test server ready at ${URL} in $(( ($(date +%s%N) - t0) / 1000000 )) ms"
      return 0
    fi
    sleep 0.25
  done
  echo "OpenCloud test server did not become ready; last logs:" >&2
  docker logs --tail 40 "$NAME" >&2 || true
  return 1
}

case "${1:-start}" in
  start) start ;;
  stop) docker rm -f "$NAME" >/dev/null 2>&1 || true; echo "stopped" ;;
  restart) docker rm -f "$NAME" >/dev/null 2>&1 || true; start ;;
  status) if ready; then echo "ready at ${URL}"; else echo "not ready"; exit 1; fi ;;
  *) echo "usage: $0 start|stop|restart|status" >&2; exit 2 ;;
esac

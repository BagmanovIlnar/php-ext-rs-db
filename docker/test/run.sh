#!/usr/bin/env bash
# Host-side entry point: builds the test image, starts PostgreSQL + Oracle
# containers, waits for health, runs the full test suite inside a container.
#
# Usage:
#   ./run.sh            # build + up + test
#   ./run.sh --shell    # start DBs and open a shell in the test image
#   ./run.sh --down     # stop and remove containers and volumes
set -euo pipefail
cd "$(dirname "$0")"

case "${1:-}" in
  --down)
    docker compose --profile web down -v
    exit 0
    ;;
  --shell)
    docker compose build test
    docker compose up -d postgres oracle
    docker compose run --rm test bash
    exit 0
    ;;
esac

echo '== building test image (first build takes a few minutes) =='
docker compose build test

echo '== starting postgres + oracle (first Oracle boot seeds ~2-4 min) =='
docker compose up -d postgres oracle

# Wait until both are healthy (compose `run` would also gate on health, but an
# explicit wait gives a clearer progress message).
for svc in postgres oracle; do
  printf 'waiting for %s: ' "$svc"
  for _ in $(seq 1 120); do
    st="$(docker inspect --format '{{if .State.Health}}{{.State.Health.Status}}{{else}}no-healthcheck{{end}}' \
      "$(docker compose ps -q "$svc")" 2>/dev/null || echo starting)"
    [ "$st" = "healthy" ] && break
    printf '.'; sleep 5
  done
  echo " $st"
  [ "$st" = "healthy" ] || { echo "$svc did not become healthy" >&2; exit 1; }
done

echo '== running tests =='
docker compose run --rm test

echo '== valgrind: PostgreSQL smoke under valgrind =='
docker compose run --rm test bash docker/test/leak-check.sh

echo '== ZTS stress (PHP ZTS built from source) + PHPT on ZTS =='
docker compose build test-zts
docker compose run --rm -T test-zts bash docker/zts/stress.sh

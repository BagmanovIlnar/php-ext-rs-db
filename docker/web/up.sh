#!/usr/bin/env bash
# nginx + php-fpm 8.1–8.6 (NTS and ZTS) with rs_database_connect and the test page.
# http://localhost:8085/php8_3/          (also /php8_2/ /php8_4/ /php8_5/ /php8_6/)
# http://localhost:8085/php8_3_zts/      (ZTS variants)
# The 10 images are built one after another: they share one cargo cache and
# differ only in the generated PHP bindings. NTS uses the official php images,
# ZTS builds PHP from source (docker/web/Dockerfile-zts: Docker ships ZTS only
# as cli images) — the first ZTS build takes ~5 min per version.
set -euo pipefail
cd "$(dirname "$0")/../.."
compose=(docker compose -f docker/test/docker-compose.yml --profile web)
for s in php81 php81-zts php82 php82-zts php83 php83-zts php84 php84-zts php85 php85-zts php86 php86-zts; do
  "${compose[@]}" build "$s"
done
"${compose[@]}" up -d --no-build postgres oracle nginx
echo "http://localhost:8085/php8_3/  — NTS: /php8_2/ … /php8_6/, ZTS: /php8_X_zts/"

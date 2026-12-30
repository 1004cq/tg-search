#!/bin/sh
set -eu
umask 077
name="/backups/tg-$(date -u +%Y%m%dT%H%M%SZ).dump"
trap 'rm -f "$name.partial"' EXIT
pg_dump --format=custom --no-owner -f "$name.partial"
pg_restore -l "$name.partial" >/dev/null
mv "$name.partial" "$name"
find /backups -name 'tg-*.dump' -type f -mtime +13 -exec rm -f {} \;

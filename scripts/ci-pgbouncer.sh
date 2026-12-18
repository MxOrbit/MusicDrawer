#!/usr/bin/env bash
set -euo pipefail

case "${1:-}" in
    0|100) max_prepared_statements=$1 ;;
    *) echo "Usage: bash scripts/ci-pgbouncer.sh {0|100}" >&2; exit 2 ;;
esac

version=1.26.1
fixture=$(mktemp -d "${RUNNER_TEMP:-/tmp}/musicdrawer-pgbouncer.XXXXXX")
curl --fail --silent --show-error --location --retry 3 \
    "https://www.pgbouncer.org/downloads/files/$version/pgbouncer-$version.tar.gz" \
    --output "$fixture/source.tar.gz"
tar -xzf "$fixture/source.tar.gz" -C "$fixture"
(
    cd "$fixture/pgbouncer-$version"
    ./configure --without-cares
    make -j"$(nproc)" pgbouncer
)
pgbouncer="$fixture/pgbouncer-$version/pgbouncer"
"$pgbouncer" --version

printf '"musicdrawer" "musicdrawer"\n' > "$fixture/users.txt"
cat > "$fixture/pgbouncer.ini" <<EOF
[databases]
musicdrawer_test = host=127.0.0.1 port=5432 dbname=musicdrawer_test

[pgbouncer]
listen_addr = 127.0.0.1
listen_port = 6432
unix_socket_dir =
auth_type = scram-sha-256
auth_file = $fixture/users.txt
pool_mode = transaction
default_pool_size = 1
max_prepared_statements = $max_prepared_statements
; A simple query clears unnamed statements when a server is released.
; This catches missing transactions even when the pool has one server.
server_reset_query = SELECT 1
server_reset_query_always = 1
admin_users = musicdrawer
pidfile = $fixture/pgbouncer.pid
logfile = $fixture/pgbouncer.log
EOF

"$pgbouncer" -d "$fixture/pgbouncer.ini"
admin_url='postgresql://musicdrawer:musicdrawer@127.0.0.1:6432/pgbouncer?sslmode=disable'
database_url='postgresql://musicdrawer:musicdrawer@127.0.0.1:6432/musicdrawer_test?sslmode=disable'
for attempt in {1..30}; do
    if PGCONNECT_TIMEOUT=2 psql -X -v ON_ERROR_STOP=1 "$database_url" -Atqc 'SELECT 1'; then
        settings=$(psql -X -v ON_ERROR_STOP=1 "$admin_url" -Atqc 'SHOW CONFIG')
        cut -d'|' -f1,2 <<< "$settings" | grep -Fx "pool_mode|transaction"
        cut -d'|' -f1,2 <<< "$settings" | grep -Fx "default_pool_size|1"
        cut -d'|' -f1,2 <<< "$settings" | grep -Fx "max_prepared_statements|$max_prepared_statements"
        cut -d'|' -f1,2 <<< "$settings" | grep -Fx 'server_reset_query|SELECT 1'
        cut -d'|' -f1,2 <<< "$settings" | grep -Fx 'server_reset_query_always|1'
        exit 0
    fi
    sleep 1
done

cat "$fixture/pgbouncer.log" >&2
exit 1

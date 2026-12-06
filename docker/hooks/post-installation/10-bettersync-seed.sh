#!/bin/sh
# Runs once, as www-data, right after Nextcloud is installed (nextcloud image
# hook). Configures the server for tests and seeds users and files.
set -eu

cd /var/www/html
occ() { php occ "$@"; }

echo "[bettersync] configuring server"
occ config:system:set skeletondirectory --value=''      # no sample files for new users
occ config:system:set templatedirectory --value=''
occ config:system:set loglevel --value=2 --type=integer
occ config:system:set auth.bruteforce.protection.enabled --value=false --type=boolean
occ config:system:set ratelimit.protection.enabled --value=false --type=boolean
# notify_push connects from another container on the compose network.
occ config:system:set trusted_proxies 0 --value='172.16.0.0/12'
occ config:system:set trusted_proxies 1 --value='192.168.0.0/16'
occ config:system:set trusted_proxies 2 --value='10.0.0.0/8'
occ app:disable password_policy || true                  # allow simple test passwords
occ background:cron

echo "[bettersync] installing notify_push"
occ app:install notify_push || occ app:enable notify_push
# Point clients at the push server directly. `notify_push:setup` would also run
# a reverse-proxy self-test, which this setup deliberately does without.
occ config:app:set notify_push base_endpoint --value="${NOTIFY_PUSH_PUBLIC_URL:-http://localhost:7867}"

echo "[bettersync] creating users"
for entry in alice:Alice bob:Bob; do
    user="${entry%%:*}"
    OC_PASS="bettersync-$user-dev" occ user:add --password-from-env --display-name="${entry#*:}" "$user"
done

echo "[bettersync] seeding files for alice"
# Write through Nextcloud (occ files:*), not into the data directory: a user who
# never logged in has no home folder yet, so files:scan would see nothing.
home=/alice/files
for dir in Documents Photos Nested Nested/a Nested/a/b Nested/a/b/c Unicode \
           "Spaces and (parens)" "Empty folder"; do
    occ files:mkdir "$home/$dir"
done
put_text() { printf '%b' "$2" | occ files:put - "$home/$1"; }
put_random() {
    tmp=$(mktemp)
    head -c "$2" /dev/urandom > "$tmp"
    occ files:put "$tmp" "$home/$1"
    rm -f "$tmp"
}
put_text "Documents/readme.txt" 'Hello from the BetterSync test server.\n'
put_text "Documents/notes.md" '# Notes\n\n- one\n- two\n'
put_random "Photos/random-1MiB.bin" 1048576
put_random "Photos/odd-size.bin" 12345
put_text "Nested/a/b/c/deep.txt" 'deep\n'
put_text "Unicode/Žluťoučký kůň.txt" 'NFC name\n'
put_text "Unicode/📁 emoji.txt" 'emoji\n'
put_text "Spaces and (parens)/file name (1).txt" 'spaces\n'
occ files:list "$home"

touch /var/www/html/data/.bettersync-seeded
echo "[bettersync] done"

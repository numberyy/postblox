#!/usr/bin/env bash
# Test postblox against a real Dovecot server in a container (podman or
# docker). Everything it makes is removed at the end.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
engine="$(command -v podman || command -v docker)"
work="$(mktemp -d)"
container=""
cleanup() {
    [[ -z "$container" ]] || "$engine" rm --force "$container" >/dev/null
    rm -rf "$work"
}
trap cleanup EXIT

openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj /CN=localhost \
    -addext "subjectAltName=DNS:localhost,IP:127.0.0.1" \
    -keyout "$work/tls.key" -out "$work/tls.crt" 2>/dev/null
chmod 644 "$work/tls.key"

container="$("$engine" run --detach --publish 127.0.0.1::993 \
    --volume "$here/dovecot.conf:/etc/dovecot/dovecot.conf:ro,z" \
    --volume "$work:/certs:ro,z" \
    docker.io/dovecot/dovecot:2.3.21)"
address="$("$engine" port "$container" 993/tcp | head -1)"

export POSTBLOX_TEST_IMAP="$address" POSTBLOX_TEST_CERTS="$work"
for _ in $(seq 100); do
    if openssl s_client -connect "$address" </dev/null >/dev/null 2>&1; then
        cargo test --test mail_server --locked -- --ignored "$@"
        exit
    fi
    sleep 0.1
done
echo "the mail server did not start:" >&2
"$engine" logs "$container" >&2
exit 1

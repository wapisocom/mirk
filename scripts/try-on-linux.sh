#!/usr/bin/env bash
# Tries the Linux program and the installer as a person uses them: on old and new systems, and as
# a service that somebody sets up and opens over ssh.
#
# Only for a throwaway computer such as a GitHub runner. It creates a user, signs in to this
# computer over ssh and changes its services. Needs Docker, systemd and sudo without a password.
#
#   scripts/try-on-linux.sh <folder with mirk-<target>>
#
# Commands in '…' are for the other side of ssh.
# shellcheck disable=SC2015,SC2016,SC2029
set -euo pipefail

if [ "${CI:-}" != true ]; then
  echo "This changes users and services. It runs only where CI=true is set." >&2
  exit 2
fi

HERE="$(cd "$(dirname "$0")" && pwd)"
SET=/opt/mirk-try
WHO=mirktry
ADDRESS=http://127.0.0.1:7420

step() { printf '\n==> %s\n' "$*"; }
fail() { printf '\nFAILED: %s\n' "$*" >&2; exit 1; }
# has <text> <in what was said>
has() { case "$2" in *"$1"*) ;; *) printf '%s\n' "$2"; fail "not said: $1" ;; esac; }
# Tries for half a minute.
until_ok() { for _ in $(seq 1 60); do if "$@" >/dev/null 2>&1; then return 0; fi; sleep 0.5; done; return 1; }
answers() { case "$(curl -fsS "$ADDRESS/health")" in *'"app":"mirk"'*) ;; *) return 1 ;; esac; }
is_silent() { ! curl -s -o /dev/null "$ADDRESS/health"; }

step "Prepare what the installer would download"
sudo install -d "$SET" "$SET/dist" "$SET/bin"
sudo cp "$1"/mirk-* "$SET/dist/"
(cd "$SET/dist" && sha256sum mirk-* | sudo tee SHA256SUMS)
sudo cp "$HERE/install.sh" "$SET/"
# Stands in for curl in the installer: `-o <file> <address>` comes from the folder above.
sudo tee "$SET/bin/curl" >/dev/null <<'CURL'
#!/bin/sh
while [ $# -gt 1 ]; do
  if [ "$1" = -o ]; then out="$2"; shift; fi
  shift
done
exec cp "/opt/mirk-try/dist/${1##*/}" "$out"
CURL
sudo chmod 755 "$SET/bin/curl" "$SET/install.sh"
command -v shellcheck >/dev/null || { sudo apt-get update -q && sudo apt-get install -y -q shellcheck; }
shellcheck --severity=warning "$HERE"/*.sh
# The help only names commands, and runs none.
has "'mirk service install' afterwards" "$(bash "$HERE/install.sh" --help)"

step "Old and new systems"
cat > "$RUNNER_TEMP/in-container.sh" <<'IN'
set -eu
export PATH="/opt/mirk-try/bin:$PATH" MIRK_AUTO_INSTALL=0
bash /opt/mirk-try/install.sh
mirk daemon > /tmp/mirk.log 2>&1 &
for _ in $(seq 1 60); do
  if mirk session status a-chat > /tmp/status 2>&1; then break; fi
  sleep 0.5
done
grep -q '"state": "IDLE"' /tmp/status || { cat /tmp/status /tmp/mirk.log; exit 1; }
kill %1
wait %1
grep -q 'Mirk daemon stopped' /tmp/mirk.log
IN
images="ubuntu:20.04 ubuntu:22.04 ubuntu:24.04 debian:11 debian:12 debian:13 almalinux:8 almalinux:9 amazonlinux:2023 fedora:latest"
in_container() { docker run --rm --pull missing -v "$SET:$SET:ro" -v "$RUNNER_TEMP/in-container.sh:/run.sh:ro" "$1" bash /run.sh; }
jobs=()
for image in $images; do
  in_container "$image" > "$RUNNER_TEMP/${image/:/-}.log" 2>&1 &
  jobs+=("$!:$image")
done
bad=""
for job in "${jobs[@]}"; do
  image="${job#*:}"
  if wait "${job%%:*}"; then echo "ok   $image"; else bad="$bad $image"; echo "BAD  $image"; cat "$RUNNER_TEMP/${image/:/-}.log"; fi
done
[ -z "$bad" ] || fail "does not work on$bad"

step "A system that is too old is told why, and nothing is left behind"
said="$(docker run --rm -v "$SET:$SET:ro" amazonlinux:2 bash -c '
  PATH=/opt/mirk-try/bin:$PATH bash /opt/mirk-try/install.sh && echo INSTALLED
  ls -A /usr/local/bin | grep -q mirk && echo LEFTOVER; true' 2>&1)"
has "needs glibc 2.28" "$said"
has "Here: glibc 2.26" "$said"
case "$said" in *INSTALLED* | *LEFTOVER*) fail "$said" ;; esac

step "Somebody sets it up over ssh"
command -v sshd >/dev/null || [ -x /usr/sbin/sshd ] || { sudo apt-get update -q && sudo apt-get install -y -q openssh-server; }
sudo systemctl start ssh
sudo useradd --create-home --shell /bin/bash "$WHO"
key="$RUNNER_TEMP/try-key"
ssh-keygen -q -t ed25519 -N '' -f "$key"
sudo install -d -m 700 -o "$WHO" -g "$WHO" "/home/$WHO/.ssh"
sudo install -m 600 -o "$WHO" -g "$WHO" "$key.pub" "/home/$WHO/.ssh/authorized_keys"
options=(-i "$key" -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR -o BatchMode=yes)
there() { ssh "${options[@]}" "$WHO@127.0.0.1" "$@"; }
said="$(there 'PATH=/opt/mirk-try/bin:$PATH MIRK_AUTO_INSTALL=0 bash /opt/mirk-try/install.sh --service' 2>&1)" || fail "$said"
printf '%s\n' "$said"
has "Mirk runs in the background" "$said"
has "ssh -L 7421:127.0.0.1:7420 $WHO@127.0.0.1" "$said"
there cat .config/systemd/user/mirk.service
has "OOMPolicy=continue" "$(there 'XDG_RUNTIME_DIR=/run/user/$(id -u) systemctl --user show mirk')"
answers || fail "it does not answer"
case "$said" in
  *"sudo loginctl enable-linger $WHO"*)
    echo "(This system wants an administrator for what follows.)"
    sudo loginctl enable-linger "$WHO"
    ;;
esac

step "It goes on after signing out"
sleep 15
answers || fail "it ended with the sign-in"
has "Mirk runs in the background." "$(there .local/bin/mirk service status 2>&1)"

step "It is opened through ssh from another port"
ssh "${options[@]}" -N -L 7421:127.0.0.1:7420 "$WHO@127.0.0.1" &
tunnel=$!
until_ok curl -fsS http://localhost:7421/health || fail "no way through ssh"
has "<html" "$(curl -fsS http://localhost:7421/)"
# What a browser sends along. Only the user of Mirk gets the token, no matter who asks here.
token_at() { curl -fsS -H 'Sec-Fetch-Dest: script' "$1/app.js" | sed -n 's/.*EMBEDDED_TOKEN = "\([^"]*\)".*/\1/p'; }
token="$(token_at http://localhost:7421)"
[ -n "$token" ] || fail "the page does not know its user"
[ -z "$(token_at "$ADDRESS")" ] || fail "somebody else on this computer gets the token"
[ "$(curl -s -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $token" -H 'Origin: http://localhost:7421' http://localhost:7421/api/v1/threads)" = 200 ] || fail "the page cannot ask for the chats"
kill "$tunnel"

step "It comes back after a crash and with the computer"
sudo pkill -9 -u "$WHO" -x mirk
sleep 1
until_ok answers || fail "it did not come back after a crash"
uid="$(id -u "$WHO")"
sudo systemctl stop "user@$uid"
is_silent || fail "it should have ended"
sudo systemctl start "user@$uid"   # the same as at the start of the computer
until_ok answers || fail "it did not start by itself"

step "An update, a second start, and taking it away"
said="$(there 'PATH=/opt/mirk-try/bin:$PATH bash /opt/mirk-try/install.sh' 2>&1)" || fail "$said"
has "mirk service restart" "$said"
has "started again" "$(there .local/bin/mirk service restart 2>&1)"
has "already running" "$(there .local/bin/mirk daemon 2>&1 || true)"
has "already running at $ADDRESS" "$(there .local/bin/mirk daemon --bind 127.0.0.1:7470 2>&1 || true)"
there 'MIRK_ALLOWED_ROOTS=/data HTTPS_PROXY=http://me:secret@proxy:1 .local/bin/mirk service install' > "$RUNNER_TEMP/said" 2>&1 || fail "$(cat "$RUNNER_TEMP/said")"
has "HTTPS_PROXY holds a password" "$(cat "$RUNNER_TEMP/said")"
said="$(there .local/bin/mirk service install 2>&1)" || fail "$said"
has "MIRK_ALLOWED_ROOTS=/data" "$said"   # it keeps what was set before
case "$(there cat .config/systemd/user/mirk.service)" in *secret*) fail "a password is in the file" ;; esac
there 'mkdir -p other && cp .local/bin/mirk other/mirk'
has "now uses /home/$WHO/other/mirk" "$(there other/mirk service restart 2>&1)"
has "now uses /home/$WHO/.local/bin/mirk" "$(there .local/bin/mirk service restart 2>&1)"
has "ssh -L 7421" "$(there .local/bin/mirk 2>&1)"
has "Run this without sudo" "$(sudo "/home/$WHO/.local/bin/mirk" service install 2>&1 || true)"
has "already runs" "$(sudo cp "/home/$WHO/.local/bin/mirk" /usr/local/bin/mirk && sudo mirk service install 2>&1 || true)"
has "no longer runs" "$(there .local/bin/mirk service remove 2>&1)"
is_silent || fail "it still runs"
has "not set up" "$(there .local/bin/mirk service status 2>&1 || true)"

step "For the whole computer, as root"
# As v0.11.0 has left it, with a link that somebody made so that the command is found.
sudo install -d /root/.local/bin
sudo mv /usr/local/bin/mirk /root/.local/bin/mirk
sudo ln -s /root/.local/bin/mirk /usr/local/bin/mirk
said="$(sudo env "PATH=$SET/bin:$PATH" MIRK_AUTO_INSTALL=0 bash "$SET/install.sh" --service 2>&1)" || fail "$said"
printf '%s\n' "$said"
has "starts with this computer" "$said"
has "ssh -L 7421:127.0.0.1:7420 $(id -un)@" "$said"
[ "$(sudo readlink -f /root/.local/bin/mirk)" = /usr/local/bin/mirk ] || fail "root's program belongs in /usr/local/bin"
cat /etc/systemd/system/mirk.service
answers || fail "it does not answer"
systemctl is-enabled mirk
has "127.0.0.1:7460" "$(sudo mirk service install --bind 127.0.0.1:7460 2>&1)"
curl -fsS http://127.0.0.1:7460/health
[ -n "$(token_at http://127.0.0.1:7460)" ] || fail "the page does not know who set it up with sudo"
[ -z "$(ssh "${options[@]}" "$WHO@127.0.0.1" "$(declare -f token_at); token_at http://127.0.0.1:7460")" ] || fail "somebody else gets root's token"
has "already running at http://127.0.0.1:7460" "$(sudo mirk daemon 2>&1 || true)"
has "127.0.0.1:7460" "$(sudo mirk service install 2>&1)"   # it keeps the address
has "no longer runs" "$(sudo mirk service remove 2>&1)"
[ ! -e /etc/systemd/system/mirk.service ] || fail "the file is still there"

step "Everything works"

#!/usr/bin/env bash
# Tries the Linux program and the installer as a person uses them: on old and new systems, as a
# service that somebody sets up and opens over ssh, and in a browser with a password.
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
fail() { printf '\nFAILED: %s\n' "$*" >&2; [ -z "${PAGE:-}" ] || explain >&2 || true; exit 1; }
# What one has to know when the page in the browser does not do what it should.
explain() {
  printf '\n--- said last\n%s\n' "${said:-}" | sed 's/Password: .*/Password: (left out)/'
  printf '\n--- ports\n'; sudo ss -ltnp
  printf '\n--- the last look at the certificate\n'; head -n 30 "$RUNNER_TEMP/tls"
  for port in 443 8443; do
    printf '\n--- port %s now\n' "$port"; openssl s_client -connect "127.0.0.1:$port" </dev/null 2>&1 | head -n 30
  done
  printf '\n--- Mirk\n'; sudo journalctl -u mirk --no-pager | tail -n 40
  printf '\n--- Pebble\n'; docker logs pebble 2>&1 | tail -n 40
}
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
has "here already, as $WHO" "$(sudo env "SUDO_USER=$WHO" mirk service install 2>&1 || true)"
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
has "Mirk runs as root here" "$(there .local/bin/mirk service status 2>&1 || true)"
has "no longer runs" "$(sudo mirk service remove 2>&1)"
[ ! -e /etc/systemd/system/mirk.service ] || fail "the file is still there"

step "In any browser, with a password"
# Pebble is Let's Encrypt for tests. It looks at the real ports 443 and 80 of this computer.
command -v nginx >/dev/null || { sudo apt-get update -q && sudo apt-get install -y -q nginx; }
command -v apache2 >/dev/null || { sudo apt-get update -q && sudo apt-get install -y -q apache2; }
sudo systemctl stop nginx apache2
mkdir "$RUNNER_TEMP/pebble"
cat > "$RUNNER_TEMP/pebble/pebble.json" <<'JSON'
{"pebble": {"listenAddress": "127.0.0.1:14000", "managementListenAddress": "127.0.0.1:15000",
  "certificate": "test/certs/localhost/cert.pem", "privateKey": "test/certs/localhost/key.pem",
  "httpPort": 80, "tlsPort": 443, "ocspResponderURL": "", "externalAccountBindingRequired": false,
  "retryAfter": {"authz": 1, "order": 1},
  "profiles": {"shortlived": {"description": "Six days", "validityPeriod": 518400}}}}
JSON
docker run -d --name pebble --network host -e PEBBLE_VA_NOSLEEP=1 -v "$RUNNER_TEMP/pebble:/try:ro" \
  ghcr.io/letsencrypt/pebble:latest -config /try/pebble.json
# It has a certificate of its own, which this computer has to know.
docker cp pebble:/test/certs/pebble.minica.pem "$RUNNER_TEMP/pebble/ca.pem"
sudo install -m 644 "$RUNNER_TEMP/pebble/ca.pem" /usr/local/share/ca-certificates/pebble.crt
sudo update-ca-certificates
DIRECTORY=https://127.0.0.1:14000/dir
until_ok curl -fsS "$DIRECTORY" || { docker logs pebble; fail "Pebble does not answer"; }

PAGE=https://127.0.0.1
JAR="$RUNNER_TEMP/jar"
KEY=""
# Answers from a terminal, after the question is there. <answer> <command>
typed() { timeout 100 script -qefc "$2" /dev/null < <(sleep 10; printf '%s\n' "$1"; sleep 90) | tr -d '\r'; }
password_in() { sed -n 's/^ *Password: \([^ ]*\).*/\1/p' <<< "$1"; }
code() { curl -sk -o /dev/null -w '%{http_code}' --max-time 20 "$@"; }
is_open() { [ "$(code "$PAGE/sign-in")" = 200 ]; }
may_use_it() { [ "$(code -b "$JAR" -H "Authorization: Bearer $KEY" "$PAGE/api/v1/threads")" = 200 ]; }
# As the form does it. Keeps what the browser gets.
signs_in() {
  rm -f "$JAR"
  KEY="$(curl -sk -c "$JAR" -H "Origin: $PAGE" --data-urlencode name=mirk --data-urlencode "password=$1" "$PAGE/sign-in" | sed -n 's/.*data-key="\([^"]*\)".*/\1/p')"
  [ -n "$KEY" ] && may_use_it
}
issuer() {
  openssl s_client -connect "${PAGE#https://}$1" </dev/null >"$RUNNER_TEMP/tls" 2>&1 || true
  openssl x509 -noout -issuer -fingerprint <"$RUNNER_TEMP/tls"
}

# With the real Let's Encrypt, and nobody there to agree to its terms.
said="$(sudo env "PATH=$SET/bin:$PATH" MIRK_AUTO_INSTALL=0 bash "$SET/install.sh" --web 2>&1 </dev/null || true)"
printf '%s\n' "$said"
has "Mirk runs in the background" "$said"
case "$said" in *"web on --agree"* | *"has no address on the internet"*) ;; *) fail "it does not say what is left to do" ;; esac
has "The page is closed" "$(sudo mirk web status 2>&1)"

said="$(typed n "sudo mirk web on 127.0.0.1 --directory $DIRECTORY" || true)"
has "Whoever has the password controls this whole server." "$said"
has "Nothing was changed" "$said"
said="$(typed y "sudo mirk web on 127.0.0.1 --directory $DIRECTORY" || true)"
has "Mirk is open." "$said"
grep -q "^ *$PAGE\$" <<< "$said" || fail "the page is not on the usual port"
password="$(password_in "$said")"
[ -n "$password" ] || fail "it shows no password"
has Pebble "$(issuer :443)"
is_open || fail "no page for the password"
has "Sign in to Mirk" "$(curl -sk "$PAGE/")"
[ "$(code "$PAGE/app.js")" = 401 ] || fail "strangers get the files of the page"
[ "$(code "$PAGE/api/v1/threads")" = 401 ] || fail "strangers can ask for the chats"
has "https://127.0.0.1" "$(curl -s -o /dev/null -w '%{redirect_url}' http://127.0.0.1/)"
signs_in "wrong-wrong-wrong" && fail "a wrong password is taken"
signs_in "$password" || fail "the password does not work"
has "Signed in:" "$(sudo mirk web status 2>&1)"
has "is open already" "$(sudo mirk web on --directory "$DIRECTORY" 2>&1)"
has "only shown in a terminal" "$(sudo mirk web password 2>&1 || true)"
may_use_it || fail "a password that nobody has seen was made"

before="$(issuer :443)"
sudo mirk service restart
until_ok is_open || fail "the page is not there after the restart"
may_use_it || fail "the restart has signed everybody out"
[ "$(issuer :443)" = "$before" ] || fail "every start gets a new certificate"

said="$(typed "" "sudo mirk web password" || true)"
may_use_it && fail "the new password has signed nobody out"
signs_in "$password" && fail "the old password still works"
password="$(password_in "$said")"
signs_in "$password" || fail "the new password does not work: $said"
has "The page is closed" "$(sudo mirk web off 2>&1)"
is_open && fail "the page is still open"
answers || fail "Mirk itself has ended too"

step "It is open whenever it says so"
for round in $(seq 1 12); do
  sudo rm /root/.mirk/web/certificate-127.0.0.1.pem
  said="$(sudo mirk web on 127.0.0.1 --agree --directory "$DIRECTORY" 2>&1)" || fail "round $round: $said"
  grep -q "^ *$PAGE\$" <<< "$said" || fail "round $round: the page is not on the usual port"
  has Pebble "$(issuer :443)"
  is_open || fail "round $round: no page"
  has "The page is closed" "$(sudo mirk web off 2>&1)"
done

step "Next to other web servers, which keep their ports"
sudo python3 -m http.server 443 --bind 0.0.0.0 --directory /opt >/dev/null 2>&1 &
sudo systemctl start apache2
until_ok curl -fsS http://127.0.0.1/ || fail "Apache does not run"
until_ok curl -fsS http://127.0.0.1:443/ || fail "nobody has port 443"
sudo rm /root/.mirk/web/certificate-127.0.0.1.pem   # so that the proof has to go through Apache
site="$(sudo ls -lAR /var/www/html)"
PAGE=https://127.0.0.1:8443
said="$(sudo mirk web on 127.0.0.1 --agree --directory "$DIRECTORY" 2>&1)" || { docker logs pebble | tail -40; fail "$said"; }
printf '%s\n' "$said"
has "$PAGE" "$said"
signs_in "$password" || fail "the password from before does not work at the other port"
# A new certificate while the other web server does not run: it gets its port back afterwards.
sudo systemctl stop apache2
sudo rm /root/.mirk/web/certificate-127.0.0.1.pem
sudo mirk service restart
said="$(sudo mirk web on 127.0.0.1 --agree --directory "$DIRECTORY" 2>&1)" || { docker logs pebble | tail -40; fail "$said"; }
until_ok is_open || fail "it gets no certificate while Apache does not run"
# And one through nginx.
sudo systemctl start nginx
curl -fsS http://127.0.0.1/ >/dev/null || fail "Mirk has kept the port of the website"
sudo rm /root/.mirk/web/certificate-127.0.0.1.pem
sudo mirk service restart
until_ok is_open || { sudo journalctl -u mirk --no-pager | tail -40; fail "it gets no certificate through nginx"; }
may_use_it || fail "the sign-in is gone"
[ "$(sudo ls -lAR /var/www/html | sed 's/[A-Z][a-z][a-z] .*:.. //')" = "$(sed 's/[A-Z][a-z][a-z] .*:.. //' <<< "$site")" ] || fail "something was left in the folder of the website"
curl -fsS http://127.0.0.1/ >/dev/null || fail "the website is gone"
has "$PAGE is closed too" "$(sudo mirk service remove 2>&1)"
is_open && fail "the page is still open"

step "Somebody who may not open the ports is told how"
sudo systemctl stop nginx
sudo pkill -f '[h]ttp.server 443'
there 'MIRK_AUTO_INSTALL=0 .local/bin/mirk service install' >/dev/null
has "ip_unprivileged_port_start=80" "$(there ".local/bin/mirk web on 127.0.0.1 --agree --directory $DIRECTORY" 2>&1 || true)"
has "no longer runs" "$(there .local/bin/mirk service remove 2>&1)"
docker rm -f pebble >/dev/null

step "Everything works"

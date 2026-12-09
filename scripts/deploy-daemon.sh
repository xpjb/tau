#!/usr/bin/env bash
# Deploy the isolated Tau 2 daemon without touching stable Tau.
set -euo pipefail

export HOME="${HOME:-/root}"
export PATH="/root/.cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:${PATH:-}"

root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"
[[ $# == 0 ]] || { echo "Usage: $0" >&2; exit 2; }
if grep -Fq '/tau2-beta.service' /proc/$$/cgroup; then
    echo 'Moving daemon build and deployment outside tau2-beta.service.'
    echo 'The current Tau connection will reset during restart; issue no further commands until reconnect.'
    exec systemd-run --quiet --scope --collect --same-dir --expand-environment=no "$root/scripts/deploy-daemon.sh"
fi
[[ $EUID == 0 ]] || { echo 'Daemon deployment requires root.' >&2; exit 1; }
[[ $(git branch --show-current) == master ]] || { echo 'Run from the master worktree.' >&2; exit 1; }
[[ -z $(git status --porcelain) ]] || { echo 'Commit or reconcile local changes first.' >&2; exit 1; }
head=$(git rev-parse HEAD)
remote=$(git ls-remote origin refs/heads/master | cut -f1)
[[ "$head" == "$remote" ]] || { echo 'Deploy only a published origin/master commit.' >&2; exit 1; }
read -r version protocol _ < <(python3 scripts/beta-release.py meta)
mkdir -p "${XDG_CACHE_HOME:-$HOME/.cache}" dist
exec 9>"${XDG_CACHE_HOME:-$HOME/.cache}/tau-daemon-deploy.lock"
flock -n 9 || { echo 'Another Tau daemon deployment owns the lock.' >&2; exit 1; }
export CARGO_BUILD_JOBS=1 RAYON_NUM_THREADS=1 CARGO_NET_OFFLINE=${CARGO_NET_OFFLINE:-true}
unset CARGO_TARGET_DIR
stable_before=$(systemctl show tau.service -p MainPID -p ActiveState -p ExecMainStartTimestampMonotonic; sha256sum /usr/local/bin/taud)
start=$SECONDS
printf '[daemon] build Tau %s / protocol %s\n' "$version" "$protocol"
/usr/local/bin/cargo build --release --locked -p taud
binary="$root/target/release/taud"
artifact="$root/dist/Tau-Beta-$version-taud"
install -m 0700 "$binary" "$artifact"
sha256sum "$artifact" > "$artifact.sha256"
printf '[daemon] build complete in %dm%02ds\n' "$(((SECONDS-start)/60))" "$(((SECONDS-start)%60))"

install -d -m 0700 /var/lib/tau2-beta /root/.local/share/tau2-beta/outbox /root/.local/share/tau2-beta/uploads
install -d -m 0755 /usr/local/lib/tau2-beta
if [[ -f /etc/tau2-beta.env ]]; then
    python3 - <<'PY'
import os
from pathlib import Path
path = Path('/etc/tau2-beta.env')
kept = [line for line in path.read_text().splitlines() if not line.startswith('TAU_TOKEN=')]
if kept:
    temporary = path.with_suffix('.env.new')
    temporary.write_text('\n'.join(kept) + '\n')
    os.chmod(temporary, 0o600)
    os.replace(temporary, path)
else:
    path.unlink()
PY
fi
v4=$(tailscale ip -4)
v6=$(tailscale ip -6)
read -r bind4 bind6 < <(V4="$v4" V6="$v6" python3 - <<'PY'
import ipaddress, json, os, subprocess
v4 = str(ipaddress.IPv4Address(os.environ['V4']))
v6 = str(ipaddress.IPv6Address(os.environ['V6']))
local = {address['local'] for interface in json.loads(subprocess.check_output(['ip', '-j', 'address'])) for address in interface.get('addr_info', [])}
print(v4 if v4 in local else '127.0.0.1', v6 if v6 in local else '::1')
PY
)
install -d -m 0755 /etc/systemd/system/tau2-beta.service.d
printf '[Service]\nEnvironment=TAU_BIND=%s:8789\nEnvironment=TAU_BIND_V6=[%s]:8789\n' "$bind4" "$bind6" > /etc/systemd/system/tau2-beta.service.d/native-bind.conf.new
chmod 0644 /etc/systemd/system/tau2-beta.service.d/native-bind.conf.new
mv /etc/systemd/system/tau2-beta.service.d/native-bind.conf.new /etc/systemd/system/tau2-beta.service.d/native-bind.conf
systemctl stop tau2-beta.service
install -m 0755 "$artifact" /usr/local/lib/tau2-beta/taud.new
mv -f /usr/local/lib/tau2-beta/taud.new /usr/local/lib/tau2-beta/taud
install -m 0644 "$root/assets/tau2-beta.service" /etc/systemd/system/tau2-beta.service
systemctl daemon-reload
systemctl enable tau2-beta.service
systemctl restart tau2-beta.service
health=
for _ in $(seq 1 600); do
    if health=$("$artifact" --probe "$bind4:8789" 2>/dev/null); then break; fi
    sleep 0.1
done
HEALTH="$health" VERSION="$version" PROTOCOL="$protocol" python3 - <<'PY'
import json, os
health = json.loads(os.environ['HEALTH'])
assert health['version'] == os.environ['VERSION']
assert health['protocolVersion'] == int(os.environ['PROTOCOL'])
PY
pid=$(systemctl show tau2-beta.service -p MainPID --value)
cmp -s "$artifact" "/proc/$pid/exe" || { echo 'Running daemon binary does not match the release artifact.' >&2; exit 1; }
tailscale serve --http=8789 off >/dev/null 2>&1 || true
stable_after=$(systemctl show tau.service -p MainPID -p ActiveState -p ExecMainStartTimestampMonotonic; sha256sum /usr/local/bin/taud)
[[ "$stable_after" == "$stable_before" ]] || { echo 'Stable Tau identity changed during deployment.' >&2; exit 1; }
systemctl --no-pager --full status tau2-beta.service | sed -n '1,12p'
name=$(tailscale status --json | python3 -c 'import json,sys; print(json.load(sys.stdin)["Self"]["DNSName"].rstrip("."))')
echo "Tau QUIC daemon $version / protocol $protocol deployed at quic://$name:8789."
echo 'Stable Tau was not modified.'

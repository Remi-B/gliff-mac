#!/usr/bin/env python3
"""Live SSH multi-hop checks (task 12) behind scripts/live-multihop-check.sh.

Topology (everything is throwaway and removed by `teardown`):

    this Mac --ProxyJump--> gliff-mh-a (container, user alpha, 127.0.0.1:22201)
                      \\--> gliff-mh-b (container, user beta,  127.0.0.1:22202,
                                         reached from a as gliff-mh-b:22202)
                       \\-> sshd of HOST (user USER, port 22) -> gliff-server

Route `one` is Mac -> b -> destination; route `two` is Mac -> a -> b -> destination.
Bastion a may only open b, bastion b may only open the destination, so the
destination is unreachable unless every hop is used. Each hop has its own
user, port, identity and host key. Keys live under the state directory (outside
the repository) and are never printed.

The session runs through the app's bridge (`display_probe`, built with the
`test-ssh-config` feature) with a private user SSH config (GLIFF_SSH_CONFIG);
the routes under test use only the harness SSH config and known hosts.
"""
from datetime import datetime
import hashlib
import json
import os
import platform
import re
import shlex
import shutil
import subprocess
import sys
import time
import uuid
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
OUT = ROOT / "build" / "live-multihop"
LOCK = ROOT.parent / ".omarchy-lock"
BASTIONS = {  # letter -> (user, published port, PermitOpen target)
    "a": ("alpha", 22201, "gliff-mh-b:22202"),  # the Docker network alias of bastion b
    "b": ("beta", 22202, None),  # filled in with the destination
}
DIAGNOSTIC = {"app-direct-relaunch"}  # only run when named
DEST_PORT = 22  # the destination is HOST's own sshd; its firewall only admits 22
# Default Cargo checks also build this example, without the test hook.
PROBE_TARGET = ROOT / "target" / "live-multihop"
PROBE = PROBE_TARGET / "debug" / "examples" / "display_probe"
CARGO_ENV = {**os.environ, "PATH": "/opt/homebrew/opt/rustup/bin:" + os.environ["PATH"]}
OWNER_MARK = "gliff-multihop-state v1"
KNOWN_SECRETS = []  # extra strings redact() hides (identity paths, host names)


def state_dir():
    """The harness's own directory: always a child named gliff-multihop of an absolute base."""
    base = os.environ.get("GLIFF_MULTIHOP_DIR")
    if base is None:
        return Path.home() / ".cache" / "gliff-multihop"
    if not base or not os.path.isabs(base):
        sys.exit("error: GLIFF_MULTIHOP_DIR must be an absolute path (the state goes to its gliff-multihop child)")
    if re.search(r'["\\\x00-\x1f\x7f]', base):
        sys.exit("error: GLIFF_MULTIHOP_DIR contains characters unsupported by the SSH config")
    return Path(base) / "gliff-multihop"


STATE = state_dir()


def redact(text, needles=None):
    """Remove harness paths and credentials from text destined for a report."""
    text = str(text)
    for secret in sorted(credential_needles() if needles is None else needles, key=len, reverse=True):
        text = text.replace(secret, "<redacted>")
    return re.sub(r"-----BEGIN [^\n]*PRIVATE KEY-----.*?(?:-----END [^\n]*PRIVATE KEY-----|$)",
                  "<redacted>", text, flags=re.S)


def die(message):
    sys.exit(f"error: {redact(message)}")


def run(cmd, check=True, timeout=120, input=None, env=None):
    result = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout, input=input, env=env)
    if check and result.returncode:
        # Commands and stderr may contain identifiers or credentials.
        die(f"{Path(str(cmd[0])).name} failed (exit {result.returncode})")
    return result


class Host:
    def __init__(self, host, user, identity):
        self.host, self.user, self.identity = host, user, identity
        KNOWN_SECRETS.extend([identity, str(Path(identity).expanduser()), host])
        self.home = f"/home/{user}"
        self.dir = f"{self.home}/.cache/gliff-multihop"

    def ssh(self, script, check=True, timeout=60):
        # AddressFamily=inet: ConnectTimeout otherwise waits on unreachable IPv6.
        # Helper calls use the Mac user's normal key; they are not under test.
        return run(
            ["/usr/bin/ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "-o", "AddressFamily=inet",
             "-o", "StrictHostKeyChecking=yes", "-o", "UpdateHostKeys=no", "-i", self.identity, f"{self.user}@{self.host}",
             'export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}";'
             'export HYPRLAND_INSTANCE_SIGNATURE="$(ls -t "$XDG_RUNTIME_DIR/hypr" | head -1)";' + script],
            check=check, timeout=timeout)

    def sha(self):
        return (ROOT / "upstream-revision").read_text().strip()

    def server(self):
        return f"{self.home}/.cache/gliff-mac-live/gliff-server-{self.sha()}.bin"


# ---------------------------------------------------------------- state files

def keypath(name):
    return STATE / name


def pub(name):
    return (STATE / f"{name}.pub").read_text().split()[:2]


def write_state(path, text, mode=0o600):
    path.write_text(text)
    path.chmod(mode)


def topology():
    path = STATE / "topology.json"
    if path.is_symlink():
        raise ValueError("unexpected topology symlink")
    return json.loads(path.read_text())


def container_id(letter):
    return topology()["containers"][letter]["id"]


def owner_id():
    """Read the run ID only from a marker in the harness's real state directory."""
    marker = STATE / ".owner"
    if not STATE.is_dir() or STATE.is_symlink() or not marker.is_file() or marker.is_symlink():
        return None
    match = re.fullmatch(re.escape(OWNER_MARK) + r" ([0-9a-f]{32})\n", marker.read_text())
    return match[1] if match else None


def save_topology(topo):
    pending = STATE / "topology.tmp"
    write_state(pending, json.dumps(topo))
    pending.replace(STATE / "topology.json")


def dest_ip(host):
    ip = host.ssh("ip -4 -o route get 1.1.1.1 | sed -n 's/.* src \\([0-9.]*\\).*/\\1/p'").stdout.strip()
    if not re.fullmatch(r"\d+\.\d+\.\d+\.\d+", ip):
        die(f"cannot determine the destination's IPv4 address: {ip!r}")
    return ip


def known_hosts(skip=(), changed=()):
    """known_hosts content: one entry per hop, minus `skip`, with a foreign key for `changed`."""
    entries = {
        "a": ("[127.0.0.1]:22201", "bastion-a"),
        "b": ("[127.0.0.1]:22202", "bastion-b"),
        "binner": ("[gliff-mh-b]:22202", "bastion-b"),
        "dest": (topology()["dest_ip"], "dest-host"),
    }
    groups = {"a": ["a"], "b": ["b", "binner"], "dest": ["dest"]}
    lines = []
    for group, names in groups.items():
        if group in skip:
            continue
        for name in names:
            label, key = entries[name]
            material = pub("other-host") if group in changed else pub(key)
            lines.append(f"{label} {material[0]} {material[1]}")
    return "\n".join(lines) + "\n"


def config(known, keys=None, agent="none"):
    """The private user SSH config: aliases with distinct host/user/port/identity per hop.

    keys: identity per hop ("a", "b", "dest") or None for OpenSSH's IdentityFile none."""
    keys = {"a": "key-a", "b": "key-b", "dest": "key-dest", **(keys or {})}

    def ident(hop):
        file = f'"{keypath(keys[hop])}"' if keys[hop] else "none"
        return f"  IdentityFile {file}\n"

    t = topology()
    ip, user = t["dest_ip"], t["user"]
    agent_only = not any(keys.values())
    return (
        f"Host mh-a\n  HostName 127.0.0.1\n  Port 22201\n  User alpha\n{ident('a')}"
        f"Host mh-b\n  HostName 127.0.0.1\n  Port 22202\n  User beta\n{ident('b')}"
        f"Host mh-b-via-a\n  HostName gliff-mh-b\n  Port 22202\n  User beta\n{ident('b')}  ProxyJump mh-a\n"
        f"Host mh-dest-1\n  HostName {ip}\n  Port {DEST_PORT}\n  User {user}\n{ident('dest')}  ProxyJump mh-b\n"
        f"Host mh-dest-2\n  HostName {ip}\n  Port {DEST_PORT}\n  User {user}\n{ident('dest')}  ProxyJump mh-b-via-a\n"
        f"Host mh-direct\n  HostName {ip}\n  Port {DEST_PORT}\n  User {user}\n{ident('dest')}"
        f"Host mh-dest-via-a-only\n  HostName {ip}\n  Port {DEST_PORT}\n  User {user}\n{ident('dest')}  ProxyJump mh-a\n"
        f"Host *\n  IdentitiesOnly {'no' if agent_only and agent != 'none' else 'yes'}\n"
        f'  IdentityAgent "{agent}"\n  UserKnownHostsFile "{known}"\n  GlobalKnownHostsFile /dev/null\n'
        "  CheckHostIP no\n  UpdateHostKeys no\n  VerifyHostKeyDNS no\n"
    )


def variants():
    """(name -> config path, name -> known_hosts file the variant uses); rewritten on every run."""
    kh = {}
    for name, kwargs in {
        "base": {}, "unknown-a": {"skip": ("a",)}, "unknown-b": {"skip": ("b",)},
        "unknown-dest": {"skip": ("dest",)}, "changed-a": {"changed": ("a",)},
        "changed-b": {"changed": ("b",)}, "changed-dest": {"changed": ("dest",)},
    }.items():
        kh[name] = STATE / f"known_hosts.{name}"
        write_state(kh[name], known_hosts(**kwargs))
    sock = STATE / "agent.sock"
    none = {"a": None, "b": None, "dest": None}
    out = {
        "base": (kh["base"], config(kh["base"])),
        "agent": (kh["base"], config(kh["base"], none, agent=str(sock))),
        "no-agent": (kh["base"], config(kh["base"], none, agent=str(STATE / "no-such-agent.sock"))),
        "rejected-a": (kh["base"], config(kh["base"], {"a": "key-wrong"})),
        "rejected-b": (kh["base"], config(kh["base"], {"b": "key-wrong"})),
        "rejected-dest": (kh["base"], config(kh["base"], {"dest": "key-wrong"})),
    }
    for name in ("unknown-a", "unknown-b", "unknown-dest", "changed-a", "changed-b", "changed-dest"):
        out[name] = (kh[name], config(kh[name]))
    paths, used = {}, {}
    for name, (known_file, text) in out.items():
        paths[name] = STATE / f"config.{name}"
        used[name] = known_file
        write_state(paths[name], text)
    return paths, used


def check_configs(paths, known_files):
    """Check the effective identity, agent and known-hosts policy of each route."""
    aliases = ("mh-a", "mh-b", "mh-b-via-a", "mh-dest-1", "mh-dest-2", "mh-direct", "mh-dest-via-a-only")
    for name, path in paths.items():
        policy = STATE / "config.inspect"
        write_state(policy, f'Include "{path}"\nHost *\nInclude /etc/ssh/ssh_config\n')
        agent = {"agent": STATE / "agent.sock", "no-agent": STATE / "no-such-agent.sock"}.get(name)
        for alias in aliases:
            out = run(["/usr/bin/ssh", "-G", "-F", str(policy), alias]).stdout
            fields = {}
            for line in out.splitlines():
                field, _, value = line.partition(" ")
                fields.setdefault(field, []).append(value)
            identities = fields.get("identityfile", [])
            valid_identity = (identities == ["none"] if agent else
                              len(identities) == 1 and Path(identities[0]).parent == STATE)
            if (not valid_identity
                    or fields.get("identityagent") != [str(agent) if agent else "none"]
                    or fields.get("identitiesonly") != ["no" if agent else "yes"]
                    or fields.get("userknownhostsfile") != [str(known_files[name])]):
                die(f"unexpected SSH identity or host key configuration for {name}/{alias}")


# ----------------------------------------------------------------- setup/teardown

DOCKERFILE = r"""FROM alpine:3.22
RUN apk add --no-cache openssh iptables && mkdir -p /etc/ssh/authorized && printf '%s\n' \
 '#!/bin/sh' 'set -e' \
 'id "$HOPUSER" >/dev/null 2>&1 || adduser -D -s /bin/sh "$HOPUSER"; echo "$HOPUSER:*" | chpasswd -e; ssh-keygen -A' \
 'printf "%s\n" "Port $HOPPORT" "HostKey /etc/ssh/ssh_host_ed25519_key" "PasswordAuthentication no" \
"KbdInteractiveAuthentication no" "PubkeyAuthentication yes" "AuthorizedKeysFile /etc/ssh/authorized/%u" \
"AllowUsers $HOPUSER" "StrictModes no" "AllowTcpForwarding yes" "PermitOpen $PERMITOPEN" "PermitTTY no" "X11Forwarding no" \
"LogLevel VERBOSE" > /etc/ssh/sshd_config' \
 'exec /usr/sbin/sshd -D -e -f /etc/ssh/sshd_config' > /entry.sh && chmod +x /entry.sh
ENTRYPOINT ["/entry.sh"]
"""

LABEL = "gliff-multihop.run"


def block_dest(host_ip, mode):
    """Black-hole (DROP) or refuse (RESET) the destination's port 22 inside bastion b."""
    target = {"DROP": ["-j", "DROP"], "RESET": ["-j", "REJECT", "--reject-with", "tcp-reset"]}[mode]
    run(["docker", "exec", container_id("b"), "iptables", "-I", "OUTPUT", "-d", host_ip, "-p", "tcp",
         "--dport", str(DEST_PORT), *target])


def unblock_dest(host_ip):
    for rule in (["-j", "DROP"], ["-j", "REJECT", "--reject-with", "tcp-reset"]):
        for _ in range(3):  # remove every rule this harness inserted
            if run(["docker", "exec", container_id("b"), "iptables", "-D", "OUTPUT", "-d", host_ip, "-p", "tcp",
                    "--dport", str(DEST_PORT), *rule], check=False).returncode:
                break


def remove_docker(kind, ident, run_id):
    """Remove the saved object only after verifying its exact ID and run label."""
    fmt = '{{.Id}} {{index .Labels "%s"}}' if kind == "network" else '{{.Id}} {{index .Config.Labels "%s"}}'
    prefix = ["docker", kind]
    result = run([*prefix, "inspect", "-f", fmt % LABEL, ident], check=False)
    if result.returncode:
        # A retry can encounter objects already removed. A failed listing is not absence.
        args = ["-a"] if kind in ("container", "image") else []
        rows = run([*prefix, "ls", *args, "--no-trunc", "--format", "{{.ID}}"], check=False)
        return rows.returncode == 0 and ident.removeprefix("sha256:") not in {
            value.removeprefix("sha256:") for value in rows.stdout.split()
        }
    if result.stdout.split() != [ident, run_id]:
        return False
    args = ["-f"] if kind == "container" else []
    return run([*prefix, "rm", *args, ident], check=False).returncode == 0


def authorized_script(line, add):
    # Compare full lines and preserve the bytes of all other entries. Rewrite in the
    # same directory so a failed cleanup can never truncate the authorization file.
    script = r"""
from pathlib import Path
import os
import stat
import sys
import tempfile

path = Path.home() / ".ssh" / "authorized_keys"
key = sys.argv[1].encode()
add = sys.argv[2] == "add"
if path.parent.is_symlink() or path.is_symlink():
    sys.exit(1)
try:
    mode = stat.S_IMODE(path.stat().st_mode)
    original = path.read_bytes()
except FileNotFoundError:
    if not add:
        sys.exit(0)
    path.parent.mkdir(mode=0o700, exist_ok=True)
    mode, original = 0o600, b""
lines = original.splitlines(keepends=True)
matches = [line for line in lines if line.rstrip(b"\r\n") == key]
if add and not matches:
    updated = key + b"\n" + original
elif not add and matches:
    updated = b"".join(line for line in lines if line.rstrip(b"\r\n") != key)
else:
    sys.exit(0)
with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as file:
    temporary = Path(file.name)
    try:
        os.fchmod(file.fileno(), mode)
        file.write(updated)
        file.close()
        if (path.exists() and path.read_bytes() != original) or (original and not path.exists()):
            sys.exit(1)
        temporary.replace(path)
    finally:
        temporary.unlink(missing_ok=True)
"""
    return shlex.join(["python3", "-c", script, line, "add" if add else "remove"])


def setup(host):
    if len(os.fsencode(STATE / "agent.sock")) >= 104:
        die("the agent socket path is too long; use a shorter GLIFF_MULTIHOP_DIR")
    if STATE.exists() or STATE.is_symlink():
        die("the harness state exists already (run teardown first); refusing to reuse or overwrite it")
    run_id = uuid.uuid4().hex
    tag = run_id[:8]
    STATE.mkdir(parents=True, mode=0o700)
    write_state(STATE / ".owner", f"{OWNER_MARK} {run_id}\n")
    OUT.mkdir(parents=True, exist_ok=True)
    labels = ["--label", f"{LABEL}={run_id}"]
    names = {letter: f"gliff-mh-{letter}-{tag}" for letter in BASTIONS}
    network = f"gliff-mh-net-{tag}"
    for name in ("key-a", "key-b", "key-dest", "key-wrong", "other-host"):
        run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-C", f"gliff-multihop-{name}", "-f", str(keypath(name))])
    ip = dest_ip(host)
    topo = {"run_id": run_id, "dest_ip": ip, "user": host.user, "host": host.host,
            "containers": {}}
    save_topology(topo)
    # The destination is HOST's own sshd (its firewall only admits port 22, and sudo is not
    # used). The throwaway key-dest is authorized with one exact line, recorded so that
    # `teardown` removes that line and nothing else.
    line = " ".join(pub("key-dest")) + f" gliff-multihop-{run_id}"
    topo["authorized"] = line
    save_topology(topo)
    host.ssh(authorized_script(line, add=True))
    # Pin the destination's host key through the authenticated helper session (not by an
    # unauthenticated ssh-keyscan): sshd's own key file, world readable.
    key = host.ssh("cat /etc/ssh/ssh_host_ed25519_key.pub").stdout.split()
    if len(key) < 2 or key[0] != "ssh-ed25519":
        die("cannot read the destination's ed25519 host key")
    write_state(STATE / "dest-host.pub", f"{key[0]} {key[1]}\n", 0o644)
    # Bastions: one container each, on a user network, with a published port.
    topo["image"] = run(["docker", "build", "-q", *labels, "-"], input=DOCKERFILE).stdout.strip()
    save_topology(topo)
    topo["network"] = run(["docker", "network", "create", *labels, network]).stdout.strip()
    save_topology(topo)
    for letter, (user, port, permit) in BASTIONS.items():
        permit = permit or f"{ip}:{DEST_PORT}"
        name = names[letter]
        created = run(["docker", "create", "--name", name, *labels, "--network", topo["network"],
                       "--network-alias", f"gliff-mh-{letter}", "--cap-add", "NET_ADMIN",
                       "-p", f"127.0.0.1:{port}:{port}", "-e", f"HOPUSER={user}",
                       "-e", f"HOPPORT={port}", "-e", f"PERMITOPEN={permit}", topo["image"]]).stdout.strip()
        topo["containers"][letter] = {"id": created}
        save_topology(topo)
        run(["docker", "cp", str(STATE / f"key-{letter}.pub"), f"{created}:/etc/ssh/authorized/{user}"])
        run(["docker", "start", created])
    # Their host keys are generated at first start; known_hosts needs them.
    for _ in range(40):
        got = [run(["docker", "exec", container_id(l), "cat", "/etc/ssh/ssh_host_ed25519_key.pub"], check=False) for l in BASTIONS]
        if all(g.returncode == 0 for g in got):
            break
        time.sleep(0.5)
    else:
        die("bastion containers did not start")
    for letter in BASTIONS:
        text = run(["docker", "exec", container_id(letter), "cat", "/etc/ssh/ssh_host_ed25519_key.pub"]).stdout
        write_state(STATE / f"bastion-{letter}.pub", text, 0o644)
    # A dedicated agent for the agent-authentication variant.
    sock = STATE / "agent.sock"
    started = run(["ssh-agent", "-s", "-a", str(sock)]).stdout
    match = re.search(r"SSH_AGENT_PID=(\d+)", started)
    topo["agent_pid"] = int(match.group(1)) if match else None
    save_topology(topo)
    env = {**os.environ, "SSH_AUTH_SOCK": str(sock)}
    for key_name in ("key-a", "key-b", "key-dest"):
        run(["ssh-add", "-q", str(keypath(key_name))], env=env)
    paths, known_files = variants()
    check_configs(paths, known_files)
    print("setup done")


def remove_state(run_id):
    if owner_id() != run_id:
        die("the state directory ownership changed during teardown")

    def handle_error(_func, _path, exc):
        # ssh-agent can unlink its socket while rmtree is traversing the directory.
        if not isinstance(exc[1], FileNotFoundError):
            raise exc[1]

    shutil.rmtree(STATE, onerror=handle_error)


def teardown(host):
    """Removes only what this run's state records, after checking ownership; reports every failure."""
    if not (STATE.exists() or STATE.is_symlink()):
        print("nothing to tear down")
        return
    rid = owner_id()
    if not rid:
        die("the state directory has no valid ownership marker; refusing to remove it")
    manifest = STATE / "topology.json"
    if not manifest.exists() and not manifest.is_symlink():
        # Setup writes the manifest before it changes any external resources.
        remove_state(rid)
        print("teardown done")
        return
    if manifest.is_symlink():
        die("the state manifest is a symlink; refusing to use it")
    topo = topology()
    if topo.get("run_id") != rid:
        die("the state manifest and ownership marker identify different runs")
    failures = []
    auth = topo.get("authorized")
    if auth:
        destination = Host(topo["host"], topo["user"], host.identity)
        try:
            result = destination.ssh(authorized_script(auth, add=False), check=False)
            if result.returncode:
                failures.append(f"could not remove the recorded authorized key (SSH exit {result.returncode})")
        except (OSError, subprocess.TimeoutExpired):
            failures.append("could not reach the recorded destination to remove the authorized key")
    for kind, ident in [*(("container", info["id"]) for info in topo["containers"].values()),
                        ("network", topo.get("network")), ("image", topo.get("image"))]:
        if ident and not remove_docker(kind, ident, rid):
            failures.append(f"could not verify ownership or remove the recorded Docker {kind}")
    pid = topo.get("agent_pid")
    if pid:
        command = run(["ps", "-p", str(pid), "-o", "command="], check=False).stdout
        if command.rstrip().endswith(f" -a {STATE / 'agent.sock'}"):
            try:
                os.kill(pid, 15)
            except ProcessLookupError:
                pass
    if failures:
        print("teardown INCOMPLETE; the state is kept so it can be run again:", file=sys.stderr)
        for failure in failures:
            print(f"  - {redact(failure)}", file=sys.stderr)
        sys.exit(1)
    remove_state(rid)
    print("teardown done")


# -------------------------------------------------------------------- probes

def local_ssh():
    # Every hop of a session names the session's private policy file.
    # (and only this harness's aliases: another client's sessions are not ours)
    out = run(["pgrep", "-f", "gliff-ssh-.* mh-"], check=False).stdout.split()
    return len([p for p in out if int(p) != os.getpid()])


def hop_sessions():
    counts = {}
    for letter, (user, _, _) in BASTIONS.items():
        name = container_id(letter)
        out = run(["docker", "exec", name, "sh", "-c", f"ps -o args | grep -c '[s]shd-session: {user}' || true"], check=False)
        counts[f"bastion-{letter}"] = int(out.stdout.strip() or 0)
    return counts


def dest_state(host):
    script = (
        "echo servers=$(pgrep -c -f 'gliff-server.*[-]-stdio' || true);"
        "echo outputs=$(hyprctl monitors all -j | python3 -c 'import json,sys; print(sum(m[\"name\"].startswith(\"gliff-\") for m in json.load(sys.stdin)))')")
    return {k: int(v) for k, v in (line.split("=") for line in host.ssh(script).stdout.split())}


def leftovers(host):
    return {"local_ssh": local_ssh(), "bastion_sessions": hop_sessions(), **dest_state(host)}


def clean(left):
    return (left["local_ssh"] == 0 and not any(left["bastion_sessions"].values())
            and left["servers"] == 0 and left["outputs"] == 0)


def settle(host, seconds=25):
    deadline = time.time() + seconds
    while True:
        left = leftovers(host)
        if clean(left) or time.time() > deadline:
            return left
        time.sleep(1)


def probe(host, config_path, alias, scenario, arg=None, identity=None, user=None, timeout=120, background=False):
    env = {**os.environ, "GLIFF_SSH_CONFIG": str(config_path)}
    env.pop("SSH_AUTH_SOCK", None)  # only the config may point at an agent
    cmd = [str(PROBE), alias, user or host.user, identity if identity is not None else str(keypath("key-dest")),
           host.server(), scenario] + ([str(arg)] if arg is not None else [])
    if background:
        return subprocess.Popen(cmd, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    started = time.time()
    result = subprocess.run(cmd, env=env, capture_output=True, text=True, timeout=timeout)
    return parse(result, time.time() - started)


CAPTURED = []  # everything the probes and the app printed or logged, scanned for secrets at the end


def parse(result, elapsed):
    CAPTURED.extend([result.stdout or "", result.stderr or ""])
    try:
        data = json.loads(result.stdout.strip().splitlines()[-1])
    except (IndexError, ValueError):
        data = {"error": "probe produced no JSON", "exit_code": result.returncode}
    data["wall_ms"] = int(elapsed * 1000)
    return data


def finish_background(proc, timeout=120):
    out, err = proc.communicate(timeout=timeout)
    return parse(subprocess.CompletedProcess(proc.args, proc.returncode, out, err), 0)


def end_of(data):
    return (data.get("session") or {}).get("end") or {}


def stats_of(data):
    return (data.get("session") or {}).get("stats") or {}


def hash_file(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


def wait_streaming(proc, seconds=40):
    # The probe prints `streaming` on stderr at its first configuration.
    import select
    deadline = time.time() + seconds
    buf = ""
    while time.time() < deadline:
        ready, _, _ = select.select([proc.stderr], [], [], 0.5)
        if ready:
            buf += os.read(proc.stderr.fileno(), 4096).decode()
            if "streaming" in buf.splitlines():
                CAPTURED.append(buf)
                return True
        if proc.poll() is not None:
            break
    CAPTURED.append(buf)
    return False


# ------------------------------------------------------------------ scenarios

class Check:
    def __init__(self, name, route, description):
        self.record = {"scenario": name, "route": route, "description": description, "assertions": [],
                       "pending": [], "ran_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())}

    def expect(self, label, condition):
        self.record["assertions"].append({"check": label, "passed": bool(condition)})

    def pend(self, label, reason):
        """A part only a human or another environment can verify: reported, never counted as passed."""
        self.record["pending"].append({"check": label, "reason": reason})

    def done(self, **details):
        self.record.update(details)
        assertions_passed = all(a["passed"] for a in self.record["assertions"])
        self.record["status"] = ("failed" if not assertions_passed
                                 else "pending" if self.record["pending"] else "passed")
        self.record["passed"] = self.record["status"] == "passed"
        return self.record


def streamed_ok(check, data, label="streamed through the route"):
    stats = stats_of(data)
    check.expect(label, data.get("streamed", True) and stats.get("frames", 0) > 0)
    check.expect("every delivered frame was acknowledged", stats.get("acks") == stats.get("frames"))


def scenarios(host, paths, known_files):
    def alias(route):
        return {"one": "mh-dest-1", "two": "mh-dest-2"}[route]

    def positive(name, route, variant, scenario, arg=None, description=""):
        def go():
            check = Check(name, route, description)
            kwargs = {}
            if variant == "agent":
                kwargs = {"identity": "-", "user": "-"}
            data = probe(host, paths[variant], alias(route), scenario, arg, **kwargs)
            left = settle(host)
            if scenario == "resize":
                steps = data.get("steps", [])
                check.expect("every resize was answered by a new configuration",
                             len(steps) == 5 and all(s.get("matched") is True for s in steps))
                check.expect("a Dual420 or Single420 stream started", len(data["session"]["configs"]) >= 1)
            if scenario == "cycles":
                cycles = data.get("cycles", [])
                check.expect("every connect/stop cycle streamed", cycles and all(c["streamed"] for c in cycles))
                check.expect("every stop completed within 3 s", all(c["teardown_ms"] < 3000 for c in cycles))
                check.expect("every cycle ended Cancelled",
                             all(c["session"]["end"]["kind"] == "cancelled" for c in cycles))
            else:
                streamed_ok(check, {"streamed": True, **data})
                check.expect("the headless output was served", (data["session"]["hello"] or {}).get("headless") is True)
            if scenario == "hold":
                check.expect("manual disconnect ended Cancelled", end_of(data).get("kind") == "cancelled")
            check.expect("no leftovers after the run", clean(left))
            return check.done(result=data, leftovers=left)
        return name, go

    def refusal(name, variant, route, expect_text, description, kind="setup", identity=None, user=None, alias_override=None):
        def go():
            before = {k: hash_file(f) for k, f in known_files.items()}
            check = Check(name, route, description)
            data = probe(host, paths[variant], alias_override or alias(route), "connect",
                         identity=identity, user=user)
            left = settle(host)
            end = end_of(data)
            check.expect("the session did not stream", data.get("streamed") is False)
            check.expect("it failed", end.get("kind") == "failed")
            check.expect(f"the failure is classified {kind}", end.get("class") == kind)
            check.expect("the message is actionable", expect_text.lower() in end.get("message", "").lower())
            check.expect("no known_hosts file (the variant's or any other) was modified",
                         {k: hash_file(f) for k, f in known_files.items()} == before)
            check.expect("it failed within the bounded startup deadline", data["wall_ms"] < 25000)
            check.expect("no leftovers after the run", clean(left))
            return check.done(result=data, leftovers=left)
        return name, go

    host_key = "fingerprint"
    auth = "key authentication"
    items = [
        positive("route-one-resize", "one", "base", "resize",
                 description="One bastion: stream, resize series, pong/ack pacing."),
        positive("route-two-resize", "two", "base", "resize",
                 description="Two bastions: stream, resize series, pong/ack pacing."),
        positive("route-two-agent", "two", "agent", "hold", 4,
                 description="Two bastions, authentication by an ssh-agent only (no identity files), then disconnect."),
        positive("route-two-cycles", "two", "base", "cycles", 10,
                 description="Ten connect/stop cycles through two bastions."),
        positive("route-one-cycles", "one", "base", "cycles", 5,
                 description="Five connect/stop cycles through one bastion."),
        positive("route-two-disconnect", "two", "base", "hold", 6,
                 description="Stream for 6 s, then the user disconnects."),
        refusal("unknown-host-key-a", "unknown-a", "two", host_key, "First hop's host key is not in known_hosts."),
        refusal("unknown-host-key-b", "unknown-b", "two", host_key, "Second hop's host key (seen through the first) is unknown."),
        refusal("unknown-host-key-dest", "unknown-dest", "two", host_key, "The destination's host key is unknown."),
        refusal("changed-host-key-a", "changed-a", "two", host_key, "First hop's host key changed."),
        refusal("changed-host-key-b", "changed-b", "two", host_key, "Second hop's host key changed."),
        refusal("changed-host-key-dest", "changed-dest", "two", host_key, "The destination's host key changed."),
        refusal("rejected-key-a", "rejected-a", "two", auth, "First hop rejects the identity."),
        refusal("rejected-key-b", "rejected-b", "two", auth, "Second hop rejects the identity."),
        refusal("rejected-key-dest", "rejected-dest", "two", auth, "The destination rejects the identity (identity passed as -i).",
                identity=str(keypath("key-wrong"))),
        refusal("no-agent", "no-agent", "two", auth, "No identity file and an unreachable agent socket."),
        refusal("hop-isolation", "base", "two", "refused to forward",
                "A bastion may only open the next hop: the destination is not reachable around the chain "
                "(a jump host's refusal is a setup error, not retried).",
                kind="setup", alias_override="mh-dest-via-a-only"),
    ]
    return dict(items)


def stall_and_loss(host, paths):
    """Scenarios that disturb a hop; each restores it afterwards."""
    pause = lambda c: run(["docker", "pause", c])
    unpause = lambda c: run(["docker", "unpause", c], check=False)
    ip = json.loads((STATE / "topology.json").read_text())["dest_ip"]
    # Packets to the destination vanish inside bastion b (a stall) or are refused.
    stop_dest = lambda: block_dest(ip, "DROP")
    cont_dest = lambda: unblock_dest(ip)
    hops = {
        "a": (lambda: pause(container_id("a")), lambda: unpause(container_id("a"))),
        "b": (lambda: pause(container_id("b")), lambda: unpause(container_id("b"))),
        "dest": (stop_dest, cont_dest),
    }
    scenarios = {}

    def stalled(hop):
        def go():
            check = Check(f"stalled-{hop}", "two", f"Hop {hop} accepts the connection and never answers (destination: its packets are dropped in bastion b).")
            hops[hop][0]()
            try:
                data = probe(host, paths["base"], "mh-dest-2", "connect")
            finally:
                hops[hop][1]()
            left = settle(host)
            end = end_of(data)
            check.expect("the session did not stream", data.get("streamed") is False)
            check.expect("it failed as a transport (retryable) error", end.get("kind") == "failed" and end.get("class") == "transport")
            check.expect("the failure was reported within the bounded deadline (30 s)", data["wall_ms"] < 30000)
            check.expect("no leftovers after the run", clean(left))
            return check.done(result=data, leftovers=left)
        return go

    def down(hop):
        def go():
            check = Check(f"down-{hop}", "two", f"Hop {hop} refuses connections.")
            if hop == "dest":
                block_dest(ip, "RESET")
            else:
                run(["docker", "stop", "-t", "1", container_id(hop)])
            try:
                data = probe(host, paths["base"], "mh-dest-2", "connect")
            finally:
                if hop == "dest":
                    unblock_dest(ip)
                else:
                    run(["docker", "start", container_id(hop)])
                    time.sleep(1)
            left = settle(host)
            end = end_of(data)
            check.expect("the session did not stream", data.get("streamed") is False)
            check.expect("it failed as a transport error", end.get("kind") == "failed" and end.get("class") == "transport")
            check.expect("it failed quickly", data["wall_ms"] < 15000)
            check.expect("no leftovers after the run", clean(left))
            return check.done(result=data, leftovers=left)
        return go

    def cancel(name, hop, delay):
        def go():
            where = f"while hop {hop} is stalled" if hop != "plain" else "mid-handshake"
            check = Check(name, "two", f"Cancel {delay} ms after start {where} (plain: during the handshake or the first frames).")
            if hop != "plain":
                hops[hop][0]()
            try:
                proc = probe(host, paths["base"], "mh-dest-2", "cancel", delay, background=True)
                time.sleep(max(delay - 150, 50) / 1000)
                in_flight = local_ssh()
                data = finish_background(proc)
            finally:
                if hop != "plain":
                    hops[hop][1]()
            left = settle(host)
            check.expect("the session ended Cancelled", end_of(data).get("kind") == "cancelled")
            if hop != "plain":
                check.expect("it had not started streaming", data.get("streamed_before_cancel") is False)
                # outer ssh plus the ProxyJump helpers of both bastions, all still starting up
                check.expect("the whole ssh chain was in flight at cancel time", in_flight >= 3)
            check.expect("teardown took less than 3 s", data.get("teardown_ms", 99999) < 3000)
            check.expect("no leftovers after the run", clean(left))
            return check.done(result=data, ssh_processes_before_cancel=in_flight, leftovers=left)
        return go

    def loss(hop):
        def go():
            check = Check(f"link-loss-{hop}", "two", f"Hop {hop} stops answering while streaming, then returns; a new session streams.")
            proc = probe(host, paths["base"], "mh-dest-2", "hold", 90, background=True)
            streaming = wait_streaming(proc)
            check.expect("the session was streaming", streaming)
            t0 = time.time()
            hops[hop][0]()
            try:
                data = finish_background(proc, timeout=100)
            finally:
                hops[hop][1]()
            detected = time.time() - t0
            end = end_of(data)
            check.expect("the link loss ended the session as a retryable transport failure",
                         end.get("kind") == "failed" and end.get("class") == "transport")
            check.expect("it was detected within 40 s", detected < 40)
            left = settle(host)
            check.expect("no leftovers after the lost session", clean(left))
            again = probe(host, paths["base"], "mh-dest-2", "hold", 3)
            check.expect("a new session through the restored route streams (reconnect)",
                         stats_of(again).get("frames", 0) > 0 and end_of(again).get("kind") == "cancelled")
            left2 = settle(host)
            check.expect("no leftovers after the reconnect", clean(left2))
            return check.done(result=data, detected_after_ms=int(detected * 1000), reconnect=again, leftovers=left2)
        return go

    for hop in ("a", "b", "dest"):
        scenarios[f"stalled-{hop}"] = stalled(hop)
        scenarios[f"down-{hop}"] = down(hop)
    scenarios["cancel-stalled-a"] = cancel("cancel-stalled-a", "a", 600)
    scenarios["cancel-stalled-b"] = cancel("cancel-stalled-b", "b", 3000)
    scenarios["cancel-stalled-dest"] = cancel("cancel-stalled-dest", "dest", 4000)
    for delay in (300, 900, 1500):
        scenarios[f"cancel-handshake-{delay}"] = cancel(f"cancel-handshake-{delay}", "plain", delay)
    for hop in ("a", "b", "dest"):
        scenarios[f"link-loss-{hop}"] = loss(hop)
    return scenarios


def recordings(host, paths):
    """Record real sessions through each route with the contract recorder, then
    check them with the reference decoder. The native VideoToolbox/Metal decode
    of the same files is `scripts/test-app.sh` with GLIFF_LIVE_STREAMS (docs)."""
    gen = ROOT / "tools" / "fixture-gen" / "target" / "release" / "gliff-fixture-gen"
    scenarios = {}

    def record(route, alias, chroma):
        name = f"record-{route}-{chroma}"

        def go():
            check = Check(name, route, f"Record {chroma} frames and a client Resize through the route; decode with the reference decoder.")
            if not gen.exists():
                run(["cargo", "build", "--release", "--locked", "--manifest-path",
                     str(ROOT / "tools" / "fixture-gen" / "Cargo.toml")], env=CARGO_ENV, timeout=900)
            (OUT / "streams").mkdir(exist_ok=True)
            stream = OUT / "streams" / f"{name}.gliffstream"
            stream.unlink(missing_ok=True)
            stream.with_suffix(".json").unlink(missing_ok=True)
            args = ["--stdio", "--headless", "--video", "cpu"] + (["--full-chroma"] if chroma == "dual420" else [])
            result = run(
                ["perl", "-e", "alarm shift; exec @ARGV", "120", str(gen), "record", "--chroma", chroma, "--frames", "4",
                 "--out", str(stream), "--resize-after", "1", "--resize", "1280x800", "--command", "ssh", "-T",
                 "-F", str(paths["base"]), "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes",
                 "-o", "ClearAllForwardings=yes", "-o", "ForwardAgent=no", "-o", "ConnectTimeout=10",
                 alias, host.server(), *args],
                check=False, timeout=130)
            # The recorder prints the expected path to the synthetic stream.
            CAPTURED.extend(text.replace(str(stream), "<recording>") for text in (result.stdout, result.stderr))
            check.expect("the recorder captured the session", result.returncode == 0)
            manifest = {}
            if result.returncode == 0:
                described = run([str(gen), "describe", str(stream), "--name", name, "--provenance",
                                 json.dumps({"kind": "live-multihop-route", "route": route})], check=False)
                CAPTURED.extend([described.stdout, described.stderr])
                check.expect("the reference decoder replays it", described.returncode == 0)
                if described.returncode == 0:
                    manifest = json.loads(described.stdout)
                    stream.with_suffix(".json").write_text(report_payload(manifest))  # the manifest the native replay compares with
                    decoded = [f for f in manifest["frames"] if f.get("decoded_bgra_sha256")]
                    check.expect("all four frames decoded", len(decoded) >= 4)
                    check.expect("the client Resize produced a second configuration", len(manifest["configs"]) >= 2)
            left = settle(host)
            check.expect("no leftovers after the run", clean(left))
            return check.done(stream_sha256=hash_file(stream) if result.returncode == 0 and stream.exists() else None,
                              recorder_exit_code=result.returncode,
                              configs=[{k: c.get(k) for k in ("chroma", "pipeline", "width", "height")}
                                       for c in manifest.get("configs", [])], leftovers=left)
        return name, go

    for route, alias in (("one", "mh-dest-1"), ("two", "mh-dest-2")):
        for chroma in ("single420", "dual420"):
            key, fn = record(route, alias, chroma)
            scenarios[key] = fn
    return scenarios


APP = ROOT / "build" / "DerivedData" / "Build" / "Products" / "Debug" / "GliffMac.app"
APP_DOMAIN = "com.remi-b.gliff-mac"


def credential_needles():
    needles = {str(STATE), str(Path.home()), *KNOWN_SECRETS}
    if owner_id():
        try:
            needles.add(topology()["dest_ip"])
        except (OSError, ValueError, KeyError):
            pass
        for key in ("key-a", "key-b", "key-dest", "key-wrong", "other-host", "bastion-a", "bastion-b", "dest-host"):
            for path in (keypath(key), keypath(f"{key}.pub")):
                if path.is_file() and not path.is_symlink():
                    lines = path.read_text().splitlines()
                    if path.suffix == ".pub" and lines:
                        needles.update(lines[0].split()[1:2])
                    elif lines:
                        needles.update(line for line in lines if not line.startswith("-----"))
    return needles - {""}


def credential_scan(text):
    return ("PRIVATE KEY-----" in text
            or any(secret in text for secret in credential_needles()))


def report_payload(record):
    # Sanitize values before JSON escaping so that paths and key text are still recognizable.
    needles = credential_needles()

    def sanitize(value):
        if isinstance(value, dict):
            return {redact(key, needles): sanitize(item) for key, item in value.items()}
        if isinstance(value, list):
            return [sanitize(item) for item in value]
        return redact(value, needles) if isinstance(value, str) else value

    payload = json.dumps(sanitize(record), indent=1) + "\n"
    if credential_scan(payload):
        die("credential scan rejected a report before writing")
    return payload


def app_log(since):
    """Read only this launch's log messages at or after the precise cutoff."""
    out = run(["/usr/bin/log", "show", "--start", since.strftime("%Y-%m-%d %H:%M:%S"),
               "--info", "--style", "compact", "--predicate", f'subsystem == "{APP_DOMAIN}"'],
              timeout=60).stdout
    pattern = r"^(\d{4}-\d\d-\d\d \d\d:\d\d:\d\d\.\d+).*?\[" + re.escape(APP_DOMAIN) + r":(.*)"
    lines = [m[2] for line in out.splitlines() if (m := re.match(pattern, line))
             and datetime.fromisoformat(m[1]) >= since]
    CAPTURED.append("\n".join(lines))
    return lines


def wait_log(since, pattern, seconds, after=0):
    """Wait until a log line matches; returns (matching line count seen, elapsed seconds)."""
    start = time.time()
    while time.time() - start < seconds:
        hits = [line for line in app_log(since) if re.search(pattern, line)]
        if len(hits) > after:
            return len(hits), time.time() - start
        time.sleep(1.5)
    return 0, time.time() - start



def bridge_has_test_hook():
    """The Debug app only reads GLIFF_SSH_CONFIG if its bridge was built with the hook."""
    try:
        provenance = json.loads((ROOT / "macos" / "Packages" / "GliffCore" / "Artifacts" / "provenance.json").read_text())
    except (OSError, ValueError):
        return False
    return provenance.get("test_hooks") is True


def launch_app(host, alias, config_path):
    """Launches the app through LaunchServices (like Finder) with the debug auto-connect hook."""
    request = json.dumps({"host": alias, "user": "", "port": "", "identityFile": "", "serverPath": host.server(), "headless": True})
    run(["defaults", "write", APP_DOMAIN, "GliffDebugAutoConnect", "-string", request])
    since = datetime.now()
    run(["open", "-n", "--env", f"GLIFF_SSH_CONFIG={config_path}", str(APP)])
    return since


def quit_app():
    run(["osascript", "-e", 'tell application "GliffMac" to quit'], check=False)
    for _ in range(20):
        if run(["pgrep", "-x", "GliffMac"], check=False).returncode:
            return True
        time.sleep(0.5)
    run(["pkill", "-x", "GliffMac"], check=False)
    return False


def app_scenarios(host, paths):
    scenarios = {}

    def go_app(name, alias, route, link_loss=False, resize=False, relaunches=1):
        def go():
            check = Check(name, route, f"The native app (Finder-style launch, Debug build with the test hook) connects through the route; quits cleanly"
                          + ("; survives a link loss by reconnecting automatically" if link_loss else "")
                          + ("; follows a window resize" if resize else "") + ".")
            if not APP.exists() or not bridge_has_test_hook():
                check.expect("the app is built with the hook (GLIFF_BRIDGE_FEATURES=test-ssh-config scripts/build-app.sh)", False)
                return check.done()
            lines = {}
            lines["upstream_aux_keyframe_failures"] = 0
            for run_number in range(relaunches):
                for _attempt in range(4):
                    since = launch_app(host, alias, paths["base"])
                    streaming, took = wait_log(since, r"session\] streaming\(", 40)
                    # Upstream defect, route-independent (docs/upstream-issues/dual420-aux-keyframe-not-idr.md):
                    # after the first window resize the server may send a keyframe whose aux
                    # stream has no IDR, which the client rightly refuses. Count it and relaunch.
                    time.sleep(4)
                    if any("lacks in-band SPS/PPS" in l for l in app_log(since)):
                        lines["upstream_aux_keyframe_failures"] += 1
                        quit_app()
                        settle(host)
                        continue
                    break
                check.expect(f"launch {run_number + 1}: the app reached streaming", streaming)
                if run_number == 0:
                    decoders, _ = wait_log(since, r"main decoder session .*hardware true", 5)
                    check.expect("native decode: a hardware VideoToolbox session was created", decoders)
                    lines["streaming_after_s"] = round(took, 1)
                    orphan, _ = wait_log(since, r"orphaned monitors: 0 found|orphaned monitors: \d+ found", 15)
                    check.expect("the orphaned-monitor check ran through the same route", orphan)
                if resize:
                    stream_size = r"session\] streaming\((\d+x\d+)\)"
                    previous_sizes = [m[1] for line in app_log(since) if (m := re.search(stream_size, line))]
                    resize_since = datetime.now()
                    size = run(["osascript", "-e", 'tell application "System Events" to tell process "GliffMac" to set size of window 1 to {900, 640}'], check=False)
                    if size.returncode == 0:
                        previous = re.escape(previous_sizes[-1]) if previous_sizes else ""
                        hits, _ = wait_log(resize_since, fr"session\] streaming\((?!{previous}\))\d+x\d+\)", 15)
                        check.expect("a window resize produced a different stream size", hits)
                        lines["scripted_resize"] = "passed" if hits else "failed"
                    else:
                        lines["scripted_resize"] = "pending"
                        check.pend("scripted window resize", "System Events could not resize the app window")
                if link_loss:
                    stream_session = r"session\] streaming\(\d+x\d+\) (session-\d+)$"
                    sessions = [m[1] for line in app_log(since) if (m := re.search(stream_session, line))]
                    check.expect("a streaming session was established before the fault", sessions)
                    previous = re.escape(sessions[-1]) if sessions else ""
                    bastion = container_id("b")
                    run(["docker", "pause", bastion])
                    fault_since = datetime.now()
                    try:
                        reconnecting, detect = wait_log(fault_since, r"session\] reconnecting\(waiting\)", 60)
                    finally:
                        restored_since = datetime.now()
                        run(["docker", "unpause", bastion])
                    check.expect("the link loss was detected and a reconnection scheduled", reconnecting)
                    lines["link_loss_detected_after_s"] = round(detect, 1) if reconnecting else None
                    recovered, recover = wait_log(
                        restored_since, fr"session\] streaming\(\d+x\d+\) (?!{previous}$)session-\d+$", 90)
                    check.expect("the automatic reconnection streamed again after the route was restored",
                                 reconnecting and recovered)
                    lines["recovered_after_restore_s"] = round(recover, 1) if recovered else None
                clean_quit = quit_app()
                check.expect("the app quit", clean_quit)
                drained, _ = wait_log(since, r"quit: sessions ended cleanly", 5)
                check.expect("quit drained every session", drained)
                lines[f"log_{run_number + 1}"] = [re.sub(r"^\(.*?\) ", "", l) for l in app_log(since)
                                                  if re.search(r"session\]|lifecycle\]|monitors\]", l)][:40]
                left = settle(host)
                check.expect(f"launch {run_number + 1}: no leftovers after quit", clean(left))
            run(["defaults", "delete", APP_DOMAIN, "GliffDebugAutoConnect"], check=False)
            return check.done(app_log=lines, leftovers=left)
        return go

    scenarios["app-one-hop"] = go_app("app-one-hop", "mh-dest-1", "one")
    scenarios["app-two-hop"] = go_app("app-two-hop", "mh-dest-2", "two", link_loss=True, resize=True)
    scenarios["app-two-hop-relaunch"] = go_app("app-two-hop-relaunch", "mh-dest-2", "two", relaunches=3)
    scenarios["app-one-hop-relaunch"] = go_app("app-one-hop-relaunch", "mh-dest-1", "one", relaunches=5)
    scenarios["app-direct-relaunch"] = go_app("app-direct-relaunch", "mh-direct", "direct", relaunches=8)  # diagnostic: not in the default run
    return scenarios


# ----------------------------------------------------------------------- main

def take_lock():
    deadline = time.time() + 30 * 60
    while True:
        try:
            LOCK.mkdir()
            return
        except FileExistsError:
            if time.time() > deadline:
                die("Omarchy lock held for more than 30 minutes")
            print("waiting for the Omarchy lock...", flush=True)
            time.sleep(60)


def provenance(host):
    def version(cmd):
        r = run(cmd, check=False)
        return (r.stdout + r.stderr).strip().splitlines()[0] if (r.stdout + r.stderr).strip() else "unknown"
    return {
        "date": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "client": {
            "source_sha": run(["git", "-C", str(ROOT), "rev-parse", "HEAD"]).stdout.strip(),
            "dirty": bool(run(["git", "-C", str(ROOT), "status", "--porcelain"]).stdout.strip()),
            "os": f"{platform.system()} {platform.mac_ver()[0]}", "arch": platform.machine(),
            "openssh": version(["/usr/bin/ssh", "-V"]),
        },
        "bastions": {
            "runtime": "Docker " + run(["docker", "version", "--format", "{{.Server.Version}}"]).stdout.strip(),
            "image": "alpine 3.22",
            "openssh": version(["docker", "exec", container_id("a"), "sshd", "-V"]),
        },
        "destination": {
            "upstream_sha": host.sha(),
            "openssh": host.ssh("/usr/bin/sshd -V 2>&1 | head -1").stdout.strip(),
            "kernel": host.ssh("uname -srm").stdout.strip(),
            "hyprland": host.ssh("hyprctl version -j | python3 -c 'import json,sys; print(json.load(sys.stdin).get(\"tag\",\"unknown\"))'", check=False).stdout.strip(),
        },
    }


def build_evidence(prov, records, scan_clean):
    """Summarize the current invocation with its own provenance."""
    rows = {}
    for name, d in records.items():
        res = d.get("result") or {}
        end = (res.get("session") or {}).get("end") or {}
        row = {"route": d.get("route"), "status": d["status"], "ran_at": d.get("ran_at"), "description": d.get("description")}
        if end.get("kind"):
            row["end"] = {k: end[k] for k in ("kind", "class") if k in end}
        if name.startswith(("stalled", "down", "unknown", "changed", "rejected", "no-agent", "hop-")) and res.get("wall_ms") is not None:
            row["failed_after_ms"] = res["wall_ms"]
        if "teardown_ms" in res:
            row["teardown_ms"] = res["teardown_ms"]
        if "ssh_processes_before_cancel" in d:
            row["ssh_processes_before_cancel"] = d["ssh_processes_before_cancel"]
        if "detected_after_ms" in d:
            row["loss_detected_after_ms"] = d["detected_after_ms"]
        if name.endswith("resize") and res.get("steps"):
            row["resize_ms"] = [x["ms"] for x in res["steps"]]
            row["stats"] = res["session"]["stats"]
            row["chroma"] = res["session"]["configs"][0]["chroma"]
        if res.get("cycles"):
            row["cycles"] = len(res["cycles"])
            row["max_teardown_ms"] = max(c["teardown_ms"] for c in res["cycles"])
        if name.startswith("record-"):
            row["configs"] = d.get("configs")
            row["stream_sha256"] = d.get("stream_sha256")
            row["recorder_exit_code"] = d.get("recorder_exit_code")
        if name.startswith("app-"):
            row["app"] = {k: v for k, v in (d.get("app_log") or {}).items() if not k.startswith("log")}
        if d.get("pending"):
            row["pending"] = d["pending"]
        if not d.get("assertions"):
            row["error"] = d.get("error")
        row["leftovers_after"] = d.get("leftovers")
        rows[name] = row
    return {
        "gate": "ssh-multi-hop", "provenance": prov,
        "summary": {"scenarios": len(rows), "failed": sorted(n for n, r in rows.items() if r["status"] == "failed"),
                    "pending": sorted(n for n, r in rows.items() if r["status"] == "pending"),
                    "credential_scan_clean": scan_clean},
        "scenarios": rows,
    }


def main(argv):
    if len(argv) < 5:
        sys.exit("usage: live-multihop-check.sh HOST USER IDENTITY (setup|check [SCENARIO]...|teardown|list)")
    host = Host(argv[1], argv[2], argv[3])
    action, names = argv[4], argv[5:]
    if action == "setup":
        return setup(host)
    if action == "teardown":
        return teardown(host)
    manifest = STATE / "topology.json"
    run_id = owner_id()
    if not run_id or not manifest.is_file() or manifest.is_symlink() or topology().get("run_id") != run_id:
        die("run `setup` first")
    if (topology()["host"], topology()["user"]) != (host.host, host.user):
        die("check must use the destination from setup")
    paths, known_files = variants()
    check_configs(paths, known_files)
    table = {**scenarios(host, paths, known_files), **recordings(host, paths), **app_scenarios(host, paths),
             **stall_and_loss(host, paths)}
    if action == "list":
        print("\n".join(table))
        return
    if action != "check":
        die(f"unknown action {action}")
    names = names or [n for n in table if n not in DIAGNOSTIC]
    unknown = [n for n in names if n not in table]
    if unknown:
        die(f"unknown scenario(s): {' '.join(unknown)}")
    run(["cargo", "build", "--locked", "-q", "-p", "gliff-mac-core", "--example", "display_probe",
         "--features", "test-ssh-config", "--target-dir", str(PROBE_TARGET)], env=CARGO_ENV, timeout=600)
    take_lock()
    try:
        for letter in BASTIONS:
            run(["docker", "start", container_id(letter)])
        baseline = settle(host)
        if not clean(baseline):
            die(f"leftovers before the run: {baseline}")
        OUT.mkdir(parents=True, exist_ok=True)
        results = {}
        for name in names:
            print(f"== {name}", flush=True)
            try:
                record = table[name]()
            except Exception as error:  # a harness fault is a failed check, not a crash
                record = {"scenario": name, "passed": False, "status": "failed", "error": f"harness error ({type(error).__name__})",
                          "ran_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())}
            results[name] = record
            (OUT / f"{name}.json").write_text(report_payload(record))
            failed = [a["check"] for a in record.get("assertions", []) if not a["passed"]]
            print(redact(f"   {record['status']}" + (f": {failed or record.get('error')}" if record["status"] == "failed" else "")
                         + "".join(f"\n   pending: {p['check']}" for p in record.get("pending", []))), flush=True)
        prov = provenance(host)
        scan_clean = not credential_scan("\n".join(CAPTURED))
        ok = all(r["passed"] for r in results.values()) and scan_clean
        summary = {"provenance": prov, "passed": ok, "credential_scan_clean": scan_clean,
                   "scenarios": {n: {"status": r["status"]} for n, r in results.items()}}
        (OUT / "summary.json").write_text(report_payload(summary))
        (OUT / "evidence.json").write_text(report_payload(build_evidence(prov, results, scan_clean)))
        print(f"credential scan: {'clean' if scan_clean else 'found sensitive text in captured output'}")
        print(f"Evidence: build/live-multihop/evidence.json (passed={ok}, "
              f"pending={sum(r['status'] == 'pending' for r in results.values())})")
        sys.exit(0 if ok else 1)
    finally:
        try:
            LOCK.rmdir()
        except OSError:
            pass


if __name__ == "__main__":
    try:
        main(sys.argv)
    except subprocess.TimeoutExpired as error:
        die(f"{Path(str(error.cmd[0])).name} timed out after {error.timeout} s")
    except (OSError, ValueError, KeyError) as error:
        die(f"harness error ({type(error).__name__})")

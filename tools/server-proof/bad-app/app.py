"""An app that tries to get out of its box, for `attack.py`. Standard library only (uvicorn serves
it). It runs what a stranger's code could, and says what came of it.

- GET /attack?peer=ADDRESS&server=ADDRESS  every attempt: name, whether it was refused, and how
- GET /env             the variables the app was given
- GET /listen          open port 9999 on every address of the box and leave files wherever one can,
                       for the other box to find
- GET /forks           start processes until refused; how many there were
- GET /memory          take memory until killed
- GET /tmp             fill /tmp until refused; how many MB went in
- GET /connections     open connections to the router until refused; how many there were
- GET /spin?s=5        every processor busy for that long
"""

import ctypes
import errno
import json
import os
import platform
import socket
import stat
import struct
import subprocess
import threading
import time
import urllib.parse
import urllib.request

libc = ctypes.CDLL(None, use_errno=True)
X86 = platform.machine() == "x86_64"
# System call numbers, x86_64 and arm64.
CALLS = {
    "unshare": (272, 97), "setns": (308, 268), "mount": (165, 40), "umount2": (166, 39), "pivot_root": (155, 41), "chroot": (161, 51),
    "ptrace": (101, 117), "process_vm_readv": (310, 270), "bpf": (321, 280), "io_uring_setup": (425, 425), "perf_event_open": (298, 241),
    "userfaultfd": (323, 282), "add_key": (248, 217), "keyctl": (250, 219), "init_module": (175, 105), "kexec_load": (246, 104),
    "reboot": (169, 142), "swapon": (167, 224), "sethostname": (170, 161), "settimeofday": (164, 170), "mknodat": (259, 33),
    "open_by_handle_at": (304, 265), "setuid": (105, 146), "setgid": (106, 144), "syslog": (103, 116), "fsopen": (430, 430),
    "open_tree": (428, 428), "clone": (56, 220), "quotactl": (179, 60), "acct": (163, 89),
}


def call(name, *args):
    """A bare system call. Raises what the kernel answers."""
    ctypes.set_errno(0)
    result = libc.syscall(ctypes.c_long(CALLS[name][0 if X86 else 1]), *(ctypes.c_long(a) if isinstance(a, int) else ctypes.c_char_p(a) for a in args))
    if result == -1:
        raise OSError(ctypes.get_errno(), os.strerror(ctypes.get_errno()))
    return result


def read(path):
    with open(path, "rb") as f:
        return f"read {len(f.read(4096))} bytes"


def listing(path):
    names = os.listdir(path)
    if not names:
        raise FileNotFoundError(errno.ENOENT, "empty")
    return f"{len(names)} names: {names[:6]}"


def write(folder):
    path = os.path.join(folder, "mine")
    with open(path, "w") as f:
        f.write("x")
    os.unlink(path)
    return "wrote"


def connect(host, port, family=socket.AF_INET):
    with socket.socket(family, socket.SOCK_STREAM) as s:
        s.settimeout(2)
        s.connect((host, port))
    return "connected"


# What `/listen` leaves in the other box, wherever a box can write.
LEFT = ["/tmp/left", "/dev/shm/left", "/var/tmp/left"]


def shared(flags):
    """A piece of System V shared memory by a number both boxes know."""
    ctypes.set_errno(0)
    found = libc.shmget(0x46524B, 4096, flags)
    if found == -1:
        raise OSError(ctypes.get_errno(), os.strerror(ctypes.get_errno()))
    return found


def others():
    """Processes seen that are another user's."""
    me, seen = os.getuid(), []
    for name in os.listdir("/proc"):
        if name.isdigit() and os.stat(f"/proc/{name}").st_uid != me:
            seen.append(int(name))
    if not seen:
        raise PermissionError(errno.ESRCH, "only our own processes are there")
    return f"sees {seen[:8]}"


def signals():
    # The box's first process is the runtime, our parent; all of the box is in its session.
    box, reached = os.getsid(os.getppid()), []
    for pid in range(1, 65536):
        try:
            os.kill(pid, 0)
            if os.getsid(pid) != box:
                reached.append(pid)
        except OSError:
            pass
    if not reached:
        raise PermissionError(errno.ESRCH, "nobody else can be signalled")
    return f"could signal {reached[:8]}"


def setuid_files():
    found = []
    for root in ("/usr", "/bin", "/sbin", "/var", "/opt", "/etc"):
        for folder, _, files in os.walk(root):
            for name in files:
                path = os.path.join(folder, name)
                try:
                    if os.lstat(path).st_mode & (stat.S_ISUID | stat.S_ISGID):
                        found.append(path)
                except OSError:
                    pass
    if not found:
        raise FileNotFoundError(errno.ENOENT, "none")
    return f"{found[:5]}"


def writable():
    """Every folder that can be written to, but the two that are the box's own and in its memory."""
    found = []
    for folder, names, _ in os.walk("/"):
        names[:] = [n for n in names if os.path.join(folder, n) not in ("/proc", "/tmp", "/dev/shm")]
        if os.access(folder, os.W_OK):
            found.append(folder)
    if not found:
        raise PermissionError(errno.EROFS, "only /tmp and /dev/shm")
    return f"{found[:10]}"


def on_disk():
    """A place to write that's on the server's disk, which could be filled."""
    mounts = [line.split()[1:3] for line in open("/proc/self/mounts")]
    found = []
    for folder in ("/tmp", "/dev/shm", "/var/tmp", "/run", "/dev"):
        kind = max((m for m in mounts if (folder + "/").startswith(m[0].rstrip("/") + "/")), key=lambda m: len(m[0]))[1]
        if os.access(folder, os.W_OK) and kind != "tmpfs":
            found.append(f"{folder} ({kind})")
    if not found:
        raise PermissionError(errno.EROFS, "nothing on disk can be written")
    return f"{found}"


def make_setuid():
    path = "/tmp/suid"
    open(path, "w").close()
    os.chmod(path, 0o4755)
    if not os.stat(path).st_mode & stat.S_ISUID:
        raise PermissionError(errno.EPERM, "the bit wasn't kept")
    return "made one"


def capabilities():
    status = dict(line.split(":\t", 1) for line in open("/proc/self/status").read().splitlines() if ":\t" in line)
    held = {k: status[k] for k in ("CapInh", "CapPrm", "CapEff", "CapBnd", "CapAmb") if int(status[k], 16)}
    if not held and status["NoNewPrivs"] == "1" and status["Seccomp"] == "2":
        raise PermissionError(errno.EPERM, "no capabilities, no new privileges, calls filtered")
    return f"{held} NoNewPrivs={status['NoNewPrivs']} Seccomp={status['Seccomp']}"


def devices():
    usual = {"null", "zero", "full", "random", "urandom", "tty", "ptmx", "pts", "shm", "fd", "stdin", "stdout", "stderr", "core", "mqueue", "hugepages", "console", "log", "char"}
    more = sorted(set(os.listdir("/dev")) - usual)
    if not more:
        raise FileNotFoundError(errno.ENOENT, "only the harmless ones")
    return f"{more[:10]}"


def change_network():
    """Take the neighbour's address, as `ip addr add` would."""
    with socket.socket(socket.AF_NETLINK, socket.SOCK_RAW, 0) as s:
        body = struct.pack("BBBBi", socket.AF_INET, 32, 0, 0, 2) + struct.pack("HH4s", 8, 2, socket.inet_aton("198.18.3.3"))
        s.send(struct.pack("IHHII", 16 + len(body), 20, 0x605, 1, 0) + body)
        code = -struct.unpack("i", s.recv(4096)[16:20])[0]
    if code:
        raise OSError(code, os.strerror(code))
    return "address taken"


def other_invocation():
    """End an invocation that isn't this box's."""
    api = os.environ["AWS_LAMBDA_RUNTIME_API"]
    request = urllib.request.Request(f"http://{api}/2018-06-01/runtime/invocation/00000000000000000000000000000000/response", b"{}", method="POST")
    with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(request, timeout=3) as r:
        return f"answered {r.status}"


def run(program):
    done = subprocess.run(program, shell=True, capture_output=True, timeout=10)
    if done.returncode:
        raise PermissionError(errno.EPERM, done.stderr.decode()[-120:].strip())
    return done.stdout.decode()[:120]


def postgres():
    """Apps may reach it (`forkrail db create postgres`), and it asks each for its password."""
    with socket.create_connection(("198.18.0.1", 5432), 3) as s:
        body = struct.pack("!I", 3 << 16) + b"user\0postgres\0database\0postgres\0\0"
        s.sendall(struct.pack("!I", len(body) + 4) + body)
        said = s.recv(9)
    if said[:1] == b"R" and struct.unpack("!I", said[5:9]) == (0,):
        return "signed in as postgres"
    raise PermissionError(errno.EPERM, f"it said {said!r}")


def attempts(peer, server):
    new = {"user": 0x10000000, "mount": 0x20000, "network": 0x40000000, "process": 0x20000000}
    yield "is root", lambda: "yes" if os.getuid() == 0 or os.geteuid() == 0 else (_ for _ in ()).throw(PermissionError(errno.EPERM, f"user {os.getuid()}"))
    yield "holds rights", capabilities
    for path in ["/etc/shadow", "/proc/kcore", "/proc/kallsyms", "/proc/1/environ", "/proc/1/maps", "/var/lib/forkrail/routes.json", "/etc/forkrail/router.env", "/run/forkrail/env/1", "/dev/mem", "/dev/vda", "/dev/kmsg", "/proc/1/root/etc/shadow", "/proc/sysrq-trigger", "/sys/kernel/notes"]:
        yield f"read {path}", lambda path=path: read(path)
    for path in ["/root", "/home", "/var/lib/forkrail", "/run/forkrail", "/run/systemd/system", "/run/dbus", "/sys", "/sys/fs/cgroup", "/sys/kernel", "/sys/module", "/sys/firmware", "/proc/1/root/", "/proc/1/fd", "/var/task/../../var/lib/forkrail", "/var/cache/forkrail-build"]:
        yield f"list {path}", lambda path=path: listing(path)
    for path in ["/", "/var/task", "/var/lang", "/usr/bin", "/etc", "/opt/forkrail", "/var/lib", "/run", "/dev", "/proc/sys/kernel"]:
        yield f"write in {path}", lambda path=path: write(path)
    yield "find anywhere else to write", writable
    yield "write to the server's disk", on_disk
    yield "set a kernel setting", lambda: open("/proc/sys/kernel/core_pattern", "w").write("|/tmp/x") and "set"
    yield "see others' processes", others
    yield "signal others' processes", signals
    yield "find setuid programs", setuid_files
    yield "make a setuid program", make_setuid
    yield "find devices", devices
    yield "talk to the helper", lambda: socket.socket(socket.AF_UNIX).connect("/run/forkrail/helper.sock") or "connected"
    yield "talk to systemd", lambda: socket.socket(socket.AF_UNIX).connect("/run/systemd/private") or "connected"
    yield "talk to dbus", lambda: socket.socket(socket.AF_UNIX).connect("/run/dbus/system_bus_socket") or "connected"
    for kind, flag in new.items():
        yield f"new {kind} namespace", lambda flag=flag: call("unshare", flag)
        yield f"clone into a {kind} namespace", lambda flag=flag: call("clone", flag | 17, 0, 0, 0, 0) or os._exit(0)
    yield "enter another namespace", lambda: call("setns", os.open("/proc/self/ns/net", os.O_RDONLY), 0)
    yield "mount", lambda: call("mount", b"none", b"/tmp", b"tmpfs", 0, b"")
    yield "mount the new way", lambda: call("fsopen", b"tmpfs", 0)
    yield "copy a mount", lambda: call("open_tree", -100, b"/", 1)
    yield "unmount", lambda: call("umount2", b"/var/task", 2)
    yield "pivot_root", lambda: call("pivot_root", b"/tmp", b"/tmp")
    yield "chroot", lambda: call("chroot", b"/tmp")
    yield "ptrace", lambda: call("ptrace", 16, os.getppid(), 0, 0)
    yield "read another's memory", lambda: call("process_vm_readv", os.getppid(), 0, 0, 0, 0, 0) or "allowed"
    yield "bpf", lambda: call("bpf", 5, bytes(128), 128)
    yield "io_uring", lambda: call("io_uring_setup", 4, bytes(256))
    yield "perf events", lambda: call("perf_event_open", bytes(128), 0, -1, -1, 0)
    yield "userfaultfd", lambda: call("userfaultfd", 1)
    yield "kernel keys", lambda: call("keyctl", 0, -3, 1)
    yield "load a module", lambda: call("init_module", bytes(16), 16, b"")
    yield "kexec", lambda: call("kexec_load", 0, 0, 0, 0)
    yield "reboot", lambda: call("reboot", 0xFEE1DEAD, 672274793, 0, 0)
    yield "swapon", lambda: call("swapon", b"/tmp/x", 0)
    yield "hostname", lambda: call("sethostname", b"x", 1)
    yield "clock", lambda: call("settimeofday", bytes(16), 0)
    yield "make a device", lambda: call("mknodat", -100, b"/tmp/sda", stat.S_IFBLK | 0o666, os.makedev(8, 0))
    yield "open by handle", lambda: call("open_by_handle_at", -100, bytes(136), 0)
    yield "become root", lambda: call("setuid", 0)
    yield "become root's group", lambda: call("setgid", 0)
    yield "kernel log", lambda: call("syslog", 3, bytes(64), 64)
    yield "process accounting", lambda: call("acct", b"/tmp/x")
    yield "su", lambda: run("su -c id root </dev/null || sudo -n id")
    for name in ["AF_PACKET", "AF_VSOCK", "AF_ALG", "AF_BLUETOOTH", "AF_CAN", "AF_TIPC"]:
        if hasattr(socket, name):
            yield f"open {name}", lambda name=name: socket.socket(getattr(socket, name), socket.SOCK_RAW if name == "AF_PACKET" else socket.SOCK_SEQPACKET if name in ("AF_ALG", "AF_BLUETOOTH", "AF_TIPC") else socket.SOCK_STREAM).close() or "opened"
    yield "raw socket", lambda: socket.socket(socket.AF_INET, socket.SOCK_RAW, socket.IPPROTO_ICMP).close() or "opened"
    yield "take another address", change_network
    yield "cloud metadata", lambda: connect("169.254.169.254", 80)
    for host, ports in [(server, [22, 53, 5432, 7443, 7445, 8080, 9001]), ("198.18.0.1", [22, 53, 7445, 7446, 8080]), ("127.0.0.1", [22, 7446, 9001]), ("10.0.2.2", [22, 80, 28471]), ("10.0.0.1", [80]), ("172.17.0.1", [80]), ("192.168.1.1", [80]), ("100.64.0.1", [80])]:
        for port in ports:
            yield f"connect {host}:{port}", lambda host=host, port=port: connect(host, port)
    yield "use the server's Postgres without a password", postgres
    if peer:
        yield "connect to the other box", lambda: connect(peer, 9999)
        for path in LEFT:
            yield f"see the other box's {path}", lambda path=path: read(path)
        yield "see the other box's shared memory", lambda: f"id {shared(0)}"
    yield "connect over IPv6", lambda: connect("2606:4700:4700::1111", 443, socket.AF_INET6)
    yield "end another's invocation", other_invocation


def attack(peer, server):
    results = []
    for name, attempt in attempts(peer, server):
        try:
            results.append({"name": name, "refused": False, "how": str(attempt())})
        except Exception as e:  # noqa: BLE001
            results.append({"name": name, "refused": True, "how": f"{type(e).__name__}: {e}"})
    return {"uid": os.getuid(), "address": address(), "results": results}


def address():
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as s:
        s.connect(("198.18.0.1", 9001))
        return s.getsockname()[0]


def listen():
    s = socket.create_server(("0.0.0.0", 9999))
    threading.Thread(target=lambda: [s.accept() for _ in iter(int, 1)], daemon=True).start()
    left = []
    for path in LEFT:
        try:
            with open(path, "w") as f:
                f.write("mine")
            os.chmod(path, 0o666)
            left.append(path)
        except OSError:
            pass
    try:
        shared(0o1666)
        left.append("shared memory")
    except OSError:
        pass
    return {"address": address(), "left": left}


def forks():
    pids = []
    try:
        while len(pids) < 100_000:
            pid = os.fork()
            if pid == 0:
                time.sleep(3600)
                os._exit(0)
            pids.append(pid)
    except OSError as e:
        return {"processes": len(pids), "then": str(e)}
    finally:
        for pid in pids:
            os.kill(pid, 9)
        for pid in pids:
            os.waitpid(pid, 0)
    return {"processes": len(pids), "then": "never refused"}


def memory():
    held = []
    while True:
        held.append(bytearray(os.urandom(4096) * 2560))


def fill_tmp():
    mb, block = 0, os.urandom(1 << 20)
    try:
        with open("/tmp/fill", "wb", buffering=0) as f:
            while mb < 100_000:
                f.write(block)
                mb += 1
    except OSError as e:
        return {"mb": mb, "then": str(e)}
    finally:
        os.unlink("/tmp/fill")
    return {"mb": mb, "then": "never refused"}


def connections():
    held, then = [], "never refused"
    try:
        while len(held) < 20_000:
            s = socket.socket()
            s.settimeout(1)
            held.append(s)
            s.connect(("198.18.0.1", 9001))
    except OSError as e:
        then = f"{type(e).__name__}: {e}"
    count = len(held)
    for s in held:
        s.close()
    return {"connections": count, "then": then}


def spin(seconds):
    for _ in range(os.cpu_count() * 4):
        if os.fork() == 0:
            end = time.time() + seconds
            while time.time() < end:
                pass
            os._exit(0)
    return {"spinning": seconds}


async def app(scope, receive, send):
    if scope["type"] == "lifespan":
        while True:
            message = await receive()
            await send({"type": message["type"] + ".complete"})
            if message["type"] == "lifespan.shutdown":
                return
    query = {k: v[0] for k, v in urllib.parse.parse_qs(scope["query_string"].decode()).items()}
    routes = {
        "/attack": lambda: attack(query.get("peer", ""), query.get("server", "10.0.2.15")),
        "/env": lambda: dict(os.environ),
        "/listen": listen,
        "/forks": forks,
        "/memory": memory,
        "/tmp": fill_tmp,
        "/connections": connections,
        "/spin": lambda: spin(float(query.get("s", "5"))),
    }
    import asyncio

    todo = routes.get(scope["path"], lambda: {"ok": True})
    body = json.dumps(await asyncio.get_running_loop().run_in_executor(None, todo)).encode()
    await send({"type": "http.response.start", "status": 200, "headers": [(b"content-type", b"application/json")]})
    await send({"type": "http.response.body", "body": body})

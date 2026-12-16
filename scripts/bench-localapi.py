"""Read-only Linux benchmark. No peer traffic and no device details printed."""
import http.client
import json
import socket
import statistics
import subprocess
import time


class Local(http.client.HTTPConnection):
    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(4)
        self.sock.connect("/var/run/tailscale/tailscaled.sock")


def direct(command, ip=None):
    path = command if ip is None else f"whois?addr={ip}:0"
    connection = Local("local-tailscaled.sock")
    try:
        connection.request("GET", "/localapi/v0/" + path)
        response = connection.getresponse()
        if response.status != 200:
            raise RuntimeError(f"LocalAPI HTTP {response.status}")
        return json.load(response)
    finally:
        connection.close()


def cli(command, ip=None):
    args = ["tailscale", command, "--json"]
    if ip:
        args.append(ip)
    return json.loads(subprocess.check_output(args, timeout=4))


def sample(fetch, addresses):
    start = time.perf_counter()
    status = fetch("status")
    nodes = [fetch("whois", ip)["Node"] for ip in addresses]
    elapsed = 1000 * (time.perf_counter() - start)
    return elapsed, (status["Self"]["ID"], [(n["StableID"], n["User"], n["Addresses"]) for n in nodes])


if __name__ == "__main__":
    status = cli("status")
    me = status["Self"]
    peer = next(p for p in status["Peer"].values()
                if p["UserID"] == me["UserID"] and not p.get("Tags") and not p.get("Expired"))
    ips = [next(ip for ip in p["TailscaleIPs"] if ":" not in ip) for p in (me, peer)]
    results = {cli: [], direct: []}
    for _ in range(31):
        expected = None
        for method, times in results.items():
            elapsed, identity = sample(method, ips)
            if expected is not None and expected != identity:
                raise RuntimeError("identity fields differ")
            expected = identity
            times.append(elapsed)
    for method, times in results.items():
        times = times[1:]  # warm-up
        print(f"{method.__name__}: n={len(times)}, median={statistics.median(times):.3f} ms, "
              f"p95={sorted(times)[28]:.3f} ms")

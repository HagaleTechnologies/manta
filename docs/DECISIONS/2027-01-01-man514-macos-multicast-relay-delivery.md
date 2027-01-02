# MAN-514: an ignored test and a hand run check that the macOS multicast relay receives its group

Date: 2027-01-01
Ticket: MAN-514 (chore, verification)
Status: the test and this procedure are in the repository. What passed here
ran on Linux, which binds the wildcard everywhere: the ignored socket test
(5/5 to both sockets, wildcard bind), the stand-in peer snippet (10 of 10)
and a research-phase `manta run` that logged a stand-in's Status and
forwarded its Decode as one spot, its startup line naming `0.0.0.0:2237`.
The group-address bind the H1 and H2 pass rules require
is exercised by no Linux run. The Mac run (H1 to H3) is outstanding: the
owner decided (2027-01-01, MAN-851) to go on without it; its results still
go on MAN-514.
Extends: [MAN-471](2026-11-06-man471-multicast-relay-port-sharing.md).

## Context

MAN-471 made the macOS multicast relay bind the group address
(`224.0.0.1:2237`) instead of `0.0.0.0:2237`, so it can share the port with
a peer such as WSJT-X that sets only `SO_REUSEADDR` (MAN-513, answer A).
Linux and Windows keep the wildcard. Its tests prove the bind succeeds and
assert the bound address per platform; none reads a datagram. Loopback
multicast is unreliable on CI runners, and `test (macos-latest)` is a
required check, so no CI test proves delivery.

## What this change adds

`bind_wsjtx_socket_receives_group_datagrams_beside_a_reuse_enabled_peer` in
`crates/manta-cli/src/relay_socket.rs` binds a WSJT-X-shaped peer
(wildcard, reuse only, joined) and the real `bind_wsjtx_socket` on one
port, sends 5 datagrams to `224.0.0.1:<port>`, and asserts both receive
all 5. Run it with
`cargo test -p manta-cli --locked --bin manta relay_socket -- --include-ignored --nocapture`.
On Linux 6.8.0 at `27d31ee` it printed
`MAN-514: relay bound 0.0.0.0:37729 received 5/5; peer bound 0.0.0.0:37729 received 5/5`.
With `multicast_bind_ip` forced to `224.0.0.2` it failed with
`relay bound 224.0.0.2:58625 received 0/5`, so it detects non-delivery.

- **D1.** It is ignored on every platform, as `discovers_a_real_radio`
  (MAN-52) is; no workflow passes `--ignored`. It takes a kernel-assigned
  port, so it runs while WSJT-X holds 2237; the real port is H2's job.
- **D2.** It sends without `IP_MULTICAST_IF`. The relay joins on `0.0.0.0`,
  the kernel's choice, and MAN-140 found a receiver joined only on the
  default interface misses loopback-interface traffic.

## Where results go

This record is not rewritten, so if the Mac run happens its results go in
one comment on MAN-514 with: date, which station Mac ran it, `sw_vers`,
WSJT-X version, `manta --version`, the Application Firewall state
(`/usr/libexec/ApplicationFirewall/socketfilterfw --getglobalstate`) and any
prompt that appeared (MAN-467), every command run, and every count printed,
including the `nettop` samples, each metric scrape, and the clock time of
every observation the H2 and H3 pass rules name.

## H1: socket check

On a Mac with the pinned toolchain and a checkout at or after this change,
run the test command above. Pass:
`relay bound 224.0.0.1:<port> received 5/5; peer bound 0.0.0.0:<port> received 5/5`.
A `0.0.0.0` relay address means the macOS branch is not active.

## H2: scenario 1, WSJT-X on the same Mac

Any manta build that contains `c0198dd` works, v0.2.0 included. WSJT-X
itself is the ticket's reuse-only port holder, and the required receipt
evidence comes from WSJT-X's own binding and counters; the stand-in peer
is an additional check only (step 9).

1. `sudo lsof -nP -iUDP:2237`: record what holds the port.
2. Set WSJT-X's UDP Server to `224.0.0.1:2237` (Settings, Reporting) and
   note its outgoing interfaces; confirm WSJT-X still decodes normally.
3. `sudo lsof -nP -iUDP:2237` again: record WSJT-X's own binding on the
   port and its pid. This is the ticket's reuse-only holder; a later
   listing without WSJT-X in it fails the pass rule.
4. Baseline WSJT-X's own receipt before manta exists: `sudo nettop -p <pid> -x -l 1`
   (any tool that reads a per-socket receive counter works; record it), twice,
   a minute apart, with nothing else replying to WSJT-X (close GridTracker,
   JTAlert and the like). The `bytes_in` of WSJT-X's
   UDP 2237 socket row, not the process total, must rise between the two
   samples: it is receiving its own group traffic before manta starts.
5. `sudo tcpdump -n -i en0 'dst host 224.0.0.1 and udp dst port 2237'`, and
   the same with `-i lo0`, to see which interface WSJT-X sends on and
   from which addresses. Leave both running through step 7.
6. Write `manta-514.toml`: `[server]` with the station call,
   `metrics_bind_addr = "127.0.0.1"`, `metrics_port = 9300`,
   `telnet_port = 0` and `json_port = 0`; the host's real `[input]`;
   `[[rbn_uplink]]` with `enabled = true`, `target_host = "127.0.0.1"`,
   `target_port = 7000` and the default `dry_run = true`; and
   `[[wsjtx_relay]]` with `listen = "224.0.0.1:2237"` and the station call.
   Run `(printf 'Please enter your call:\r\n'; cat) | nc -l 7000` as the
   collector, so nothing leaves the Mac. Check the file with
   `manta config check --config manta-514.toml`.
7. `RUST_LOG=info manta run --config manta-514.toml`, started in the first
   second or two of an FT8 period (UTC second 0, 15, 30 or 45) so that
   period's decodes land inside the 15 s window. The log lines carry
   timestamps; note the startup line's. Then, 15 s after it,
   `curl -s http://127.0.0.1:9300/metrics | grep manta_relay_`, then step 1
   again.
8. Repeat step 4's nettop sampling with the same spacing after manta has
   run for a minute: that `bytes_in` must keep rising while manta holds
   the port.
9. Additional check, not required for the pass: `python3 -I peer.py
   224.0.0.1 2237 900` (the snippet below) once WSJT-X and manta are both
   up. If the wildcard bind is refused beside WSJT-X (the
   `crates/manta-cli/src/relay_socket.rs` module doc's model: a second
   wildcard bind needs `SO_REUSEPORT`), record that and
   rely on steps 4 and 8; if it binds, its count rising after manta
   starts is extra confirmation.

Pass, with the clock time of every observation recorded:

- the startup line reads `wsjtx_relay 224.0.0.1:2237: listening for WSJT-X`;
  a `0.0.0.0` there means the macOS branch is not active;
- within 15 s of that line's timestamp, a `hearing WSJT-X instance "..."`
  line appears. That line is logged from the Status handler, so it is the
  Status observation, not Decode evidence;
- in the step-7 scrape taken 15 s after that line,
  `manta_relay_spots_total{relay="224.0.0.1:2237",kind="wsjtx"}` is 1 or
  more: a Decode datagram arrived and produced a spot. This needs the
  step-6 collector connected (the counter only moves while an uplink
  connection is open) and an FT8/FT4 period that decodes an
  eligible CQ; a period with no eligible CQ decodes nothing to relay, so
  run this while the band is busy. `manta_relay_up` being 1 does not meet
  this bullet by itself: any decodable datagram, Status included, sets it;
- `manta_relay_up{relay="224.0.0.1:2237",kind="wsjtx"} 1`;
- the step-5 captures show no sender to `224.0.0.1:2237` but this Mac
  during that window, so the Status and Decode came from the local WSJT-X
  and not another station on the LAN;
- `lsof` lists WSJT-X and manta both, manta bound to `224.0.0.1:2237`;
- the `bytes_in` of WSJT-X's UDP 2237 socket row rose in the step-8
  samples as it did in the step-4 ones: WSJT-X keeps receiving its own
  group traffic.

## H3: scenario 2, a second LAN host

With H2's manta still running, capture only the other host's datagrams,
since WSJT-X keeps sending to the same group:
`sudo tcpdump -n -i en0 'src host <other-host-ip> and dst host 224.0.0.1 and udp dst port 2237'`.

1. Sample the counter before the burst:
   `curl -s http://127.0.0.1:9300/metrics | grep 'manta_relay_dropped_total.*bad_datagram'`;
   record the value.
2. On the other host run
   `python3 -c "import socket;s=socket.socket(socket.AF_INET,socket.SOCK_DGRAM);[s.sendto(b'test'*8,('224.0.0.1',2237)) for _ in range(10)]"`.
3. Stop the capture, count its datagrams, and sample the counter again
   the same way; record both values.

Pass: the capture holds 10 datagrams and the counter rose by exactly 10
(the before sample plus 10 equals the after sample). Zero captured with a
zero rise is not a pass: the burst must show up positively on both sides.
A raw payload fails the WSJT-X parse and counts as `bad_datagram`, which
proves it reached manta's socket (`crates/manta-server/src/relay/wsjtx.rs`).

## Stand-in peer (`peer.py`)

`python3 -I peer.py <group> <port> <seconds>` exits after `<seconds>`. On
Linux it counted 10 of 10 from the H3 one-liner on port 22370.

```python
import signal, socket, struct, sys
group, port, secs = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
signal.alarm(secs)
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM, socket.IPPROTO_UDP)
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)  # reuse only, like WSJT-X
s.bind(("0.0.0.0", port))
mreq = struct.pack("4s4s", socket.inet_aton(group), socket.inet_aton("0.0.0.0"))
s.setsockopt(socket.IPPROTO_IP, socket.IP_ADD_MEMBERSHIP, mreq)
n = 0
while True:
    s.recvfrom(65535)
    n += 1
    print(f"peer {group}:{port} received {n}", flush=True)
```

## Triage

- The startup line says `0.0.0.0`: the build lacks `c0198dd` or is not a
  macOS build.
- tcpdump shows datagrams, manta gets none: check for a firewall prompt or
  deny first (MAN-467).
- H3 passes, H2 fails, and tcpdump sees WSJT-X only on `lo0`: suspect an
  interface mismatch, since manta joins only on the default interface (D2).
  This is a hypothesis from BSD socket-filter behaviour and MAN-140's Linux
  finding, not verified on macOS. Add the LAN interface to WSJT-X's
  outgoing interfaces, rerun, record both runs, and file a separate ticket.
- `bad_datagram` climbs while WSJT-X sends: check WSJT-X's UDP settings.

## Fallback

If H1 fails, or H2 or H3 fails with datagrams arriving on the joined
interface and none reaching a correctly bound manta, file a ticket that
reopens MAN-471's approach: MAN-513 option B, peers set `SO_REUSEPORT`.
The ka9q listener (`crates/manta-input/src/ka9q/mod.rs`) is the in-repo
pattern. Link that ticket from MAN-514.

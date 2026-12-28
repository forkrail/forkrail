//! Each box's own network: a namespace with one interface, `eth0`, whose other end is `frb<slot>`
//! on the server. From there it reaches the internet, a DNS server, and the router (its runtime
//! API, its tunnel, and its public ports as any visitor would: 80, 443 and those of apps without a
//! domain, which it tells; the dashboard's and the builds' boxes also the store, told by their
//! numbers; and the server's Postgres, where there is one), and nothing else: not the server's other ports, not another box, and no private or link-local address, where cloud
//! providers answer with the server's own keys (169.254.169.254) and where a private network's
//! databases are.
//!
//! What a box asks of this server at an address that isn't on it is answered here all the same (the
//! set `ours`): at the one that visitors see of a server behind a NAT, which often can't be reached from
//! inside, and at the server's that the apps moved here from, for as long as DNS may still say that.
//!
//! The rules are one nftables table of our own, `inet forkrail`, replaced whole when the helper
//! starts. A packet that claims an address its box doesn't have is dropped before anything else.
//! Boxes have no IPv6 for now.

use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use forkrail_common::boxes::{BUILD_API_PORT, BUILD_SLOTS, HOST_ADDRESS, LOGS_PORT, OWN_PORT, OWN_SLOTS, POSTGRES_PORT, POSTGRES_PORT_IN_BOX, RUNTIME_API_PORT, STORE_PORT, TUNNEL_PORT, address, valid_slot};

use crate::run::run;

/// What a box's `/etc/resolv.conf` is, mounted read-only (`unit.rs`).
pub const RESOLV_CONF: &str = "/run/forkrail/resolv.conf";
/// The server's interface with `HOST_ADDRESS`, there while no box is.
const HOST_INTERFACE: &str = "forkrail0";
/// The apps' ports, as the router said last: kept for a helper that starts again.
const PORTS: &str = "/run/forkrail/ports";
/// There while the router listens at `OWN_PORT` for what boxes ask of the server's own addresses. (One
/// of a version before that doesn't.)
const APART: &str = "/run/forkrail/ports-apart";
/// There while it's this helper that has the server pass packets on.
const PASSES_ON: &str = "/run/forkrail/passes-on";
/// The router's settings, for the address that visitors have for this server; and, where the apps moved
/// here (`forkrail server move`), the address they had, and until when that counts.
const ROUTER_ENV: &str = "/etc/forkrail/router.env";
const MOVED_FROM_ENV: &str = "/etc/forkrail/moved-from.env";
/// Used when the server names no DNS server but itself.
const PUBLIC_DNS: [Ipv4Addr; 2] = [Ipv4Addr::new(1, 1, 1, 1), Ipv4Addr::new(9, 9, 9, 9)];
/// Connections one box may have open at once, so it can't fill the server's table of them.
const MAX_CONNECTIONS: u32 = 4096;
/// Those to forkrail's own ports, of which a box needs a handful.
const MAX_TO_ROUTER: u32 = 256;
/// The table's size, if it's smaller. An entry takes memory (about 300 bytes) only when used.
const CONNECTION_TABLE: u32 = 262_144;

/// How often another firewall is looked for (`stay_let_through`) if none tells of itself.
const OTHERS_LOOK: Duration = Duration::from_secs(60);
/// The kernel tells of each change of its rules, and a firewall that's turned on makes many: how long
/// none may have come before they're looked at, and how long that may go on.
const OTHERS_SETTLE: Duration = Duration::from_millis(100);
const OTHERS_SETTLED: Duration = Duration::from_secs(2);
/// `NFNLGRP_NFTABLES`, as the bit that `sockaddr_nl` has for it.
const RULES_CHANGES: u32 = 1 << (7 - 1);
/// What's said to it, as iptables' arguments: uninstall.sh takes them out again.
const OTHERS_RULES: [&[&str]; 3] = [
    &["INPUT", "-i", "frb+", "-m", "comment", "--comment", "forkrail", "-j", "ACCEPT"],
    &["FORWARD", "-i", "frb+", "-m", "comment", "--comment", "forkrail", "-j", "ACCEPT"],
    &["FORWARD", "-o", "frb+", "-m", "comment", "--comment", "forkrail", "-j", "ACCEPT"],
];

/// Addresses that aren't the internet's (IANA's special-purpose registry).
const NOT_PUBLIC: &str = "0.0.0.0/8, 10.0.0.0/8, 100.64.0.0/10, 127.0.0.0/8, 169.254.0.0/16, 172.16.0.0/12, 192.0.0.0/24, 192.0.2.0/24, 192.88.99.0/24, 192.168.0.0/16, 198.18.0.0/15, 198.51.100.0/24, 203.0.113.0/24, 224.0.0.0/3";

pub fn interface(slot: u16) -> String {
    format!("frb{slot}")
}

pub fn namespace_path(slot: u16) -> String {
    format!("/run/netns/{}", interface(slot))
}

/// The server's side: its address on the boxes' network, forwarding, and the rules.
pub fn prepare() -> Result<(), String> {
    const FORWARD: &str = "/proc/sys/net/ipv4/ip_forward";
    if std::fs::read_to_string(FORWARD).is_ok_and(|on| on.trim() == "0") {
        crate::unit::write(PASSES_ON, "", 0o400)?;
        std::fs::write(FORWARD, "1").map_err(|e| format!("ip_forward: {e}"))?;
    }
    if run("ip", &["link", "show", HOST_INTERFACE], "").is_err() {
        run("ip", &["link", "add", HOST_INTERFACE, "type", "dummy"], "")?;
    }
    run("ip", &["address", "replace", &format!("{HOST_ADDRESS}/32"), "dev", HOST_INTERFACE], "")?;
    run("ip", &["link", "set", HOST_INTERFACE, "up"], "")?;
    let dns = dns_servers();
    let conf: String = dns.iter().map(|d| format!("nameserver {d}\n")).collect();
    crate::unit::write(RESOLV_CONF, &conf, 0o444)?;
    let outside = if std::path::Path::new(PASSES_ON).exists() { to_the_internet() } else { None };
    run("nft", &["-f", "-"], &rules(&dns, &there_already(), &std::fs::read_to_string(PORTS).unwrap_or_default(), std::path::Path::new(APART).exists(), crate::postgres::there(), outside.as_deref()))?;
    run("nft", &["-f", "-"], &ours())?;
    let table = "/proc/sys/net/netfilter/nf_conntrack_max";
    if std::fs::read_to_string(table).ok().and_then(|n| n.trim().parse::<u32>().ok()).is_some_and(|n| n < CONNECTION_TABLE) {
        let _ = std::fs::write(table, CONNECTION_TABLE.to_string());
    }
    Ok(())
}

/// Whether this server's `nft` takes the rules, with something in every set: older ones refuse what
/// newer ones understand. Nothing changes.
pub fn check() -> Result<(), String> {
    let all = rules(&dns_servers(), &[*OWN_SLOTS.start(), *BUILD_SLOTS.start()], "5001, 20000", true, true, Some("lo"));
    run("nft", &["-c", "-f", "-"], &format!("{all}{}", ours())).map(drop)
}

/// The interface that the server reaches the internet by.
fn to_the_internet() -> Option<String> {
    let routes = run("ip", &["-4", "route", "show", "default"], "").ok()?;
    let mut words = routes.lines().next()?.split_whitespace().skip_while(|w| *w != "dev");
    words.nth(1).filter(|name| name.len() < 16 && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.@".contains(&b))).map(str::to_owned)
}

/// The set of this server's addresses that aren't on it, as its files say now.
fn ours() -> String {
    let read = |path| std::fs::read_to_string(path).unwrap_or_default();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    ours_of(&read(ROUTER_ENV), &read(MOVED_FROM_ENV), now)
}

fn ours_of(router: &str, moved_from: &str, now: u64) -> String {
    let value = |file: &str, name: &str| file.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix('=')).map(|v| v.trim().to_owned());
    let own = value(router, "FORKRAIL_ADDRESS").and_then(|a| a.parse::<Ipv4Addr>().ok());
    // Later it may be anybody's server.
    let left = value(moved_from, "FORKRAIL_MOVED_FROM_UNTIL").and_then(|t| t.parse::<u64>().ok()).unwrap_or(0).saturating_sub(now);
    let before = value(moved_from, "FORKRAIL_MOVED_FROM").filter(|_| left > 0).unwrap_or_default();
    let before = before.split(',').filter_map(|a| a.trim().parse::<Ipv4Addr>().ok()).filter(|a| Some(*a) != own).map(|a| format!("{a} timeout {left}s"));
    let all: Vec<String> = own.iter().map(Ipv4Addr::to_string).chain(before).collect();
    let add = if all.is_empty() { String::new() } else { format!("add element inet forkrail ours {{ {} }}\n", all.join(", ")) };
    format!("flush set inet forkrail ours\n{add}")
}

/// The DNS servers the server uses, by address: `resolv.conf` as systemd-resolved got it, or the
/// server's own, without a resolver on the server itself, which no box can reach.
fn dns_servers() -> Vec<Ipv4Addr> {
    let found = ["/run/systemd/resolve/resolv.conf", "/etc/resolv.conf"].iter().find_map(|path| {
        let servers = nameservers(&std::fs::read_to_string(path).ok()?);
        (!servers.is_empty()).then_some(servers)
    });
    found.unwrap_or_else(|| PUBLIC_DNS.to_vec())
}

fn nameservers(conf: &str) -> Vec<Ipv4Addr> {
    let mut found: Vec<Ipv4Addr> = conf
        .lines()
        .filter_map(|l| l.trim().strip_prefix("nameserver")?.trim().parse::<Ipv4Addr>().ok())
        .filter(|a| !a.is_loopback() && !a.is_unspecified())
        .take(3)
        .collect();
    found.dedup();
    found
}

/// The boxes that were running before this helper started.
fn there_already() -> Vec<u16> {
    std::fs::read_dir("/run/netns")
        .map(|dir| dir.filter_map(|e| e.ok()?.file_name().to_str()?.strip_prefix("frb")?.parse().ok()).filter(|s| valid_slot(*s)).collect())
        .unwrap_or_default()
}

/// Let the boxes' traffic past another firewall on the server, for as long as this runs: Docker and
/// ufw drop what they don't know, and either may be put here, or turned on, at any time. What a box
/// may do isn't theirs to say but `rules`', which come first and whose drop is the last word.
pub fn stay_let_through() {
    let changes = Changes::listen().inspect_err(|e| eprintln!("forkrail-helper: the kernel's word of its rules: {e}")).ok();
    loop {
        if let Err(e) = let_through() {
            eprintln!("forkrail-helper: another firewall: {e}");
        }
        match &changes {
            Some(changes) => changes.wait(OTHERS_LOOK),
            None => std::thread::sleep(OTHERS_LOOK),
        }
    }
}

/// What the kernel tells of changes to its rules, whoever made them.
struct Changes(OwnedFd);

impl Changes {
    fn listen() -> std::io::Result<Self> {
        // SAFETY: plain system calls; the descriptor is ours alone, and the address lives on.
        unsafe {
            let fd = libc::socket(libc::AF_NETLINK, libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, libc::NETLINK_NETFILTER);
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let fd = OwnedFd::from_raw_fd(fd);
            let mut at: libc::sockaddr_nl = std::mem::zeroed();
            at.nl_family = libc::AF_NETLINK as libc::sa_family_t;
            at.nl_groups = RULES_CHANGES;
            if libc::bind(fd.as_raw_fd(), (&raw const at).cast(), size_of::<libc::sockaddr_nl>() as libc::socklen_t) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(Self(fd))
        }
    }

    /// Until something changed and it's quiet again, or `longest` is over.
    fn wait(&self, longest: Duration) {
        if !self.come(longest) {
            return;
        }
        let since = Instant::now();
        while since.elapsed() < OTHERS_SETTLED && self.come(OTHERS_SETTLE) {}
    }

    /// Whether one came within `longest`. All that did are done with then: only that they came
    /// counts, and that some were lost says it too.
    fn come(&self, longest: Duration) -> bool {
        let mut on = libc::pollfd { fd: self.0.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one pollfd of ours.
        if unsafe { libc::poll(&raw mut on, 1, longest.as_millis() as i32) } <= 0 {
            return false;
        }
        let mut one = [0u8; 4096];
        // SAFETY: it writes no more than `one` has. What's longer is cut off.
        while unsafe { libc::recv(self.0.as_raw_fd(), one.as_mut_ptr().cast(), one.len(), 0) } > 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOBUFS) {}
        true
    }
}

fn let_through() -> Result<(), String> {
    // iptables makes its tables when asked for them: only where somebody else has.
    let there = run("nft", &["list", "tables"], "")?.lines().any(|t| t.trim() == "table ip filter") || std::fs::read_to_string("/proc/net/ip_tables_names").is_ok_and(|t| t.lines().any(|t| t == "filter"));
    if !there {
        return Ok(());
    }
    for rule in OTHERS_RULES {
        let args = |what: &'static str| [["-w", "5", what].as_slice(), rule].concat();
        // Once there, it's found at each look.
        if run("iptables", &args("-C"), "").is_err() {
            run("iptables", &args("-I"), "")?;
        }
    }
    Ok(())
}

/// Let boxes reach these of the server's ports, and no other of the apps'; `apart`, at `OWN_PORT`.
pub fn open(ports: &[u16], apart: bool) -> Result<(), String> {
    if let Some(port) = ports.iter().find(|p| !forkrail_common::ports::is_a_hosts(**p)) {
        return Err(format!("{port} isn't an app's port"));
    }
    let list = ports.iter().map(u16::to_string).collect::<Vec<_>>().join(", ");
    let add = if ports.is_empty() { String::new() } else { format!("add element inet forkrail ports {{ {list} }}\n") };
    let asked = format!("flush map inet forkrail asked\nadd element inet forkrail asked {{ {} }}\n", asked(&list, apart));
    // The router says its ports when it starts, as it does once apps have moved here.
    run("nft", &["-f", "-"], &format!("flush set inet forkrail ports\n{add}{asked}{}", ours()))?;
    match apart {
        true => crate::unit::write(APART, "", 0o400)?,
        false => drop(std::fs::remove_file(APART)),
    }
    crate::unit::write(PORTS, &list, 0o400)
}

/// Where a box's connection to one of the server's own addresses goes, by the port it asks for.
fn asked(ports: &str, apart: bool) -> String {
    let to = |port: &str| format!("{port} : {}", if apart { OWN_PORT.to_string() } else { port.to_owned() });
    ["80", "443"].into_iter().chain(ports.split(", ").filter(|p| !p.is_empty())).map(to).collect::<Vec<_>>().join(", ")
}

/// Let boxes reach the server's Postgres, from when there is one: until then the port is whoever's.
pub fn open_postgres() -> Result<(), String> {
    run("nft", &["add", "element", "inet", "forkrail", "postgres", &format!("{{ {POSTGRES_PORT} }}")], "").map(drop)
}

/// The table: `boxes` are those that run, `ports` the apps' that are open, as in `PORTS`, `apart` is as
/// in `APART`, and `outside` the interface to the internet, where the server only passes packets on for
/// the boxes' sake: then nobody out there is let through to the other networks it's in.
fn rules(dns: &[Ipv4Addr], boxes: &[u16], ports: &str, apart: bool, postgres: bool, outside: Option<&str>) -> String {
    let dns: Vec<String> = dns.iter().map(Ipv4Addr::to_string).collect();
    let dns = dns.join(", ");
    let boxes: Vec<String> = boxes.iter().map(|s| element(*s)).collect();
    let boxes = if boxes.is_empty() { String::new() } else { format!("elements = {{ {} }}", boxes.join(", ")) };
    let asked = asked(ports, apart);
    let ports = if ports.is_empty() { String::new() } else { format!("elements = {{ {ports} }}") };
    let postgres = if postgres { format!("elements = {{ {POSTGRES_PORT} }}") } else { String::new() };
    // What a container's published port brings in has another address by then.
    let through = outside.map_or_else(String::new, |outside| format!("iifname \"{outside}\" ct state new ct status != dnat drop"));
    let range = |slots: std::ops::RangeInclusive<u16>| format!("{}-{}", address(*slots.start()), address(*slots.end()));
    let (own, builds) = (range(OWN_SLOTS), range(BUILD_SLOTS));
    format!(
        r#"table inet forkrail {{}}
delete table inet forkrail
table inet forkrail {{
  set boxes {{ type ifname . ipv4_addr; {boxes} }}
  set dns {{ type ipv4_addr; elements = {{ {dns} }} }}
  set ports {{ type inet_service; {ports} }}
  map asked {{ type inet_service : inet_service; elements = {{ {asked} }} }}
  set postgres {{ type inet_service; {postgres} }}
  set ours {{ type ipv4_addr; flags timeout; }}
  set not_public {{ type ipv4_addr; flags interval; auto-merge; elements = {{ {NOT_PUBLIC} }} }}
  set open {{ type ipv4_addr; flags dynamic; size 65535; }}
  set to_router {{ type ipv4_addr; flags dynamic; size 65535; }}
  chain spoofed {{
    type filter hook prerouting priority -310; policy accept;
    iifname "frb*" meta nfproto != ipv4 drop
    iifname "frb*" iifname . ip saddr != @boxes drop
  }}
  chain to_us {{
    type nat hook prerouting priority -100; policy accept;
    iifname "frb*" ip daddr {HOST_ADDRESS} tcp dport {POSTGRES_PORT_IN_BOX} dnat ip to {HOST_ADDRESS}:{POSTGRES_PORT}
    iifname "frb*" ip daddr @ours meta l4proto tcp dnat ip to {HOST_ADDRESS} : tcp dport map @asked
  }}
  chain to_server {{
    type filter hook input priority -10; policy accept;
    iifname "frb*" jump box_to_server
    iifname != "lo" ip daddr 198.18.0.0/16 drop
  }}
  chain box_to_server {{
    ct state established,related accept
    ip daddr {HOST_ADDRESS} ct status dnat ct state new add @open {{ ip saddr ct count over {MAX_CONNECTIONS} }} reject
    ip daddr {HOST_ADDRESS} ct status dnat tcp dport {{ 80, 443, {OWN_PORT} }} accept
    ip daddr {HOST_ADDRESS} ct status dnat tcp dport @ports accept
    ip daddr {HOST_ADDRESS} ct state new add @to_router {{ ip saddr ct count over {MAX_TO_ROUTER} }} reject
    ip daddr {HOST_ADDRESS} tcp dport @postgres accept
    ip saddr {builds} ip daddr {HOST_ADDRESS} tcp dport {{ {BUILD_API_PORT}, {STORE_PORT} }} accept
    ip saddr {builds} ip daddr {HOST_ADDRESS} drop
    ip saddr {own} ip daddr {HOST_ADDRESS} tcp dport {{ {STORE_PORT}, {LOGS_PORT} }} accept
    ip daddr {HOST_ADDRESS} tcp dport {{ {RUNTIME_API_PORT}, {TUNNEL_PORT} }} accept
    ip daddr {HOST_ADDRESS} drop
    ct state new add @open {{ ip saddr ct count over {MAX_CONNECTIONS} }} reject
    ip daddr != 127.0.0.0/8 tcp dport {{ 80, 443 }} accept
    ip daddr != 127.0.0.0/8 tcp dport @ports accept
    drop
  }}
  chain through {{
    type filter hook forward priority -10; policy accept;
    iifname "frb*" jump box_to_world
    oifname "frb*" ct state established,related accept
    oifname "frb*" drop
    {through}
  }}
  chain box_to_world {{
    oifname "frb*" drop
    ct state established,related accept
    ct state new add @open {{ ip saddr ct count over {MAX_CONNECTIONS} }} reject
    ip daddr @dns meta l4proto {{ tcp, udp }} th dport 53 accept
    ip daddr @not_public reject with icmp type admin-prohibited
    accept
  }}
  chain leaving {{
    type nat hook postrouting priority 100; policy accept;
    # The server's own, to itself, keeps the address that it's told by.
    ip saddr {HOST_ADDRESS} return
    ip saddr 198.18.0.0/16 oifname != "frb*" masquerade
  }}
}}
"#
    )
}

/// The hardware address of box `slot`'s outer end: `02:` is for addresses no maker gave out.
fn hardware(slot: u16) -> String {
    let [high, low] = slot.to_be_bytes();
    format!("02:66:72:62:{high:02x}:{low:02x}")
}

fn element(slot: u16) -> String {
    format!("\"{}\" . {}", interface(slot), address(slot))
}

/// Give box `slot` its network.
pub fn add(slot: u16) -> Result<(), String> {
    let (name, ip) = (interface(slot), address(slot));
    // What a stop that failed halfway left.
    let _ = remove(slot);
    run("ip", &["netns", "add", &name], "")?;
    let made = (|| {
        // The outer end's hardware address is said, not left to chance: a cloud's own rule may wait
        // for network cards by how theirs begin (cloud-init's at Hetzner, 86:), and would take one
        // box in sixty-four for a card just plugged in.
        run("ip", &["link", "add", &name, "address", &hardware(slot), "type", "veth", "peer", "name", "eth0", "netns", &name], "")?;
        // No IPv6 on either end, before the interfaces are up.
        let _ = std::fs::write(format!("/proc/sys/net/ipv6/conf/{name}/disable_ipv6"), "1");
        run("ip", &["-batch", "-"], &format!("link set {name} up\nroute replace {ip}/32 dev {name}\n"))?;
        let inside = format!("link set lo up\naddress add {ip}/32 dev eth0\nlink set eth0 up\nroute add {HOST_ADDRESS} dev eth0\nroute add default via {HOST_ADDRESS} dev eth0\n");
        run("ip", &["-netns", &name, "-batch", "-"], &inside)?;
        run("nft", &["add", "element", "inet", "forkrail", "boxes", &format!("{{ {} }}", element(slot))], "")
    })();
    if made.is_err() {
        let _ = remove(slot);
    }
    made.map(drop)
}

/// Take box `slot`'s network away: its namespace, and both ends of its interface with it.
pub fn remove(slot: u16) -> Result<(), String> {
    let name = interface(slot);
    let _ = run("nft", &["delete", "element", "inet", "forkrail", "boxes", &format!("{{ {} }}", element(slot))], "");
    // The interface first: the namespace lives on while anything holds it.
    let _ = run("ip", &["link", "delete", &name], "");
    match std::path::Path::new(&namespace_path(slot)).exists() {
        true => run("ip", &["netns", "delete", &name], "").map(drop),
        false => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_resolver_on_the_server_itself_is_no_use_to_a_box() {
        assert_eq!(nameservers("# x\nnameserver 127.0.0.53\noptions edns0\n"), Vec::<Ipv4Addr>::new());
        assert_eq!(nameservers("nameserver 185.12.64.1\nnameserver 185.12.64.2\nnameserver 2a01:4ff:ff00::add:1\nsearch .\n"), ["185.12.64.1".parse::<Ipv4Addr>().unwrap(), "185.12.64.2".parse().unwrap()]);
    }

    #[test]
    fn its_addresses_before_a_move_count_for_a_while() {
        let router = "FORKRAIL_BASE_DOMAIN=apps.example.com\nFORKRAIL_ADDRESS=203.0.113.7\n";
        assert_eq!(ours_of(router, "", 5), "flush set inet forkrail ours\nadd element inet forkrail ours { 203.0.113.7 }\n");
        let moved = "FORKRAIL_MOVED_FROM=198.51.100.4,203.0.113.7,x\nFORKRAIL_MOVED_FROM_UNTIL=1000\n";
        assert_eq!(ours_of(router, moved, 400), "flush set inet forkrail ours\nadd element inet forkrail ours { 203.0.113.7, 198.51.100.4 timeout 600s }\n");
        assert_eq!(ours_of("", moved, 1000), "flush set inet forkrail ours\n");
    }

    #[test]
    fn the_rules_name_every_box_that_runs() {
        let rules = rules(&PUBLIC_DNS, &[1, 300], "5001, 20000", true, true, Some("eth0"));
        assert!(rules.contains("set ports { type inet_service; elements = { 5001, 20000 } }"), "{rules}");
        assert!(rules.contains(r#"elements = { "frb1" . 198.18.1.1, "frb300" . 198.18.2.44 }"#), "{rules}");
        assert!(rules.contains("ip saddr 198.18.16.61-198.18.16.128 ip daddr 198.18.0.1 tcp dport { 9003, 9004 } accept"), "{rules}");
        assert!(rules.contains("set postgres { type inet_service; elements = { 9006 } }"), "{rules}");
        assert!(rules.contains("iifname \"eth0\" ct state new ct status != dnat drop"), "{rules}");
        assert!(rules.contains("elements = { 80 : 9007, 443 : 9007, 5001 : 9007, 20000 : 9007 } }"), "{rules}");
        let none = super::rules(&PUBLIC_DNS, &[], "", false, false, None);
        assert!(none.contains("elements = { 80 : 80, 443 : 443 } }"), "{none}");
        assert!(!none.contains("status != dnat"));
        assert!(none.contains("set boxes { type ifname . ipv4_addr;  }") && none.contains("set postgres { type inet_service;  }"));
    }
}

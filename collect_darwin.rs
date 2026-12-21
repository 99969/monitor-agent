//! macOS-only metric collection.
//!
//! Unlike the Linux agent, macOS exposes everything through BSD-style syscalls
//! rather than `/proc` and `/sys`:
//!
//! * CPU: Mach `host_statistics(HOST_CPU_LOAD_INFO)` -- the only source of
//!   system-wide cumulative CPU ticks on macOS (there is no `kern.cp_times`).
//! * Memory: Mach `host_statistics64(HOST_VM_INFO64)` + `hw.memsize`.
//! * Load / boot time / hostname / OS version: `sysctlbyname`.
//! * Addresses: `getifaddrs(3)` (via the cross-platform `if_addrs` crate).
//! * Interface byte counters: the `NET_RT_IFLIST2` routing socket, whose
//!   `if_msghdr2.ifm_data` is a `struct if_data64` with 64-bit counters.
//!   `getifaddrs`' `ifa_data` only carries the 32-bit `struct if_data`, which
//!   wraps every few seconds on a busy link, so the routing socket is used for
//!   the lifetime totals the hub accumulates.
//! * Disk: `getfsstat(2)` for the mount table, `statvfs` per mount.
//! * TCP/UDP sockets: `net.inet.{tcp,udp}.pcblist`, walked by each record's
//!   self-described length (same scheme `sockstat(1)` uses).
//! * Processes: `proc_listpids`.
//!
//! The public types ([`Facts`], [`Metrics`], [`Ifaces`], [`Collector`]) and
//! their method signatures mirror the Linux module exactly, so `main.rs` and
//! the hub see one contract across both platforms.

use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::mem;
use std::net::IpAddr;
use std::ptr;
use std::slice;
use std::sync::Once;
use std::time::Instant;

use serde::Serialize;

/// Interfaces that carry neither this machine's traffic nor its identity.
///
/// macOS names the real NIC `en0`/`en1` (Wi-Fi, Ethernet, Thunderbolt); those
/// are deliberately *not* skipped. Everything else here is loopback, a tunnel,
/// or a bridge/virtual device created by a hypervisor or VPN.
const SKIP_IFACES: &[&str] = &[
    "lo",      // loopback (lo0)
    "bridge",  // vmware / Parallels bridges (bridge0, bridge100)
    "utun",    // userland tunnels (WireGuard app, VPN, NE)
    "tun",
    "tap",
    "wg",      // third-party wireguard
    "tailscale",
    "zt",      // ZeroTier
    "gif",     // generic tunnel
    "stf",     // 6to4
    "awdl",    // Apple Wireless Direct Link (awdl0)
    "llw",     // Low Latency WLAN (llw0)
    "vnic",    // Parallels virtual NIC
    "vmnet",   // VMware virtual network
    "pktap",   // packet tap
    "pflog",   // packet filter log
    "p2p",     // awdl peer-to-peer
    "feth",    // Apple internal
    "ap",      // personal-hotspot AP (ap1)
    "anpi",    // Apple internal
];

/// Filesystem types that must not count toward disk totals.
const SKIP_FSTYPES: &[&str] = &[
    "devfs",
    "tmpfs",
    "autofs",
    "smbfs",
    "cifs",
    "nfs",
    "nfs4",
    "afpfs",
    "webdav",
    "ftp",
    "mtmfs",
    "volfs",
    "linprocfs",
    "linsysfs",
    "fdescfs",
    "procfs",
];

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Facts {
    pub hostname: String,
    pub os: String,
    pub kernel: String,
    pub arch: String,
    pub virt: String,
    pub cpu_name: String,
    pub cpu_cores: u32,
    pub agent_version: String,
    /// The host's own addresses, public ones first; see [`pick`]. The hub sees
    /// only the family the agent connected over.
    pub ipv4: String,
    pub ipv6: String,
}

#[derive(Serialize, Debug, Clone, Default, PartialEq)]
pub struct Metrics {
    /// Names the span over which `net_rx_total` and `net_tx_total` readings
    /// are comparable. The hub only tests it for equality, and a change makes
    /// it re-baseline rather than book the difference. macOS has no boot_id
    /// file; `kern.boottime` (seconds since the epoch) serves: it changes when
    /// the counters restart at zero. A digest of the summed interfaces
    /// follows, so an interface joining the sum within one boot does not have
    /// its lifetime bytes booked as traffic.
    pub boot_id: String,
    /// The `--iface` this agent runs with, empty for the default rules. Shown
    /// by the panel.
    pub iface: String,
    pub uptime: u64,
    pub cpu: f32,
    pub load: [f32; 3],
    pub mem_total: u64,
    pub mem_used: u64,
    pub swap_total: u64,
    pub swap_used: u64,
    pub disk_total: u64,
    pub disk_used: u64,
    /// Kernel lifetime byte counters. The hub accumulates these; the agent
    /// stores nothing and does not attempt to survive a reboot.
    pub net_rx_total: u64,
    pub net_tx_total: u64,
    pub net_rx: u64,
    pub net_tx: u64,
    pub tcp: u32,
    pub udp: u32,
    pub procs: u32,
}

/// The traffic filter set by `--iface`: full interface names separated by
/// commas.
///
/// A plain entry makes the list the whole answer: nothing unlisted is counted.
/// Only the machine's owner knows which port carries the counted traffic. A
/// listed name is counted whatever the built-in rules say. An entry starting
/// with `-` removes that interface from what is counted otherwise. Exclusions
/// win over inclusions.
#[derive(Default)]
pub struct Ifaces {
    spec: String,
    only: Vec<String>,
    skip: Vec<String>,
}

impl Ifaces {
    pub fn parse(spec: &str) -> Result<Self, String> {
        let entries: Vec<&str> = spec.split(',').map(str::trim).filter(|e| !e.is_empty()).collect();
        let mut ifaces = Self { spec: entries.join(","), ..Self::default() };
        for entry in entries {
            let (list, name) = match entry.strip_prefix('-') {
                Some(name) => (&mut ifaces.skip, name),
                None => (&mut ifaces.only, entry),
            };
            if name.is_empty() || name.starts_with('-') || name.contains(char::is_whitespace) {
                return Err(format!(
                    "--iface: {entry:?} is not an interface name; give full names separated by commas"
                ));
            }
            list.push(name.to_owned());
        }
        Ok(ifaces)
    }

    fn counts(&self, name: &str) -> bool {
        if self.skip.iter().any(|n| n == name) {
            return false;
        }
        if !self.only.is_empty() {
            return self.only.iter().any(|n| n == name);
        }
        !skip_iface(name)
    }
}

/// See [`Metrics::boot_id`].
fn epoch(boot_time: u64, names: impl Iterator<Item = String>) -> String {
    let mut names: Vec<String> = names.collect();
    names.sort();
    let digest = names
        .join("\n")
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
    format!("{boot_time}/{digest:016x}")
}

#[derive(Default)]
pub struct Collector {
    ifaces: Ifaces,
    prev_cpu: Option<(u64, u64)>,
    /// When the last sample was taken, and each counted interface's counters.
    prev_net_at: Option<Instant>,
    prev_net: HashMap<String, (u64, u64)>,
}

impl Collector {
    pub fn new(ifaces: Ifaces) -> Self {
        Self { ifaces, ..Self::default() }
    }

    /// The interfaces the traffic totals include at this moment.
    pub fn counted_ifaces(&self) -> Vec<String> {
        raw_if_counters().into_iter().filter(|(name, ..)| self.ifaces.counts(name)).map(|(name, ..)| name).collect()
    }

    fn counted(&self) -> Vec<(String, u64, u64)> {
        raw_if_counters().into_iter().filter(|(name, ..)| self.ifaces.counts(name)).collect()
    }

    /// Memory, swap and disk totals as a report carries them, for the first
    /// hello of a session alone. Kept out of [`Facts`] so a floating total
    /// (e.g. ZFS) does not resend the hello every minute.
    pub fn capacities(&self) -> [(&'static str, u64); 3] {
        [
            ("mem_total", memory().0),
            ("swap_total", swap().0),
            ("disk_total", disk_usage(&real_mount_points()).0),
        ]
    }

    pub fn facts(&self) -> Facts {
        let (v4, v6) = addresses();
        let (cpu_name, cpu_cores) = cpu_info();
        Facts {
            hostname: sysctl_string("kern.hostname").unwrap_or_else(|| "unknown".into()),
            os: os_name(),
            kernel: sysctl_string("kern.osrelease").unwrap_or_else(|| "unknown".into()),
            arch: std::env::consts::ARCH.into(),
            virt: virtualization(),
            cpu_name,
            cpu_cores,
            agent_version: env!("CARGO_PKG_VERSION").into(),
            ipv4: v4,
            ipv6: v6,
        }
    }

    pub fn collect(&mut self) -> Metrics {
        let (mem_total, mem_used) = memory();
        let (swap_total, swap_used) = swap();
        let (disk_total, disk_used) = disk_usage(&real_mount_points());
        let counted = self.counted();
        let (rx_total, tx_total) = totals(&counted);
        let boot_time = sysctl_boottime_secs().unwrap_or(0);
        let boot_id = epoch(boot_time, counted.iter().map(|(name, ..)| name.clone()));
        let (rx, tx) = self.net_rate(&counted, Instant::now());
        let (tcp, udp) = conn_counts();

        Metrics {
            boot_id,
            iface: self.ifaces.spec.clone(),
            uptime: uptime(),
            cpu: self.cpu_percent(),
            load: loadavg(),
            mem_total,
            mem_used,
            swap_total,
            swap_used,
            disk_total,
            disk_used,
            net_rx_total: rx_total,
            net_tx_total: tx_total,
            net_rx: rx,
            net_tx: tx,
            tcp,
            udp,
            procs: proc_count(),
        }
    }

    /// CPU busy share since the previous call. The first call has no baseline
    /// and reports 0 rather than a since-boot average.
    fn cpu_percent(&mut self) -> f32 {
        let Some(now) = cpu_times() else {
            return 0.0;
        };
        let pct = self.prev_cpu.map_or(0.0, |prev| busy_percent(prev, now));
        self.prev_cpu = Some(now);
        pct
    }

    /// Per interface, over those in both samples: one joining brings a lifetime
    /// counter that is not this interval's traffic, and one whose counter
    /// restarted moved backwards. Either would otherwise read as a burst in the
    /// history. Kept in memory only; a restarted agent reports no rate once.
    fn net_rate(&mut self, counted: &[(String, u64, u64)], now: Instant) -> (u64, u64) {
        let rate = match self.prev_net_at {
            Some(t) => {
                let secs = now.saturating_duration_since(t).as_secs_f64();
                let (rx, tx) = counted
                    .iter()
                    .filter_map(|(name, rx, tx)| {
                        let (prx, ptx) = self.prev_net.get(name)?;
                        Some((rx.saturating_sub(*prx), tx.saturating_sub(*ptx)))
                    })
                    .fold((0u64, 0u64), |(a, b), (r, t)| (a.saturating_add(r), b.saturating_add(t)));
                if secs <= 0.0 {
                    (0, 0)
                } else {
                    ((rx as f64 / secs) as u64, (tx as f64 / secs) as u64)
                }
            }
            None => (0, 0),
        };
        self.prev_net_at = Some(now);
        self.prev_net = counted.iter().map(|(n, r, t)| (n.clone(), (*r, *t))).collect();
        rate
    }
}

// ---------------------------------------------------------------------------
// sysctl plumbing
// ---------------------------------------------------------------------------

/// One string-valued sysctl, read by name via `sysctlbyname`.
fn sysctl_string(name: &str) -> Option<String> {
    let c = CString::new(name).ok()?;
    let mut len = 0usize;
    if unsafe { libc::sysctlbyname(c.as_ptr(), ptr::null_mut(), &mut len, ptr::null_mut(), 0) } != 0
        || len == 0
    {
        return None;
    }
    let mut buf = vec![0u8; len];
    if unsafe { libc::sysctlbyname(c.as_ptr(), buf.as_mut_ptr().cast(), &mut len, ptr::null_mut(), 0) } != 0 {
        return None;
    }
    while buf.last() == Some(&0) {
        buf.pop();
    }
    String::from_utf8(buf).ok()
}

/// One integer-valued sysctl, read by name. macOS returns 32-bit ints for some
/// names and 64-bit for others; whichever it is, the low bytes carry the value.
fn sysctl_u64(name: &str) -> Option<u64> {
    let c = CString::new(name).ok()?;
    let mut len = mem::size_of::<u64>();
    let mut val: u64 = 0;
    if unsafe {
        libc::sysctlbyname(
            c.as_ptr(),
            (&mut val as *mut u64).cast(),
            &mut len,
            ptr::null_mut(),
            0,
        )
    } != 0
    {
        return None;
    }
    if len == 4 {
        Some(val & 0xffff_ffff)
    } else if len >= 8 {
        Some(val)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// CPU
// ---------------------------------------------------------------------------

/// `(total, idle)` across all CPUs, from Mach `host_statistics(HOST_CPU_LOAD_INFO)`.
/// The four `cpu_ticks` states are USER, SYSTEM, IDLE, NICE; busy is
/// everything except IDLE.
// `libc::mach_host_self` is marked deprecated in favour of the `mach2` crate,
// but pulling in a second Mach binding for one call is not worth it.
#[allow(deprecated)]
fn cpu_times() -> Option<(u64, u64)> {
    let host = unsafe { libc::mach_host_self() };
    let mut info = libc::host_cpu_load_info { cpu_ticks: [0; libc::CPU_STATE_MAX as usize] };
    let mut count: libc::mach_msg_type_number_t = libc::HOST_CPU_LOAD_INFO_COUNT;
    let rc = unsafe {
        libc::host_statistics(
            host,
            libc::HOST_CPU_LOAD_INFO,
            &mut info as *mut _ as *mut libc::integer_t,
            &mut count,
        )
    };
    if rc != 0 {
        return None;
    }
    let t = info.cpu_ticks;
    let total = t.iter().map(|v| *v as u64).sum();
    let idle = t[libc::CPU_STATE_IDLE as usize] as u64;
    Some((total, idle))
}

/// Busy share between two `(total, idle)` readings.
fn busy_percent(prev: (u64, u64), now: (u64, u64)) -> f32 {
    let ((pt, pi), (total, idle)) = (prev, now);
    if total <= pt {
        return 0.0;
    }
    let dt = (total - pt) as f32;
    let di = idle.saturating_sub(pi) as f32;
    ((dt - di) / dt * 100.0).clamp(0.0, 100.0)
}

/// One, two and fifteen-minute load, from `getloadavg(3)`.
fn loadavg() -> [f32; 3] {
    let mut loads = [0.0f64; 3];
    let n = unsafe { libc::getloadavg(loads.as_mut_ptr(), 3) };
    if n < 3 {
        return [0.0; 3];
    }
    loads.map(|v| v as f32)
}

fn uptime() -> u64 {
    let boot = sysctl_boottime_secs().unwrap_or(0);
    now_secs().saturating_sub(boot)
}

/// `kern.boottime` as raw seconds since the epoch, read as a `struct timeval`
/// (first field `tv_sec`).
fn sysctl_boottime_secs() -> Option<u64> {
    let c = CString::new("kern.boottime").ok()?;
    #[repr(C)]
    struct TimeVal {
        sec: i64,
        _pad: i64,
    }
    let mut tv = TimeVal { sec: 0, _pad: 0 };
    let mut len = mem::size_of::<TimeVal>();
    if unsafe { libc::sysctlbyname(c.as_ptr(), (&mut tv as *mut TimeVal).cast(), &mut len, ptr::null_mut(), 0) } != 0 {
        return None;
    }
    u64::try_from(tv.sec).ok()
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn os_name() -> String {
    sysctl_string("kern.osproductversion")
        .map(|v| format!("macOS {v}"))
        .unwrap_or_else(|| "macOS".into())
}

// ---------------------------------------------------------------------------
// Memory
// ---------------------------------------------------------------------------

/// `(total, used)` in bytes.
///
/// `total` is `hw.memsize`. `used` is the App + Wired working set:
/// `(active_count + wire_count) * page_size`. This matches Activity Monitor's
/// "Memory Used" (cached files are reported separately and intentionally not
/// counted here), and is what `free`-style tools show on macOS.
#[allow(deprecated)]
fn memory() -> (u64, u64) {
    let total = sysctl_u64("hw.memsize").unwrap_or(0);
    let page = sysctl_u64("hw.pagesize").filter(|v| *v > 0).unwrap_or(4096).max(1);
    let mut vm: libc::vm_statistics64 = unsafe { mem::zeroed() };
    let mut count: libc::mach_msg_type_number_t = libc::HOST_VM_INFO64_COUNT;
    let rc = unsafe {
        libc::host_statistics64(
            libc::mach_host_self(),
            libc::HOST_VM_INFO64,
            &mut vm as *mut _ as *mut libc::integer_t,
            &mut count,
        )
    };
    if rc != 0 {
        return (total, 0);
    }
    let active = vm.active_count as u64 * page;
    let wire = vm.wire_count as u64 * page;
    let used = active.saturating_add(wire).min(total);
    (total, used)
}

/// `struct xsw_usage` from `<sys/sysctl.h>`. `total`/`avail`/`used` are already
/// counted in **bytes**, despite the `pagesize` member sitting alongside them:
/// Apple's own `sysctl(8)` prints them as `xsu_total / (1024.0 * 1024.0)` to get
/// MiB (`S_xswusage` in system_cmds/sysctl/sysctl.c), with no page scaling.
/// Multiplying here would overstate swap 4096-fold.
#[repr(C)]
struct XswUsage {
    total: u64,
    avail: u64,
    used: u64,
    pagesize: u32,
    encrypted: u32,
}

/// `(total, used)` swap, from `vm.swapusage`.
///
/// Swap is a set of files under `/private/var/vm` that the kernel grows on
/// demand, so the total moves as the machine is used; that is why this is read
/// every round rather than cached in `Facts`. If the sysctl is unavailable
/// (no swap configured, or a restricted context) both figures are zero and the
/// panel simply shows no swap.
fn swap() -> (u64, u64) {
    let name = match CString::new("vm.swapusage") {
        Ok(c) => c,
        Err(_) => return (0, 0),
    };
    let mut val: XswUsage = unsafe { mem::zeroed() };
    let mut len = mem::size_of::<XswUsage>();
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&mut val as *mut XswUsage).cast(),
            &mut len,
            ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || len < mem::size_of::<XswUsage>() {
        return (0, 0);
    }
    let _ = val.pagesize; // reported alongside, but the byte counts need no scaling
    (val.total, val.used)
}

// ---------------------------------------------------------------------------
// Disk
// ---------------------------------------------------------------------------

/// `getfsstat(2)` returns every mounted filesystem with its `struct statfs`.
/// The skip list drops pseudo and network filesystems. APFS spreads one
/// physical disk across several volumes (e.g. `/` and `/System/Volumes/Data`);
/// deduplicating by the underlying `diskN` keeps the totals from being counted
/// several times over.
fn real_mount_points() -> Vec<String> {
    let statfs_size = mem::size_of::<libc::statfs>();
    let mut buf = vec![0u8; statfs_size * 256];
    let n = unsafe { libc::getfsstat(buf.as_mut_ptr().cast(), buf.len() as libc::c_int, libc::MNT_WAIT) };
    if n <= 0 {
        return vec!["/".to_owned()];
    }
    let rows: &[libc::statfs] = unsafe { slice::from_raw_parts(buf.as_ptr().cast(), n as usize) };
    let mut seen = Vec::new();
    let mut out = Vec::new();
    for row in rows {
        let fstype = f2s(&row.f_fstypename);
        if skip_fstype(&fstype) {
            continue;
        }
        let mount = f2s(&row.f_mntonname);
        let from = f2s(&row.f_mntfromname);
        let key = disk_key(&from);
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        out.push(mount);
    }
    if out.is_empty() {
        out.push("/".to_owned());
    }
    out
}

fn f2s(f: &[libc::c_char]) -> String {
    let bytes: Vec<u8> = f.iter().take_while(|&&c| c != 0).map(|&c| c as u8).collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Reduce a `f_mntfromname` like `/dev/disk1s1s1` or `disk1s5` to its physical
/// disk `disk1`, so APFS volumes on one disk deduplicate.
fn disk_key(from: &str) -> String {
    let f = from.trim_start_matches('/').trim_start_matches("dev/").trim_start_matches('/');
    if let Some(pos) = f.find("disk") {
        let rest = &f[pos + 4..];
        let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
        return format!("disk{}", &rest[..end]);
    }
    f.to_owned()
}

/// `used = total - free`, exactly what df reports. Blocking, on the thread that
/// also runs the reporting loop. The skip list above keeps network filesystems
/// from reaching statvfs, where a dead server would hang the agent.
fn disk_usage(mounts: &[String]) -> (u64, u64) {
    let mut total = 0u64;
    let mut used = 0u64;
    for m in mounts {
        let Ok(s) = rustix::fs::statvfs(m.as_str()) else { continue };
        let bs = if s.f_frsize > 0 { s.f_frsize } else { s.f_bsize };
        total = total.saturating_add(s.f_blocks.saturating_mul(bs));
        used = used.saturating_add(s.f_blocks.saturating_sub(s.f_bfree).saturating_mul(bs));
    }
    (total, used)
}

fn skip_fstype(fstype: &str) -> bool {
    SKIP_FSTYPES.iter().any(|s| fstype == *s || fstype.starts_with(s.trim()))
}

// ---------------------------------------------------------------------------
// Network
// ---------------------------------------------------------------------------

/// `(name, rx bytes, tx bytes)` for every interface, read from the
/// `NET_RT_IFLIST2` routing socket.
///
/// Each message is an `if_msghdr2` whose `ifm_data` is a `struct if_data64`
/// with 64-bit `ifi_ibytes`/`ifi_obytes` -- the correct, non-wrapping source
/// for the lifetime totals the hub accumulates. The interface name comes from a
/// separate `getifaddrs` pass keyed by index, because the routing socket's
/// `sockaddr_dl` offsets are not worth hand-parsing.
fn raw_if_counters() -> Vec<(String, u64, u64)> {
    match selector_counters() {
        Ok((sel, v)) => {
            net_info(&format!(
                "interface counters from routing socket (selector {sel})"
            ));
            v
        }
        Err(e) => {
            net_warn(&format!(
                "no 64-bit interface counters available ({e}); falling back to \
                 getifaddrs counters, which wrap at 4 GiB"
            ));
            getifaddrs_counters()
        }
    }
}

/// Routing-socket selectors worth trying for "interface list with 64-bit
/// counters" (`if_msghdr2` records).
///
/// `NET_RT_IFLIST2` is not exported by any public macOS header -- it is absent
/// from the macOS SDK's `<net/route.h>`, `<net/if.h>` and `<sys/sysctl.h>` --
/// so there is nothing trustworthy to compile against, and guessing wrong fails
/// silently: the kernel happily answers a neighbouring selector with a
/// different message stream, nothing matches `RTM_IFINFO2`, and the agent ends
/// up reporting no network at all. So ask the kernel instead, and keep the
/// first selector that answers with `RTM_IFINFO2` records naming interfaces
/// `getifaddrs` also sees.
///
/// `6` leads because it is what actually works: confirmed empirically on an
/// Intel Mac (`--dump-net` reports `interface counters from routing socket
/// (selector 6)`). The rest stay as spares for macOS versions we have not run
/// on -- the cost of trying them is one sysctl each, and only on failure.
const IFLIST2_SELECTORS: [libc::c_int; 8] = [6, 4, 5, 3, 2, 1, 7, 8];

/// The selector that worked, cached after first use. `0` = undecided,
/// `NO_SELECTOR` = we established that none of them work.
static IFLIST2_SELECTOR: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
const NO_SELECTOR: isize = -1;

/// Choose a routing-socket selector once, then reuse it.
fn selector_counters() -> Result<(libc::c_int, Vec<(String, u64, u64)>), String> {
    use std::sync::atomic::Ordering;

    let cached = IFLIST2_SELECTOR.load(Ordering::Relaxed);
    if cached != 0 {
        if cached == NO_SELECTOR {
            return Err("no selector produced interface messages".into());
        }
        return iflist2_counters(cached as libc::c_int).map(|v| (cached as libc::c_int, v));
    }

    let mut last = String::from("every candidate returned nothing");
    for sel in IFLIST2_SELECTORS {
        match iflist2_counters(sel) {
            Ok(v) if v.iter().any(|(name, _, _)| !name.is_empty()) => {
                IFLIST2_SELECTOR.store(sel as isize, Ordering::Relaxed);
                return Ok((sel, v));
            }
            Ok(_) => last = format!("selector {sel} returned no RTM_IFINFO2 records"),
            Err(e) => last = format!("selector {sel}: {e}"),
        }
    }
    IFLIST2_SELECTOR.store(NO_SELECTOR, Ordering::Relaxed);
    Err(last)
}

/// One-shot stderr note: called every round, so it must not repeat.
fn net_warn(msg: &str) {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| eprintln!("monitor-agent: {msg}"));
}

/// One-shot stderr note for the healthy path, useful to see the selector picked.
fn net_info(msg: &str) {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| eprintln!("monitor-agent: {msg}"));
}

/// `(name, rx bytes, tx bytes)` for every interface, from the routing socket.
///
/// Each message is an `if_msghdr2` whose `ifm_data` is a `struct if_data64`
/// with 64-bit `ifi_ibytes`/`ifi_obytes` -- the correct, non-wrapping source
/// for the lifetime totals the hub accumulates. The interface name comes from a
/// separate `getifaddrs` pass keyed by index, because the routing socket's
/// `sockaddr_dl` offsets are not worth hand-parsing.
fn iflist2_counters(selector: libc::c_int) -> Result<Vec<(String, u64, u64)>, String> {
    // 1) index -> name, from getifaddrs' AF_LINK records.
    let mut index_to_name: HashMap<u16, String> = HashMap::new();
    let mut addrs: *mut libc::ifaddrs = ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut addrs) } == 0 {
        let mut cur = addrs;
        while !cur.is_null() {
            let ifa = unsafe { &*cur };
            if !ifa.ifa_addr.is_null()
                && unsafe { (*ifa.ifa_addr).sa_family as i32 } == libc::AF_LINK
            {
                let name = unsafe { CStr::from_ptr(ifa.ifa_name) }.to_string_lossy().into_owned();
                let sdl = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_dl) };
                index_to_name.entry(sdl.sdl_index).or_insert(name);
            }
            cur = ifa.ifa_next;
        }
        unsafe { libc::freeifaddrs(addrs) };
    }

    // 2) routing socket: NET_RT_IFLIST2 -> buffer of if_msghdr2 messages.
    // libc declares sysctl's name vector as `*mut c_int` (the kernel does not
    // write to it, but the signature predates const-correctness). The fifth
    // slot is the routing-socket selector; see IFLIST2_SELECTORS.
    let mut mib = [libc::CTL_NET, libc::AF_ROUTE, 0, 0, selector, 0];
    let mut len = 0usize;
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as u32,
            ptr::null_mut(),
            &mut len,
            ptr::null_mut(),
            0,
        )
    } != 0
        || len == 0
    {
        return Err(format!("sizing sysctl failed: {}", io_err()));
    }
    let mut buf = vec![0u8; len];
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as u32,
            buf.as_mut_ptr().cast(),
            &mut len,
            ptr::null_mut(),
            0,
        )
    } != 0
    {
        return Err(format!("second sysctl failed: {}", io_err()));
    }
    // The kernel may have written fewer bytes than it offered first time round.
    if len == 0 {
        return Err("routing socket returned an empty list".into());
    }

    // if_msghdr2: msglen(u16), version(u8), type(u8), addrs(i32), flags(i32),
    // index(u16), pad, snd_len/snd_maxlen/snd_drops/timer(i32 x4),
    // if_data64 at offset 32.
    const RTM_IFINFO2: u8 = 0x12;
    let mut out = Vec::new();
    let mut off = 0usize;
    while off + 8 <= len {
        let msglen = u16::from_ne_bytes([buf[off], buf[off + 1]]) as usize;
        let msgtype = buf[off + 3];
        if msglen < 8 || off + msglen > len {
            break;
        }
        if msgtype == RTM_IFINFO2 {
            let ifm_index = u16::from_ne_bytes([buf[off + 12], buf[off + 13]]);
            let data: IfData64 =
                unsafe { ptr::read_unaligned(buf.as_ptr().add(off + 32) as *const IfData64) };
            let name = index_to_name.get(&ifm_index).cloned().unwrap_or_default();
            out.push((name, data.ifi_ibytes, data.ifi_obytes));
        }
        off += msglen;
    }
    Ok(out)
}

/// The errno of the most recent syscall, thread-local and so safe to read
/// immediately after the call that may have failed.
fn io_err() -> String {
    std::io::Error::last_os_error().to_string()
}

/// Fallback interface statistics from `getifaddrs`, whose `ifa_data` points at
/// the 32-bit `struct if_data`.
///
/// Those counters wrap every few seconds to minutes on a busy link, which is
/// why the routing socket is preferred. This exists so a Mac where the routing
/// socket is unavailable still reports a plausible number rather than nothing --
/// but it is never the primary path, and it is announced on stderr when used.
fn getifaddrs_counters() -> Vec<(String, u64, u64)> {
    let mut out = Vec::new();
    let mut addrs: *mut libc::ifaddrs = ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut addrs) } != 0 {
        return out;
    }
    let mut cur = addrs;
    while !cur.is_null() {
        let ifa = unsafe { &*cur };
        if !ifa.ifa_addr.is_null()
            && unsafe { (*ifa.ifa_addr).sa_family as i32 } == libc::AF_LINK
            && !ifa.ifa_data.is_null()
        {
            let name = unsafe { CStr::from_ptr(ifa.ifa_name) }.to_string_lossy().into_owned();
            // struct if_data: 8 bytes of u_char, then mtu/metric/baudrate/
            // ipackets/ierrors/opackets/oerrors/collisions, so ibytes lands
            // at +40 and obytes at +44.
            let base = ifa.ifa_data as *const u8;
            let ibytes = unsafe { ptr::read_unaligned(base.add(40) as *const u32) };
            let obytes = unsafe { ptr::read_unaligned(base.add(44) as *const u32) };
            out.push((name, u64::from(ibytes), u64::from(obytes)));
        }
        cur = ifa.ifa_next;
    }
    unsafe { libc::freeifaddrs(addrs) };
    out
}

/// Print every interface with its counters and whether it is counted, then
/// exit. Diagnostic: `monitor-agent --dump-net`.
pub fn dump_net() {
    let specs = std::env::args()
        .skip_while(|a| a != "--iface")
        .nth(1)
        .unwrap_or_default();
    let ifaces = Ifaces::parse(&specs).unwrap_or_default();
    println!("--iface: {:?}", specs);
    println!("{:<12} {:>16} {:>16}  {}", "interface", "rx bytes", "tx bytes", "counted");
    let mut rows = raw_if_counters();
    // raw_if_counters prints the source it settled on; echo it here too so a
    // diagnostic run is self-contained.
    println!("{:<12} {:>16} {:>16}  {}", "interface", "rx bytes", "tx bytes", "counted");
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    if rows.is_empty() {
        println!("(no interfaces reported by either source)");
    }
    for (name, rx, tx) in rows {
        println!("{name:<12} {rx:>16} {tx:>16}  {}", if ifaces.counts(&name) { "yes" } else { "no" });
    }
    std::process::exit(0);
}

/// `struct if_data64` (net/if_var.h), the 64-bit statistics block carried by
/// `if_msghdr2.ifm_data` on macOS. `ifi_ibytes` (RX) sits at +64, `ifi_obytes`
/// (TX) at +72. The trailing `timeval` is read as padding; only the counters
/// above it are used.
#[repr(C)]
struct IfData64 {
    ifi_type: u8,
    ifi_typelen: u8,
    ifi_physical: u8,
    ifi_addrlen: u8,
    ifi_hdrlen: u8,
    ifi_recvquota: u8,
    ifi_xmitquota: u8,
    ifi_unused1: u8,
    ifi_mtu: u32,
    ifi_metric: u32,
    ifi_baudrate: u64,
    ifi_ipackets: u64,
    ifi_ierrors: u64,
    ifi_opackets: u64,
    ifi_oerrors: u64,
    ifi_collisions: u64,
    ifi_ibytes: u64,
    ifi_obytes: u64,
    ifi_imcasts: u64,
    ifi_omcasts: u64,
    ifi_iqdrops: u64,
    ifi_noproto: u64,
    ifi_recvtiming: u32,
    ifi_xmittiming: u32,
    ifi_lastchange: [u64; 2],
}

const _: () = {
    // 8 bytes of header + 2 words + 11 u64 (baudrate..noproto) + 8 (timing) +
    // 16 (timeval) = 136. A drift would mean the read above hits the wrong
    // counters; the build stops instead.
    assert!(mem::size_of::<IfData64>() == 136);
};

fn skip_iface(name: &str) -> bool {
    SKIP_IFACES.iter().any(|p| name.starts_with(p))
}

/// Sums the kernel's lifetime byte counters of the counted interfaces, one
/// count per byte on the wire.
fn totals(counted: &[(String, u64, u64)]) -> (u64, u64) {
    counted.iter().fold((0, 0), |(rx, tx), (_, r, t)| (rx.saturating_add(*r), tx.saturating_add(*t)))
}

/// One address of each family the machine holds, public first.
fn addresses() -> (String, String) {
    let held: Vec<IpAddr> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|i| !skip_iface(&i.name) && !i.is_link_local() && i.is_oper_up())
        .map(|i| i.ip())
        .collect();
    pick(&held)
}

/// A public address before any other, then a stable v6; ties keep the
/// kernel's order.
fn pick(held: &[IpAddr]) -> (String, String) {
    let best = |v6: bool| {
        held.iter()
            .filter(|ip| ip.is_ipv6() == v6)
            .min_by_key(|ip| !is_public(**ip))
            .map_or_else(String::new, ToString::to_string)
    };
    (best(false), best(true))
}

/// Globally routable. Excluded on the v4 side: RFC 1918, CGNAT (100.64/10),
/// loopback, link-local, 0/8, 192.0.0/24, 198.18/15, multicast and reserved.
/// On the v6 side only 2000::/3 counts, leaving out ULA, link-local and
/// loopback. The hub applies the same ranges; the three lists change together.
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || a == 0
                || a >= 224
                || (a == 100 && b & 0xc0 == 64)
                || (a == 192 && b == 0 && c == 0)
                || (a == 198 && b & 0xfe == 18))
        }
        IpAddr::V6(v6) => v6.segments()[0] & 0xe000 == 0x2000,
    }
}

// ---------------------------------------------------------------------------
// Sockets and processes
// ---------------------------------------------------------------------------

/// TCP and UDP connection counts.
fn conn_counts() -> (u32, u32) {
    (inpcb_count("net.inet.tcp.pcblist"), inpcb_count("net.inet.udp.pcblist"))
}

/// Count the per-PCB records in a `pcblist` sysctl, walking by each record's
/// self-described length (the `xi_len`/`xig_len` leading the header and every
/// xinpcb). The first record is the `xinpgen` header and is skipped. Bounds are
/// checked every step, so a layout that differs from what is assumed here
/// yields zero rather than reading past the buffer.
fn inpcb_count(name: &str) -> u32 {
    let c = match CString::new(name) {
        Ok(c) => c,
        Err(_) => return 0,
    };
    let mut len = 0usize;
    if unsafe { libc::sysctlbyname(c.as_ptr(), ptr::null_mut(), &mut len, ptr::null_mut(), 0) } != 0
        || len < 4
    {
        return 0;
    }
    let mut buf = vec![0u8; len];
    if unsafe { libc::sysctlbyname(c.as_ptr(), buf.as_mut_ptr().cast(), &mut len, ptr::null_mut(), 0) } != 0 {
        return 0;
    }
    let mut count = 0u32;
    let mut off = 0usize;
    let mut first = true;
    while off + 4 <= len {
        let rec = u32::from_ne_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]) as usize;
        if rec < 4 || off + rec > len {
            break;
        }
        if !first {
            count += 1;
        }
        first = false;
        off += rec;
    }
    count
}

/// Processes visible to this machine, from `proc_listpids`.
fn proc_count() -> u32 {
    extern "C" {
        fn proc_listpids(type_: libc::c_int, typeinfo: u32, buffer: *mut libc::c_void, buffersize: libc::c_int)
            -> libc::c_int;
    }
    const PROC_ALL_PIDS: libc::c_int = 1;
    let n = unsafe { proc_listpids(PROC_ALL_PIDS, 0, ptr::null_mut(), 0) };
    if n <= 0 {
        return 0;
    }
    (n as u64 / 4) as u32
}

// ---------------------------------------------------------------------------
// Identity
// ---------------------------------------------------------------------------

fn cpu_info() -> (String, u32) {
    let name = sysctl_string("machdep.cpu.brand_string").unwrap_or_else(|| "unknown".into());
    let cores = sysctl_u64("hw.logicalcpu").filter(|v| *v > 0).unwrap_or(1) as u32;
    (name, cores)
}

/// A Mac runs under a hypervisor when the kernel reports one (Parallels,
/// VMware Fusion, and friends set `kern.hv_vmm_present`).
fn virtualization() -> String {
    if sysctl_u64("kern.hv_vmm_present").unwrap_or(0) == 1 {
        return "vm".into();
    }
    "none".into()
}

/// macOS has no `ProtectHome`-style shadowed mounts; reported as none.
///
/// `main` reaches this only on Linux, which is the sole platform whose unit
/// file mounts a tmpfs over a real filesystem.
#[allow(dead_code)]
pub fn shadowed_mounts(_text: &str) -> Vec<String> {
    Vec::new()
}

/// macOS has no PID-1 mount namespace hiding disks from a sandboxed service;
/// reported as none. Mirrors the Linux API so `main.rs` compiles unchanged.
#[allow(dead_code)]
pub fn hidden_mounts(_host: &str, _own: &str) -> Vec<String> {
    Vec::new()
}

/// macOS disks are reachable through `statvfs`; there is no unreadable-mount
/// case to report. Mirrors the Linux API so `main.rs` compiles unchanged.
#[allow(dead_code)]
pub fn unreadable_mounts(_text: &str) -> Vec<(String, rustix::io::Errno)> {
    Vec::new()
}

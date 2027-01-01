//! OMT source discovery + advertising over mDNS/DNS-SD (`_omt._tcp`).
//!
//! OMT is a discovery-first protocol (like NDI): senders advertise a named
//! service and receivers browse for it by name, then resolve to host:port.

use std::collections::{BTreeSet, VecDeque};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};

const SERVICE_TYPE: &str = "_omt._tcp.local.";

/// The longest name a service can have, in bytes (RFC 6763 section 4.1.1).
/// A longer one can't be advertised.
const MAX_NAME: usize = 63;

/// This device's name, as it should appear in an OMT source name. Set it at
/// startup where the OS hostname is unusable - on Android `gethostname()`
/// returns "localhost" - or to match the name another protocol (NDI) uses.
static MACHINE_NAME: Mutex<Option<String>> = Mutex::new(None);

/// Prefix of the synthetic mDNS host name an [`Advertiser`] publishes
/// (`{prefix}-{port}.local.`). Cosmetic; receivers only use its addresses.
static HOST_PREFIX: Mutex<Option<String>> = Mutex::new(None);

pub fn set_advertised_host_prefix(prefix: &str) {
    let cleaned: String = prefix
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(MAX_NAME - "-65535".len())
        .collect();
    *HOST_PREFIX.lock().unwrap() = (!cleaned.is_empty()).then_some(cleaned);
}

pub fn set_machine_name(name: &str) {
    let cleaned = name.trim().trim_matches('.').to_uppercase();
    if !cleaned.is_empty() {
        *MACHINE_NAME.lock().unwrap() = Some(cleaned);
    }
}

/// The discovery name OMT uses for a source: `MACHINE (Name)`.
///
/// Mandatory, not cosmetic: libomt's `OMTAddress.IsValid()` requires both
/// parentheses and `Create()` returns null without them, so a receiver
/// silently DISCARDS a bare-named record - it can never appear in its source
/// list. Dots are stripped from the label exactly as libomt does, because
/// Windows DNS-SD rejects them.
///
/// A name that would be longer than the 63 bytes mDNS allows is shortened:
/// the machine's part first, so that one machine's sources stay apart.
pub fn full_source_name(name: &str) -> String {
    let machine = MACHINE_NAME
        .lock()
        .unwrap()
        .clone()
        .or_else(|| {
            // Desktop default. Mobile apps should call set_machine_name:
            // neither variable exists there.
            std::env::var("COMPUTERNAME")
                .or_else(|_| std::env::var("HOSTNAME"))
                .ok()
        })
        .unwrap_or_else(|| "OMT".to_string());
    let machine = machine.split('.').next().unwrap_or("OMT").to_uppercase();
    fit(&machine, &name.replace('.', ""))
}

/// `machine (name)` within [`MAX_NAME`]. The name stays whole if one character
/// of the machine's still fits beside it.
fn fit(machine: &str, name: &str) -> String {
    const ROOM: usize = MAX_NAME - " ()".len();
    let least = machine.chars().next().map_or(0, char::len_utf8);
    let name = start(name, ROOM - least).trim_end();
    let machine = start(machine, ROOM - name.len()).trim_end();
    format!("{machine} ({name})")
}

/// The first `max` bytes of `s` at most, in whole characters.
fn start(s: &str, max: usize) -> &str {
    let end = (0..=max.min(s.len())).rev().find(|&i| s.is_char_boundary(i));
    &s[..end.unwrap_or(0)]
}

/// Whether `heard` is the name `cut` with a number after it, as mDNS renames a
/// service whose name is taken: "name (2)", with the name's end cut off to
/// make room.
fn is_renamed(heard: &str, cut: &str) -> bool {
    let Some((name, number)) = heard.strip_suffix(')').and_then(|h| h.rsplit_once(" (")) else {
        return false;
    };
    let digits = !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit());
    // Up to three bytes less, for a character that didn't fit whole.
    digits && cut.starts_with(name) && name.len() + " ()".len() + number.len() + 3 >= cut.len()
}

/// The OMT source name in a service's full name, e.g. "HOST (Source)": the
/// instance label, without its escapes and the `._omt._tcp.local.` after it.
fn name_of(full: &str) -> String {
    mdns_sd::instance_name_unescaped(full).replace("\\ ", " ")
}

/// An mDNS daemon on the chosen interface (see [`crate::net`]).
fn mdns() -> Result<ServiceDaemon, String> {
    mdns_on(crate::net::preferred_interface())
}

/// An mDNS daemon on `ip` alone, or on every interface for `None`.
fn mdns_on(ip: Option<Ipv4Addr>) -> Result<ServiceDaemon, String> {
    let daemon = ServiceDaemon::new().map_err(|e| format!("mDNS: {e}"))?;
    crate::net::restrict_mdns_to(&daemon, ip);
    Ok(daemon)
}

/// A search for OMT sources; dropping it ends it.
///
/// It asks the daemon again after 1.5 s, then 3 s, 6 s and so on. A sender that
/// restarts takes its name back within a second. A search that began in
/// between hears the old one's goodbye first, and mdns-sd then takes the new
/// one's records for known ones and reports nothing. Asked again, it reports
/// all it knows.
struct Search {
    daemon: ServiceDaemon,
    /// The latest answer last. One before it ends once the daemon has turned
    /// to the next, so that no event is lost.
    answers: VecDeque<mdns_sd::Receiver<ServiceEvent>>,
    again: Instant,
    wait: Duration,
}

impl Search {
    fn new() -> Result<Self, String> {
        let wait = Duration::from_millis(1500);
        let mut search =
            Self { daemon: mdns()?, answers: VecDeque::new(), again: Instant::now() + wait, wait };
        search.ask()?;
        Ok(search)
    }

    fn ask(&mut self) -> Result<(), String> {
        let answer = self.daemon.browse(SERVICE_TYPE).map_err(|e| format!("mDNS browse: {e}"))?;
        self.answers.push_back(answer);
        Ok(())
    }

    /// The next event, or `None` if none comes before `end`.
    fn next(&mut self, end: Instant) -> Option<ServiceEvent> {
        loop {
            let now = Instant::now();
            if now >= end {
                return None;
            }
            if now >= self.again {
                self.wait = (self.wait * 2).min(Duration::from_secs(3600));
                self.again = now + self.wait;
                if let Err(e) = self.ask() {
                    log::warn!("OMT: {e}");
                }
            }
            let left = end.min(self.again).saturating_duration_since(now);
            match self.answers.front()?.recv_timeout(left) {
                Ok(event) => return Some(event),
                Err(e) if e == mdns_sd::RecvTimeoutError::Disconnected => {
                    if self.answers.len() > 1 {
                        self.answers.pop_front();
                    } else {
                        std::thread::sleep(left);
                    }
                }
                Err(_) => {}
            }
        }
    }
}

impl Drop for Search {
    fn drop(&mut self) {
        let _ = self.daemon.shutdown();
    }
}

/// Browses for OMT sources on the LAN, returning their names (sorted, unique).
/// Blocks up to `timeout_ms`.
pub fn discover(timeout_ms: u64) -> Vec<String> {
    let Ok(mut search) = Search::new() else {
        return Vec::new();
    };
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut names = BTreeSet::new();
    while let Some(event) = search.next(deadline) {
        if let ServiceEvent::ServiceResolved(info) = event {
            names.insert(name_of(&info.fullname));
        }
    }
    names.into_iter().collect()
}

/// A running [`watch`]; dropping it stops browsing.
pub struct Watch {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// How long the first report waits for answers, so it isn't an empty list
/// sent a moment before the first sources resolve.
const SETTLE: Duration = Duration::from_millis(1500);

/// Browses for OMT sources until the returned [`Watch`] is dropped, calling
/// `on_change` on its own thread with the full, sorted list whenever a
/// source appears or goes away. The first call comes after a short settle,
/// even with no sources.
pub fn watch(on_change: impl Fn(Vec<String>) + Send + 'static) -> Result<Watch, String> {
    let mut search = Search::new()?;
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let thread = std::thread::Builder::new()
        .name("omt-discovery".into())
        .spawn(move || {
            let started = Instant::now();
            let mut names = BTreeSet::new();
            let mut reported: Option<BTreeSet<String>> = None;
            while !flag.load(Ordering::Relaxed) {
                match search.next(Instant::now() + Duration::from_millis(250)) {
                    Some(ServiceEvent::ServiceResolved(info)) => {
                        names.insert(name_of(&info.fullname));
                    }
                    Some(ServiceEvent::ServiceRemoved(_, full)) => {
                        names.remove(&name_of(&full));
                    }
                    _ => {}
                }
                let settled = started.elapsed() >= SETTLE;
                if settled && reported.as_ref() != Some(&names) {
                    on_change(names.iter().cloned().collect());
                    reported = Some(names.clone());
                }
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(Watch { stop, thread: Some(thread) })
}

/// Resolves an OMT source name to a `host:port` string. Blocks up to
/// `timeout_ms`. Returns the first usable address.
///
/// No service can have a name longer than 63 bytes. libomt still reports such
/// a name for its sender on a machine with a long one, and macOS advertises
/// its first 63 bytes. So a longer name finds the source with that start,
/// unless more than one could be meant: then this returns `None`.
pub fn resolve(name: &str, timeout_ms: u64) -> Option<String> {
    if name.len() > MAX_NAME {
        return resolve_cut(name, timeout_ms);
    }
    let mut search = Search::new().ok()?;
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    // Prefer a routable IPv4 address. mdns-sd returns an unordered address set
    // that often includes link-local IPv6 (fe80::…) — which can't be dialed
    // without a scope id and needs bracket notation — so never just take the
    // first. Keep a bracketed global-IPv6 fallback but wait for IPv4.
    let mut result: Option<String> = None;
    while let Some(event) = search.next(deadline) {
        match event {
            ServiceEvent::ServiceResolved(info) => {
                if name_of(&info.fullname) == name {
                    let addrs: Vec<IpAddr> = info.addresses.iter().map(|a| a.to_ip_addr()).collect();
                    match dialable(&addrs, info.port) {
                        Some((addr, true)) => {
                            result = Some(addr);
                            break;
                        }
                        Some((addr, false)) if result.is_none() => result = Some(addr),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    result
}

/// `host:port` of the best address, and whether it is IPv4.
fn dialable(addrs: &[IpAddr], port: u16) -> Option<(String, bool)> {
    if let Some(v4) = addrs.iter().find(|a| a.is_ipv4()) {
        return Some((format!("{v4}:{port}"), true));
    }
    addrs.iter().find(|a| is_global_v6(a)).map(|v6| (format!("[{v6}]:{port}"), false))
}

/// [`resolve`] for a name longer than a service's can be.
fn resolve_cut(name: &str, timeout_ms: u64) -> Option<String> {
    let cut = start(name, MAX_NAME);
    let mut search = Search::new().ok()?;
    let mut deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut found: Option<(String, bool)> = None;
    let mut renamed = BTreeSet::new();
    while let Some(event) = search.next(deadline) {
        match event {
            ServiceEvent::ServiceResolved(info) => {
                let heard = name_of(&info.fullname);
                if is_renamed(&heard, cut) {
                    renamed.insert(heard);
                } else if heard == cut {
                    let addrs: Vec<IpAddr> = info.addresses.iter().map(|a| a.to_ip_addr()).collect();
                    if let Some(addr) = dialable(&addrs, info.port) {
                        if found.is_none() {
                            // Time for another source that could be meant.
                            deadline = deadline.min(Instant::now() + SETTLE);
                        }
                        if addr.1 || found.is_none() {
                            found = Some(addr);
                        }
                    }
                }
            }
            ServiceEvent::ServiceRemoved(_, full) => {
                renamed.remove(&name_of(&full));
            }
            _ => {}
        }
    }
    let (addr, _) = found?;
    if !renamed.is_empty() {
        log::warn!("OMT source {name:?} could be {cut:?} or {renamed:?}: taking none of them");
        return None;
    }
    log::info!("OMT source {name:?} found as {cut:?}, the 63 bytes that mDNS carries: {addr}");
    Some(addr)
}

/// A non-link-local IPv6 address (dialable without a scope id).
fn is_global_v6(addr: &IpAddr) -> bool {
    match addr {
        IpAddr::V6(v6) => (v6.segments()[0] & 0xffc0) != 0xfe80,
        IpAddr::V4(_) => false,
    }
}

/// A registered `_omt._tcp` advertisement, so a sender is discoverable by
/// every OMT receiver while it runs; unregisters on drop.
pub struct Advertiser {
    daemon: ServiceDaemon,
    fullname: String,
}

impl Advertiser {
    /// Advertises `name` on `port`. Addresses are auto-detected from the host's
    /// interfaces (`enable_addr_auto`), so no IP needs to be supplied.
    ///
    /// The record is published as `MACHINE (name)` - see [`full_source_name`].
    /// Publishing the bare `name` makes the source invisible to every libomt
    /// receiver, which is to say to every other OMT application.
    pub fn new(name: &str, port: u16) -> Option<Self> {
        Self::on(name, port, None)
    }

    /// Advertises `name` on `port` at `address` alone, the one a sender
    /// listens on, or like [`Self::new`] for `None` (the chosen interface of
    /// [`crate::net`], else every one). A receiver handed another address
    /// would find nothing listening there.
    pub fn on(name: &str, port: u16, address: Option<Ipv4Addr>) -> Option<Self> {
        let ip = address.or_else(crate::net::preferred_interface);
        let daemon = mdns_on(ip).ok()?;
        // A synthetic, unique host name; the actual A records are filled in by
        // enable_addr_auto() from the live interfaces.
        let prefix = HOST_PREFIX
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| "omt".into());
        let host = format!("{prefix}-{port}.local.");
        // With an address chosen, advertise it alone; otherwise let mdns-sd
        // fill in every live interface.
        let info = match ip {
            Some(ip) => ServiceInfo::new(
                SERVICE_TYPE,
                &full_source_name(name),
                &host,
                ip.to_string().as_str(),
                port,
                None,
            )
            .ok()?,
            None => ServiceInfo::new(SERVICE_TYPE, &full_source_name(name), &host, "", port, None)
                .ok()?
                .enable_addr_auto(),
        };
        let fullname = info.get_fullname().to_string();
        daemon.register(info).ok()?;
        Some(Self { daemon, fullname })
    }
}

impl Drop for Advertiser {
    fn drop(&mut self) {
        let _ = self.daemon.unregister(&self.fullname);
        // The goodbye goes out on the daemon's own thread, which a process
        // that exits right after this would take down with it: wait for the
        // daemon to have worked through both.
        if let Ok(done) = self.daemon.shutdown() {
            let _ = done.recv_timeout(Duration::from_secs(1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_names_carry_the_machine_and_lose_dots() {
        set_machine_name("studio-pc.local");
        assert_eq!(full_source_name("Program 1.0"), "STUDIO-PC (Program 10)");
    }

    #[test]
    fn long_names_are_shortened_to_what_mdns_carries() {
        let as_it_is = format!("{} ({})", "M".repeat(30), "n".repeat(30));
        assert_eq!(fit(&"M".repeat(30), &"n".repeat(30)), as_it_is);
        // The machine's part gives way, without a space left at its end.
        assert_eq!(fit(&"M".repeat(70), "Camera 1"), format!("{} (Camera 1)", "M".repeat(52)));
        assert_eq!(fit("STUDIO PC", &"n".repeat(53)), format!("STUDIO ({})", "n".repeat(53)));
        assert_eq!(fit("STUDIO-PC", &"n".repeat(59)), format!("S ({})", "n".repeat(59)));
        // The source's name only if it doesn't fit even so.
        assert_eq!(fit("STUDIO-PC", &"n".repeat(60)), format!("S ({})", "n".repeat(59)));
        // Whole characters only.
        assert_eq!(fit(&"É".repeat(40), "Kamera"), format!("{} (Kamera)", "É".repeat(27)));
        assert_eq!(fit("ÉCRAN", &"雪".repeat(40)), format!("ÉC ({})", "雪".repeat(19)));
    }

    #[test]
    fn a_name_that_was_taken_is_told_from_another_source() {
        let cut = &format!("{} (Cam", "M".repeat(58))[..63];
        let renamed = |n: u32| format!("{} ({n})", &cut[..60 - n.to_string().len()]);
        assert!(is_renamed(&renamed(2), cut) && is_renamed(&renamed(12), cut));
        assert!(!is_renamed(cut, cut));
        assert!(!is_renamed("MMMM (2)", cut), "a short name of its own");
        assert!(!is_renamed(&format!("{} (Cam)", "M".repeat(57)), cut));
        assert_eq!(start("雪雪", 4), "雪");
    }

    #[test]
    fn a_full_name_gives_the_source_name() {
        assert_eq!(name_of("STUDIO-PC (Program)._omt._tcp.local."), "STUDIO-PC (Program)");
        assert_eq!(name_of("STUDIO-PC (Program 1\\.0)._omt._tcp.local."), "STUDIO-PC (Program 1.0)");
    }

    #[test]
    fn link_local_v6_is_not_dialable() {
        assert!(!is_global_v6(&"fe80::1".parse().unwrap()));
        assert!(is_global_v6(&"2001:db8::1".parse().unwrap()));
        assert!(!is_global_v6(&"192.168.1.2".parse().unwrap()));
    }

    /// By the time an advertiser is gone its record is withdrawn, so a
    /// process may exit at once.
    #[test]
    fn an_advertiser_withdraws_its_record_before_it_is_gone() {
        crate::network::allowed();
        let advertiser = Advertiser::new("Goodbye Test", 6999).expect("advertise");
        let daemon = advertiser.daemon.clone();
        let metrics = || daemon.get_metrics().unwrap().recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(metrics().get("unregister"), None);
        drop(advertiser);
        let status = daemon.status().unwrap().recv_timeout(Duration::from_millis(1)).unwrap();
        assert!(matches!(status, mdns_sd::DaemonStatus::Shutdown), "still at work: {status:?}");
    }
}

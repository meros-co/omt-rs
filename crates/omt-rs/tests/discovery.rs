//! Advertising, discovering and resolving over real mDNS, in a test program of
//! its own because the machine's name is one setting for the whole process.
//! These need multicast.

use std::net::{Ipv4Addr, UdpSocket};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use omt::send::{Sender, SenderConfig};

mod network;

/// The machine name every test here advertises under.
const MACHINE: &str = "OMTRSTEST";

/// A sender is found by its name, and its name resolves to its port.
#[test]
fn discovery_finds_an_advertised_sender() {
    network::allowed();
    omt::discovery::set_machine_name(MACHINE);
    let mut config = SenderConfig::new("Discovery Check", 640, 360, (30, 1));
    config.port = 0;
    let tx = Sender::new(config).unwrap();
    let name = format!("{MACHINE} (Discovery Check)");
    let found = (0..4).any(|_| omt::discovery::discover(3000).iter().any(|n| *n == name));
    assert!(found, "{name} not discovered");
    let addr = omt::discovery::resolve(&name, 5000).expect("resolve");
    assert!(addr.ends_with(&format!(":{}", tx.port())), "{addr}");
}

/// A watch reports an advertised sender, then its removal.
#[test]
fn the_watch_reports_a_sender_coming_and_going() {
    network::allowed();
    omt::discovery::set_machine_name(MACHINE);
    let lists: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
    let seen = lists.clone();
    let _watch = omt::discovery::watch(move |l| seen.lock().unwrap().push(l)).expect("watch");
    let advertiser = omt::discovery::Advertiser::new("Watched", 6499).expect("advertise");
    let name = omt::discovery::full_source_name("Watched");
    let latest_has = |want: bool| {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(15) {
            let has = lists.lock().unwrap().last().is_some_and(|l| l.contains(&name));
            if has == want {
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        false
    };
    assert!(latest_has(true), "{name} never appeared: {:?}", lists.lock().unwrap());
    drop(advertiser);
    assert!(latest_has(false), "{name}'s removal was never reported");
    let all = lists.lock().unwrap();
    assert!(all.windows(2).all(|w| w[0] != w[1]), "repeated a list: {all:?}");
}

/// An mDNS answer about the source `label`: all its records, to live for
/// `ttl` s. With 0 s it is the source's goodbye.
fn answer(label: &str, ttl: u32) -> Vec<u8> {
    fn name(labels: &[&str]) -> Vec<u8> {
        let mut out = Vec::new();
        for l in labels {
            out.push(l.len() as u8);
            out.extend(l.as_bytes());
        }
        out.push(0);
        out
    }
    let service = name(&["_omt", "_tcp", "local"]);
    let instance = name(&[label, "_omt", "_tcp", "local"]);
    let host = name(&["omt-goodbye-test", "local"]);
    let port = [&[0, 0, 0, 0], &6498u16.to_be_bytes()[..], &host].concat();
    // An answer, of four records.
    let mut packet = vec![0, 0, 0x84, 0, 0, 0, 0, 4, 0, 0, 0, 0];
    // (name, type, class: 0x8001 for a record that has one owner, data)
    for (name, kind, class, data) in [
        (&service, 12u16, 1u16, instance.clone()),
        (&instance, 33, 0x8001, port),
        (&instance, 16, 0x8001, vec![0]),
        (&host, 1, 0x8001, vec![127, 0, 0, 1]),
    ] {
        packet.extend(name);
        packet.extend(kind.to_be_bytes());
        packet.extend(class.to_be_bytes());
        packet.extend(ttl.to_be_bytes());
        packet.extend((data.len() as u16).to_be_bytes());
        packet.extend(data);
    }
    packet
}

/// A sender that restarts takes its name back within a second. A search that
/// began in between hears the old one's goodbye first, and still finds it.
#[test]
fn a_source_that_restarts_is_found_by_a_search_that_heard_its_goodbye() {
    network::allowed();
    let label = "OMTRSTEST (Restarted)";
    let wire = UdpSocket::bind("127.0.0.1:0").unwrap();
    // On the loopback interface: macOS lets nothing from 127.0.0.1 out on
    // another one.
    socket2::SockRef::from(&wire).set_multicast_if_v4(&Ipv4Addr::LOCALHOST).unwrap();
    let say = |ttl| wire.send_to(&answer(label, ttl), "224.0.0.251:5353").unwrap();
    let lists: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
    let seen = lists.clone();
    let _watch = omt::discovery::watch(move |l| seen.lock().unwrap().push(l)).expect("watch");
    let resolving = std::thread::spawn(move || omt::discovery::resolve(label, 5000));
    let discovering = std::thread::spawn(|| omt::discovery::discover(5000));
    std::thread::sleep(Duration::from_millis(500));
    say(0);
    std::thread::sleep(Duration::from_millis(700));
    say(120);
    assert_eq!(resolving.join().unwrap().as_deref(), Some("127.0.0.1:6498"));
    let found = discovering.join().unwrap();
    assert!(found.iter().any(|n| n == label), "discovered {found:?}");
    let lists = lists.lock().unwrap();
    assert!(lists.last().is_some_and(|l| l.iter().any(|n| n == label)), "watched {lists:?}");
}

/// An IPv4 address of this machine other than loopback: the one the OS would
/// send from (no packet goes out for a UDP connect).
fn own_address() -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
    match socket.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_unspecified() => Some(ip),
        _ => None,
    }
}

/// A sender bound to an address is advertised at that address alone, not at
/// the machine's other ones, where nothing would answer a receiver.
#[test]
fn a_sender_bound_to_an_address_is_advertised_at_it_alone() {
    network::allowed();
    let Some(ip) = own_address() else {
        eprintln!("not run: this machine has no address but loopback");
        return;
    };
    omt::discovery::set_machine_name(MACHINE);
    let mut config = SenderConfig::new("Bound", 640, 360, (30, 1));
    config.port = 0;
    config.bind = Some(ip);
    let tx = Sender::new(config).unwrap();
    let daemon = mdns_sd::ServiceDaemon::new().unwrap();
    let events = daemon.browse("_omt._tcp.local.").unwrap();
    let name = omt::discovery::full_source_name("Bound");
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut addresses = None;
    while addresses.is_none() && Instant::now() < deadline {
        if let Ok(mdns_sd::ServiceEvent::ServiceResolved(info)) = events.recv_timeout(Duration::from_millis(500)) {
            if info.get_fullname().starts_with(&name) && info.get_port() == tx.port() {
                addresses = Some(info.get_addresses().iter().map(|a| a.to_ip_addr()).collect::<Vec<_>>());
            }
        }
    }
    let _ = daemon.shutdown();
    let addresses = addresses.unwrap_or_else(|| panic!("{name} was not resolved"));
    assert_eq!(addresses, vec![std::net::IpAddr::V4(ip)], "advertised at");
}

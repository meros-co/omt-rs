//! Advertising, discovering and resolving over real mDNS, in a test program of
//! its own because the machine's name is one setting for the whole process.
//! These need multicast. Windows' firewall asks about a program that opens
//! mDNS's port, so there they run only with `--include-ignored`, as CI does.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use omt::send::{Sender, SenderConfig};

/// The machine name every test here advertises under.
const MACHINE: &str = "OMTRSTEST";

/// A sender is found by its name, and its name resolves to its port.
#[test]
#[cfg_attr(windows, ignore = "opens UDP 5353 on every interface, so Windows' firewall asks")]
fn discovery_finds_an_advertised_sender() {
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
#[cfg_attr(windows, ignore = "opens UDP 5353 on every interface, so Windows' firewall asks")]
fn the_watch_reports_a_sender_coming_and_going() {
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

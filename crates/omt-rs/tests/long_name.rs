//! Senders on a machine whose name alone is longer than an mDNS name can be,
//! over real mDNS, in a test program of its own because the machine's name is
//! one setting for the whole process. This needs multicast.

use mdns_sd::{ServiceDaemon, ServiceInfo};
use omt::discovery::{Advertiser, full_source_name, resolve, set_machine_name};

mod network;

/// They are found, resolve, and stay apart.
#[test]
fn senders_on_a_machine_with_a_long_name_are_found() {
    network::allowed();
    set_machine_name("OMTRSTEST-LONG-0A1B2C3D-4E5F-6071-8293-A4B5C6D7E8F9-0A1B2C3D4E5F6071");
    let senders = [("Camera 1", 6497), ("Camera 2", 6498)].map(|(source, port)| {
        let advertiser = Advertiser::new(source, port).expect("advertise");
        (full_source_name(source), port, advertiser)
    });
    for (name, port, _) in &senders {
        assert!(name.len() <= 63 && name.starts_with("OMTRSTEST-LONG-"), "{name}");
        assert!(name.ends_with("(Camera 1)") || name.ends_with("(Camera 2)"), "{name}");
        let addr = resolve(name, 10_000).unwrap_or_else(|| panic!("{name} doesn't resolve"));
        assert!(addr.ends_with(&format!(":{port}")), "{name}: {addr}");
    }
}

/// libomt reports a sender's whole name, however long, and macOS advertises
/// the first 63 bytes. Such a name finds that sender, but none if a second one
/// was renamed because its first 63 bytes are the same.
#[test]
fn a_longer_name_finds_the_source_advertised_under_its_start() {
    network::allowed();
    let machine = "OMTRSTEST-CUT-0A1B2C3D-4E5F-6071-8293-A4B5C6D7E8F9-0A1B2C3D4E5F6071";
    let (whole, cut) = (format!("{machine} (Camera 1)"), &machine[..63]);
    let daemon = ServiceDaemon::new().expect("mDNS");
    let advertise = |name: &str, port: u16| {
        let host = format!("omt-cut-{port}.local.");
        let info = ServiceInfo::new("_omt._tcp.local.", name, &host, "", port, None).unwrap().enable_addr_auto();
        daemon.register(info).unwrap();
    };
    advertise(&cut[..62], 6494); // another source, whose name only starts the same
    advertise(cut, 6495);
    let addr = resolve(&whole, 10_000).expect("resolve");
    assert!(addr.ends_with(":6495"), "{addr}");
    assert!(resolve(cut, 10_000).is_some_and(|a| a.ends_with(":6495")), "by the name it is advertised under");

    let renamed = format!("{} (2)", &cut[..59]);
    advertise(&renamed, 6496);
    assert!(resolve(&renamed, 10_000).is_some_and(|a| a.ends_with(":6496")));
    assert_eq!(resolve(&whole, 10_000), None, "either could be meant");
    if let Ok(done) = daemon.shutdown() {
        let _ = done.recv_timeout(std::time::Duration::from_secs(5));
    }
}

//! Senders on a machine whose name alone is longer than an mDNS name can be,
//! over real mDNS, in a test program of its own because the machine's name is
//! one setting for the whole process. This needs multicast.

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
        let addr = resolve(name, 10_000).unwrap_or_else(|| panic!("{name} doesn't resolve"));
        assert!(addr.ends_with(&format!(":{port}")), "{name}: {addr}");
    }
}

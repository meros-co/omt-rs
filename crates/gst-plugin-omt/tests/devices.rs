//! The device provider against an advertised omtsink. In a file of its own:
//! mDNS needs a real interface, and the other tests' process keeps to loopback.

use std::time::Duration;

use gst::prelude::*;

#[path = "../../omt-rs/tests/network/mod.rs"]
mod network;

fn init() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        gst::init().unwrap();
        gstomt::plugin_register_static().expect("register plugin");
    });
}

fn pipeline(desc: &str) -> gst::Pipeline {
    gst::parse::launch(desc)
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap()
}

/// The device provider lists an advertised omtsink. Needs multicast.
#[test]
fn device_provider_lists_an_advertised_sink() {
    network::allowed();
    init();
    omt::discovery::set_machine_name("GSTTEST");
    let sender = pipeline(
        "videotestsrc is-live=true ! video/x-raw,format=UYVY,width=1920,height=1080 !          omtvideosink omt-name=DeviceCheck port=9792 product-name=CheckProduct manufacturer=Meros",
    );
    sender.set_state(gst::State::Playing).unwrap();
    std::thread::sleep(Duration::from_secs(1));
    let provider = gst::DeviceProviderFactory::by_name("omtdeviceprovider").expect("provider");
    let device = (0..3).find_map(|_| {
        provider
            .devices()
            .into_iter()
            .find(|d| d.display_name() == "GSTTEST (DeviceCheck)")
    });
    sender.set_state(gst::State::Null).unwrap();
    let device = device.expect("omtdeviceprovider did not list the sink");
    // The device carries the source's own sender info.
    let props = device.properties().expect("device properties");
    assert_eq!(
        props.get::<&str>("omt.source").unwrap(),
        "GSTTEST (DeviceCheck)"
    );
    assert_eq!(
        props.get::<&str>("omt.product-name").unwrap(),
        "CheckProduct"
    );
    assert_eq!(props.get::<&str>("omt.manufacturer").unwrap(), "Meros");
}

//! The elements against each other over loopback: omtsink publishes test
//! video and audio, omtsrc receives both through appsinks.

use std::time::Duration;

use omt::protocol::video_flags;
use omt::receive::{BlockingReceiver, Frame, ReceiverOptions};

use gst::prelude::*;

fn init() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        // The elements only talk to each other here.
        omt::net::set_preferred_interface("127.0.0.1");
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

fn pull(sink: &gst_app::AppSink, what: &str) -> gst::Sample {
    sink.try_pull_sample(gst::ClockTime::from_seconds(10))
        .unwrap_or_else(|| panic!("no {what} sample within 10 s"))
}

fn check_errors(p: &gst::Pipeline) {
    let bus = p.bus().unwrap();
    while let Some(msg) = bus.pop() {
        if let gst::MessageView::Error(e) = msg.view() {
            panic!(
                "{}: {} ({:?})",
                e.src().map(|s| s.path_string()).unwrap_or_default(),
                e.error(),
                e.debug()
            );
        }
    }
}

#[test]
fn omtsink_to_omtsrc_carries_video_and_audio() {
    init();
    let port = 9790;
    let sender = pipeline(&format!(
        "videotestsrc is-live=true pattern=smpte ! video/x-raw,format=UYVY,width=640,height=360,framerate=30/1 ! s.video \
         audiotestsrc is-live=true wave=sine freq=1000 ! audio/x-raw,format=F32LE,channels=2,rate=48000 ! s.audio \
         omtsink name=s omt-name=gst-loopback port={port} advertise=false"
    ));
    sender.set_state(gst::State::Playing).unwrap();
    std::thread::sleep(Duration::from_millis(500));

    let receiver = pipeline(&format!(
        "omtsrc name=r source=127.0.0.1:{port} \
         r.video ! appsink name=v sync=false \
         r.audio ! appsink name=a sync=false"
    ));
    receiver.set_state(gst::State::Playing).unwrap();
    let v = receiver
        .by_name("v")
        .unwrap()
        .downcast::<gst_app::AppSink>()
        .unwrap();
    let a = receiver
        .by_name("a")
        .unwrap()
        .downcast::<gst_app::AppSink>()
        .unwrap();

    let video = pull(&v, "video");
    let caps = video.caps().unwrap().structure(0).unwrap().to_owned();
    assert_eq!(caps.get::<i32>("width").unwrap(), 640);
    assert_eq!(caps.get::<i32>("height").unwrap(), 360);
    assert_eq!(caps.get::<&str>("format").unwrap(), "UYVY");
    assert_eq!(
        caps.get::<gst::Fraction>("framerate").unwrap(),
        gst::Fraction::new(30, 1)
    );
    let buf = video.buffer().unwrap();
    assert_eq!(buf.size(), 640 * 360 * 2);
    assert!(buf.pts().is_some());

    let audio = pull(&a, "audio");
    let caps = audio.caps().unwrap().structure(0).unwrap().to_owned();
    assert_eq!(caps.get::<i32>("rate").unwrap(), 48_000);
    assert_eq!(caps.get::<i32>("channels").unwrap(), 2);
    let map = audio.buffer().unwrap().map_readable().unwrap();
    let peak = map
        .as_slice()
        .chunks_exact(4)
        .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]).abs())
        .fold(0.0f32, f32::max);
    assert!(peak > 0.1, "audio arrived silent (peak {peak})");
    drop(map);

    // Video and audio share a time base, so their timestamps are close.
    let (vt, at) = (
        pull(&v, "video").buffer().unwrap().pts().unwrap(),
        pull(&a, "audio").buffer().unwrap().pts().unwrap(),
    );
    let skew = if vt > at { vt - at } else { at - vt };
    assert!(
        skew < gst::ClockTime::from_mseconds(500),
        "video {vt} vs audio {at}"
    );

    check_errors(&sender);
    check_errors(&receiver);
    receiver.set_state(gst::State::Null).unwrap();
    sender.set_state(gst::State::Null).unwrap();
}

#[test]
fn bgra_with_alpha_round_trips() {
    init();
    let port = 9791;
    let sender = pipeline(&format!(
        "videotestsrc is-live=true ! video/x-raw,format=BGRA,width=1920,height=1080,framerate=25/1 ! \
         omtvideosink omt-name=gst-bgra port={port} advertise=false"
    ));
    sender.set_state(gst::State::Playing).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let receiver = pipeline(&format!(
        "omtvideosrc source=127.0.0.1:{port} alpha=true ! appsink name=v sync=false"
    ));
    receiver.set_state(gst::State::Playing).unwrap();
    let v = receiver
        .by_name("v")
        .unwrap()
        .downcast::<gst_app::AppSink>()
        .unwrap();
    let sample = pull(&v, "video");
    let caps = sample.caps().unwrap().structure(0).unwrap().to_owned();
    assert_eq!(caps.get::<&str>("format").unwrap(), "BGRA");
    assert_eq!(sample.buffer().unwrap().size(), 1920 * 1080 * 4);
    check_errors(&receiver);
    receiver.set_state(gst::State::Null).unwrap();
    sender.set_state(gst::State::Null).unwrap();
}

/// BGRA goes out with the alpha flag and its alpha comes back. BGRx, which has
/// none, goes out without the flag and comes back opaque.
#[test]
fn alpha_is_sent_when_the_input_has_it() {
    init();
    for (port, format, alpha) in [(9801, "BGRA", Some(0x40u8)), (9802, "BGRx", None)] {
        let sender = pipeline(&format!(
            "videotestsrc is-live=true pattern=solid-color foreground-color=0x405ac828 ! \
             video/x-raw,format={format},width=1920,height=1080,framerate=25/1 ! \
             omtvideosink omt-name=gst-alpha port={port} advertise=false"
        ));
        sender.set_state(gst::State::Playing).unwrap();
        std::thread::sleep(Duration::from_millis(300));

        let address = format!("127.0.0.1:{port}");
        let mut receiver = BlockingReceiver::connect(&address, ReceiverOptions::default()).unwrap();
        let flags = loop {
            if let Frame::Video(v) = receiver.next_frame().unwrap() {
                break v.header.flags;
            }
        };
        assert_eq!(flags & video_flags::ALPHA != 0, alpha.is_some(), "{format}");

        let receiver = pipeline(&format!(
            "omtvideosrc source={address} alpha=true ! appsink name=v sync=false"
        ));
        receiver.set_state(gst::State::Playing).unwrap();
        let v = receiver
            .by_name("v")
            .unwrap()
            .downcast::<gst_app::AppSink>()
            .unwrap();
        let sample = pull(&v, "video");
        let map = sample.buffer().unwrap().map_readable().unwrap();
        let right = |px: &[u8]| alpha.map_or(px[3] == 255, |a| px[3].abs_diff(a) <= 2);
        assert!(
            map.as_slice().chunks(4).all(right),
            "{format}: {:?}",
            &map.as_slice()[..4]
        );
        check_errors(&receiver);
        receiver.set_state(gst::State::Null).unwrap();
        sender.set_state(gst::State::Null).unwrap();
    }
}

/// The color space survives below HD, where GStreamer and the codec would
/// guess BT.601, and the RGB picture gets its own colors back.
#[test]
fn the_color_space_is_carried_below_hd() {
    init();
    for (port, format, colorimetry) in [
        (9795, "UYVY", "bt709"),
        (9796, "UYVY", "bt601"),
        (9797, "BGRA", "sRGB"),
        (9798, "NV12", "bt601"),
    ] {
        let caps = format!(
            "video/x-raw,format={format},colorimetry={colorimetry},\
             width=1920,height=1080,framerate=25/1"
        );
        let sender = pipeline(&format!(
            "videotestsrc is-live=true pattern=solid-color foreground-color=0xff5ac828 ! {caps} ! \
             omtvideosink omt-name=gst-colors port={port} advertise=false"
        ));
        sender.set_state(gst::State::Playing).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let receiver = pipeline(&format!(
            "omtvideosrc source=127.0.0.1:{port} alpha={} ! appsink name=v sync=false",
            format == "BGRA"
        ));
        receiver.set_state(gst::State::Playing).unwrap();
        let v = receiver
            .by_name("v")
            .unwrap()
            .downcast::<gst_app::AppSink>()
            .unwrap();
        let sample = pull(&v, "video");
        let info = gst_video::VideoInfo::from_caps(sample.caps().unwrap()).unwrap();
        assert_eq!(info.colorimetry(), colorimetry.parse().unwrap(), "{caps}");
        if format == "BGRA" {
            let map = sample.buffer().unwrap().map_readable().unwrap();
            let px = &map.as_slice()[(540 * 1920 + 960) * 4..][..3];
            let want = [40u8, 200, 90];
            assert!((0..3).all(|c| px[c].abs_diff(want[c]) <= 4), "{px:?}, not {want:?}");
        }
        check_errors(&receiver);
        receiver.set_state(gst::State::Null).unwrap();
        sender.set_state(gst::State::Null).unwrap();
    }
}

/// NV12, I420 and YV12 arrive with the colors the same picture has in UYVY, so
/// none of them has its U and V mixed up.
#[test]
fn planar_4_2_0_arrives_like_uyvy() {
    init();
    let center = |port: u16, format: &str| -> [u8; 4] {
        let sender = pipeline(&format!(
            "videotestsrc is-live=true pattern=solid-color foreground-color=0xff5ac828 ! \
             video/x-raw,format={format},width=1920,height=1080,framerate=25/1 ! \
             omtvideosink omt-name=gst-420-{format} port={port} advertise=false"
        ));
        sender.set_state(gst::State::Playing).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let receiver = pipeline(&format!(
            "omtvideosrc source=127.0.0.1:{port} ! appsink name=v sync=false"
        ));
        receiver.set_state(gst::State::Playing).unwrap();
        let v = receiver
            .by_name("v")
            .unwrap()
            .downcast::<gst_app::AppSink>()
            .unwrap();
        let sample = pull(&v, "video");
        let caps = sample.caps().unwrap().structure(0).unwrap();
        assert_eq!(caps.get::<&str>("format").unwrap(), "UYVY");
        let map = sample.buffer().unwrap().map_readable().unwrap();
        let px: [u8; 4] = map.as_slice()[(540 * 1920 + 960) * 2..][..4]
            .try_into()
            .unwrap();
        check_errors(&sender);
        check_errors(&receiver);
        receiver.set_state(gst::State::Null).unwrap();
        sender.set_state(gst::State::Null).unwrap();
        px
    };
    let want = center(9803, "UYVY");
    for (port, format) in [(9804, "NV12"), (9805, "I420"), (9806, "YV12")] {
        let px = center(port, format);
        assert!(
            (0..4).all(|c| px[c].abs_diff(want[c]) <= 3),
            "{format}: {px:?}, UYVY: {want:?}"
        );
    }
}

#[test]
fn a_missing_source_errors_instead_of_hanging() {
    init();
    // Nothing listens on this port.
    let receiver = pipeline("omtvideosrc source=127.0.0.1:9799 ! fakesink");
    let result = receiver.set_state(gst::State::Playing);
    let bus = receiver.bus().unwrap();
    let error =
        bus.timed_pop_filtered(gst::ClockTime::from_seconds(10), &[gst::MessageType::Error]);
    assert!(
        result.is_err() || error.is_some(),
        "no error for an unreachable source"
    );
    receiver.set_state(gst::State::Null).unwrap();
}

/// Non-interleaved (planar) audio into omtaudiosink arrives intact.
#[test]
fn planar_audio_is_accepted() {
    init();
    let port = 9793;
    let sender = pipeline(&format!(
        "audiotestsrc is-live=true wave=sine freq=440 ! audio/x-raw,format=F32LE,channels=2,rate=48000,layout=non-interleaved !          omtaudiosink omt-name=gst-planar port={port} advertise=false"
    ));
    sender.set_state(gst::State::Playing).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let receiver = pipeline(&format!(
        "omtaudiosrc source=127.0.0.1:{port} ! appsink name=a sync=false"
    ));
    receiver.set_state(gst::State::Playing).unwrap();
    let a = receiver
        .by_name("a")
        .unwrap()
        .downcast::<gst_app::AppSink>()
        .unwrap();
    let sample = pull(&a, "audio");
    let map = sample.buffer().unwrap().map_readable().unwrap();
    let samples: Vec<f32> = map
        .as_slice()
        .chunks_exact(4)
        .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect();
    // Interleaved out: left and right carry the same sine.
    assert!(
        samples
            .chunks_exact(2)
            .all(|lr| (lr[0] - lr[1]).abs() < 1e-6)
    );
    assert!(samples.iter().any(|s| s.abs() > 0.1));
    drop(map);
    check_errors(&sender);
    receiver.set_state(gst::State::Null).unwrap();
    sender.set_state(gst::State::Null).unwrap();
}

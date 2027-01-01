//! Sender to receiver over loopback: the whole stack (framing, subscription
//! handling, VMX, audio) against itself.

use std::time::{Duration, Instant};

use omt::protocol::video_flags;
use omt::receive::{BlockingReceiver, Frame, ReceiverOptions};
use omt::send::{PixelFormat, Sender, SenderConfig};
use omt::vmx::{DecodeFormat, VmxDecoder};

const W: i32 = 1920;
const H: i32 = 1080;

fn sender(name: &str) -> Sender {
    let mut config = SenderConfig::new(name, W, H, (30, 1));
    config.advertise = false;
    config.bind = Some(std::net::Ipv4Addr::LOCALHOST);
    Sender::new(config).expect("sender")
}

/// A smooth BGRA gradient (VMX is lossy; smooth content measures the round
/// trip rather than the quantizer).
fn gradient() -> Vec<u8> {
    let mut px = vec![0u8; (W * H * 4) as usize];
    for y in 0..H {
        for x in 0..W {
            let i = ((y * W + x) * 4) as usize;
            px[i] = (x * 255 / W) as u8;
            px[i + 1] = (y * 255 / H) as u8;
            px[i + 2] = 128;
            px[i + 3] = 255;
        }
    }
    px
}

fn connect(sender: &Sender, options: ReceiverOptions) -> BlockingReceiver {
    let rx = BlockingReceiver::connect(&format!("127.0.0.1:{}", sender.port()), options)
        .expect("connect");
    rx.set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    rx
}

/// Sends `send` repeatedly (the subscribe arrives asynchronously, so the first
/// frames may go nowhere) until `want` matches a received frame.
fn pump<T>(
    rx: &mut BlockingReceiver,
    mut send: impl FnMut(i64),
    mut want: impl FnMut(Frame) -> Option<T>,
) -> Option<T> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut n = 0i64;
    while Instant::now() < deadline {
        send(n * 333_333);
        n += 1;
        match rx.next_frame() {
            Ok(frame) => {
                if let Some(t) = want(frame) {
                    return Some(t);
                }
            }
            Err(omt::Error::Io(_)) => {} // read timeout: send again
            Err(e) => panic!("receive failed: {e}"),
        }
    }
    None
}

#[test]
fn a_picture_with_red_first_arrives_with_its_colors_and_alpha() {
    for alpha in [false, true] {
        let mut tx = sender("loopback-rgba");
        let mut rx = connect(&tx, ReceiverOptions::default());
        let mut src = gradient();
        for (n, px) in src.chunks_exact_mut(4).enumerate() {
            px[3] = if n % W as usize > W as usize / 2 { 40 } else { 255 };
        }
        let rgba: Vec<u8> = src
            .chunks_exact(4)
            .flat_map(|p| [p[2], p[1], p[0], p[3]])
            .collect();
        assert!(
            tx.send_rgba(&rgba[4..], W * 4, alpha, 0).is_err(),
            "too short"
        );
        let frame = pump(
            &mut rx,
            |ts| {
                tx.send_rgba(&rgba, W * 4, alpha, ts).unwrap();
            },
            |f| match f {
                Frame::Video(v) => Some(v),
                _ => None,
            },
        )
        .expect("no video frame arrived");
        assert_eq!(frame.header.flags & video_flags::ALPHA != 0, alpha);
        let format = if alpha {
            DecodeFormat::Bgra
        } else {
            DecodeFormat::Bgrx
        };
        let mut out = vec![0u8; format.frame_size(W, H)];
        VmxDecoder::new()
            .decode(&frame.data, W, H, format, &mut out, W * 4)
            .expect("decode");
        for channel in 0..4 {
            let off: u64 = src
                .chunks_exact(4)
                .zip(out.chunks_exact(4))
                .map(|(a, b)| match channel {
                    3 if !alpha => (255, b[3]),
                    c => (a[c], b[c]),
                })
                .map(|(a, b)| u64::from(a.abs_diff(b)))
                .sum();
            let mean = off as f64 / f64::from(W * H);
            // As for blue first, below; a channel by itself may be off more.
            assert!(mean < 12.0, "alpha {alpha}, channel {channel}: {mean:.2}");
        }
    }
}

/// Smooth 4:2:0 planes: Y across, U down, V across the other way, so a U and
/// V mixed up or a chroma row out of place shows.
fn yuv420() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let (cw, ch) = (W / 2, H / 2);
    let y = (0..H)
        .flat_map(|_| (0..W).map(|x| (16 + x * 219 / W) as u8))
        .collect();
    let u = (0..ch)
        .flat_map(|r| (0..cw).map(move |_| (32 + r * 192 / ch) as u8))
        .collect();
    let v = (0..ch)
        .flat_map(|_| (0..cw).map(|c| (224 - c * 192 / cw) as u8))
        .collect();
    (y, u, v)
}

/// The mean absolute error of a UYVY picture against the 4:2:0 planes it was
/// sent from, over its Y, U and V bytes.
fn off_from_yuv420(uyvy: &[u8], (y, u, v): &(Vec<u8>, Vec<u8>, Vec<u8>)) -> f64 {
    let (w, h) = (W as usize, H as usize);
    let mut off = 0u64;
    for row in 0..h {
        for pair in 0..w / 2 {
            let p = &uyvy[(row * w + pair * 2) * 2..][..4];
            let c = (row / 2) * (w / 2) + pair;
            let at = row * w + pair * 2;
            off += u64::from(p[0].abs_diff(u[c]))
                + u64::from(p[1].abs_diff(y[at]))
                + u64::from(p[2].abs_diff(v[c]))
                + u64::from(p[3].abs_diff(y[at + 1]));
        }
    }
    off as f64 / (w * h * 2) as f64
}

fn decoded_uyvy(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; DecodeFormat::Uyvy.frame_size(W, H)];
    VmxDecoder::new()
        .decode(data, W, H, DecodeFormat::Uyvy, &mut out, W * 2)
        .expect("decode");
    out
}

#[test]
fn an_nv12_picture_arrives_with_its_colors() {
    let mut tx = sender("loopback-nv12");
    let mut rx = connect(&tx, ReceiverOptions::default());
    let planes = yuv420();
    let (y, u, v) = &planes;
    let uv: Vec<u8> = u.iter().zip(v).flat_map(|(&u, &v)| [u, v]).collect();
    assert!(tx.send_nv12(y, W, &uv[2..], W, 0).is_err(), "too short");
    assert!(
        tx.send_nv12(y, W - 1, &uv, W, 0).is_err(),
        "stride too small"
    );
    let frame = pump(
        &mut rx,
        |ts| {
            tx.send_nv12(y, W, &uv, W, ts).unwrap();
        },
        |f| match f {
            Frame::Video(v) => Some(v),
            _ => None,
        },
    )
    .expect("no video frame arrived");
    assert_eq!(frame.header.flags & video_flags::ALPHA, 0);
    let mean = off_from_yuv420(&decoded_uyvy(&frame.data), &planes);
    assert!(mean < 2.0, "mean absolute error {mean:.2}");
}

#[test]
fn an_i420_picture_arrives_with_its_colors() {
    let mut tx = sender("loopback-i420");
    let mut rx = connect(&tx, ReceiverOptions::default());
    let planes = yuv420();
    let (y, u, v) = &planes;
    let c = W / 2;
    assert!(
        tx.send_yuv420(y, W, u, c, &v[1..], c, 0).is_err(),
        "too short"
    );
    let frame = pump(
        &mut rx,
        |ts| {
            tx.send_yuv420(y, W, u, c, v, c, ts).unwrap();
        },
        |f| match f {
            Frame::Video(v) => Some(v),
            _ => None,
        },
    )
    .expect("no video frame arrived");
    let mean = off_from_yuv420(&decoded_uyvy(&frame.data), &planes);
    assert!(mean < 2.0, "mean absolute error {mean:.2}");
}

#[test]
fn video_arrives_and_decodes_to_the_same_picture() {
    let mut tx = sender("loopback-video");
    let mut rx = connect(&tx, ReceiverOptions::default());
    let src = gradient();
    let frame = pump(
        &mut rx,
        |ts| {
            let mut px = src.clone();
            tx.send_video(PixelFormat::Bgra, &mut px, W * 4, ts)
                .unwrap();
        },
        |f| match f {
            Frame::Video(v) => Some(v),
            _ => None,
        },
    )
    .expect("no video frame arrived");

    assert_eq!(&frame.header.codec, b"VMX1");
    assert_eq!((frame.header.width, frame.header.height), (W, H));
    assert_eq!(
        (frame.header.frame_rate_n, frame.header.frame_rate_d),
        (30, 1)
    );
    assert_eq!(frame.header.color_space, 709);
    assert_eq!(
        frame.timestamp % 333_333,
        0,
        "timestamp must survive unchanged"
    );

    let mut out = vec![0u8; DecodeFormat::Bgra.frame_size(W, H)];
    VmxDecoder::new()
        .decode(&frame.data, W, H, DecodeFormat::Bgra, &mut out, W * 4)
        .expect("decode");
    let mae: f64 = src
        .chunks_exact(4)
        .zip(out.chunks_exact(4))
        .map(|(a, b)| (0..3).map(|c| a[c].abs_diff(b[c]) as f64).sum::<f64>())
        .sum::<f64>()
        / (W * H * 3) as f64;
    // The sender's default profile is OMT SQ (the HQ round trip in the vmx
    // unit test holds a tighter bound).
    assert!(mae < 8.0, "mean absolute error {mae:.2}");
}

#[test]
fn audio_arrives_planar_and_exact() {
    let mut tx = sender("loopback-audio");
    let mut rx = connect(
        &tx,
        ReceiverOptions {
            video: false,
            ..Default::default()
        },
    );
    // 2 channels x 480 samples, planar, with distinct per-channel values.
    let planar: Vec<f32> = (0..960)
        .map(|i| if i < 480 { i as f32 / 480.0 } else { -0.25 })
        .collect();
    let audio = pump(
        &mut rx,
        |ts| {
            tx.send_audio(48_000, 2, &planar, ts).unwrap();
        },
        |f| match f {
            Frame::Audio(a) => Some(a),
            Frame::Video(_) => panic!("video sent to a receiver that only subscribed to audio"),
            _ => None,
        },
    )
    .expect("no audio arrived");
    assert_eq!(&audio.header.codec, b"FPA1");
    assert_eq!(audio.header.sample_rate, 48_000);
    assert_eq!(audio.header.channels, 2);
    assert_eq!(audio.header.samples_per_channel, 480);
    assert_eq!(audio.header.active_channels, 0b11);
    assert_eq!(audio.planar, planar);
}

/// The reference libomt opens a video-only and an audio-only connection per
/// receiver; each must get only its own type.
#[test]
fn each_connection_gets_only_what_it_subscribed_to() {
    let mut tx = sender("loopback-split");
    let mut video_rx = connect(
        &tx,
        ReceiverOptions {
            audio: false,
            ..Default::default()
        },
    );
    let mut audio_rx = connect(
        &tx,
        ReceiverOptions {
            video: false,
            ..Default::default()
        },
    );
    let planar = vec![0.1f32; 960];
    let deadline = Instant::now() + Duration::from_secs(10);
    let (mut saw_video, mut saw_audio) = (false, false);
    let mut ts = 0;
    while !(saw_video && saw_audio) && Instant::now() < deadline {
        let mut px = gradient();
        tx.send_video(PixelFormat::Bgra, &mut px, W * 4, ts)
            .unwrap();
        tx.send_audio(48_000, 2, &planar, ts).unwrap();
        ts += 333_333;
        // Metadata (the tally a sender sends on connect) may arrive on
        // either; media must only go where it was subscribed.
        match video_rx.next_frame() {
            Ok(Frame::Video(_)) => saw_video = true,
            Ok(Frame::Audio(_)) => panic!("video connection got audio"),
            _ => {}
        }
        match audio_rx.next_frame() {
            Ok(Frame::Audio(_)) => saw_audio = true,
            Ok(Frame::Video(_)) => panic!("audio connection got video"),
            _ => {}
        }
    }
    assert!(
        saw_video && saw_audio,
        "video={saw_video} audio={saw_audio}"
    );
}

#[test]
fn uyva_is_flagged_as_alpha() {
    let mut tx = sender("loopback-alpha");
    let mut rx = connect(
        &tx,
        ReceiverOptions {
            audio: false,
            ..Default::default()
        },
    );
    let size = DecodeFormat::Uyva.frame_size(W, H);
    let frame = pump(
        &mut rx,
        |ts| {
            let mut px = vec![128u8; size];
            tx.send_video(PixelFormat::Uyva, &mut px, W * 2, ts)
                .unwrap();
        },
        |f| match f {
            Frame::Video(v) => Some(v),
            _ => None,
        },
    )
    .expect("no video frame arrived");
    assert_ne!(frame.header.flags & video_flags::ALPHA, 0);
}

/// The alpha plane itself survives the round trip, not just the flag: a
/// transparent left half and an opaque right half come back that way.
#[test]
fn uyva_alpha_plane_round_trips() {
    let mut tx = sender("loopback-alpha-plane");
    let mut rx = connect(
        &tx,
        ReceiverOptions {
            audio: false,
            ..Default::default()
        },
    );
    let (w, h) = (W as usize, H as usize);
    let mut src = vec![128u8; DecodeFormat::Uyva.frame_size(W, H)];
    for (i, a) in src[w * h * 2..].iter_mut().enumerate() {
        *a = if i % w < w / 2 { 0 } else { 255 };
    }
    let frame = pump(
        &mut rx,
        |ts| {
            let mut px = src.clone();
            tx.send_video(PixelFormat::Uyva, &mut px, W * 2, ts)
                .unwrap();
        },
        |f| match f {
            Frame::Video(v) => Some(v),
            _ => None,
        },
    )
    .expect("no video frame arrived");

    let mut out = vec![0u8; DecodeFormat::Uyva.frame_size(W, H)];
    VmxDecoder::new()
        .decode(&frame.data, W, H, DecodeFormat::Uyva, &mut out, W * 2)
        .expect("decode");
    let alpha = &out[w * h * 2..];
    // Sample away from the edge, where the codec may blur the step.
    for y in [h / 4, h / 2, 3 * h / 4] {
        assert!(
            alpha[y * w + w / 8] < 16,
            "left half should stay transparent"
        );
        assert!(
            alpha[y * w + 7 * w / 8] > 239,
            "right half should stay opaque"
        );
    }
}

/// A receiver that never reads must not slow the sender: frames for it are
/// dropped (and reported) instead.
#[test]
fn a_stalled_receiver_never_blocks_the_sender() {
    let mut tx = sender("loopback-stall");
    let _stalled = connect(
        &tx,
        ReceiverOptions {
            audio: false,
            ..Default::default()
        },
    );
    // Keep sending until the stalled receiver's socket buffers and queue are
    // full and frames start being dropped for it. However long that takes
    // (loopback buffers can hold megabytes), no single send may block.
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut dropped = 0;
    let mut i = 0;
    while dropped == 0 {
        assert!(
            Instant::now() < deadline,
            "no frame was ever dropped for a receiver that never reads"
        );
        // Noise compresses badly, so the buffers fill quickly.
        let mut px: Vec<u8> = (0..(W * H * 4) as u32)
            .map(|v| (v.wrapping_mul(2654435761) >> 24) as u8)
            .collect();
        let started = Instant::now();
        dropped += tx
            .send_video(PixelFormat::Bgra, &mut px, W * 4, i)
            .unwrap()
            .dropped;
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "a send blocked on a stalled receiver"
        );
        i += 1;
    }
}

#[test]
fn dropping_the_sender_disconnects_receivers() {
    let mut tx = sender("loopback-bye");
    let mut rx = connect(
        &tx,
        ReceiverOptions {
            audio: false,
            ..Default::default()
        },
    );
    // Make sure the connection is fully up first.
    pump(
        &mut rx,
        |ts| {
            let mut px = gradient();
            tx.send_video(PixelFormat::Bgra, &mut px, W * 4, ts)
                .unwrap();
        },
        |f| matches!(f, Frame::Video(_)).then_some(()),
    )
    .expect("connection never came up");
    drop(tx);
    rx.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    loop {
        match rx.next_frame() {
            Ok(_) => continue, // frames already in flight
            Err(omt::Error::Disconnected(_)) => break,
            Err(e) => panic!("expected Disconnected, got {e}"),
        }
    }
}

#[cfg(feature = "tokio")]
#[tokio::test(flavor = "multi_thread")]
async fn the_async_receiver_reads_video_and_audio() {
    use omt::receive::Receiver;
    let tx = std::sync::Arc::new(std::sync::Mutex::new(sender("loopback-async")));
    let port = tx.lock().unwrap().port();
    let mut rx = Receiver::connect(&format!("127.0.0.1:{port}"), ReceiverOptions::default())
        .await
        .unwrap();
    let pumping = tx.clone();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop2 = stop.clone();
    let pump = std::thread::spawn(move || {
        let mut ts = 0;
        while !stop2.load(std::sync::atomic::Ordering::Relaxed) {
            let mut px = gradient();
            let mut s = pumping.lock().unwrap();
            s.send_video(PixelFormat::Bgra, &mut px, W * 4, ts).unwrap();
            s.send_audio(48_000, 2, &[0.5; 960], ts).unwrap();
            drop(s);
            ts += 333_333;
            std::thread::sleep(Duration::from_millis(20));
        }
    });
    let (mut video, mut audio) = (false, false);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !(video && audio) {
        let frame = tokio::time::timeout_at(deadline, rx.next_frame())
            .await
            .expect("timed out")
            .unwrap();
        match frame {
            Frame::Video(v) => {
                assert_eq!((v.header.width, v.header.height), (W, H));
                video = true;
            }
            Frame::Audio(a) => {
                assert_eq!(a.planar.len(), 960);
                audio = true;
            }
            Frame::Metadata { .. } => {}
        }
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    pump.join().unwrap();
}

/// A sender may be created before its video format is known (a GStreamer sink
/// learns it from caps) and may change it mid-stream.
#[test]
fn the_video_format_can_be_set_late_and_changed() {
    let mut config = SenderConfig::new("loopback-late", 0, 0, (30, 1));
    config.advertise = false;
    config.bind = Some(std::net::Ipv4Addr::LOCALHOST);
    let mut tx = Sender::new(config).expect("a 0x0 sender is allowed");
    let mut rx = connect(
        &tx,
        ReceiverOptions {
            audio: false,
            ..Default::default()
        },
    );
    for (w, h) in [(W, H), (160, 90)] {
        tx.set_video_format(w, h, (25, 1));
        let frame = pump(
            &mut rx,
            |ts| {
                let mut px = vec![100u8; (w * h * 4) as usize];
                tx.send_video(PixelFormat::Bgra, &mut px, w * 4, ts)
                    .unwrap();
            },
            |f| match f {
                Frame::Video(v) if v.header.width == w => Some(v),
                _ => None,
            },
        )
        .unwrap_or_else(|| panic!("no {w}x{h} frame"));
        assert_eq!((frame.header.height, frame.header.frame_rate_n), (h, 25));
    }
}

/// A read timeout that lands in the middle of a frame must not lose bytes:
/// the frame arrives intact on a later call, and the next frame after it too.
#[test]
fn a_timeout_part_way_through_a_frame_loses_nothing() {
    use std::io::Write;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let first = omt::receive::metadata_frame("<First />");
        let second = omt::receive::metadata_frame("<Second />");
        // Half of the header, a pause longer than the receiver's timeout,
        // then the rest: the timeout fires mid-header and again mid-body.
        s.write_all(&first[..8]).unwrap();
        std::thread::sleep(Duration::from_millis(250));
        s.write_all(&first[8..20]).unwrap();
        std::thread::sleep(Duration::from_millis(250));
        s.write_all(&first[20..]).unwrap();
        s.write_all(&second).unwrap();
        std::thread::sleep(Duration::from_millis(500));
    });
    let mut rx = BlockingReceiver::connect(
        &format!("127.0.0.1:{port}"),
        ReceiverOptions {
            video: false,
            audio: false,
            ..Default::default()
        },
    )
    .unwrap();
    rx.set_read_timeout(Some(Duration::from_millis(50)))
        .unwrap();
    let mut got = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while got.len() < 2 && Instant::now() < deadline {
        match rx.next_frame() {
            Ok(Frame::Metadata { xml, .. }) => got.push(xml),
            Ok(other) => panic!("unexpected {other:?}"),
            Err(omt::Error::Io(_)) => {} // timeout: try again
            Err(e) => panic!("{e}"),
        }
    }
    assert_eq!(got, ["<First />", "<Second />"]);
    server.join().unwrap();
}

/// A server that sends each piece of `pieces` after its pause, then closes.
#[cfg(feature = "tokio")]
fn send_in_pieces(pieces: Vec<(u64, Vec<u8>)>) -> (String, std::thread::JoinHandle<()>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let server = std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        for (pause_ms, bytes) in pieces {
            std::thread::sleep(Duration::from_millis(pause_ms));
            s.write_all(&bytes).unwrap();
        }
        // Closing with the receiver's subscriptions unread would reset the
        // connection and could lose what was just sent.
        s.shutdown(std::net::Shutdown::Write).unwrap();
        let _ = s.read_to_end(&mut Vec::new());
    });
    (address, server)
}

/// The async receiver keeps its place too when a wait for the next frame is
/// given up part way through one.
#[cfg(feature = "tokio")]
#[tokio::test]
async fn an_async_wait_given_up_part_way_through_a_frame_loses_nothing() {
    let first = omt::receive::metadata_frame("<First />");
    let second = omt::receive::metadata_frame("<Second />");
    // Pauses mid-header and mid-body, each longer than the wait below.
    let (address, server) = send_in_pieces(vec![
        (0, first[..8].to_vec()),
        (250, first[8..20].to_vec()),
        (250, [&first[20..], &second[..]].concat()),
    ]);
    let mut rx = omt::Receiver::connect(&address, ReceiverOptions::default()).await.unwrap();
    let (mut got, mut given_up) = (Vec::new(), 0);
    while got.len() < 2 && given_up < 100 {
        match tokio::time::timeout(Duration::from_millis(50), rx.next_frame()).await {
            Ok(Ok(Frame::Metadata { xml, .. })) => got.push(xml),
            Ok(other) => panic!("unexpected {other:?}"),
            Err(_) => given_up += 1,
        }
    }
    assert_eq!(got, ["<First />", "<Second />"]);
    assert!(given_up >= 2, "the waits never ended part way through a frame");
    drop(rx);
    server.join().unwrap();
}

/// A sender lost part way through a frame is a disconnect in both receivers,
/// whether it stops in the header or in the body.
#[cfg(feature = "tokio")]
#[tokio::test]
async fn a_connection_lost_part_way_through_a_frame_is_a_disconnect() {
    let frame = omt::receive::metadata_frame("<First />");
    for cut in [8, 20] {
        let (address, server) = send_in_pieces(vec![(0, frame[..cut].to_vec())]);
        let mut rx = omt::Receiver::connect(&address, ReceiverOptions::default()).await.unwrap();
        let e = rx.next_frame().await.unwrap_err();
        assert!(matches!(e, omt::Error::Disconnected(_)), "async, cut at {cut}: {e:?}");
        assert!(!e.is_timeout());
        drop(rx);
        server.join().unwrap();

        let (address, server) = send_in_pieces(vec![(0, frame[..cut].to_vec())]);
        let mut rx = BlockingReceiver::connect(&address, ReceiverOptions::default()).unwrap();
        let e = rx.next_frame().unwrap_err();
        assert!(matches!(e, omt::Error::Disconnected(_)), "blocking, cut at {cut}: {e:?}");
        drop(rx);
        server.join().unwrap();
    }
}

/// A read timeout says so on every system, and nothing else does.
#[test]
fn a_read_timeout_is_told_from_a_failure() {
    let tx = sender("loopback-timeout");
    let mut rx = connect(&tx, ReceiverOptions::default());
    // (Past any metadata the sender greets a receiver with.)
    let mut error = || std::iter::from_fn(|| Some(rx.next_frame())).find_map(Result::err).unwrap();
    let e = error();
    assert!(e.is_timeout(), "{e:?}");
    drop(tx);
    let e = error();
    assert!(!e.is_timeout(), "{e:?}");
    assert!(!omt::Error::Protocol("TimedOut".into()).is_timeout());
}

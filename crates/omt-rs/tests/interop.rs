//! Interop against the official libomt (openmediatransport/libomt), loaded at
//! run time from `OMT_LIB_DIR` (libomt + libvmx shared libraries, built by
//! `scripts/build-libomt.sh` / `scripts/build-libomt.ps1`).
//!
//!     OMT_LIB_DIR=/path/to/libs cargo test --features interop --test interop
//!
//! Without the `interop` feature this file compiles to nothing. With it and no
//! `OMT_LIB_DIR`, the test fails rather than silently passing, so CI cannot
//! lose the check by accident.
//!
//! One test function runs every scenario in sequence, then calls
//! `omt_shutdown`: libomt's embedded .NET runtime keeps threads alive that can
//! crash the process during exit unless it is shut down first.
#![cfg(feature = "interop")]

mod network;

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use libloading::{Library, Symbol};
use omt::protocol::video_flags;
use omt::receive::{BlockingReceiver, Frame, ReceiverOptions};
use omt::send::{PixelFormat, Sender, SenderConfig};
use omt::vmx::{DecodeFormat, VmxDecoder};
use omt::{SenderInfo, Tally};

const W: i32 = 1920;
const H: i32 = 1080;

const FRAME_VIDEO: c_int = 2;
const FRAME_AUDIO: c_int = 4;
const CODEC_BGRA: c_int = 0x4152_4742;
const CODEC_FPA1: c_int = 0x3141_5046;
const PREFERRED_BGRA: c_int = 2;
const QUALITY_DEFAULT: c_int = 0;
const COLOR_BT709: c_int = 709;

/// `OMTMediaFrame` from libomt.h (natural alignment).
#[repr(C)]
struct MediaFrame {
    frame_type: c_int,
    timestamp: i64,
    codec: c_int,
    width: c_int,
    height: c_int,
    stride: c_int,
    flags: c_int,
    frame_rate_n: c_int,
    frame_rate_d: c_int,
    aspect_ratio: f32,
    color_space: c_int,
    sample_rate: c_int,
    channels: c_int,
    samples_per_channel: c_int,
    data: *mut c_void,
    data_length: c_int,
    compressed_data: *mut c_void,
    compressed_length: c_int,
    frame_metadata: *mut c_void,
    frame_metadata_length: c_int,
}

/// `OMTTally` from libomt.h.
#[repr(C)]
#[derive(Default, Clone, Copy, Debug, PartialEq)]
struct RefTally {
    preview: c_int,
    program: c_int,
}

const MAX_STRING: usize = 1024;

/// `OMTSenderInfo` from libomt.h.
#[repr(C)]
struct RefSenderInfo {
    product_name: [c_char; MAX_STRING],
    manufacturer: [c_char; MAX_STRING],
    version: [c_char; MAX_STRING],
    reserved: [[c_char; MAX_STRING]; 3],
}

impl RefSenderInfo {
    fn zeroed() -> Box<Self> {
        Box::new(unsafe { std::mem::zeroed() })
    }

    fn from(info: &SenderInfo) -> Box<Self> {
        let mut r = Self::zeroed();
        let put = |dst: &mut [c_char; MAX_STRING], s: &str| {
            for (d, b) in dst.iter_mut().zip(s.bytes()) {
                *d = b as c_char;
            }
        };
        put(&mut r.product_name, &info.product_name);
        put(&mut r.manufacturer, &info.manufacturer);
        put(&mut r.version, &info.version);
        r
    }

    fn get(field: &[c_char; MAX_STRING]) -> String {
        unsafe { CStr::from_ptr(field.as_ptr()) }
            .to_string_lossy()
            .to_string()
    }
}

impl Default for MediaFrame {
    fn default() -> Self {
        // The header says: zero this struct before use.
        unsafe { std::mem::zeroed() }
    }
}

struct LibOmt {
    lib: Library,
    _vmx: Library,
    /// What libomt logs, for a test that fails.
    log: PathBuf,
}

impl LibOmt {
    fn load() -> Self {
        let dir = PathBuf::from(std::env::var("OMT_LIB_DIR").expect(
            "OMT_LIB_DIR must point at a folder holding the official libomt and libvmx \
             (scripts/build-libomt.sh or .ps1)",
        ));
        let (omt, vmx) = if cfg!(windows) {
            ("libomt.dll", "libvmx.dll")
        } else if cfg!(target_os = "macos") {
            ("libomt.dylib", "libvmx.dylib")
        } else {
            ("libomt.so", "libvmx.so")
        };
        // libomt's .NET NativeAOT code P/Invokes "libvmx", and its resolver is
        // anchored to the executable's directory, not libomt's. Loading libvmx
        // by full path first lets the OS satisfy that import from the module
        // already in memory.
        let vmx = unsafe { Library::new(dir.join(vmx)) }.expect("load libvmx");
        let lib = unsafe { Library::new(dir.join(omt)) }.expect("load libomt");
        let log = std::env::temp_dir().join(format!("omt-rs-interop-{}.log", std::process::id()));
        let _ = std::fs::remove_file(&log);
        let name = CString::new(log.to_str().unwrap()).unwrap();
        unsafe {
            let set_log: Symbol<unsafe extern "C" fn(*const c_char)> =
                lib.get(b"omt_setloggingfilename\0").expect("omt_setloggingfilename");
            set_log(name.as_ptr());
        }
        Self { lib, _vmx: vmx, log }
    }

    fn sym<T>(&self, name: &[u8]) -> Symbol<'_, T> {
        unsafe { self.lib.get(name) }
            .unwrap_or_else(|e| panic!("{}: {e}", String::from_utf8_lossy(name)))
    }
}

/// Sizes, and the alpha of the picture if it has one. The second width isn't a
/// multiple of 32: for those the codec fills up its rows, and omt-rs' copy of
/// it does that in another way than the official one.
type Picture = (i32, i32, Option<u8>);
const PICTURES: [Picture; 5] =
    [(W, H, None), (W, H, Some(64)), (3840, 2160, None), (720, 480, None), (720, 480, Some(64))];
const FLAG_ALPHA: c_int = 2;

fn gradient_bgra((w, h, alpha): Picture) -> Vec<u8> {
    let mut px = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let i = ((y * w + x) * 4) as usize;
            px[i] = (x * 255 / w) as u8;
            px[i + 1] = (y * 255 / h) as u8;
            px[i + 2] = 96;
            px[i + 3] = alpha.unwrap_or(77);
        }
    }
    px
}

/// A decoded BGRA picture is the one that was sent, also in its last columns
/// and rows: close on average there and as a whole, and no pixel far off.
fn assert_same_picture(got: &[u8], stride: i32, want: &[u8], (w, h, alpha): Picture) {
    let (w, h) = (w as usize, h as usize);
    for y in 0..h {
        for x in 0..w {
            let got = got[y * stride as usize + x * 4 + 3];
            let right = alpha.map_or(got == 255, |a| got.abs_diff(a) <= 3);
            assert!(right, "{w}x{h}: alpha {got} at {x},{y}, sent {alpha:?}");
        }
    }
    let error = |x: usize, y: usize| {
        let got = &got[y * stride as usize + x * 4..][..3];
        let want = &want[(y * w + x) * 4..][..3];
        (0..3).map(move |c| u32::from(got[c].abs_diff(want[c])))
    };
    for (part, xs, ys) in [
        ("whole picture", 0..w, 0..h),
        ("last columns", w - 24..w, 0..h),
        ("last rows", 0..w, h - 16..h),
    ] {
        let errors = ys.flat_map(|y| xs.clone().flat_map(move |x| error(x, y)));
        let (mut sum, mut max, mut n) = (0, 0, 0);
        for e in errors {
            (sum, max, n) = (sum + e, max.max(e), n + 1);
        }
        let average = f64::from(sum) / f64::from(n);
        assert!(
            average < 2.0 && max < 16,
            "{w}x{h}, {part}: off by {average:.2} on average, {max} at most"
        );
    }
}

#[test]
fn interop_with_the_official_libomt() {
    network::allowed();
    // Never unloaded: the .NET runtime inside libomt registers a thread-exit
    // destructor on every thread that calls it, and on Linux dlclose really
    // unmaps the code, so dropping the library before this thread exits
    // crashes it (SIGSEGV) after every check has passed.
    let lib: &'static LibOmt = Box::leak(Box::new(LibOmt::load()));
    for picture in PICTURES {
        our_sender_to_their_receiver(lib, picture);
        their_sender_to_our_receiver(lib, picture);
    }
    our_interlaced_sender_to_their_receiver(lib);
    tally_and_info_with_their_receiver(lib);
    tally_and_info_with_their_sender(lib);
    let shutdown: Option<Symbol<unsafe extern "C" fn()>> =
        unsafe { lib.lib.get(b"omt_shutdown\0") }.ok();
    if let Some(shutdown) = shutdown {
        unsafe { shutdown() };
    }
    let _ = std::fs::remove_file(&lib.log);
}

/// omt-rs sends; libomt receives, decodes, and reports what it got. This is
/// the check for two of the interop fixes: libomt opens separate video and
/// audio connections and only gets the right frames on each if the sender
/// honours per-connection subscriptions.
fn our_sender_to_their_receiver(lib: &LibOmt, picture: Picture) {
    let (w, h, alpha) = picture;
    let create: Symbol<unsafe extern "C" fn(*const c_char, c_int, c_int, c_int) -> *mut c_void> =
        lib.sym(b"omt_receive_create\0");
    let receive: Symbol<unsafe extern "C" fn(*mut c_void, c_int, c_int) -> *mut MediaFrame> =
        lib.sym(b"omt_receive\0");
    let destroy: Symbol<unsafe extern "C" fn(*mut c_void)> = lib.sym(b"omt_receive_destroy\0");

    let mut config = SenderConfig::new("omt-rs interop", w, h, (30, 1));
    config.advertise = false;
    config.bind = Some(std::net::Ipv4Addr::LOCALHOST);
    let mut tx = Sender::new(config).expect("sender");
    let address = CString::new(format!("omt://127.0.0.1:{}", tx.port())).unwrap();
    let rx = unsafe {
        create(
            address.as_ptr(),
            FRAME_VIDEO | FRAME_AUDIO,
            PREFERRED_BGRA,
            0,
        )
    };
    assert!(!rx.is_null(), "omt_receive_create failed");

    let src = gradient_bgra(picture);
    let planar: Vec<f32> = (0..1600)
        .map(|i| if i < 800 { 0.5 } else { -0.5 })
        .collect();
    let (mut got_video, mut got_audio) = (false, false);
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut ts = 0i64;
    while !(got_video && got_audio) && Instant::now() < deadline {
        let mut px = src.clone();
        let format = match alpha {
            Some(_) => PixelFormat::BgraWithAlpha,
            None => PixelFormat::Bgra,
        };
        tx.send_video(format, &mut px, w * 4, ts)
            .unwrap();
        tx.send_audio(48_000, 2, &planar, ts).unwrap();
        ts += 333_333;
        for kind in [FRAME_VIDEO, FRAME_AUDIO] {
            let f = unsafe { receive(rx, kind, 30) };
            if f.is_null() {
                continue;
            }
            let f = unsafe { &*f };
            match f.frame_type {
                FRAME_VIDEO => {
                    assert_eq!((f.width, f.height), (w, h));
                    assert_eq!(f.codec, CODEC_BGRA);
                    assert_eq!(f.flags & FLAG_ALPHA != 0, alpha.is_some());
                    let px = unsafe {
                        std::slice::from_raw_parts(f.data as *const u8, f.data_length as usize)
                    };
                    assert_same_picture(px, f.stride, &src, picture);
                    got_video = true;
                }
                FRAME_AUDIO => {
                    assert_eq!(f.codec, CODEC_FPA1);
                    assert_eq!(
                        (f.sample_rate, f.channels, f.samples_per_channel),
                        (48_000, 2, 800)
                    );
                    let s = unsafe { std::slice::from_raw_parts(f.data as *const f32, 1600) };
                    assert_eq!((s[0], s[800]), (0.5, -0.5));
                    got_audio = true;
                }
                other => panic!("unexpected frame type {other}"),
            }
        }
    }
    unsafe { destroy(rx) };
    assert!(got_video, "libomt received no video from omt-rs");
    assert!(got_audio, "libomt received no audio from omt-rs");
}

/// The codec's encoder with its interlaced flag, which `Sender::send_video`
/// has no use for.
fn encoded_interlaced(px: &mut [u8], w: i32, h: i32) -> Vec<u8> {
    #[repr(C)]
    struct Size(c_int, c_int);
    unsafe extern "C" {
        fn VMX_Create(size: Size, profile: c_int, color_space: c_int) -> *mut c_void;
        fn VMX_Destroy(vmx: *mut c_void);
        fn VMX_EncodeBGRX(vmx: *mut c_void, src: *mut u8, stride: c_int, il: c_int) -> c_int;
        fn VMX_SaveTo(vmx: *mut c_void, dst: *mut u8, len: c_int) -> c_int;
    }
    let mut out = vec![0; px.len()];
    unsafe {
        let vmx = VMX_Create(Size(w, h), omt::vmx::VmxProfile::OmtHq as c_int, 0);
        assert!(!vmx.is_null());
        assert_eq!(VMX_EncodeBGRX(vmx, px.as_mut_ptr(), w * 4, 1), 0);
        let len = VMX_SaveTo(vmx, out.as_mut_ptr(), px.len() as c_int);
        out.truncate(len as usize);
        VMX_Destroy(vmx);
    }
    out
}

/// A field of 540 rows ends within the codec's blocks: libomt shows its last
/// rows as well as the others.
fn our_interlaced_sender_to_their_receiver(lib: &LibOmt) {
    const W: usize = 1920;
    const H: usize = 1080;
    let create: Symbol<unsafe extern "C" fn(*const c_char, c_int, c_int, c_int) -> *mut c_void> =
        lib.sym(b"omt_receive_create\0");
    let receive: Symbol<unsafe extern "C" fn(*mut c_void, c_int, c_int) -> *mut MediaFrame> =
        lib.sym(b"omt_receive\0");
    let destroy: Symbol<unsafe extern "C" fn(*mut c_void)> = lib.sym(b"omt_receive_destroy\0");

    let mut config = SenderConfig::new("omt-rs interlaced", W as i32, H as i32, (30, 1));
    config.advertise = false;
    config.bind = Some(std::net::Ipv4Addr::LOCALHOST);
    let mut tx = Sender::new(config).expect("sender");
    let address = CString::new(format!("omt://127.0.0.1:{}", tx.port())).unwrap();
    let rx = unsafe { create(address.as_ptr(), FRAME_VIDEO, PREFERRED_BGRA, 0) };
    assert!(!rx.is_null(), "omt_receive_create failed");

    let mut src = gradient_bgra((W as i32, H as i32, None));
    let packet = encoded_interlaced(&mut src, W as i32, H as i32);
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut errors = None;
    let mut ts = 0i64;
    while errors.is_none() && Instant::now() < deadline {
        tx.send_vmx(&packet, video_flags::INTERLACED, ts).unwrap();
        ts += 333_333;
        let f = unsafe { receive(rx, FRAME_VIDEO, 30) };
        if f.is_null() {
            continue;
        }
        let f = unsafe { &*f };
        assert_eq!((f.width, f.height), (W as c_int, H as c_int));
        assert_eq!(f.flags & video_flags::INTERLACED, video_flags::INTERLACED);
        let px = unsafe {
            std::slice::from_raw_parts(f.data as *const u8, f.data_length as usize)
        };
        // The largest error in the last rows and in the others.
        let mut largest = [0; 2];
        for y in 0..H {
            let worst = &mut largest[usize::from(y < H - 16)];
            let got = &px[y * f.stride as usize..][..W * 4];
            for (at, (a, b)) in got.iter().zip(&src[y * W * 4..][..W * 4]).enumerate() {
                if at % 4 != 3 {
                    *worst = a.abs_diff(*b).max(*worst);
                }
            }
        }
        errors = Some(largest);
    }
    unsafe { destroy(rx) };
    let [last, others] = errors.expect("libomt received no interlaced video from omt-rs");
    eprintln!("interlaced 1080: off by {last} at most in the last rows, {others} in the others");
    assert!(last <= others + 1, "{last} in the last rows, {others} in the others");
}

/// libomt sends; omt-rs receives and decodes. This is the check for the third
/// interop fix: libomt ignores a subscribe that carries a trailing null, so it
/// sends nothing unless omt-rs writes metadata exactly as libomt does.
fn their_sender_to_our_receiver(lib: &LibOmt, picture: Picture) {
    let (w, h, alpha) = picture;
    let create: Symbol<unsafe extern "C" fn(*const c_char, c_int) -> *mut c_void> =
        lib.sym(b"omt_send_create\0");
    let send: Symbol<unsafe extern "C" fn(*mut c_void, *mut MediaFrame) -> c_int> =
        lib.sym(b"omt_send\0");
    let destroy: Symbol<unsafe extern "C" fn(*mut c_void)> = lib.sym(b"omt_send_destroy\0");

    let name = CString::new(format!("omt-rs ref {w}{}", if alpha.is_some() { " A" } else { "" })).unwrap();
    let tx = unsafe { create(name.as_ptr(), QUALITY_DEFAULT) };
    assert!(!tx.is_null(), "omt_send_create failed");
    let port = their_port(lib, &their_name(lib, tx));
    let mut rx =
        BlockingReceiver::connect(&format!("127.0.0.1:{port}"), ReceiverOptions::default())
            .expect("connect");
    rx.set_read_timeout(Some(Duration::from_millis(50)))
        .unwrap();

    let mut src = gradient_bgra(picture);
    let mut planar: Vec<f32> = vec![0.25; 1600];
    let (mut video, mut audio) = (None, None);
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut ts = 0i64;
    while (video.is_none() || audio.is_none()) && Instant::now() < deadline {
        let mut vf = MediaFrame {
            frame_type: FRAME_VIDEO,
            timestamp: ts,
            codec: CODEC_BGRA,
            width: w,
            height: h,
            stride: w * 4,
            flags: if alpha.is_some() { FLAG_ALPHA } else { 0 },
            frame_rate_n: 30,
            frame_rate_d: 1,
            aspect_ratio: w as f32 / h as f32,
            color_space: COLOR_BT709,
            data: src.as_mut_ptr().cast(),
            data_length: src.len() as c_int,
            ..Default::default()
        };
        unsafe { send(tx, &mut vf) };
        let mut af = MediaFrame {
            frame_type: FRAME_AUDIO,
            timestamp: ts,
            codec: CODEC_FPA1,
            sample_rate: 48_000,
            channels: 2,
            samples_per_channel: 800,
            data: planar.as_mut_ptr().cast(),
            data_length: (planar.len() * 4) as c_int,
            ..Default::default()
        };
        unsafe { send(tx, &mut af) };
        ts += 333_333;
        match rx.next_frame() {
            Ok(Frame::Video(v)) => video = Some(v),
            Ok(Frame::Audio(a)) => audio = Some(a),
            Ok(Frame::Metadata { .. }) | Err(omt::Error::Io(_)) => {}
            Err(e) => panic!("omt-rs receive failed: {e}"),
        }
    }
    unsafe { destroy(tx) };

    let video = video.expect("omt-rs received no video from libomt");
    assert_eq!(&video.header.codec, b"VMX1");
    assert_eq!((video.header.width, video.header.height), (w, h));
    let flag = video.header.flags & video_flags::ALPHA != 0;
    assert_eq!(flag, alpha.is_some());
    let format = if flag { DecodeFormat::Bgra } else { DecodeFormat::Bgrx };
    let mut out = vec![0u8; format.frame_size(w, h)];
    let mut decoder = VmxDecoder::new();
    decoder.set_color_space(video.header.color_space.into());
    decoder
        .decode(&video.data, w, h, format, &mut out, w * 4)
        .expect("decode libomt's VMX");
    assert_same_picture(&out, w * 4, &src, picture);
    let audio = audio.expect("omt-rs received no audio from libomt");
    assert_eq!(
        (
            audio.header.sample_rate,
            audio.header.channels,
            audio.header.samples_per_channel
        ),
        (48_000, 2, 800)
    );
    assert!(audio.planar.iter().all(|&s| (s - 0.25).abs() < 1e-6));
}

/// The full name ("HOST (name)") libomt advertises its sender under, which is
/// what `omt_send_getaddress` reports.
fn their_name(lib: &LibOmt, sender: *mut c_void) -> String {
    let get_address: Symbol<unsafe extern "C" fn(*mut c_void, *mut c_char, c_int) -> c_int> =
        lib.sym(b"omt_send_getaddress\0");
    let mut buf = vec![0 as c_char; 512];
    unsafe { get_address(sender, buf.as_mut_ptr(), buf.len() as c_int) };
    unsafe { CStr::from_ptr(buf.as_ptr()) }
        .to_string_lossy()
        .to_string()
}

/// The port libomt's sender listens on, from its advertisement, which checks
/// omt-rs discovery against libomt too.
fn their_port(lib: &LibOmt, source: &str) -> u16 {
    let addr = omt::discovery::resolve(source, 5000).unwrap_or_else(|| {
        panic!(
            "omt-rs discovery could not resolve libomt's {source:?}\n\n\
             Answers to a plain mDNS query for OMT sources, without omt-rs:\n{}\n\
             libomt's log (a sender it advertises has a \"RegisterAddress\" line):\n{}",
            answers_on_the_wire(),
            std::fs::read_to_string(&lib.log).unwrap_or_else(|e| e.to_string())
        )
    });
    eprintln!("resolved libomt's advertisement: {source} -> {addr}");
    addr.rsplit(':').next().unwrap().parse().unwrap()
}

/// Asks for OMT sources on each interface, from a port of its own there, which
/// every responder answers directly, and gives what comes within 2 s: on which
/// interface, from where, and the text in it.
fn answers_on_the_wire() -> String {
    let query = b"\0\x01\0\0\0\x01\0\0\0\0\0\0\x04_omt\x04_tcp\x05local\0\0\x0c\0\x01";
    let mut report = String::new();
    let mut asked = Vec::new();
    for interface in if_addrs::get_if_addrs().unwrap_or_default() {
        let std::net::IpAddr::V4(ip) = interface.ip() else { continue };
        let ask = || -> std::io::Result<std::net::UdpSocket> {
            let socket = std::net::UdpSocket::bind((ip, 0))?;
            socket2::SockRef::from(&socket).set_multicast_if_v4(&ip)?;
            socket.set_read_timeout(Some(Duration::from_millis(10)))?;
            socket.send_to(query, "224.0.0.251:5353")?;
            Ok(socket)
        };
        let name = format!("{} {ip}", interface.name);
        match ask() {
            Ok(socket) => {
                report += &format!("  {name}: asked\n");
                asked.push((name, socket));
            }
            Err(e) => report += &format!("  {name}: couldn't ask: {e}\n"),
        }
    }
    let end = Instant::now() + Duration::from_secs(2);
    let mut packet = [0; 9000];
    while !asked.is_empty() && Instant::now() < end {
        for (name, socket) in &asked {
            let Ok((n, from)) = socket.recv_from(&mut packet) else { continue };
            let text = packet[..n].iter().map(|&b| if (32..127).contains(&b) { b as char } else { '.' });
            report += &format!("  {name}: {from} answered {}\n", text.collect::<String>());
        }
    }
    report
}

fn wait_until(mut cond: impl FnMut() -> bool, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !cond() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// omt-rs sends with sender info set; libomt receives. libomt's receiver
/// reads the info, sets program tally, and hears the combined tally back.
fn tally_and_info_with_their_receiver(lib: &LibOmt) {
    let create: Symbol<unsafe extern "C" fn(*const c_char, c_int, c_int, c_int) -> *mut c_void> =
        lib.sym(b"omt_receive_create\0");
    let receive: Symbol<unsafe extern "C" fn(*mut c_void, c_int, c_int) -> *mut MediaFrame> =
        lib.sym(b"omt_receive\0");
    let set_tally: Symbol<unsafe extern "C" fn(*mut c_void, *mut RefTally)> =
        lib.sym(b"omt_receive_settally\0");
    let get_tally: Symbol<unsafe extern "C" fn(*mut c_void, c_int, *mut RefTally) -> c_int> =
        lib.sym(b"omt_receive_gettally\0");
    let get_info: Symbol<unsafe extern "C" fn(*mut c_void, *mut RefSenderInfo)> =
        lib.sym(b"omt_receive_getsenderinformation\0");
    let destroy: Symbol<unsafe extern "C" fn(*mut c_void)> = lib.sym(b"omt_receive_destroy\0");

    let mut config = SenderConfig::new("omt-rs tally", W, H, (30, 1));
    config.advertise = false;
    config.bind = Some(std::net::Ipv4Addr::LOCALHOST);
    let mut tx = Sender::new(config).expect("sender");
    let info = SenderInfo {
        product_name: "Example".into(),
        manufacturer: "Meros".into(),
        version: "1.2.3".into(),
    };
    tx.set_sender_info(Some(&info));
    let address = CString::new(format!("omt://127.0.0.1:{}", tx.port())).unwrap();
    let rx = unsafe {
        create(
            address.as_ptr(),
            FRAME_VIDEO | FRAME_AUDIO,
            PREFERRED_BGRA,
            0,
        )
    };
    assert!(!rx.is_null());

    // Keep frames flowing so libomt's connections come up and stay busy.
    let src = gradient_bgra((W, H, None));
    let mut ts = 0i64;
    let mut pump = |tx: &mut Sender| {
        let mut px = src.clone();
        tx.send_video(PixelFormat::Bgra, &mut px, W * 4, ts)
            .unwrap();
        ts += 333_333;
        unsafe { receive(rx, FRAME_VIDEO, 30) };
    };

    let mut got_info = RefSenderInfo::zeroed();
    wait_until(
        || {
            pump(&mut tx);
            unsafe { get_info(rx, &mut *got_info) };
            RefSenderInfo::get(&got_info.product_name) == "Example"
        },
        "libomt receiver reading omt-rs sender info",
    );
    assert_eq!(RefSenderInfo::get(&got_info.manufacturer), "Meros");
    assert_eq!(RefSenderInfo::get(&got_info.version), "1.2.3");

    let mut program = RefTally {
        preview: 0,
        program: 1,
    };
    unsafe { set_tally(rx, &mut program) };
    wait_until(
        || {
            pump(&mut tx);
            tx.tally()
                == Tally {
                    program: true,
                    preview: false,
                }
        },
        "omt-rs sender seeing libomt receiver's program tally",
    );
    let mut back = RefTally::default();
    wait_until(
        || {
            pump(&mut tx);
            unsafe { get_tally(rx, 10, &mut back) };
            back == program
        },
        "libomt receiver hearing the combined tally back",
    );

    let mut none = RefTally::default();
    unsafe { set_tally(rx, &mut none) };
    wait_until(
        || {
            pump(&mut tx);
            tx.tally() == Tally::NONE
        },
        "tally cleared",
    );
    unsafe { destroy(rx) };
}

/// libomt sends with sender info set; omt-rs receives the info and sends
/// tally, which libomt's sender reports.
fn tally_and_info_with_their_sender(lib: &LibOmt) {
    let create: Symbol<unsafe extern "C" fn(*const c_char, c_int) -> *mut c_void> =
        lib.sym(b"omt_send_create\0");
    let set_info: Symbol<unsafe extern "C" fn(*mut c_void, *mut RefSenderInfo)> =
        lib.sym(b"omt_send_setsenderinformation\0");
    let get_tally: Symbol<unsafe extern "C" fn(*mut c_void, c_int, *mut RefTally) -> c_int> =
        lib.sym(b"omt_send_gettally\0");
    let destroy: Symbol<unsafe extern "C" fn(*mut c_void)> = lib.sym(b"omt_send_destroy\0");

    let name = CString::new("omt-rs tally ref").unwrap();
    let tx = unsafe { create(name.as_ptr(), QUALITY_DEFAULT) };
    assert!(!tx.is_null());
    let info = SenderInfo {
        product_name: "vMix".into(),
        manufacturer: "StudioCoast".into(),
        version: "29".into(),
    };
    let mut ref_info = RefSenderInfo::from(&info);
    unsafe { set_info(tx, &mut *ref_info) };
    let port = their_port(lib, &their_name(lib, tx));

    let mut rx = BlockingReceiver::connect(
        &format!("127.0.0.1:{port}"),
        ReceiverOptions {
            video: true,
            audio: false,
            metadata: true,
            quality: None,
        },
    )
    .expect("connect");
    rx.set_read_timeout(Some(Duration::from_millis(50)))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    while rx.sender_info() != Some(&info) {
        assert!(
            Instant::now() < deadline,
            "omt-rs never read libomt's sender info (got {:?})",
            rx.sender_info()
        );
        let _ = rx.next_frame();
    }

    rx.control()
        .unwrap()
        .send_tally(Tally {
            program: false,
            preview: true,
        })
        .unwrap();
    let mut t = RefTally::default();
    wait_until(
        || {
            unsafe { get_tally(tx, 20, &mut t) };
            t == RefTally {
                preview: 1,
                program: 0,
            }
        },
        "libomt sender seeing omt-rs receiver's preview tally",
    );
    // And libomt broadcasts the combined tally, which omt-rs records.
    let deadline = Instant::now() + Duration::from_secs(15);
    while rx.sender_tally()
        != (Tally {
            program: false,
            preview: true,
        })
    {
        assert!(
            Instant::now() < deadline,
            "omt-rs never heard libomt's tally broadcast"
        );
        let _ = rx.next_frame();
    }
    drop(rx);
    unsafe { destroy(tx) };
}

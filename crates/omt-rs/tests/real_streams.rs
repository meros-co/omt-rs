//! A sender and its receivers in programs of their own, as in use, with
//! detailed, moving, numbered pictures at the sizes and rates of real
//! productions: every picture arrives, once, in order and on time, and looks
//! as it did, and eight channels of sound come with it unchanged.

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use omt::receive::{BlockingReceiver, Frame, ReceiverOptions};
use omt::send::{PixelFormat, Sender, SenderConfig};
use omt::vmx::{DecodeFormat, VmxDecoder, VmxProfile};
use test_picture::{Clip, Format};

const JOB: &str = "OMT_TEST_SENDER";
const SECS: u64 = 5;
const CHANNELS: usize = 8;

/// One at a time: they run in real time.
static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn profile(name: &str) -> VmxProfile {
    match name {
        "lq" => VmxProfile::OmtLq,
        "sq" => VmxProfile::OmtSq,
        _ => VmxProfile::OmtHq,
    }
}

/// The sound of 10 ms: a ramp of its own on each channel.
fn sound(n: u64) -> Vec<f32> {
    (0..CHANNELS)
        .flat_map(|c| (0..480).map(move |i| ((n * 480 + i) % 4_800) as f32 / 4_800.0 * (c + 1) as f32 / 10.0))
        .collect()
}

/// The sender's program: it says its port, waits for its receivers, and sends.
#[test]
fn sender_program() {
    let Ok(job) = std::env::var(JOB) else { return };
    let job: Vec<&str> = job.split(' ').collect();
    let [w, h, num, den, receivers] = [0, 1, 2, 3, 5].map(|i| job[i].parse::<i32>().unwrap());
    let mut config = SenderConfig::new("real", w, h, (num, den));
    config.advertise = false;
    config.bind = Some(std::net::Ipv4Addr::LOCALHOST);
    config.profile = profile(job[4]);
    let mut tx = Sender::new(config).unwrap();
    println!("\nport {}", tx.port());
    let clip = Clip::new(w as usize, h as usize, Format::Uyvy);
    let deadline = Instant::now() + Duration::from_secs(20);
    while (tx.statistics().connections as i32) < receivers {
        assert!(Instant::now() < deadline, "the receivers never came");
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(500));
    let (mut px, start, mut blocks, mut slips) = (Vec::new(), Instant::now(), 0, Vec::new());
    for n in 0..SECS * num as u64 / den as u64 {
        clip.draw(n, false, &mut px);
        let at = Duration::from_nanos(n * den as u64 * 1_000_000_000 / num as u64);
        std::thread::sleep((start + at).saturating_duration_since(Instant::now()));
        while Duration::from_millis(blocks * 10) <= at {
            tx.send_audio(48_000, CHANNELS as i32, &sound(blocks), blocks as i64 * 100_000).unwrap();
            blocks += 1;
        }
        tx.send_video(PixelFormat::Uyvy, &mut px, w * 2, at.as_nanos() as i64 / 100).unwrap();
        // How late this picture was handed over: oversleeping, the encoding and
        // a busy machine, all before the picture is on its way.
        slips.push(Instant::now().saturating_duration_since(start + at).as_secs_f64() * 1e3);
    }
    println!("\nslips {}", slips.iter().map(|s| format!("{s:.3}")).collect::<Vec<_>>().join(" "));
    std::thread::sleep(Duration::from_millis(1000));
}

struct Program(Child);

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The sender's program, its port, and (once it has sent everything) how many
/// milliseconds after its time it handed each picture over.
fn sender(job: &str) -> (Program, u16, std::thread::JoinHandle<Vec<f64>>) {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "sender_program", "--nocapture"])
        .env(JOB, job)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let port = lines.find_map(|l| l.unwrap().strip_prefix("port ").map(|p| p.parse().unwrap())).expect("the sender's port");
    let slips = std::thread::spawn(move || {
        lines.map_while(Result::ok).filter_map(|l| l.strip_prefix("slips ").map(|s| s.split(' ').map(|v| v.parse().unwrap()).collect())).last().unwrap_or_default()
    });
    (Program(child), port, slips)
}

/// Receives everything, and says what is wrong with it and how late after the
/// first each picture arrived (by its number), in milliseconds.
fn receiver(port: u16, (w, h): (i32, i32), rate: (u64, u64), decode: bool) -> (Vec<String>, Vec<(usize, f64)>) {
    let mut rx = BlockingReceiver::connect(&format!("127.0.0.1:{port}"), ReceiverOptions::default()).unwrap();
    rx.set_read_timeout(Some(Duration::from_secs(12))).unwrap();
    let (mut times, mut late, mut pictures, mut blocks) = (Vec::new(), Vec::new(), Vec::new(), 0u64);
    let mut began = None;
    let mut wrong = Vec::new();
    while let Ok(frame) = rx.next_frame() {
        match frame {
            Frame::Video(v) => {
                let began = *began.get_or_insert_with(|| Instant::now() - Duration::from_nanos(v.timestamp as u64 * 100));
                late.push(began.elapsed().as_secs_f64() * 1e3 - v.timestamp as f64 / 1e4);
                times.push(v.timestamp);
                if decode {
                    pictures.push(v.data);
                }
            }
            Frame::Audio(a) => {
                if a.planar != sound(blocks) || a.timestamp != blocks as i64 * 100_000 {
                    wrong.push(format!("sound block {blocks} is another"));
                }
                blocks += 1;
            }
            _ => {}
        }
    }
    let want: Vec<i64> = (0..SECS * rate.0 / rate.1).map(|n| (n * rate.1 * 1_000_000_000 / rate.0) as i64 / 100).collect();
    if times != want {
        let missing: Vec<usize> = want.iter().enumerate().filter(|t| !times.contains(t.1)).map(|t| t.0).collect();
        wrong.push(format!("{} pictures of {}, missing {missing:?}", times.len(), want.len()));
    }
    // One every 10 ms up to the last picture.
    let sent = want.last().unwrap() / 100_000 + 1;
    if blocks as i64 != sent {
        wrong.push(format!("{blocks} blocks of sound of {sent}"));
    }
    eprintln!("{w}x{h} at {rate:?}: {} pictures, {blocks} blocks of sound", times.len());
    let arrived = times.iter().zip(&late).filter_map(|(t, l)| Some((want.iter().position(|w| w == t)?, *l))).collect();
    let (clip, mut sent, mut out) = (Clip::new(w as usize, h as usize, Format::Uyvy), Vec::new(), vec![0; DecodeFormat::Uyvy.frame_size(w, h)]);
    let mut decoder = VmxDecoder::new();
    for (n, p) in pictures.iter().enumerate() {
        decoder.decode(p, w, h, DecodeFormat::Uyvy, &mut out, w * 2).expect("VMX decode");
        let number = test_picture::number(&out, w as usize, h as usize, Format::Uyvy);
        if number != Some(n as u16) {
            wrong.push(format!("picture {n} shows {number:?}"));
        }
        if n % 50 == 7 {
            clip.draw(n as u64, false, &mut sent);
            let error = |from: usize| {
                let squares: f64 = sent.iter().zip(&out).skip(from).step_by(2).map(|(a, b)| f64::from(a.abs_diff(*b)).powi(2)).sum();
                10.0 * (255.0 * 255.0 / (squares / (sent.len() / 2) as f64)).log10()
            };
            let (luma, color) = (error(1), error(0));
            eprintln!("picture {n}: {luma:.1} dB, color {color:.1} dB");
            if luma < 28.0 || color < 28.0 {
                wrong.push(format!("picture {n} is only {luma:.1} dB like the one sent, its color {color:.1} dB"));
            }
        }
    }
    (wrong, arrived)
}

fn case(size: (i32, i32), rate: (u64, u64), profile: &str, receivers: usize) {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let (_program, port, slips) = sender(&format!("{} {} {} {} {profile} {receivers}", size.0, size.1, rate.0, rate.1));
    let results: Vec<_> = std::thread::scope(|s| {
        let all: Vec<_> = (0..receivers).map(|n| s.spawn(move || receiver(port, size, rate, n == 0))).collect();
        all.into_iter().map(|r| r.join().unwrap()).collect()
    });
    let slips = slips.join().unwrap();
    assert_eq!(slips.len() as u64, SECS * rate.0 / rate.1, "the sender's account of its pictures");
    let most = slips.iter().fold(0f64, |m, s| m.max(*s));
    eprintln!("{size:?} at {rate:?}: the sender handed pictures over up to {most:.1} ms after their time");
    let mut wrong = Vec::new();
    for (n, (errors, arrived)) in results.into_iter().enumerate() {
        wrong.extend(errors.into_iter().map(|w| format!("receiver {n}: {w}")));
        // From when the sender handed each picture over: how late the sender
        // itself was (a busy machine) is not the way's doing.
        let late: Vec<f64> = arrived.iter().map(|&(i, l)| l - slips[i]).collect();
        let span = late.iter().fold(f64::MIN, |m, l| m.max(*l)) - late.iter().fold(f64::MAX, |m, l| m.min(*l));
        eprintln!("receiver {n}: pictures arriving within {span:.1} ms of each other");
        // The next picture is due by then.
        if span > 1e3 * rate.1 as f64 / rate.0 as f64 * 2.0 {
            wrong.push(format!("receiver {n}: pictures come up to {span:.1} ms later than others"));
        }
    }
    assert!(wrong.is_empty(), "{size:?} at {rate:?}, {profile}:\n{}", wrong.join("\n"));
}

#[test]
fn every_picture_arrives_at_1080p_in_every_quality() {
    for (rate, profile) in [((60, 1), "sq"), ((60, 1), "hq"), ((60, 1), "lq"), ((30, 1), "sq"), ((25, 1), "sq"), ((50, 1), "sq"), ((30_000, 1001), "sq"), ((60_000, 1001), "sq")] {
        case((1920, 1080), rate, profile, 1);
    }
}

#[test]
fn every_picture_arrives_at_2160p() {
    case((3840, 2160), (30, 1), "sq", 1);
    case((3840, 2160), (60, 1), "sq", 1);
}

/// A multiview, a recorder and the switchers of a house take one source.
#[test]
fn sixteen_receivers_each_get_every_picture() {
    case((1920, 1080), (30, 1), "sq", 16);
}
